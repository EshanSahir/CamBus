use crate::d3d11::{AdapterLuid, D3d11Context, D3d11VideoConverter};
use crate::{
    classify_hresult, contains_idr_nal, ensure_sps_pps_on_idr, extract_sps_pps_from_annex_b,
    pack_u32_pair, win_err, EncodedAccessUnit, MediaError, Nv12Frame, Result,
    SW_FALLBACK_BITRATE_BPS, SW_FALLBACK_MAX_FPS, SW_FALLBACK_MAX_HEIGHT, SW_FALLBACK_MAX_WIDTH,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
    eAVEncH264VProfile_Base, eAVEncH264VProfile_Main, CLSID_MSH264EncoderMFT,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoGradualIntraRefresh, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAttributes, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MFCreateAttributes, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFTEnum2, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFSampleExtension_CleanPoint, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::core::{Interface, VARIANT};

use crate::capture::read_mf_string;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControlMode {
    Cbr,
    LowDelayVbr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub rate_control: RateControlMode,
    /// Probe and enable `CODECAPI_AVEncVideoGradualIntraRefresh` (~10–15 frames) if supported.
    pub prefer_intra_refresh: bool,
    pub intra_refresh_frames: u32,
    /// GOP seconds used when `CODECAPI_AVEncVideoGradualIntraRefresh` returns `E_NOTIMPL`.
    pub gop_seconds: u32,
    /// Force `CLSID_MSH264EncoderMFT` software path (primarily for fallback testing).
    pub force_software: bool,
}

impl Default for H264EncoderConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_bps: 4_000_000,
            rate_control: RateControlMode::Cbr,
            prefer_intra_refresh: true,
            intra_refresh_frames: 12,
            gop_seconds: 2,
            force_software: false,
        }
    }
}

struct EncoderCandidate {
    activate: IMFActivate,
    friendly_name: String,
    luid_match: bool,
    vendor_match: bool,
}

/// Low-latency H.264 Encoder MFT (Hardware D3D11/DXGI LUID+Vendor matched with
/// `CLSID_MSH264EncoderMFT` software fallback).
pub struct H264Encoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    pending_need_input: usize,
    d3d_ctx: Option<D3d11Context>,
    video_converter: Option<D3d11VideoConverter>,
    config: H264EncoderConfig,
    is_hardware: bool,
    backend_name: String,
    adapter_luid: Option<AdapterLuid>,
    intra_refresh_enabled: bool,
    mft_provides_samples: bool,
    output_buf_bytes: u32,
    cached_sps_pps: Option<Vec<u8>>,
    force_next_keyframe: bool,
    frame_count: u64,
    next_config_changed: bool,
}

impl H264Encoder {
    /// Create and configure a low-latency H.264 encoder MFT matched to `d3d_ctx`'s adapter LUID
    /// and vendor ID (`VEN_8086`, `VEN_10DE`, `VEN_1002`), falling back to software
    /// `CLSID_MSH264EncoderMFT` (capped at `1280x720@30`, `2.5 Mbps`) if no hardware MFT succeeds.
    pub fn new(d3d_ctx: Option<D3d11Context>, config: H264EncoderConfig) -> Result<Self> {
        if !config.force_software {
            if let Some(ref ctx) = d3d_ctx {
                match Self::try_hardware_matched(ctx, &config) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => {
                        tracing::warn!(
                            "hardware H.264 encoder MFT unavailable on {} ({}): {e}; falling back to CLSID_MSH264EncoderMFT",
                            ctx.adapter().description,
                            ctx.adapter().vendor_id_attr(),
                        );
                    }
                }
            }
        }

