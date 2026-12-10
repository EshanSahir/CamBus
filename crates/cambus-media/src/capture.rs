use crate::control::CameraControlBridge;
use crate::d3d11::{destride_nv12, D3d11Context, D3d11VideoConverter};
use crate::{
    guid_to_bytes, pack_u32_pair, unpack_u32_pair, win_err, CameraCapability, CameraDeviceInfo,
    CaptureSubtype, MediaError, Nv12Frame, Result, Yuy2Frame,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MjpegDec, IMF2DBuffer, IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFMediaBuffer,
    IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader, IMFTransform, MFCreateAttributes,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFMediaType_Video, MFTEnumEx, MFVideoFormat_MJPG, MFVideoFormat_NV12,
    MFVideoFormat_YUY2, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, MF_LOW_LATENCY,
    MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::core::{Interface, GUID, PWSTR};

/// How frames are delivered by [`CameraCaptureSession::read_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOutputKind {
    /// Native `MFVideoFormat_NV12` directly from `IMFSourceReader` (zero color conversion).
    NativeNv12,
    /// Raw `MFVideoFormat_MJPG` decoded via explicit MJPG MFT (`NV12`).
    ExplicitMjpgMft,
    /// Legacy `MFVideoFormat_YUY2` converted on GPU via `ID3D11VideoProcessorBlt`.
    GpuYuy2ToNv12,
}

/// Captured frame ready for the H.264 encoder (carrying a GPU texture when available and/or CPU NV12).
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub output_kind: CaptureOutputKind,
    pub gpu_texture: Option<ID3D11Texture2D>,
    pub cpu_nv12: Option<Nv12Frame>,
}

pub(crate) fn read_mf_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut pwstr = PWSTR::null();
    let mut len = 0u32;
    let res = unsafe { attrs.GetAllocatedString(key, &mut pwstr, &mut len) };
    if res.is_err() || pwstr.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(pwstr.0, len as usize) };
    let text = String::from_utf16_lossy(slice);
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    Some(text)
}

fn enum_video_activates() -> Result<Vec<IMFActivate>> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 1) }.map_err(|e| win_err("MFCreateAttributes", e))?;
    let attrs = attrs.ok_or_else(|| {
        MediaError::InvalidArgument("MFCreateAttributes returned null IMFAttributes".into())
    })?;

    unsafe {
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(|e| win_err("SetGUID(VIDCAP)", e))?;

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe { MFEnumDeviceSources(&attrs, &mut raw_ptr, &mut count) }
        .map_err(|e| win_err("MFEnumDeviceSources", e))?;

    let mut out = Vec::with_capacity(count as usize);
    if !raw_ptr.is_null() {
        for i in 0..(count as usize) {
            let item = unsafe { std::ptr::read(raw_ptr.add(i)) };
            if let Some(act) = item {
                out.push(act);
            }
        }
        unsafe { CoTaskMemFree(Some(raw_ptr.cast())) };
    }
    Ok(out)
}

fn create_raw_reader(
    source: &IMFMediaSource,
    d3d_ctx: Option<&D3d11Context>,
) -> Result<IMFSourceReader> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 4) }.map_err(|e| win_err("MFCreateAttributes", e))?;
    let attrs = attrs.ok_or_else(|| {
        MediaError::InvalidArgument("MFCreateAttributes returned null IMFAttributes".into())
    })?;

    // CRITICAL: Explicitly disable MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING to avoid
    // Microsoft's unoptimized software color converter / resizer latency trap.
    unsafe {
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 0)
            .map_err(|e| win_err("SetUINT32(ENABLE_VIDEO_PROCESSING=0)", e))?;
        attrs
            .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
            .map_err(|e| win_err("SetUINT32(ENABLE_HARDWARE_TRANSFORMS=1)", e))?;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

        if let Some(ctx) = d3d_ctx {
            let _ = attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, ctx.dxgi_manager());
        }
    }

    unsafe { MFCreateSourceReaderFromMediaSource(source, &attrs) }
        .map_err(|e| win_err("MFCreateSourceReaderFromMediaSource", e))
}

