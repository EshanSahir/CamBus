//! CamBus Media Pipeline (`cambus-media`)
//!
//! Implements the Windows 10 Media Foundation & D3D11VA pipeline:
//! 1. Physical webcam enumeration (`MFEnumDeviceSources`) & capability probing.
//! 2. `IMFSourceReader` capture without `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`
//!    (native NV12 first, explicit MJPG MFT decode fallback, GPU `ID3D11VideoProcessorBlt`
//!    `YUY2 -> NV12` fallback).
//! 3. `IAMCameraControl` low-light FPS lock (`AUTO_EXPOSURE_PRIORITY = 0`) and
//!    `IAMVideoProcAmp` / `IAMCameraControl` get/set bridge.
//! 4. Adapter-LUID / Vendor-matched Hardware H.264 Encoder MFT with `IMFDXGIDeviceManager`,
//!    `CODECAPI_AVLowLatencyMode = TRUE` (0 B-frames), gradual intra-refresh / `PLI` force
//!    keyframe, dynamic bitrate, and `CLSID_MSH264EncoderMFT` software fallback.
//! 5. Server D3D11VA Hardware H.264 Decoder MFT + 2-slot `D3D11_USAGE_STAGING`
//!    `RowPitch`-aware NV12 de-strider.

pub mod capture;
pub mod control;
pub mod d3d11;
pub mod decoder;
pub mod encoder;

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use thiserror::Error;
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_YUY2,
    MFSTARTUP_NOSOCKET, MF_E_DXGI_DEVICE_NOT_INITIALIZED,
    MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::core::GUID;

pub use capture::{
    select_best_capability, CameraCaptureSession, CapturedFrame, CaptureOutputKind,
};
pub use control::{
    CameraControlBridge, CameraControlProp, PropertyKind, PropertyRange, PropertyValue,
    VideoProcAmpProp,
};
pub use d3d11::{
    destride_nv12, destride_nv12_cropped_into, destride_nv12_into, AdapterLuid, D3d11Context,
    D3d11VideoConverter, StagingNv12Ring,
};
pub use decoder::{H264Decoder, H264DecoderConfig};
pub use encoder::{H264Encoder, H264EncoderConfig, RateControlMode};

/// FourCC for tightly packed NV12 (`'21VN'` in little-endian `u32`).
pub const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
/// FourCC for YUY2 (`'2YUY'` in little-endian `u32`).
pub const FOURCC_YUY2: u32 = u32::from_le_bytes(*b"YUY2");
/// FourCC for MJPG (`'GPJM'` in little-endian `u32`).
pub const FOURCC_MJPG: u32 = u32::from_le_bytes(*b"MJPG");

/// Software fallback maximum width (`1280`).
pub const SW_FALLBACK_MAX_WIDTH: u32 = 1280;
/// Software fallback maximum height (`720`).
pub const SW_FALLBACK_MAX_HEIGHT: u32 = 720;
/// Software fallback maximum FPS (`30`).
pub const SW_FALLBACK_MAX_FPS: u32 = 30;
/// Software fallback target bitrate (`2.5 Mbps`).
pub const SW_FALLBACK_BITRATE_BPS: u32 = 2_500_000;

/// Maximum allowed Annex-B Access Unit payload size (`8 MiB`).
pub const MAX_ANNEX_B_AU_BYTES: usize = 8 * 1024 * 1024;

const HRESULT_ERROR_DEVICE_NOT_CONNECTED: i32 = 0x8007_048F_u32 as i32;
const HRESULT_ERROR_SHARING_VIOLATION: i32 = 0x8007_0020_u32 as i32;

/// Unified error type for `cambus-media`.
#[derive(Debug, Error)]
pub enum MediaError {
    #[error("GPU device lost / TDR reset in {context} (HRESULT=0x{hresult:08X}, reason={reason:?}) — rebuild D3D11 context and MFTs")]
    DeviceLost {
        context: &'static str,
        hresult: i32,
        reason: Option<i32>,
    },

    #[error("webcam disconnected or invalidated in {context} (HRESULT=0x{hresult:08X}) — check camera connection or sleep/resume state and reopen")]
    CameraDisconnected {
        context: &'static str,
        hresult: i32,
    },

    #[error("camera access denied by Windows privacy policy in {context} (HRESULT=0x{hresult:08X}) — enable Camera access in Windows Settings > Privacy > Camera")]
    CameraPrivacyBlocked {
        context: &'static str,
        hresult: i32,
    },