        Self::new_software_fallback(d3d_ctx, &config)
    }

    fn try_hardware_matched(ctx: &D3d11Context, config: &H264EncoderConfig) -> Result<Self> {
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut enum_attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut enum_attrs, 1) }
            .map_err(|e| win_err("MFCreateAttributes(MFTEnum2)", e))?;
        let enum_attrs = enum_attrs.unwrap();

        let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &enum_attrs,
                &mut raw_ptr,
                &mut count,
            )
        }
        .map_err(|e| win_err("MFTEnum2(H264 hardware encoder)", e))?;

        let target_luid = ctx.adapter_luid().as_u64();
        let target_vendor = ctx.adapter().vendor_id_attr();

        let mut candidates = Vec::with_capacity(count as usize);
        if !raw_ptr.is_null() {
            for i in 0..(count as usize) {
                if let Some(act) = unsafe { std::ptr::read(raw_ptr.add(i)) } {
                    let attrs: Option<IMFAttributes> = act.cast().ok();
                    let friendly_name = attrs
                        .as_ref()
                        .and_then(|a| read_mf_string(a, &MFT_FRIENDLY_NAME_Attribute))
                        .unwrap_or_else(|| "Hardware H.264 MFT".to_string());
                    let mft_luid = attrs
                        .as_ref()
                        .and_then(|a| unsafe { a.GetUINT64(&MFT_ENUM_ADAPTER_LUID) }.ok());
                    let mft_vendor = attrs
                        .as_ref()
                        .and_then(|a| read_mf_string(a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute));

                    let luid_match = mft_luid == Some(target_luid);
                    let vendor_match = mft_vendor
                        .as_deref()
                        .map(|v| v.eq_ignore_ascii_case(&target_vendor))
                        .unwrap_or(false);

                    candidates.push(EncoderCandidate {
                        activate: act,
                        friendly_name,
                        luid_match,
                        vendor_match,
                    });
                }
            }
            unsafe { CoTaskMemFree(Some(raw_ptr.cast())) };
        }

        // Prefer exact LUID match first, then vendor match, and avoid mismatched vendor/LUIDs
        // when at least one matched candidate exists.
        candidates.sort_by_key(|c| (!(c.luid_match), !(c.vendor_match)));

        let has_matched = candidates.iter().any(|c| c.luid_match || c.vendor_match);
        let mut last_err = String::from("no hardware H.264 MFT candidates found");

        for cand in candidates {
            if has_matched && !cand.luid_match && !cand.vendor_match {
                continue;
            }
            match unsafe { cand.activate.ActivateObject::<IMFTransform>() } {
                Ok(transform) => {
                    match Self::init_transform(
                        transform,
                        Some(ctx.clone()),
                        config.clone(),
                        true,
                        cand.friendly_name.clone(),
                    ) {
                        Ok(enc) => return Ok(enc),
                        Err(e) => {
                            tracing::debug!(
                                "H.264 HW candidate '{}' rejected: {e}",
                                cand.friendly_name
                            );
                            last_err = e.to_string();
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("ActivateObject({}) failed: {e}", cand.friendly_name);
                }
            }
        }

        Err(MediaError::NoMftAvailable {
            role: "encoder",
            reason: last_err,
        })
    }

    fn new_software_fallback(
        d3d_ctx: Option<D3d11Context>,
        requested: &H264EncoderConfig,
    ) -> Result<Self> {
        let mut sw_cfg = requested.clone();
        sw_cfg.width = sw_cfg.width.min(SW_FALLBACK_MAX_WIDTH).max(2) & !1;
        sw_cfg.height = sw_cfg.height.min(SW_FALLBACK_MAX_HEIGHT).max(2) & !1;
        sw_cfg.fps = sw_cfg.fps.min(SW_FALLBACK_MAX_FPS).max(1);
        sw_cfg.bitrate_bps = sw_cfg.bitrate_bps.min(SW_FALLBACK_BITRATE_BPS).max(250_000);

        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| win_err("CoCreateInstance(CLSID_MSH264EncoderMFT)", e))?;

        Self::init_transform(
            transform,
            d3d_ctx,
            sw_cfg,
            false,
            "Microsoft H.264 Software MFT (CLSID_MSH264EncoderMFT)".to_string(),
        )
    }

    fn init_transform(
        transform: IMFTransform,
        d3d_ctx: Option<D3d11Context>,
        config: H264EncoderConfig,
        is_hardware: bool,
        backend_name: String,
    ) -> Result<Self> {
        let mut is_async = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
            if is_async {
                unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                    .map_err(|e| win_err("SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK=1)", e))?;
            }
        }

        if is_hardware {
            let ctx = d3d_ctx.as_ref().ok_or_else(|| {
                MediaError::InvalidArgument("hardware encoder requires D3d11Context".into())
            })?;
            let mgr_ptr = ctx.dxgi_manager().as_raw() as usize;
            unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr) }
                .map_err(|e| win_err("MFT_MESSAGE_SET_D3D_MANAGER", e))?;
        }

        let codec_api = transform.cast::<ICodecAPI>().ok();
        let mut intra_refresh_enabled = false;
        if let Some(ref api) = codec_api {
            intra_refresh_enabled = configure_low_latency_codec_api(api, &config)?;
        }

        // Output type MUST be configured before input type on H.264 encoder MFTs.
        set_h264_output_type(&transform, &config)?;
        set_nv12_input_type(&transform, config.width, config.height, config.fps)?;

        let cached_sps_pps = unsafe { transform.GetOutputCurrentType(0) }
            .ok()
            .and_then(|mt| extract_sequence_header_annex_b(&mt));

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| win_err("Encoder GetOutputStreamInfo", e))?;
        let mft_provides_samples = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32)
            != 0;
        let output_buf_bytes = stream_info
            .cbSize
            .max((config.width * config.height).max(256 * 1024));

        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| win_err("Encoder BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| win_err("Encoder START_OF_STREAM", e))?;
        }

        let event_gen = if is_async {
            transform.cast::<IMFMediaEventGenerator>().ok()
        } else {
            None
        };

        let video_converter = match d3d_ctx.as_ref() {
            Some(ctx) => D3d11VideoConverter::new(ctx).ok(),
            None => None,
        };
        let adapter_luid = d3d_ctx.as_ref().map(|c| c.adapter_luid());

        Ok(Self {
            transform,
            codec_api,
            event_gen,
            is_async,
            pending_need_input: 0,
            d3d_ctx,
            video_converter,
            config,
            is_hardware,
            backend_name,
            adapter_luid,
            intra_refresh_enabled,
            mft_provides_samples,
            output_buf_bytes,
            cached_sps_pps,
            force_next_keyframe: true,
            frame_count: 0,
            next_config_changed: false,
        })
    }

    pub fn config(&self) -> &H264EncoderConfig {
        &self.config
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

    pub fn intra_refresh_enabled(&self) -> bool {
        self.intra_refresh_enabled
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

    /// Rebuild the encoder and its underlying `D3d11Context` after a GPU TDR (`MediaError::DeviceLost`)
    /// or sleep/resume device invalidation. Forces the next emitted frame to be an IDR keyframe.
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
        let mut rebuilt = Self::new(next_d3d, self.config.clone())?;
        rebuilt.force_next_keyframe = true;
        *self = rebuilt;
        Ok(())
    }

    /// Trigger an immediate IDR frame on the next encode call (`CODECAPI_AVEncVideoForceKeyFrame = 1`),
    /// typically in response to Server `CMD_PLI`.
    pub fn force_keyframe(&mut self) -> Result<()> {
        self.force_next_keyframe = true;
        if let Some(ref api) = self.codec_api {
            set_codec_api_u32_or_bool(api, &CODECAPI_AVEncVideoForceKeyFrame, true)
                .map_err(|e| win_err("CODECAPI_AVEncVideoForceKeyFrame", e))?;
        }
        Ok(())
    }

    /// Dynamically update encoder target bitrate (`CODECAPI_AVEncCommonMeanBitRate`) without
    /// resetting the camera or MFT stream.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        let clamped = if self.is_hardware {
            bitrate_bps.clamp(500_000, 25_000_000)
        } else {
            bitrate_bps.clamp(250_000, SW_FALLBACK_BITRATE_BPS)
        };
        self.config.bitrate_bps = clamped;
        if let Some(ref api) = self.codec_api {
            let val = VARIANT::from(clamped);
            unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &val) }
                .map_err(|e| win_err("CODECAPI_AVEncCommonMeanBitRate", e))?;
        }
        Ok(())
    }

    /// Encode a tightly packed CPU [`Nv12Frame`] into zero or more Annex-B [`EncodedAccessUnit`]s.
    ///
    /// If the encoder fell back to software (`1280x720` cap) and receives a larger frame, it
    /// automatically scales on GPU (if `D3d11Context` is present) or CPU nearest-neighbor before encoding.
    pub fn encode_nv12(&mut self, frame: &Nv12Frame) -> Result<Vec<EncodedAccessUnit>> {
        if frame.width != self.config.width || frame.height != self.config.height {
            if let (Some(ctx), Some(conv)) = (self.d3d_ctx.as_ref(), self.video_converter.as_mut())
            {
                let src_tex = ctx.upload_nv12(frame)?;
                let dst_tex = ctx.create_default_texture(
                    self.config.width,
                    self.config.height,
                    DXGI_FORMAT_NV12,
                    windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET.0 as u32
                        | windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0
                            as u32,
                )?;
                conv.convert_texture(&src_tex, 0, &dst_tex, true)?;
                return self.encode_texture(&dst_tex, frame.pts_us);
            }
            let scaled = scale_nv12_nearest(frame, self.config.width, self.config.height)?;
            return self.encode_nv12_exact(&scaled);
        }

        if self.is_hardware {
            if let Some(ref ctx) = self.d3d_ctx {
                let tex = ctx.upload_nv12(frame)?;
                return self.encode_texture(&tex, frame.pts_us);
            }
        }

        self.encode_nv12_exact(frame)
    }

    fn encode_nv12_exact(&mut self, frame: &Nv12Frame) -> Result<Vec<EncodedAccessUnit>> {
        let expected = Nv12Frame::expected_bytes(frame.width, frame.height);
        if frame.data.len() < expected {
            return Err(MediaError::BufferTooSmall {
                expected,
                actual: frame.data.len(),
            });
        }

        let buf = unsafe { MFCreateMemoryBuffer(expected as u32) }
            .map_err(|e| win_err("MFCreateMemoryBuffer(NV12 encode)", e))?;
        unsafe {
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| win_err("IMFMediaBuffer::Lock", e))?;
            std::ptr::copy_nonoverlapping(frame.data.as_ptr(), ptr, expected);
            buf.Unlock()
                .map_err(|e| win_err("IMFMediaBuffer::Unlock", e))?;
            buf.SetCurrentLength(expected as u32)
                .map_err(|e| win_err("IMFMediaBuffer::SetCurrentLength", e))?;
        }

        let sample = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample", e))?;
        unsafe {
            sample
                .AddBuffer(&buf)
                .map_err(|e| win_err("IMFSample::AddBuffer", e))?;
        }
        self.encode_sample(sample, frame.pts_us)
    }

    /// Encode a GPU-resident `DXGI_FORMAT_NV12` `ID3D11Texture2D` directly (`MFCreateDXGISurfaceBuffer`).
    pub fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_us: u64,
    ) -> Result<Vec<EncodedAccessUnit>> {
        let mut desc = Default::default();
        unsafe { texture.GetDesc(&mut desc) };

        let tex_for_encode = if desc.Width != self.config.width || desc.Height != self.config.height
        {
            let ctx = self.d3d_ctx.as_ref().ok_or_else(|| {
                MediaError::InvalidArgument("encoder resize requires D3d11Context".into())
            })?;
            let conv = self.video_converter.as_mut().ok_or_else(|| {
                MediaError::InvalidArgument("encoder resize requires D3d11VideoConverter".into())
            })?;
            let dst = ctx.create_default_texture(
                self.config.width,
                self.config.height,
                DXGI_FORMAT_NV12,
                windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET.0 as u32
                    | windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0 as u32,
            )?;
            conv.convert_texture(texture, 0, &dst, true)?;
            dst
        } else {
            texture.clone()
        };

        let buf = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex_for_encode, 0, false)
        }
        .map_err(|e| win_err("MFCreateDXGISurfaceBuffer(encode)", e))?;

        let sample = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample", e))?;
        unsafe {
            sample
                .AddBuffer(&buf)
                .map_err(|e| win_err("IMFSample::AddBuffer", e))?;
        }
        self.encode_sample(sample, pts_us)
    }

    /// Flush remaining buffered frames at end-of-stream.
    pub fn flush(&mut self) -> Result<Vec<EncodedAccessUnit>> {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
        let mut out = Vec::new();
        self.drain_available_outputs(&mut out)?;
        Ok(out)
    }

    fn encode_sample(&mut self, sample: IMFSample, pts_us: u64) -> Result<Vec<EncodedAccessUnit>> {
        let dur_100ns = 10_000_000i64 / (self.config.fps.max(1) as i64);
        let pts_100ns = (pts_us as i64) * 10;
        unsafe {
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(dur_100ns);
        }

        if self.force_next_keyframe {
            self.force_next_keyframe = false;
            if let Some(ref api) = self.codec_api {
                let _ = set_codec_api_u32_or_bool(api, &CODECAPI_AVEncVideoForceKeyFrame, true);
            }
        }

        let mut out = Vec::new();

        if self.is_async {
            self.wait_for_need_input(&mut out)?;
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| self.classify_err("Async H264 Encoder ProcessInput", e))?;
            self.pending_need_input = self.pending_need_input.saturating_sub(1);
            self.frame_count += 1;
            self.drain_async_after_input(&mut out)?;
        } else {
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.drain_sync_outputs(&mut out)?;
                    unsafe { self.transform.ProcessInput(0, &sample, 0) }
                        .map_err(|e2| self.classify_err("Sync H264 Encoder ProcessInput retry", e2))?;
                }
                Err(e) => return Err(self.classify_err("Sync H264 Encoder ProcessInput", e)),
            }
            self.frame_count += 1;
            self.drain_sync_outputs(&mut out)?;
        }

        Ok(out)
    }

    fn wait_for_need_input(&mut self, out: &mut Vec<EncodedAccessUnit>) -> Result<()> {
        let Some(eg) = self.event_gen.clone() else {
            return Ok(());
        };
        // Drain any non-blocking events first.
        while let Ok(ev) = unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            let et = unsafe { ev.GetType() }.unwrap_or(0);
            if et == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if et == METransformHaveOutput.0 as u32 {
                self.pull_one_output(out)?;
            }
        }
        while self.pending_need_input == 0 {
            let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| win_err("Encoder IMFMediaEventGenerator::GetEvent", e))?;
            let et = unsafe { ev.GetType() }.unwrap_or(0);
            if et == METransformNeedInput.0 as u32 {
                self.pending_need_input += 1;
            } else if et == METransformHaveOutput.0 as u32 {
                self.pull_one_output(out)?;
            }
        }
        Ok(())
    }

    fn drain_async_after_input(&mut self, out: &mut Vec<EncodedAccessUnit>) -> Result<()> {
        let Some(eg) = self.event_gen.clone() else {
            return Ok(());
        };
        let initial_len = out.len();
        loop {
            match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let et = unsafe { ev.GetType() }.unwrap_or(0);
                    if et == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(out)?;
                    } else if et == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if out.len() > initial_len || self.pending_need_input > 0 {
                        break;
                    }
                    // Wait once for the encoder's 1-in-1-out response.
                    let ev = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                        .map_err(|err| win_err("Encoder GetEvent(wait output)", err))?;
                    let et = unsafe { ev.GetType() }.unwrap_or(0);
                    if et == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(out)?;
                        break;
                    } else if et == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                        break;
                    }
                }
                Err(e) => return Err(win_err("Encoder GetEvent", e)),
            }
        }
        Ok(())
    }

    fn drain_available_outputs(&mut self, out: &mut Vec<EncodedAccessUnit>) -> Result<()> {
        if self.is_async {
            if let Some(eg) = self.event_gen.clone() {
                while let Ok(ev) = unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    let et = unsafe { ev.GetType() }.unwrap_or(0);
                    if et == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(out)?;
                    } else if et == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    }
                }
            }
            Ok(())
        } else {
            self.drain_sync_outputs(out)
        }
    }

    fn drain_sync_outputs(&mut self, out: &mut Vec<EncodedAccessUnit>) -> Result<()> {
        loop {
            if !self.pull_one_output(out)? {
                break;
            }
        }
        Ok(())
    }

    fn pull_one_output(&mut self, out: &mut Vec<EncodedAccessUnit>) -> Result<bool> {
        let sample = if self.mft_provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }.map_err(|e| win_err("MFCreateSample(enc out)", e))?;
            let b = unsafe { MFCreateMemoryBuffer(self.output_buf_bytes) }
                .map_err(|e| win_err("MFCreateMemoryBuffer(enc out)", e))?;
            unsafe {
                s.AddBuffer(&b)
                    .map_err(|e| win_err("IMFSample::AddBuffer(enc out)", e))?;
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
                    let pts_100ns = unsafe { out_sample.GetSampleTime() }.unwrap_or(0);
                    let pts_us = (pts_100ns.max(0) as u64) / 10;
                    let clean_point =
                        unsafe { out_sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0)
                            != 0;

                    let media_buf: IMFMediaBuffer =
                        unsafe { out_sample.ConvertToContiguousBuffer() }
                            .map_err(|e| win_err("Encoder ConvertToContiguousBuffer", e))?;
                    let mut ptr = std::ptr::null_mut();
                    let mut cur_len = 0u32;
                    unsafe { media_buf.Lock(&mut ptr, None, Some(&mut cur_len)) }
                        .map_err(|e| win_err("Encoder IMFMediaBuffer::Lock", e))?;
                    let raw = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec();
                    unsafe {
                        let _ = media_buf.Unlock();
                    }

                    if let Some(sps_pps) = extract_sps_pps_from_annex_b(&raw) {
                        self.cached_sps_pps = Some(sps_pps);
                    }

                    let is_keyframe = clean_point || contains_idr_nal(&raw);
                    let data =
                        ensure_sps_pps_on_idr(raw, self.cached_sps_pps.as_deref(), is_keyframe);
                    let config_changed = self.next_config_changed;
                    self.next_config_changed = false;

                    out.push(EncodedAccessUnit {
                        data,
                        width: self.config.width,
                        height: self.config.height,
                        pts_us,
                        is_keyframe,
                        config_changed,
                    });
                }
                Ok(true)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if let Ok(mt) = unsafe { self.transform.GetOutputAvailableType(0, 0) } {
                    let _ = unsafe { self.transform.SetOutputType(0, &mt, 0) };
                    if let Some(seq) = extract_sequence_header_annex_b(&mt) {
                        self.cached_sps_pps = Some(seq);
                    }
                    self.next_config_changed = true;
                }
                Ok(true)
            }
            Err(e) => Err(win_err("H264 Encoder ProcessOutput", e)),
        }
    }
}

