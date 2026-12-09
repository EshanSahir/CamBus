use crate::capture::read_mf_string;
use crate::d3d11::{
    destride_nv12, AdapterLuid, D3d11Context, D3d11VideoConverter, StagingNv12Ring,
};
use crate::{
    classify_hresult, pack_u32_pair, unpack_u32_pair, validate_annex_b_access_unit, win_err,
    MediaError, Nv12Frame, Result,
};
use cambus_shm::{ShmWriter, CAMBUS_FOURCC_NV12, CAMBUS_SLOT_FLAG_KEYFRAME};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate,
    IMFAttributes, IMFDXGIBuffer, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFSample, IMFTransform, MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFTEnum2, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_ADAPTER_LUID,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    METransformHaveOutput, METransformNeedInput,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::core::Interface;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264DecoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub force_software: bool,
}

impl Default for H264DecoderConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            force_software: false,
        }
    }
}

/// Server-side D3D11VA Hardware H.264 Decoder MFT + 2-slot `D3D11_USAGE_STAGING`
/// `RowPitch`-aware NV12 de-strider.
pub struct H264Decoder {
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    pending_need_input: usize,
    d3d_ctx: Option<D3d11Context>,
    staging_ring: Option<StagingNv12Ring>,
    video_converter: Option<D3d11VideoConverter>,
    width: u32,
    height: u32,
    fps: u32,
    is_hardware: bool,
    backend_name: String,
    adapter_luid: Option<AdapterLuid>,
    mft_provides_samples: bool,
    output_buf_bytes: u32,
}

impl H264Decoder {
    /// Instantiate a low-latency D3D11VA Hardware H.264 Decoder MFT bound via
    /// `IMFDXGIDeviceManager` (falling back to CPU `CLSID_MSH264DecoderMFT` if unavailable).
    pub fn new(d3d_ctx: Option<D3d11Context>, config: H264DecoderConfig) -> Result<Self> {
        if !config.force_software {
            if let Some(ref ctx) = d3d_ctx {
                if let Ok(dec) = Self::try_hardware_mfts(ctx, &config) {
                    return Ok(dec);
                }
                if let Ok(dec) = Self::try_inbox_d3d11va(ctx, &config) {
                    return Ok(dec);
                }
            }
        }

        Self::new_software_fallback(d3d_ctx, &config)
    }