    #[error("webcam preempted or in use by another app in {context} (HRESULT=0x{hresult:08X}) — close conflicting camera apps and retry")]
    CameraPreempted {
        context: &'static str,
        hresult: i32,
    },

    #[error("corrupted or malformed H.264 Annex-B bitstream: {0}")]
    CorruptedBitstream(String),

    #[error("Windows COM / Media Foundation error in {context}: {source}")]
    Win32 {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("device not found: {0}")]
    DeviceNotFound(String),

    #[error("no compatible stream capability found for {width}x{height}@{fps}")]
    NoMatchingCapability { width: u32, height: u32, fps: u32 },

    #[error("no H.264 {role} MFT could be initialized: {reason}")]
    NoMftAvailable { role: &'static str, reason: String },

    #[error("unsupported pixel format / subtype: {0}")]
    UnsupportedFormat(String),

    #[error("buffer too small: expected at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },

    #[error("unexpected end of stream")]
    EndOfStream,

    #[error("property not supported: {0}")]
    PropertyUnsupported(String),
}

impl MediaError {
    /// Returns `true` when the error indicates a D3D11/DXGI GPU TDR or device removal
    /// requiring `D3d11Context::rebuild` + MFT re-creation.
    pub fn is_device_lost(&self) -> bool {
        matches!(self, Self::DeviceLost { .. })
    }

    /// Returns `true` when the error represents a transient/recoverable webcam disruption
    /// (USB unplug, sleep/resume invalidation, preemption, or stream end).
    pub fn is_camera_recoverable(&self) -> bool {
        matches!(
            self,
            Self::CameraDisconnected { .. } | Self::CameraPreempted { .. } | Self::EndOfStream
        )
    }

    /// Human-readable remediation hint suitable for tray notifications or diagnostics.
    pub fn remediation_hint(&self) -> Option<&'static str> {
        match self {
            Self::DeviceLost { .. } => {
                Some("GPU driver reset (TDR); CamBus will rebuild the D3D11 video pipeline.")
            }
            Self::CameraDisconnected { .. } => {
                Some("Physical webcam disconnected or invalidated; reconnect camera and retry.")
            }
            Self::CameraPrivacyBlocked { .. } => {
                Some("Windows Camera Privacy is blocking access. Enable 'Let desktop apps access your camera' in Windows Settings.")
            }
            Self::CameraPreempted { .. } => {
                Some("Another application holds exclusive access to the webcam. Close the other camera app and retry.")
            }
            Self::CorruptedBitstream(_) => {
                Some("Malformed H.264 Annex-B packet dropped; requesting IDR keyframe via PLI.")
            }
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, MediaError>;

/// Classify a Win32 / Media Foundation / DXGI HRESULT into a typed recoverable [`MediaError`].
pub fn classify_hresult_code(
    context: &'static str,
    hresult: i32,
    device_removed_reason: Option<i32>,
) -> Option<MediaError> {
    if hresult == DXGI_ERROR_DEVICE_REMOVED.0
        || hresult == DXGI_ERROR_DEVICE_HUNG.0
        || hresult == DXGI_ERROR_DEVICE_RESET.0
        || hresult == DXGI_ERROR_DRIVER_INTERNAL_ERROR.0
        || hresult == MF_E_DXGI_DEVICE_NOT_INITIALIZED.0
    {
        return Some(MediaError::DeviceLost {
            context,
            hresult,
            reason: device_removed_reason,
        });
    }
    if hresult == MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.0
        || hresult == HRESULT_ERROR_DEVICE_NOT_CONNECTED
    {
        return Some(MediaError::CameraDisconnected { context, hresult });
    }
    if hresult == E_ACCESSDENIED.0 {
        return Some(MediaError::CameraPrivacyBlocked { context, hresult });
    }
    if hresult == MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED.0
        || hresult == HRESULT_ERROR_SHARING_VIOLATION
    {
        return Some(MediaError::CameraPreempted { context, hresult });
    }
    if let Some(reason) = device_removed_reason {
        if reason != 0 {
            return Some(MediaError::DeviceLost {
                context,
                hresult,
                reason: Some(reason),
            });
        }
    }
    None
}

/// Classify a `windows::core::Error` into a typed [`MediaError`].
pub fn classify_hresult(
    context: &'static str,
    source: windows::core::Error,
    device_removed_reason: Option<i32>,
) -> MediaError {
    if let Some(classified) =
        classify_hresult_code(context, source.code().0, device_removed_reason)
    {
        return classified;
    }
    MediaError::Win32 { context, source }
}

#[inline]
pub(crate) fn win_err(context: &'static str, source: windows::core::Error) -> MediaError {
    classify_hresult(context, source, None)
}

static MF_INIT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// RAII guard for COM (MTA) + Media Foundation initialization on the current scope.
///
/// Multiple guards can coexist safely across threads; `MFStartup` and `MFShutdown` are
/// reference-counted via an atomic counter so shutting down one guard never tears down
/// another active pipeline.
pub struct MfRuntimeGuard {
    com_initialized: bool,
}

impl MfRuntimeGuard {
    /// Initialize COM (`COINIT_MULTITHREADED`) and Media Foundation (`MFSTARTUP_NOSOCKET`).
    pub fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK (0) or S_FALSE (1) means CoUninitialize must be called.
        // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized on this thread
        // with another apartment model; we must NOT call CoUninitialize in that case.
        let com_initialized = if hr.is_ok() {
            true
        } else if hr.0 == windows::Win32::Foundation::RPC_E_CHANGED_MODE.0 {
            false
        } else {
            return Err(win_err("CoInitializeEx", windows::core::Error::from(hr)));
        };

        if MF_INIT_COUNT.fetch_add(1, Ordering::AcqRel) == 0 {
            if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
                MF_INIT_COUNT.fetch_sub(1, Ordering::AcqRel);
                if com_initialized {
                    unsafe { CoUninitialize() };
                }
                return Err(win_err("MFStartup", e));
            }
        }

        Ok(Self { com_initialized })
    }
}

impl Drop for MfRuntimeGuard {
    fn drop(&mut self) {
        if MF_INIT_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _ = unsafe { MFShutdown() };
        }
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

/// Native pixel/compressed subtype of a physical camera stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureSubtype {
    Nv12,
    Mjpg,
    Yuy2,
    Other(u32),
}

impl CaptureSubtype {
    /// Lower number = higher priority (`NV12 = 1`, `MJPG = 2`, `YUY2 = 3`).
    pub fn priority(self) -> u8 {
        match self {
            CaptureSubtype::Nv12 => 1,
            CaptureSubtype::Mjpg => 2,
            CaptureSubtype::Yuy2 => 3,
            CaptureSubtype::Other(_) => 100,
        }
    }