fn probe_reader_capabilities(reader: &IMFSourceReader) -> Vec<CameraCapability> {
    let mut caps = Vec::new();
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut idx = 0u32;

    loop {
        let mt = match unsafe { reader.GetNativeMediaType(stream, idx) } {
            Ok(mt) => mt,
            Err(_) => break,
        };
        idx += 1;

        let subtype_guid = match unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
            Ok(g) => g,
            Err(_) => continue,
        };
        let frame_size = match unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) } {
            Ok(v) => v,
            Err(_) => continue,
        };
        let frame_rate = unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(pack_u32_pair(30, 1));

        let (width, height) = unpack_u32_pair(frame_size);
        let (fps_num, fps_den) = unpack_u32_pair(frame_rate);
        if width == 0 || height == 0 || fps_den == 0 {
            continue;
        }
        let fps = (fps_num as f32) / (fps_den as f32);
        caps.push(CameraCapability {
            width,
            height,
            fps_num,
            fps_den,
            fps,
            subtype: CaptureSubtype::from_mf_guid(subtype_guid),
            subtype_guid: guid_to_bytes(subtype_guid),
        });
    }

    caps
}

/// Enumerate all physical video capture devices via `MFEnumDeviceSources` and probe each
/// device's native `IMFSourceReader` capabilities (without `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`).
pub fn enumerate_capture_devices() -> Result<Vec<CameraDeviceInfo>> {
    let activates = enum_video_activates()?;
    let mut devices = Vec::with_capacity(activates.len());

    for act in activates {
        let attrs: IMFAttributes = act
            .cast()
            .map_err(|e| win_err("IMFActivate::cast::<IMFAttributes>", e))?;
        let friendly_name =
            read_mf_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_default();
        let symbolic_link =
            read_mf_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                .unwrap_or_default();

        let capabilities = match unsafe { act.ActivateObject::<IMFMediaSource>() } {
            Ok(source) => {
                let caps = match create_raw_reader(&source, None) {
                    Ok(reader) => probe_reader_capabilities(&reader),
                    Err(e) => {
                        tracing::debug!("probe reader failed for {friendly_name}: {e}");
                        Vec::new()
                    }
                };
                unsafe {
                    let _ = source.Shutdown();
                }
                caps
            }
            Err(e) => {
                tracing::debug!("ActivateObject failed for {friendly_name}: {e}");
                Vec::new()
            }
        };

        devices.push(CameraDeviceInfo {
            friendly_name,
            symbolic_link,
            capabilities,
        });
    }

    Ok(devices)
}