    fn try_hardware_mfts(ctx: &D3d11Context, config: &H264DecoderConfig) -> Result<Self> {
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        let mut enum_attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut enum_attrs, 1) }
            .map_err(|e| win_err("MFCreateAttributes(decoder enum)", e))?;
        let enum_attrs = enum_attrs.unwrap();

        let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnum2(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &enum_attrs,
                &mut raw_ptr,
                &mut count,
            )
        }
        .map_err(|e| win_err("MFTEnum2(H264 hardware decoder)", e))?;

        let target_luid = ctx.adapter_luid().as_u64();
        let target_vendor = ctx.adapter().vendor_id_attr();

        struct Cand {
            act: IMFActivate,
            name: String,
            luid_match: bool,
            vendor_match: bool,
        }

        let mut cands = Vec::with_capacity(count as usize);
        if !raw_ptr.is_null() {
            for i in 0..(count as usize) {
                if let Some(act) = unsafe { std::ptr::read(raw_ptr.add(i)) } {
                    let attrs: Option<IMFAttributes> = act.cast().ok();
                    let name = attrs
                        .as_ref()
                        .and_then(|a| read_mf_string(a, &MFT_FRIENDLY_NAME_Attribute))
                        .unwrap_or_else(|| "Hardware H.264 Decoder MFT".to_string());
                    let luid = attrs
                        .as_ref()
                        .and_then(|a| unsafe { a.GetUINT64(&MFT_ENUM_ADAPTER_LUID) }.ok());
                    let vendor = attrs
                        .as_ref()
                        .and_then(|a| read_mf_string(a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute));
                    cands.push(Cand {
                        act,
                        name,
                        luid_match: luid == Some(target_luid),
                        vendor_match: vendor
                            .as_deref()
                            .map(|v| v.eq_ignore_ascii_case(&target_vendor))
                            .unwrap_or(false),
                    });
                }
            }
            unsafe { CoTaskMemFree(Some(raw_ptr.cast())) };
        }

        cands.sort_by_key(|c| (!c.luid_match, !c.vendor_match));

        for cand in cands {
            if let Ok(transform) = unsafe { cand.act.ActivateObject::<IMFTransform>() } {
                if let Ok(dec) =
                    Self::init_transform(transform, Some(ctx.clone()), config, true, cand.name)
                {
                    return Ok(dec);
                }
            }
        }

        Err(MediaError::NoMftAvailable {
            role: "decoder",
            reason: "no enumerated hardware H.264 decoder MFT initialized".into(),
        })
    }

    fn try_inbox_d3d11va(ctx: &D3d11Context, config: &H264DecoderConfig) -> Result<Self> {
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| win_err("CoCreateInstance(CLSID_MSH264DecoderMFT)", e))?;
        Self::init_transform(
            transform,
            Some(ctx.clone()),
            config,
            true,
            "Microsoft D3D11VA H.264 Decoder MFT".to_string(),
        )
    }

    fn new_software_fallback(
        d3d_ctx: Option<D3d11Context>,
        config: &H264DecoderConfig,
    ) -> Result<Self> {
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| win_err("CoCreateInstance(CLSID_MSH264DecoderMFT SW)", e))?;
        Self::init_transform(
            transform,
            d3d_ctx,
            config,
            false,
            "Microsoft H.264 Software Decoder MFT".to_string(),
        )
    }

    fn init_transform(
        transform: IMFTransform,
        d3d_ctx: Option<D3d11Context>,
        config: &H264DecoderConfig,
        use_d3d11va: bool,
        backend_name: String,
    ) -> Result<Self> {
        let mut is_async = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
            if is_async {
                unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                    .map_err(|e| win_err("Decoder MF_TRANSFORM_ASYNC_UNLOCK=1", e))?;
            }
        }

        if use_d3d11va {
            let ctx = d3d_ctx.as_ref().ok_or_else(|| {
                MediaError::InvalidArgument("D3D11VA decoder requires D3d11Context".into())
            })?;
            let mgr_ptr = ctx.dxgi_manager().as_raw() as usize;
            unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr) }
                .map_err(|e| win_err("Decoder MFT_MESSAGE_SET_D3D_MANAGER", e))?;
        }

        // Mandatory low-latency decoder mode: never buffer future frames waiting for B-frames.
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            if let Err(e) = crate::encoder::set_codec_api_u32_or_bool(
                &api,
                &CODECAPI_AVLowLatencyMode,
                true,
            ) {
                tracing::warn!("decoder CODECAPI_AVLowLatencyMode failed: {e}");
            }
        }

        // Input type H.264 first, then output type NV12.
        let in_mt = unsafe { MFCreateMediaType() }.map_err(|e| win_err("MFCreateMediaType", e))?;
        unsafe {
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| win_err("SetGUID(MAJOR_TYPE)", e))?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| win_err("SetGUID(H264)", e))?;
            in_mt
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u32_pair(config.width.max(2), config.height.max(2)),
                )
                .map_err(|e| win_err("SetUINT64(FRAME_SIZE)", e))?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps.max(1), 1))
                .map_err(|e| win_err("SetUINT64(FRAME_RATE)", e))?;
            in_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| win_err("SetUINT32(INTERLACE_MODE)", e))?;
            transform
                .SetInputType(0, &in_mt, 0)
                .map_err(|e| win_err("Decoder SetInputType(H264)", e))?;
        }

        select_nv12_output_type(&transform, config.width, config.height, config.fps)?;

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| win_err("Decoder GetOutputStreamInfo", e))?;
        let mft_provides_samples = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32)
            != 0;
        let output_buf_bytes = stream_info
            .cbSize
            .max((config.width * config.height * 3 / 2).max(256 * 1024));

        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| win_err("Decoder BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| win_err("Decoder START_OF_STREAM", e))?;
        }

        let staging_ring = match d3d_ctx.as_ref() {
            Some(ctx) => Some(StagingNv12Ring::new(ctx, config.width, config.height)?),
            None => None,
        };
        let video_converter = match d3d_ctx.as_ref() {
            Some(ctx) => D3d11VideoConverter::new(ctx).ok(),
            None => None,
        };
        let adapter_luid = d3d_ctx.as_ref().map(|c| c.adapter_luid());
        let event_gen = if is_async {
            transform.cast::<IMFMediaEventGenerator>().ok()
        } else {
            None
        };

        Ok(Self {
            transform,
            event_gen,
            is_async,
            pending_need_input: 0,
            d3d_ctx,
            staging_ring,
            video_converter,
            width: config.width,
            height: config.height,
            fps: config.fps,
            is_hardware: use_d3d11va,
            backend_name,
            adapter_luid,
            mft_provides_samples,
            output_buf_bytes,
        })
    }

    pub fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    pub fn adapter_luid(&self) -> Option<AdapterLuid> {
        self.adapter_luid
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn d3d_context(&self) -> Option<&D3d11Context> {
        self.d3d_ctx.as_ref()
    }

    fn classify_err(&self, context: &'static str, err: windows::core::Error) -> MediaError {
        let reason = self
            .d3d_ctx
            .as_ref()
            .and_then(|c| c.device_removed_reason());
        classify_hresult(context, err, reason)
    }

    /// Rebuild the D3D11VA decoder, staging ring, video converter, and underlying `D3d11Context`
    /// after a GPU TDR (`MediaError::DeviceLost`) or sleep/resume device invalidation.
    pub fn rebuild(&mut self, fresh_d3d: Option<D3d11Context>) -> Result<()> {
        let next_d3d = match fresh_d3d {
            Some(ctx) => Some(ctx),
            None => match self.d3d_ctx.take() {
                Some(mut old) => {
                    old.rebuild()?;
                    Some(old)
                }
                None => None,
            },
        };
        let cfg = H264DecoderConfig {
            width: self.width,
            height: self.height,
            fps: self.fps,
            force_software: !self.is_hardware,
        };
        let rebuilt = Self::new(next_d3d, cfg)?;
        *self = rebuilt;
        Ok(())
    }

    /// Decode one H.264 Annex-B Access Unit (`SPS+PPS+IDR` or `P`-frame) immediately via
    /// D3D11VA + 2-slot `D3D11_USAGE_STAGING` RowPitch-aware de-striding.
    pub fn decode(&mut self, annex_b_au: &[u8], pts_us: u64) -> Result<Vec<Nv12Frame>> {
        self.decode_with_target(annex_b_au, pts_us, None)
    }

    /// Decode one H.264 Annex-B Access Unit and optionally run a GPU `ID3D11VideoProcessorBlt`
    /// center-crop/scale guard so the returned `Nv12Frame` always matches `target_dims`.
    pub fn decode_with_target(
        &mut self,
        annex_b_au: &[u8],
        pts_us: u64,
        target_dims: Option<(u32, u32)>,
    ) -> Result<Vec<Nv12Frame>> {
        validate_annex_b_access_unit(annex_b_au)?;

        let in_buf = unsafe { MFCreateMemoryBuffer(annex_b_au.len() as u32) }
            .map_err(|e| win_err("MFCreateMemoryBuffer(H264 dec in)", e))?;
        unsafe {
            let mut ptr = std::ptr::null_mut();
            in_buf
                .Lock(&mut ptr, None, None)
                .map_err(|e| win_err("Decoder input Lock", e))?;
            std::ptr::copy_nonoverlapping(annex_b_au.as_ptr(), ptr, annex_b_au.len());
            in_buf
                .Unlock()
                .map_err(|e| win_err("Decoder input Unlock", e))?;
            in_buf
                .SetCurrentLength(annex_b_au.len() as u32)
                .map_err(|e| win_err("Decoder input SetCurrentLength", e))?;
        }

        let sample = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample(dec in)", e))?;
        let pts_100ns = (pts_us as i64) * 10;
        let dur_100ns = 10_000_000i64 / (self.fps.max(1) as i64);
        unsafe {
            sample
                .AddBuffer(&in_buf)
                .map_err(|e| win_err("Decoder AddBuffer", e))?;
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(dur_100ns);
        }

        let mut out = Vec::new();
        if self.is_async {
            self.wait_for_need_input(&mut out, target_dims)?;
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| self.classify_err("Async H264 Decoder ProcessInput", e))?;
            self.pending_need_input = self.pending_need_input.saturating_sub(1);
            self.drain_async_after_input(&mut out, target_dims)?;
        } else {
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.drain_sync_outputs(&mut out, target_dims)?;
                    unsafe { self.transform.ProcessInput(0, &sample, 0) }
                        .map_err(|e2| self.classify_err("Sync H264 Decoder ProcessInput retry", e2))?;
                }
                Err(e) => return Err(self.classify_err("Sync H264 Decoder ProcessInput", e)),
            }
            self.drain_sync_outputs(&mut out, target_dims)?;
        }

        Ok(out)
    }

    /// Decode an Annex-B Access Unit and write every resulting tight NV12 frame straight into
    /// `cambus_shm::ShmWriter` (for `cambus-server`). Returns the number of published frames.
    pub fn decode_into_shm(
        &mut self,
        annex_b_au: &[u8],
        pts_us: u64,
        writer: &mut ShmWriter,
        target_dims: Option<(u32, u32)>,
        is_keyframe: bool,
    ) -> Result<usize> {
        let frames = self.decode_with_target(annex_b_au, pts_us, target_dims)?;
        let flags = if is_keyframe {
            CAMBUS_SLOT_FLAG_KEYFRAME
        } else {
            0
        };
        let mut published = 0usize;
        for f in frames {
            writer
                .publish_frame(
                    f.width,
                    f.height,
                    CAMBUS_FOURCC_NV12,
                    f.width,
                    &f.data,
                    f.pts_us,
                    flags,
                )
                .map_err(|e| MediaError::InvalidArgument(format!("ShmWriter::publish_frame: {e}")))?;
            published += 1;
        }
        Ok(published)
    }

    /// Flush buffered decoder frames at end-of-stream.
    pub fn flush(&mut self, target_dims: Option<(u32, u32)>) -> Result<Vec<Nv12Frame>> {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
        let mut out = Vec::new();
        if self.is_async {
            if let Some(eg) = self.event_gen.clone() {
                while let Ok(ev) = unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    let et = unsafe { ev.GetType() }.unwrap_or(0);
                    if et == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(&mut out, target_dims)?;
                    } else if et == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    }
                }
            }
        } else {
            self.drain_sync_outputs(&mut out, target_dims)?;
        }
        Ok(out)
    }

    fn wait_for_need_input(
        &mut self,
        out: &mut Vec<Nv12Frame>,
        target_dims: Option<(u32, u32)>,
    ) -> Result<()> {
        let Some(eg) = self.event_gen.clone() else {
            return Ok(());
        };
        while let Ok(ev) = unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            let et = unsafe { ev.GetType() }.unwrap_or(0);
            if et == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if et == METransformHaveOutput.0 as u32 {
                self.pull_one_output(out, target_dims)?;
            }
        }
        while self.pending_need_input == 0 {
            let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| win_err("Decoder GetEvent(need input)", e))?;
            let et = unsafe { ev.GetType() }.unwrap_or(0);
            if et == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if et == METransformHaveOutput.0 as u32 {
                self.pull_one_output(out, target_dims)?;
            }
        }
        Ok(())
    }

    fn drain_async_after_input(
        &mut self,
        out: &mut Vec<Nv12Frame>,
        target_dims: Option<(u32, u32)>,
    ) -> Result<()> {
        let Some(eg) = self.event_gen.clone() else {
            return Ok(());
        };
        let initial = out.len();
        loop {
            match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let et = unsafe { ev.GetType() }.unwrap_or(0);
                    if et == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(out, target_dims)?;
                    } else if et == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if out.len() > initial || self.pending_need_input > 0 {
                        break;
                    }
                    let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                        .map_err(|err| win_err("Decoder GetEvent(wait output)", err))?;
                    let et = unsafe { ev.GetType() }.unwrap_or(0);
                    if et == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(out, target_dims)?;
                        break;
                    } else if et == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                        break;
                    }
                }
                Err(e) => return Err(win_err("Decoder GetEvent", e)),
            }
        }
        Ok(())
    }

    fn drain_sync_outputs(
        &mut self,
        out: &mut Vec<Nv12Frame>,
        target_dims: Option<(u32, u32)>,
    ) -> Result<()> {
        loop {
            if !self.pull_one_output(out, target_dims)? {
                break;
            }
        }
        Ok(())
    }

    fn pull_one_output(
        &mut self,
        out: &mut Vec<Nv12Frame>,
        target_dims: Option<(u32, u32)>,
    ) -> Result<bool> {
        let sample = if self.mft_provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample(dec out)", e))?;
            let b = unsafe { MFCreateMemoryBuffer(self.output_buf_bytes) }
                .map_err(|e| win_err("MFCreateMemoryBuffer(dec out)", e))?;
            unsafe {
                s.AddBuffer(&b)
                    .map_err(|e| win_err("IMFSample::AddBuffer(dec out)", e))?;
            }
            Some(s)
        };

        let mut buf_desc = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0u32;

        let res = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut buf_desc), &mut status)
        };

        let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut buf_desc.pSample) };
        let _events = unsafe { std::mem::ManuallyDrop::take(&mut buf_desc.pEvents) };

        match res {
            Ok(()) => {
                if let Some(out_sample) = sample_opt {
                    let frame = self.sample_to_nv12(&out_sample, target_dims)?;
                    out.push(frame);
                }
                Ok(true)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let (w, h) = select_nv12_output_type(
                    &self.transform,
                    self.width,
                    self.height,
                    self.fps,
                )?;
                self.width = w;
                self.height = h;
                if let (Some(ctx), Some(ring)) = (self.d3d_ctx.as_ref(), self.staging_ring.as_mut())
                {
                    ring.ensure_size(ctx, w, h)?;
                }
                let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                    .map_err(|err| win_err("Decoder GetOutputStreamInfo(stream change)", err))?;
                self.mft_provides_samples = (info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                        as u32)
                    != 0;
                self.output_buf_bytes = info.cbSize.max((w * h * 3 / 2).max(256 * 1024));
                Ok(true)
            }
            Err(e) => Err(win_err("H264 Decoder ProcessOutput", e)),
        }
    }

    fn sample_to_nv12(
        &mut self,
        sample: &IMFSample,
        target_dims: Option<(u32, u32)>,
    ) -> Result<Nv12Frame> {
        let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        let pts_us = (pts_100ns.max(0) as u64) / 10;

        // 1) D3D11VA hardware surface path: IMFDXGIBuffer -> 2-slot D3D11_USAGE_STAGING -> de-stride
        if let Ok(buf0) = unsafe { sample.GetBufferByIndex(0) } {
            if let Ok(dxgi_buf) = buf0.cast::<IMFDXGIBuffer>() {
                let mut raw_tex = std::ptr::null_mut();
                if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex) }.is_ok()
                    && !raw_tex.is_null()
                {
                    let src_tex = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
                    let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);

                    if let (Some(ctx), Some(ring)) =
                        (self.d3d_ctx.as_ref(), self.staging_ring.as_mut())
                    {
                        if let Some((tw, th)) = target_dims {
                            if (tw, th) != (self.width, self.height) {
                                if let Some(conv) = self.video_converter.as_mut() {
                                    let dst_tex = ctx.create_default_texture(
                                        tw,
                                        th,
                                        DXGI_FORMAT_NV12,
                                        D3D11_BIND_RENDER_TARGET.0 as u32
                                            | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                                    )?;
                                    conv.convert_texture(&src_tex, subresource, &dst_tex, true)?;
                                    return ring.download_nv12_cropped(
                                        ctx, &dst_tex, 0, tw, th, pts_us,
                                    );
                                }
                            }
                        }

                        return ring.download_nv12_cropped(
                            ctx,
                            &src_tex,
                            subresource,
                            self.width,
                            self.height,
                            pts_us,
                        );
                    }
                }
            }
        }

        // 2) CPU-memory buffer path (software MFT or CPU-mapped IMFSample): de-stride via IMF2DBuffer or flat Lock.
        let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| win_err("Decoder ConvertToContiguousBuffer", e))?;

        let raw_frame = if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }
                .map_err(|e| win_err("Decoder IMF2DBuffer::Lock2D", e))?;
            let pitch_usize = pitch.unsigned_abs() as usize;
            let total_rows = (self.height as usize) * 3 / 2;
            let slice = unsafe { std::slice::from_raw_parts(scanline0, pitch_usize * total_rows) };
            let res = destride_nv12(slice, pitch_usize, self.width, self.height);
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            Nv12Frame::new(self.width, self.height, pts_us, res?)?
        } else {
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
                .map_err(|e| win_err("Decoder IMFMediaBuffer::Lock", e))?;
            let slice = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
            let res = destride_nv12(slice, self.width as usize, self.width, self.height);
            unsafe {
                let _ = buffer.Unlock();
            }
            Nv12Frame::new(self.width, self.height, pts_us, res?)?
        };

        // Optional GPU center-crop/scale mismatch guard when target_dims != decoded dims
        if let Some((tw, th)) = target_dims {
            if (tw, th) != (raw_frame.width, raw_frame.height) {
                if let (Some(ctx), Some(conv), Some(ring)) = (
                    self.d3d_ctx.as_ref(),
                    self.video_converter.as_mut(),
                    self.staging_ring.as_mut(),
                ) {
                    let src_tex = ctx.upload_nv12(&raw_frame)?;
                    let dst_tex = ctx.create_default_texture(
                        tw,
                        th,
                        DXGI_FORMAT_NV12,
                        D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    )?;
                    conv.convert_texture(&src_tex, 0, &dst_tex, true)?;
                    return ring.download_nv12_cropped(ctx, &dst_tex, 0, tw, th, pts_us);
                }
            }
        }

        Ok(raw_frame)
    }
}