    pub fn from_mf_guid(guid: GUID) -> Self {
        if guid == MFVideoFormat_NV12 {
            Self::Nv12
        } else if guid == MFVideoFormat_MJPG {
            Self::Mjpg
        } else if guid == MFVideoFormat_YUY2 {
            Self::Yuy2
        } else {
            Self::Other(guid.data1)
        }
    }

    pub fn to_mf_guid(self) -> Option<GUID> {
        match self {
            Self::Nv12 => Some(MFVideoFormat_NV12),
            Self::Mjpg => Some(MFVideoFormat_MJPG),
            Self::Yuy2 => Some(MFVideoFormat_YUY2),
            Self::Other(_) => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::Mjpg => "MJPG",
            Self::Yuy2 => "YUY2",
            Self::Other(_) => "OTHER",
        }
    }
}

/// A discrete native mode reported by `IMFSourceReader::GetNativeMediaType`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraCapability {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub fps: f32,
    pub subtype: CaptureSubtype,
    pub subtype_guid: [u8; 16],
}

impl CameraCapability {
    pub fn fourcc(&self) -> u32 {
        match self.subtype {
            CaptureSubtype::Nv12 => FOURCC_NV12,
            CaptureSubtype::Mjpg => FOURCC_MJPG,
            CaptureSubtype::Yuy2 => FOURCC_YUY2,
            CaptureSubtype::Other(v) => v,
        }
    }

    pub fn to_proto(&self) -> cambus_proto::CameraCapability {
        cambus_proto::CameraCapability {
            width: self.width,
            height: self.height,
            fps_num: self.fps_num,
            fps_den: self.fps_den,
            fourcc: self.fourcc(),
        }
    }

    pub fn to_shm(&self) -> cambus_shm::ShmFormatCap {
        cambus_shm::ShmFormatCap {
            width: self.width,
            height: self.height,
            fps_num: self.fps_num,
            fps_den: self.fps_den,
            fourcc: self.fourcc(),
            flags: 0,
        }
    }
}

/// Physical video capture device enumerated by `MFEnumDeviceSources`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraDeviceInfo {
    pub friendly_name: String,
    pub symbolic_link: String,
    pub capabilities: Vec<CameraCapability>,
}