/// Select the lowest-overhead native camera capability matching `(target_w, target_h, >= target_fps)`.
///
/// Priority order: `NV12` (1) > `MJPG` (2) > `YUY2` (3).
pub fn select_best_capability(
    caps: &[CameraCapability],
    target_w: u32,
    target_h: u32,
    target_fps: u32,
) -> Option<CameraCapability> {
    let supported: Vec<&CameraCapability> = caps
        .iter()
        .filter(|c| !matches!(c.subtype, CaptureSubtype::Other(_)))
        .collect();
    if supported.is_empty() {
        return None;
    }

    let target_fps_f = target_fps as f32;
    let exact_res_fps: Vec<&CameraCapability> = supported
        .iter()
        .copied()
        .filter(|c| c.width == target_w && c.height == target_h && c.fps + 0.5 >= target_fps_f)
        .collect();

    if !exact_res_fps.is_empty() {
        return exact_res_fps
            .into_iter()
            .min_by(|a, b| {
                a.subtype
                    .priority()
                    .cmp(&b.subtype.priority())
                    .then_with(|| a.fps.partial_cmp(&b.fps).unwrap_or(std::cmp::Ordering::Equal))
            })
            .cloned();
    }

    let exact_res: Vec<&CameraCapability> = supported
        .iter()
        .copied()
        .filter(|c| c.width == target_w && c.height == target_h)
        .collect();
    if !exact_res.is_empty() {
        return exact_res
            .into_iter()
            .min_by(|a, b| {
                a.subtype.priority().cmp(&b.subtype.priority()).then_with(|| {
                    b.fps
                        .partial_cmp(&a.fps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            })
            .cloned();
    }

    // Fallback: closest resolution by pixel count delta, then subtype priority, then FPS >= target.
    let target_pixels = (target_w as i64) * (target_h as i64);
    supported
        .into_iter()
        .min_by(|a, b| {
            let da = ((a.width as i64) * (a.height as i64) - target_pixels).abs();
            let db = ((b.width as i64) * (b.height as i64) - target_pixels).abs();
            da.cmp(&db)
                .then_with(|| a.subtype.priority().cmp(&b.subtype.priority()))
                .then_with(|| {
                    let a_ok = a.fps + 0.5 >= target_fps_f;
                    let b_ok = b.fps + 0.5 >= target_fps_f;
                    b_ok.cmp(&a_ok)
                })
                .then_with(|| {
                    b.fps
                        .partial_cmp(&a.fps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        })
        .cloned()
}

/// Explicit MJPG MFT decoder (hardware MJPG MFT first, then Windows inbox `CLSID_MjpegDec`).
struct MjpgMftDecoder {
    transform: IMFTransform,
    width: u32,
    height: u32,
    output_is_nv12: bool,
    mft_provides_samples: bool,
}

impl MjpgMftDecoder {
    fn new(width: u32, height: u32, fps_num: u32, fps_den: u32) -> Result<Self> {
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_MJPG,
        };
        let out_nv12 = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        // 1) Try hardware MJPG -> NV12 decoder MFTs first.
        if let Ok(dec) = Self::try_enum_flags(
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            &in_info,
            Some(&out_nv12),
            width,
            height,
            fps_num,
            fps_den,
        ) {
            return Ok(dec);
        }

        // 2) Try software/local MJPG -> NV12 MFTs.
        if let Ok(dec) = Self::try_enum_flags(
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            &in_info,
            Some(&out_nv12),
            width,
            height,
            fps_num,
            fps_den,
        ) {
            return Ok(dec);
        }

        // 3) Fallback to Windows inbox CLSID_MjpegDec (supports YUY2/NV12).
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MjpegDec, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| win_err("CoCreateInstance(CLSID_MjpegDec)", e))?;
        Self::configure_transform(transform, width, height, fps_num, fps_den)
    }

    fn try_enum_flags(
        flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
        in_info: &MFT_REGISTER_TYPE_INFO,
        out_info: Option<&MFT_REGISTER_TYPE_INFO>,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    ) -> Result<Self> {
        let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(in_info),
                out_info.map(|o| o as *const _),
                &mut raw_ptr,
                &mut count,
            )
        }
        .map_err(|e| win_err("MFTEnumEx(MJPG decoder)", e))?;

        let mut activates = Vec::with_capacity(count as usize);
        if !raw_ptr.is_null() {
            for i in 0..(count as usize) {
                if let Some(a) = unsafe { std::ptr::read(raw_ptr.add(i)) } {
                    activates.push(a);
                }
            }
            unsafe { CoTaskMemFree(Some(raw_ptr.cast())) };
        }

        for act in activates {
            if let Ok(transform) = unsafe { act.ActivateObject::<IMFTransform>() } {
                if let Ok(configured) =
                    Self::configure_transform(transform, width, height, fps_num, fps_den)
                {
                    return Ok(configured);
                }
            }
        }

        Err(MediaError::NoMftAvailable {
            role: "MJPG decoder",
            reason: "no matching MJPG decoder MFT accepted types".into(),
        })
    }

    fn configure_transform(
        transform: IMFTransform,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    ) -> Result<Self> {
        let in_mt = build_video_media_type(MFVideoFormat_MJPG, width, height, fps_num, fps_den)?;
        unsafe { transform.SetInputType(0, &in_mt, 0) }
            .map_err(|e| win_err("MJPG SetInputType", e))?;

        let out_nv12_mt =
            build_video_media_type(MFVideoFormat_NV12, width, height, fps_num, fps_den)?;
        let output_is_nv12 = if unsafe { transform.SetOutputType(0, &out_nv12_mt, 0) }.is_ok() {
            true
        } else {
            let out_yuy2_mt =
                build_video_media_type(MFVideoFormat_YUY2, width, height, fps_num, fps_den)?;
            unsafe { transform.SetOutputType(0, &out_yuy2_mt, 0) }
                .map_err(|e| win_err("MJPG SetOutputType(NV12/YUY2)", e))?;
            false
        };

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| win_err("MJPG GetOutputStreamInfo", e))?;
        let mft_provides_samples = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32)
            != 0;

        Ok(Self {
            transform,
            width,
            height,
            output_is_nv12,
            mft_provides_samples,
        })
    }

    fn decode_packet(
        &mut self,
        mjpg_bytes: &[u8],
        pts_100ns: i64,
        pts_us: u64,
    ) -> Result<Option<(bool, Vec<u8>)>> {
        let in_buf = unsafe { MFCreateMemoryBuffer(mjpg_bytes.len() as u32) }
            .map_err(|e| win_err("MFCreateMemoryBuffer(MJPG)", e))?;
        unsafe {
            let mut ptr = std::ptr::null_mut();
            in_buf
                .Lock(&mut ptr, None, None)
                .map_err(|e| win_err("IMFMediaBuffer::Lock", e))?;
            std::ptr::copy_nonoverlapping(mjpg_bytes.as_ptr(), ptr, mjpg_bytes.len());
            in_buf
                .Unlock()
                .map_err(|e| win_err("IMFMediaBuffer::Unlock", e))?;
            in_buf
                .SetCurrentLength(mjpg_bytes.len() as u32)
                .map_err(|e| win_err("IMFMediaBuffer::SetCurrentLength", e))?;
        }

        let in_sample = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample", e))?;
        unsafe {
            in_sample
                .AddBuffer(&in_buf)
                .map_err(|e| win_err("IMFSample::AddBuffer", e))?;
            let _ = in_sample.SetSampleTime(pts_100ns);
        }

        unsafe { self.transform.ProcessInput(0, &in_sample, 0) }
            .map_err(|e| win_err("MJPG ProcessInput", e))?;

        let expected_bytes = if self.output_is_nv12 {
            Nv12Frame::expected_bytes(self.width, self.height)
        } else {
            (self.width as usize) * (self.height as usize) * 2
        };

        loop {
            let out_sample = if self.mft_provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample", e))?;
                let b = unsafe { MFCreateMemoryBuffer(expected_bytes as u32) }
                    .map_err(|e| win_err("MFCreateMemoryBuffer(MJPG out)", e))?;
                unsafe {
                    s.AddBuffer(&b)
                        .map_err(|e| win_err("IMFSample::AddBuffer", e))?;
                }
                Some(s)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;

            let res = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_buf.pSample) };
            let _events = unsafe { std::mem::ManuallyDrop::take(&mut out_buf.pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt {
                        let data = extract_cpu_sample_bytes(
                            &sample,
                            self.width,
                            self.height,
                            self.output_is_nv12,
                        )?;
                        let _ = pts_us;
                        return Ok(Some((self.output_is_nv12, data)));
                    }
                    return Ok(None);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // Re-select output media type if MJPG decoder reports exact dimensions/stride.
                    let mt = unsafe { self.transform.GetOutputAvailableType(0, 0) }
                        .map_err(|err| win_err("MJPG GetOutputAvailableType", err))?;
                    let sub = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or(MFVideoFormat_NV12);
                    self.output_is_nv12 = sub == MFVideoFormat_NV12;
                    unsafe { self.transform.SetOutputType(0, &mt, 0) }
                        .map_err(|err| win_err("MJPG SetOutputType(stream change)", err))?;
                    continue;
                }
                Err(e) => return Err(win_err("MJPG ProcessOutput", e)),
            }
        }
    }
}