fn select_nv12_output_type(
    transform: &IMFTransform,
    fallback_w: u32,
    fallback_h: u32,
    fps: u32,
) -> Result<(u32, u32)> {
    let mut idx = 0u32;
    while let Ok(mt) = unsafe { transform.GetOutputAvailableType(0, idx) } {
        idx += 1;
        if let Ok(sub) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
            if sub == MFVideoFormat_NV12 {
                unsafe { transform.SetOutputType(0, &mt, 0) }
                    .map_err(|e| win_err("Decoder SetOutputType(NV12 avail)", e))?;
                let (w, h) = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }
                    .map(unpack_u32_pair)
                    .unwrap_or((fallback_w, fallback_h));
                return Ok((w.max(2) & !1, h.max(2) & !1));
            }
        }
    }

    let mt = unsafe { MFCreateMediaType() }.map_err(|e| win_err("MFCreateMediaType", e))?;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("SetGUID(MAJOR_TYPE)", e))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| win_err("SetGUID(NV12)", e))?;
        mt.SetUINT64(
            &MF_MT_FRAME_SIZE,
            pack_u32_pair(fallback_w.max(2), fallback_h.max(2)),
        )
        .map_err(|e| win_err("SetUINT64(FRAME_SIZE)", e))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1))
            .map_err(|e| win_err("SetUINT64(FRAME_RATE)", e))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("SetUINT32(INTERLACE_MODE)", e))?;
        transform
            .SetOutputType(0, &mt, 0)
            .map_err(|e| win_err("Decoder SetOutputType(NV12 explicit)", e))?;
    }
    Ok((fallback_w, fallback_h))
}