pub(crate) fn set_codec_api_u32_or_bool(
    api: &ICodecAPI,
    guid: &windows::core::GUID,
    enabled: bool,
) -> windows::core::Result<()> {
    let u32_var = VARIANT::from(if enabled { 1u32 } else { 0u32 });
    match unsafe { api.SetValue(guid, &u32_var) } {
        Ok(()) => Ok(()),
        Err(_) => {
            let bool_var = VARIANT::from(enabled);
            unsafe { api.SetValue(guid, &bool_var) }
        }
    }
}

fn configure_low_latency_codec_api(api: &ICodecAPI, config: &H264EncoderConfig) -> Result<bool> {
    // 1) Mandatory low latency mode (0 B-frames, zero lookahead)
    set_codec_api_u32_or_bool(api, &CODECAPI_AVLowLatencyMode, true)
        .map_err(|e| win_err("CODECAPI_AVLowLatencyMode", e))?;

    // 2) Real-time encoding priority
    let _ = set_codec_api_u32_or_bool(api, &CODECAPI_AVEncCommonRealTime, true);

    // 3) Rate control (CBR or LowDelayVBR)
    let rc_mode = match config.rate_control {
        RateControlMode::Cbr => eAVEncCommonRateControlMode_CBR.0 as u32,
        RateControlMode::LowDelayVbr => eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
    };
    let rc_var = VARIANT::from(rc_mode);
    let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_var) };

    // 4) Target mean bitrate
    let br_var = VARIANT::from(config.bitrate_bps);
    let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br_var) };

    // 5) Probe gradual intra-refresh (GDR); fallback to short GOP + PLI force keyframe if E_NOTIMPL.
    let mut intra_refresh = false;
    if config.prefer_intra_refresh
        && unsafe { api.IsSupported(&CODECAPI_AVEncVideoGradualIntraRefresh) }.is_ok()
    {
        let frames = VARIANT::from(config.intra_refresh_frames.clamp(5, 30));
        if unsafe { api.SetValue(&CODECAPI_AVEncVideoGradualIntraRefresh, &frames) }.is_ok() {
            intra_refresh = true;
        }
    }

    if !intra_refresh {
        let gop_frames = (config.fps.max(1) * config.gop_seconds.max(1)).max(15);
        let gop_var = VARIANT::from(gop_frames);
        let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop_var) };
    }

    Ok(intra_refresh)
}