fn build_video_media_type(
    subtype: GUID,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| win_err("MFCreateMediaType", e))?;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("SetGUID(MF_MT_MAJOR_TYPE)", e))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|e| win_err("SetGUID(MF_MT_SUBTYPE)", e))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))
            .map_err(|e| win_err("SetUINT64(MF_MT_FRAME_SIZE)", e))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps_num.max(1), fps_den.max(1)))
            .map_err(|e| win_err("SetUINT64(MF_MT_FRAME_RATE)", e))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("SetUINT32(MF_MT_INTERLACE_MODE)", e))?;
    }
    Ok(mt)
}

fn extract_cpu_sample_bytes(
    sample: &IMFSample,
    width: u32,
    height: u32,
    is_nv12: bool,
) -> Result<Vec<u8>> {
    let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| win_err("ConvertToContiguousBuffer", e))?;

    if is_nv12 {
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }
                .map_err(|e| win_err("IMF2DBuffer::Lock2D", e))?;
            let pitch_usize = pitch.unsigned_abs() as usize;
            let total_rows = (height as usize) * 3 / 2;
            let len = pitch_usize * total_rows;
            let slice = unsafe { std::slice::from_raw_parts(scanline0, len) };
            let res = destride_nv12(slice, pitch_usize, width, height);
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            return res;
        }
    }

    let mut ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
        .map_err(|e| win_err("IMFMediaBuffer::Lock", e))?;
    let bytes = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec();
    unsafe {
        let _ = buffer.Unlock();
    }
    Ok(bytes)
}