/// Tightly packed CPU-resident NV12 frame (`stride == width`, total bytes `width * height * 3 / 2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    /// Tightly packed Y (`width * height`) followed immediately by interleaved UV (`width * height / 2`).
    pub data: Vec<u8>,
}

impl Nv12Frame {
    /// Expected tight byte count for `(width, height)`.
    pub fn expected_bytes(width: u32, height: u32) -> usize {
        (width as usize) * (height as usize) * 3 / 2
    }

    /// Construct and validate a tightly packed NV12 frame.
    pub fn new(width: u32, height: u32, pts_us: u64, data: Vec<u8>) -> Result<Self> {
        if width == 0 || height == 0 || (width % 2) != 0 || (height % 2) != 0 {
            return Err(MediaError::InvalidArgument(format!(
                "NV12 dimensions must be positive even integers, got {width}x{height}"
            )));
        }
        let expected = Self::expected_bytes(width, height);
        if data.len() < expected {
            return Err(MediaError::BufferTooSmall {
                expected,
                actual: data.len(),
            });
        }
        Ok(Self {
            width,
            height,
            pts_us,
            data,
        })
    }

    pub fn y_plane(&self) -> &[u8] {
        let y_len = (self.width as usize) * (self.height as usize);
        &self.data[..y_len]
    }

    pub fn uv_plane(&self) -> &[u8] {
        let y_len = (self.width as usize) * (self.height as usize);
        let uv_len = y_len / 2;
        &self.data[y_len..y_len + uv_len]
    }
}

/// Packed YUY2 frame (`stride == width * 2`, total bytes `width * height * 2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuy2Frame {
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub data: Vec<u8>,
}

/// Encoded H.264 Annex-B Access Unit emitted by [`H264Encoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAccessUnit {
    /// Raw H.264 Annex-B bitstream (`00 00 00 01` start codes).
    /// Keyframes always have `SPS + PPS` prepended.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub config_changed: bool,
}

/// Generate a deterministic synthetic NV12 moving color-bar pattern for loopback tests.
pub fn generate_synthetic_nv12(width: u32, height: u32, frame_idx: u64, pts_us: u64) -> Nv12Frame {
    let w = width.max(2) & !1;
    let h = height.max(2) & !1;
    let y_len = (w as usize) * (h as usize);
    let uv_len = y_len / 2;
    let mut data = vec![0u8; y_len + uv_len];

    let shift = ((frame_idx * 7) % w as u64) as usize;
    let bar_w = (w as usize / 6).max(1);

    // Y plane
    for row in 0..(h as usize) {
        let row_off = row * (w as usize);
        for col in 0..(w as usize) {
            let bar = ((col + shift) / bar_w) % 6;
            let luma = match bar {
                0 => 210u8,
                1 => 170,
                2 => 145,
                3 => 106,
                4 => 72,
                _ => 41,
            };
            // Subtle vertical gradient so corruption/stride shear is immediately measurable.
            data[row_off + col] = luma.saturating_sub(((row * 16) / h as usize) as u8);
        }
    }

    // Interleaved UV plane (half vertical resolution)
    for row in 0..(h as usize / 2) {
        let row_off = y_len + row * (w as usize);
        for pair in 0..(w as usize / 2) {
            let col = pair * 2;
            let bar = ((col + shift) / bar_w) % 6;
            let (u, v) = match bar {
                0 => (128u8, 128u8),
                1 => (44, 142),
                2 => (166, 20),
                3 => (72, 58),
                4 => (202, 222),
                _ => (90, 240),
            };
            data[row_off + col] = u;
            data[row_off + col + 1] = v;
        }
    }

    Nv12Frame {
        width: w,
        height: h,
        pts_us,
        data,
    }
}

/// Compute average absolute pixel error (MAE) between two NV12 frames of identical dimensions.
pub fn nv12_mae(a: &Nv12Frame, b: &Nv12Frame) -> Option<f64> {
    if a.width != b.width || a.height != b.height {
        return None;
    }
    let expected = Nv12Frame::expected_bytes(a.width, a.height);
    if a.data.len() < expected || b.data.len() < expected {
        return None;
    }
    let sum: u64 = a.data[..expected]
        .iter()
        .zip(b.data[..expected].iter())
        .map(|(&x, &y)| x.abs_diff(y) as u64)
        .sum();
    Some(sum as f64 / expected as f64)
}

#[inline]
pub(crate) fn guid_to_bytes(guid: GUID) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&guid.data1.to_le_bytes());
    out[4..6].copy_from_slice(&guid.data2.to_le_bytes());
    out[6..8].copy_from_slice(&guid.data3.to_le_bytes());
    out[8..16].copy_from_slice(&guid.data4);
    out
}