fn set_h264_output_type(transform: &IMFTransform, config: &H264EncoderConfig) -> Result<()> {
    let profiles = [eAVEncH264VProfile_Main.0 as u32, eAVEncH264VProfile_Base.0 as u32];
    let mut last_err = None;
    for profile in profiles {
        let mt = unsafe { MFCreateMediaType() }.map_err(|e| win_err("MFCreateMediaType", e))?;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| win_err("SetGUID(MAJOR_TYPE)", e))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| win_err("SetGUID(H264)", e))?;
            mt.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)
                .map_err(|e| win_err("SetUINT32(AVG_BITRATE)", e))?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(config.width, config.height))
                .map_err(|e| win_err("SetUINT64(FRAME_SIZE)", e))?;
            mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(config.fps.max(1), 1))
                .map_err(|e| win_err("SetUINT64(FRAME_RATE)", e))?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| win_err("SetUINT32(INTERLACE_MODE)", e))?;
            mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                .map_err(|e| win_err("SetUINT32(MPEG2_PROFILE)", e))?;
        }
        match unsafe { transform.SetOutputType(0, &mt, 0) } {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    Err(win_err(
        "Encoder SetOutputType(H264)",
        last_err.unwrap(),
    ))
}

fn set_nv12_input_type(transform: &IMFTransform, width: u32, height: u32, fps: u32) -> Result<()> {
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| win_err("MFCreateMediaType", e))?;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("SetGUID(MAJOR_TYPE)", e))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| win_err("SetGUID(NV12)", e))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))
            .map_err(|e| win_err("SetUINT64(FRAME_SIZE)", e))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1))
            .map_err(|e| win_err("SetUINT64(FRAME_RATE)", e))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("SetUINT32(INTERLACE_MODE)", e))?;
        transform
            .SetInputType(0, &mt, 0)
            .map_err(|e| win_err("Encoder SetInputType(NV12)", e))
    }
}