/// Active physical camera capture session backed by `IMFSourceReader` (WITHOUT
/// `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`).
pub struct CameraCaptureSession {
    source: IMFMediaSource,
    reader: IMFSourceReader,
    control: CameraControlBridge,
    active_cap: CameraCapability,
    d3d_ctx: Option<D3d11Context>,
    video_converter: Option<D3d11VideoConverter>,
    mjpg_decoder: Option<MjpgMftDecoder>,
    symbolic_link: String,
    friendly_name: String,
    invalidated: bool,
    closed: bool,
}

impl CameraCaptureSession {
    /// Open a physical webcam by symbolic link (or `None` to open the first available camera),
    /// select the lowest-overhead native stream (`NV12 > MJPG > YUY2`), and apply low-light
    /// FPS lock (`AUTO_EXPOSURE_PRIORITY = 0`) if `lock_smooth_fps == true`.
    pub fn open(
        symbolic_link: Option<&str>,
        width: u32,
        height: u32,
        fps: u32,
        d3d_ctx: Option<D3d11Context>,
        lock_smooth_fps: bool,
    ) -> Result<Self> {
        let activates = enum_video_activates()?;
        if activates.is_empty() {
            return Err(MediaError::DeviceNotFound(
                "no physical video capture devices found".into(),
            ));
        }

        let mut selected_act = None;
        let mut friendly_name = String::new();
        let mut resolved_link = String::new();

        for act in activates {
            let attrs: IMFAttributes = act
                .cast()
                .map_err(|e| win_err("IMFActivate::cast::<IMFAttributes>", e))?;
            let link =
                read_mf_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                    .unwrap_or_default();
            let name =
                read_mf_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_default();

            if symbolic_link.is_none() || symbolic_link == Some(link.as_str()) {
                selected_act = Some(act);
                friendly_name = name;
                resolved_link = link;
                break;
            }
        }

        let act = selected_act.ok_or_else(|| {
            MediaError::DeviceNotFound(symbolic_link.unwrap_or("<first>").to_string())
        })?;

        let source: IMFMediaSource = unsafe { act.ActivateObject() }
            .map_err(|e| win_err("IMFActivate::ActivateObject(IMFMediaSource)", e))?;

        let init_res = (|| -> Result<Self> {
            let reader = create_raw_reader(&source, d3d_ctx.as_ref())?;
            let control = CameraControlBridge::from_source_reader(&reader);

            let caps = probe_reader_capabilities(&reader);
            let active_cap = select_best_capability(&caps, width, height, fps).ok_or(
                MediaError::NoMatchingCapability { width, height, fps },
            )?;

            Self::apply_native_mode(&reader, &active_cap)?;

            if lock_smooth_fps {
                if let Err(e) = control.set_low_light_fps_lock(true) {
                    tracing::warn!(
                        "low-light FPS lock (AUTO_EXPOSURE_PRIORITY=0) unsupported on {friendly_name}: {e}"
                    );
                }
            }

            let video_converter = match d3d_ctx.as_ref() {
                Some(ctx) => Some(D3d11VideoConverter::new(ctx)?),
                None => None,
            };

            let mjpg_decoder = if active_cap.subtype == CaptureSubtype::Mjpg {
                Some(MjpgMftDecoder::new(
                    active_cap.width,
                    active_cap.height,
                    active_cap.fps_num,
                    active_cap.fps_den,
                )?)
            } else {
                None
            };

            Ok(Self {
                source: source.clone(),
                reader,
                control,
                active_cap,
                d3d_ctx,
                video_converter,
                mjpg_decoder,
                symbolic_link: resolved_link,
                friendly_name,
                invalidated: false,
                closed: false,
            })
        })();

        if init_res.is_err() {
            unsafe {
                let _ = source.Shutdown();
            }
        }
        init_res
    }

