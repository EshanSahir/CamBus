pub mod abi;
pub mod placeholder;
pub mod security;
pub mod win32;

pub use abi::{
    checked_shm_slot_offset, checked_shm_total_size, shm_slot_offset, shm_total_size,
    ShmControlProps, ShmFormatCap, ShmHeader, ShmSlotMeta, CAMBUS_CAMCTRL_AUTO_EXPOSURE,
    CAMBUS_CAMCTRL_AUTO_FOCUS, CAMBUS_CAMCTRL_AUTO_IRIS, CAMBUS_CAMCTRL_AUTO_PAN,
    CAMBUS_CAMCTRL_AUTO_ROLL, CAMBUS_CAMCTRL_AUTO_TILT, CAMBUS_CAMCTRL_AUTO_ZOOM,
    CAMBUS_CAMCTRL_LOW_LIGHT_COMP, CAMBUS_DEFAULT_MAX_SLOT_BYTES, CAMBUS_FOURCC_MJPG,
    CAMBUS_FOURCC_NV12, CAMBUS_FOURCC_RGB24, CAMBUS_FOURCC_YUY2, CAMBUS_FRAME_EVENT_NAME,
    CAMBUS_MAX_CAPS, CAMBUS_MAX_DIM, CAMBUS_MAX_SAFE_SLOT_BYTES, CAMBUS_MIN_DIM,
    CAMBUS_PROCAMP_AUTO_BACKLIGHT, CAMBUS_PROCAMP_AUTO_BRIGHTNESS, CAMBUS_PROCAMP_AUTO_CONTRAST,
    CAMBUS_PROCAMP_AUTO_GAIN, CAMBUS_PROCAMP_AUTO_GAMMA, CAMBUS_PROCAMP_AUTO_HUE,
    CAMBUS_PROCAMP_AUTO_SATURATION, CAMBUS_PROCAMP_AUTO_SHARPNESS,
    CAMBUS_PROCAMP_AUTO_WHITE_BALANCE, CAMBUS_SHM_HEADER_SIZE, CAMBUS_SHM_MAGIC, CAMBUS_SHM_NAME,
    CAMBUS_SHM_VERSION, CAMBUS_SLOTS, CAMBUS_SLOT_FLAG_KEYFRAME, CAMBUS_SLOT_FLAG_PLACEHOLDER,
    CAMBUS_WAKE_EVENT_NAME,
};
pub use placeholder::{
    checked_nv12_frame_size, generate_nv12_placeholder, generate_nv12_placeholder_into,
    nv12_frame_size,
};
pub use win32::{monotonic_tick_ms, ShmFrameView, ShmMappingNames, ShmReader, ShmWriter};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShmError {
    #[error("Win32 API error in {op}: code={code}")]
    Win32 { op: &'static str, code: u32 },
    #[error("shared-memory header magic/version mismatch")]
    InvalidHeader,
    #[error("shared-memory mapping or event is owned by an untrusted SID")]
    UntrustedMappingOwner,
    #[error("invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("frame payload ({size} bytes) exceeds slot capacity ({capacity} bytes)")]
    PayloadTooLarge { size: usize, capacity: usize },
    #[error("invalid slot metadata (payload={payload_bytes}, max={max_slot_bytes})")]
    CorruptSlotMeta {
        payload_bytes: u32,
        max_slot_bytes: u32,
    },
    #[error("torn read retry budget exceeded")]
    TornRead,
}