fn extract_sequence_header_annex_b(mt: &IMFMediaType) -> Option<Vec<u8>> {
    let len = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()? as usize;
    if len == 0 {
        return None;
    }
    let mut blob = vec![0u8; len];
    unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None) }.ok()?;
    if blob.starts_with(&[0, 0, 0, 1]) || blob.starts_with(&[0, 0, 1]) {
        return Some(blob);
    }
    // Convert AVCC (avcC) configuration record to Annex-B SPS/PPS if vendor MFT emitted avcC.
    if blob.len() >= 7 && blob[0] == 1 {
        let mut out = Vec::new();
        let num_sps = (blob[5] & 0x1F) as usize;
        let mut pos = 6usize;
        for _ in 0..num_sps {
            if pos + 2 > blob.len() {
                return None;
            }
            let sz = u16::from_be_bytes([blob[pos], blob[pos + 1]]) as usize;
            pos += 2;
            if pos + sz > blob.len() {
                return None;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&blob[pos..pos + sz]);
            pos += sz;
        }
        if pos >= blob.len() {
            return None;
        }
        let num_pps = blob[pos] as usize;
        pos += 1;
        for _ in 0..num_pps {
            if pos + 2 > blob.len() {
                return None;
            }
            let sz = u16::from_be_bytes([blob[pos], blob[pos + 1]]) as usize;
            pos += 2;
            if pos + sz > blob.len() {
                return None;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&blob[pos..pos + sz]);
            pos += sz;
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn scale_nv12_nearest(src: &Nv12Frame, dst_w: u32, dst_h: u32) -> Result<Nv12Frame> {
    let sw = src.width as usize;
    let sh = src.height as usize;
    let dw = (dst_w.max(2) & !1) as usize;
    let dh = (dst_h.max(2) & !1) as usize;
    let mut out = vec![0u8; dw * dh * 3 / 2];

    for y in 0..dh {
        let sy = (y * sh) / dh;
        for x in 0..dw {
            let sx = (x * sw) / dw;
            out[y * dw + x] = src.data[sy * sw + sx];
        }
    }

    let y_src = sw * sh;
    let y_dst = dw * dh;
    for y in 0..(dh / 2) {
        let sy = (y * (sh / 2)) / (dh / 2);
        for x in 0..(dw / 2) {
            let sx = (x * (sw / 2)) / (dw / 2);
            out[y_dst + y * dw + x * 2] = src.data[y_src + sy * sw + sx * 2];
            out[y_dst + y * dw + x * 2 + 1] = src.data[y_src + sy * sw + sx * 2 + 1];
        }
    }

    Nv12Frame::new(dw as u32, dh as u32, src.pts_us, out)
}