    fn apply_native_mode(reader: &IMFSourceReader, cap: &CameraCapability) -> Result<()> {
        let subtype = cap.subtype.to_mf_guid().ok_or_else(|| {
            MediaError::UnsupportedFormat("cannot apply non-standard subtype".into())
        })?;
        let mt = build_video_media_type(subtype, cap.width, cap.height, cap.fps_num, cap.fps_den)?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        unsafe { reader.SetCurrentMediaType(stream, None, &mt) }
            .map_err(|e| win_err("IMFSourceReader::SetCurrentMediaType", e))
    }

    pub fn active_capability(&self) -> &CameraCapability {
        &self.active_cap
    }

    pub fn control(&self) -> &CameraControlBridge {
        &self.control
    }

    pub fn symbolic_link(&self) -> &str {
        &self.symbolic_link
    }

    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    pub fn is_invalidated(&self) -> bool {
        self.invalidated || self.closed
    }

    /// Idempotently shut down `IMFMediaSource` and release GPU/MFT capture resources cleanly.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.mjpg_decoder = None;
        self.video_converter = None;
        unsafe {
            let _ = self.source.Shutdown();
        }
    }

    /// Reconfigure the capture stream (`CMD_SET_FORMAT` handler) without recreating the media source.
    pub fn reconfigure(&mut self, width: u32, height: u32, fps: u32) -> Result<CameraCapability> {
        if self.closed || self.invalidated {
            return Err(MediaError::CameraDisconnected {
                context: "CameraCaptureSession::reconfigure(invalidated)",
                hresult: MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0,
            });
        }
        let caps = probe_reader_capabilities(&self.reader);
        let next_cap = select_best_capability(&caps, width, height, fps).ok_or(
            MediaError::NoMatchingCapability { width, height, fps },
        )?;
        Self::apply_native_mode(&self.reader, &next_cap)?;

        self.mjpg_decoder = if next_cap.subtype == CaptureSubtype::Mjpg {
            Some(MjpgMftDecoder::new(
                next_cap.width,
                next_cap.height,
                next_cap.fps_num,
                next_cap.fps_den,
            )?)
        } else {
            None
        };
        self.active_cap = next_cap.clone();
        Ok(next_cap)
    }

    /// Read the next frame synchronously from `IMFSourceReader`, converting MJPG / YUY2 into NV12
    /// according to the zero-waste pipeline rules.
    pub fn read_frame(&mut self) -> Result<Option<CapturedFrame>> {
        if self.closed || self.invalidated {
            return Err(MediaError::CameraDisconnected {
                context: "CameraCaptureSession::read_frame(already closed)",
                hresult: MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0,
            });
        }

        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mut flags = 0u32;
        let mut timestamp_100ns = 0i64;
        let mut sample: Option<IMFSample> = None;

        if let Err(e) = unsafe {
            self.reader.ReadSample(
                stream,
                0,
                None,
                Some(&mut flags),
                Some(&mut timestamp_100ns),
                Some(&mut sample),
            )
        } {
            let mapped = win_err("IMFSourceReader::ReadSample", e);
            if mapped.is_camera_recoverable() || matches!(mapped, MediaError::CameraPrivacyBlocked { .. }) {
                self.invalidated = true;
                self.close();
            }
            return Err(mapped);
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            self.invalidated = true;
            self.close();
            return Err(MediaError::EndOfStream);
        }
        if (flags & MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
            self.invalidated = true;
            self.close();
            return Err(MediaError::CameraDisconnected {
                context: "IMFSourceReader::ReadSample(MF_SOURCE_READERF_ERROR)",
                hresult: MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0,
            });
        }

        let Some(sample) = sample else {
            return Ok(None);
        };
        let pts_us = (timestamp_100ns.max(0) as u64) / 10;
        let w = self.active_cap.width;
        let h = self.active_cap.height;

        match self.active_cap.subtype {
            CaptureSubtype::Nv12 => {
                // Check if sample already wraps an ID3D11Texture2D via IMFDXGIBuffer.
                if let Ok(buf0) = unsafe { sample.GetBufferByIndex(0) } {
                    if let Ok(dxgi_buf) = buf0.cast::<IMFDXGIBuffer>() {
                        let mut raw_tex = std::ptr::null_mut();
                        if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex) }
                            .is_ok()
                            && !raw_tex.is_null()
                        {
                            let tex = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
                            return Ok(Some(CapturedFrame {
                                width: w,
                                height: h,
                                pts_us,
                                output_kind: CaptureOutputKind::NativeNv12,
                                gpu_texture: Some(tex),
                                cpu_nv12: None,
                            }));
                        }
                    }
                }

                let nv12_bytes = extract_cpu_sample_bytes(&sample, w, h, true)?;
                let frame = Nv12Frame::new(w, h, pts_us, nv12_bytes)?;
                let gpu_texture = match self.d3d_ctx.as_ref() {
                    Some(ctx) => Some(ctx.upload_nv12(&frame)?),
                    None => None,
                };
                Ok(Some(CapturedFrame {
                    width: w,
                    height: h,
                    pts_us,
                    output_kind: CaptureOutputKind::NativeNv12,
                    gpu_texture,
                    cpu_nv12: Some(frame),
                }))
            }

            CaptureSubtype::Mjpg => {
                let raw_mjpg = extract_cpu_sample_bytes(&sample, w, h, false)?;
                let dec = self.mjpg_decoder.as_mut().ok_or_else(|| {
                    MediaError::NoMftAvailable {
                        role: "MJPG decoder",
                        reason: "MJPG decoder was not initialized".into(),
                    }
                })?;
                match dec.decode_packet(&raw_mjpg, timestamp_100ns, pts_us)? {
                    Some((true, nv12_bytes)) => {
                        let frame = Nv12Frame::new(w, h, pts_us, nv12_bytes)?;
                        let gpu_texture = match self.d3d_ctx.as_ref() {
                            Some(ctx) => Some(ctx.upload_nv12(&frame)?),
                            None => None,
                        };
                        Ok(Some(CapturedFrame {
                            width: w,
                            height: h,
                            pts_us,
                            output_kind: CaptureOutputKind::ExplicitMjpgMft,
                            gpu_texture,
                            cpu_nv12: Some(frame),
                        }))
                    }
                    Some((false, yuy2_bytes)) => {
                        let yuy2 = Yuy2Frame {
                            width: w,
                            height: h,
                            pts_us,
                            data: yuy2_bytes,
                        };
                        let (gpu_tex, cpu_nv12) = self.convert_yuy2_frame_to_nv12(&yuy2)?;
                        Ok(Some(CapturedFrame {
                            width: w,
                            height: h,
                            pts_us,
                            output_kind: CaptureOutputKind::ExplicitMjpgMft,
                            gpu_texture: gpu_tex,
                            cpu_nv12,
                        }))
                    }
                    None => Ok(None),
                }
            }

            CaptureSubtype::Yuy2 => {
                let yuy2_bytes = extract_cpu_sample_bytes(&sample, w, h, false)?;
                let yuy2 = Yuy2Frame {
                    width: w,
                    height: h,
                    pts_us,
                    data: yuy2_bytes,
                };
                let (gpu_tex, cpu_nv12) = self.convert_yuy2_frame_to_nv12(&yuy2)?;
                Ok(Some(CapturedFrame {
                    width: w,
                    height: h,
                    pts_us,
                    output_kind: CaptureOutputKind::GpuYuy2ToNv12,
                    gpu_texture: gpu_tex,
                    cpu_nv12,
                }))
            }

            CaptureSubtype::Other(code) => Err(MediaError::UnsupportedFormat(format!(
                "unsupported camera subtype 0x{code:08x}"
            ))),
        }
    }

    fn convert_yuy2_frame_to_nv12(
        &mut self,
        yuy2: &Yuy2Frame,
    ) -> Result<(Option<ID3D11Texture2D>, Option<Nv12Frame>)> {
        if let (Some(ctx), Some(conv)) = (self.d3d_ctx.as_ref(), self.video_converter.as_mut()) {
            let yuy2_tex = ctx.upload_yuy2(yuy2)?;
            let nv12_tex = conv.yuy2_to_nv12(ctx, &yuy2_tex)?;
            return Ok((Some(nv12_tex), None));
        }
        // CPU fallback only if no D3D11Context was supplied by caller.
        let nv12 = yuy2_to_nv12_cpu_fallback(yuy2)?;
        Ok((None, Some(nv12)))
    }
}