#[inline]
pub(crate) fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
pub(crate) fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// Iterate Annex-B NAL unit payloads `(nal_header_byte, full_slice_including_start_code)`
/// from an Annex-B bitstream.
pub fn iter_annex_b_nals(data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push((i, 4usize));
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, 3usize));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (sc_off, sc_len) = starts[idx];
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        let nal_start = sc_off + sc_len;
        if nal_start < end {
            out.push((data[nal_start] & 0x1F, &data[sc_off..end]));
        }
    }
    out
}

/// Returns `true` if the Annex-B bitstream contains an IDR slice (NAL unit type `5`).
pub fn contains_idr_nal(annex_b: &[u8]) -> bool {
    iter_annex_b_nals(annex_b)
        .into_iter()
        .any(|(nal_type, _)| nal_type == 5)
}

/// Returns `true` if the Annex-B bitstream contains both SPS (7) and PPS (8).
pub fn contains_sps_pps(annex_b: &[u8]) -> bool {
    let nals = iter_annex_b_nals(annex_b);
    let has_sps = nals.iter().any(|(t, _)| *t == 7);
    let has_pps = nals.iter().any(|(t, _)| *t == 8);
    has_sps && has_pps
}

/// Extract concatenated Annex-B `SPS + PPS` NALs if present in `annex_b`.
pub fn extract_sps_pps_from_annex_b(annex_b: &[u8]) -> Option<Vec<u8>> {
    let nals = iter_annex_b_nals(annex_b);
    let mut out = Vec::new();
    let mut has_sps = false;
    let mut has_pps = false;
    for (nal_type, slice) in nals {
        if nal_type == 7 || nal_type == 8 {
            if nal_type == 7 {
                has_sps = true;
            } else {
                has_pps = true;
            }
            if slice.starts_with(&[0, 0, 1]) {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(&slice[3..]);
            } else {
                out.extend_from_slice(slice);
            }
        }
    }
    if has_sps && has_pps {
        Some(out)
    } else {
        None
    }
}

/// Ensure an IDR access unit always begins with `SPS + PPS` Annex-B headers.
pub fn ensure_sps_pps_on_idr(au: Vec<u8>, cached_sps_pps: Option<&[u8]>, is_keyframe: bool) -> Vec<u8> {
    if !is_keyframe || contains_sps_pps(&au) {
        return au;
    }
    if let Some(sps_pps) = cached_sps_pps {
        if !sps_pps.is_empty() {
            let mut combined = Vec::with_capacity(sps_pps.len() + au.len());
            combined.extend_from_slice(sps_pps);
            combined.extend_from_slice(&au);
            return combined;
        }
    }
    au
}

/// Validate a raw H.264 Annex-B Access Unit before submitting it to the decoder MFT.
///
/// Rejects empty payloads, oversized payloads (`> MAX_ANNEX_B_AU_BYTES`), payloads lacking
/// Annex-B start codes, or NAL units with `forbidden_zero_bit == 1`.
pub fn validate_annex_b_access_unit(annex_b: &[u8]) -> Result<()> {
    if annex_b.is_empty() {
        return Err(MediaError::CorruptedBitstream(
            "empty Annex-B access unit".into(),
        ));
    }
    if annex_b.len() > MAX_ANNEX_B_AU_BYTES {
        return Err(MediaError::CorruptedBitstream(format!(
            "Annex-B access unit size {} exceeds {MAX_ANNEX_B_AU_BYTES} bytes",
            annex_b.len()
        )));
    }

    let nals = iter_annex_b_nals(annex_b);
    if nals.is_empty() {
        return Err(MediaError::CorruptedBitstream(
            "missing H.264 Annex-B start codes (00 00 01 / 00 00 00 01)".into(),
        ));
    }

    for (nal_type, slice) in &nals {
        let sc_len = if slice.starts_with(&[0, 0, 0, 1]) { 4 } else { 3 };
        let nal_hdr = slice[sc_len];
        if (nal_hdr & 0x80) != 0 {
            return Err(MediaError::CorruptedBitstream(format!(
                "illegal H.264 forbidden_zero_bit=1 in NAL header 0x{nal_hdr:02X}"
            )));
        }
        if *nal_type == 0 {
            return Err(MediaError::CorruptedBitstream(
                "illegal H.264 NAL unit type 0".into(),
            ));
        }
    }

    Ok(())
}