impl Drop for CameraCaptureSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Pure CPU `YUY2 -> NV12` conversion fallback used ONLY when a caller opens capture without a `D3d11Context`.
pub fn yuy2_to_nv12_cpu_fallback(yuy2: &Yuy2Frame) -> Result<Nv12Frame> {
    let w = yuy2.width as usize;
    let h = yuy2.height as usize;
    if w == 0 || h == 0 || (w % 2) != 0 || (h % 2) != 0 {
        return Err(MediaError::InvalidArgument(format!(
            "YUY2 dimensions must be positive even integers, got {}x{}",
            yuy2.width, yuy2.height
        )));
    }
    let expected = w * h * 2;
    if yuy2.data.len() < expected {
        return Err(MediaError::BufferTooSmall {
            expected,
            actual: yuy2.data.len(),
        });
    }

    let y_len = w * h;
    let mut out = vec![0u8; y_len + y_len / 2];

    for row in 0..h {
        let src_row = &yuy2.data[row * w * 2..(row + 1) * w * 2];
        let y_dst = &mut out[row * w..(row + 1) * w];
        for pair in 0..(w / 2) {
            y_dst[pair * 2] = src_row[pair * 4];
            y_dst[pair * 2 + 1] = src_row[pair * 4 + 2];
        }
    }

    for row_pair in 0..(h / 2) {
        let r0 = &yuy2.data[(row_pair * 2) * w * 2..(row_pair * 2 + 1) * w * 2];
        let r1 = &yuy2.data[(row_pair * 2 + 1) * w * 2..(row_pair * 2 + 2) * w * 2];
        let uv_dst = &mut out[y_len + row_pair * w..y_len + (row_pair + 1) * w];
        for pair in 0..(w / 2) {
            let u = ((r0[pair * 4 + 1] as u16) + (r1[pair * 4 + 1] as u16)) / 2;
            let v = ((r0[pair * 4 + 3] as u16) + (r1[pair * 4 + 3] as u16)) / 2;
            uv_dst[pair * 2] = u as u8;
            uv_dst[pair * 2 + 1] = v as u8;
        }
    }

    Ok(Nv12Frame {
        width: yuy2.width,
        height: yuy2.height,
        pts_us: yuy2.pts_us,
        data: out,
    })
}
