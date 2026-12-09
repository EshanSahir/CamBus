use std::mem::{offset_of, size_of};
use std::sync::atomic::{AtomicI32, AtomicU64};

pub const CAMBUS_SHM_MAGIC: u32 = 0x434D_4253; // "CMBS"
pub const CAMBUS_SHM_VERSION: u32 = 1;
pub const CAMBUS_SLOTS: usize = 3;
pub const CAMBUS_SHM_HEADER_SIZE: usize = 4096;
pub const CAMBUS_DEFAULT_MAX_SLOT_BYTES: u32 = 4 * 1024 * 1024; // 4 MiB
pub const CAMBUS_MAX_SAFE_SLOT_BYTES: u32 = 64 * 1024 * 1024; // 64 MiB hard cap
pub const CAMBUS_MAX_CAPS: usize = 16;
pub const CAMBUS_MIN_DIM: u32 = 16;
pub const CAMBUS_MAX_DIM: u32 = 4096;

pub const CAMBUS_SHM_NAME: &str = "Local\\CamBusRing";
pub const CAMBUS_WAKE_EVENT_NAME: &str = "Local\\CamBusWakeEvent";
pub const CAMBUS_FRAME_EVENT_NAME: &str = "Local\\CamBusFrameEvent";

pub const CAMBUS_FOURCC_NV12: u32 = 0x3231_564E; // 'NV12'
pub const CAMBUS_FOURCC_YUY2: u32 = 0x3259_5559; // 'YUY2'
pub const CAMBUS_FOURCC_MJPG: u32 = 0x4750_4A4D; // 'MJPG'
pub const CAMBUS_FOURCC_RGB24: u32 = 0x3342_4752; // 'RGB3'

pub const CAMBUS_SLOT_FLAG_KEYFRAME: u32 = 0x0000_0001;
pub const CAMBUS_SLOT_FLAG_PLACEHOLDER: u32 = 0x0000_0002;

pub const CAMBUS_PROCAMP_AUTO_BRIGHTNESS: u32 = 1 << 0;
pub const CAMBUS_PROCAMP_AUTO_CONTRAST: u32 = 1 << 1;
pub const CAMBUS_PROCAMP_AUTO_HUE: u32 = 1 << 2;
pub const CAMBUS_PROCAMP_AUTO_SATURATION: u32 = 1 << 3;
pub const CAMBUS_PROCAMP_AUTO_SHARPNESS: u32 = 1 << 4;
pub const CAMBUS_PROCAMP_AUTO_GAMMA: u32 = 1 << 5;
pub const CAMBUS_PROCAMP_AUTO_WHITE_BALANCE: u32 = 1 << 6;
pub const CAMBUS_PROCAMP_AUTO_BACKLIGHT: u32 = 1 << 7;
pub const CAMBUS_PROCAMP_AUTO_GAIN: u32 = 1 << 8;

pub const CAMBUS_CAMCTRL_AUTO_EXPOSURE: u32 = 1 << 0;
pub const CAMBUS_CAMCTRL_AUTO_FOCUS: u32 = 1 << 1;
pub const CAMBUS_CAMCTRL_AUTO_ZOOM: u32 = 1 << 2;
pub const CAMBUS_CAMCTRL_AUTO_PAN: u32 = 1 << 3;
pub const CAMBUS_CAMCTRL_AUTO_TILT: u32 = 1 << 4;
pub const CAMBUS_CAMCTRL_AUTO_ROLL: u32 = 1 << 5;
pub const CAMBUS_CAMCTRL_AUTO_IRIS: u32 = 1 << 6;
pub const CAMBUS_CAMCTRL_LOW_LIGHT_COMP: u32 = 1 << 7;

/// Per-slot metadata matching `CAMBUS_SLOT_META` in `native/include/cambus_shm_abi.h`.
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, Default)]
pub struct ShmSlotMeta {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub payload_bytes: u32,
    pub flags: u32,
    pub client_pts_us: u64,
    pub _pad: [u8; 32],
}

/// Format capability entry matching `CAMBUS_FORMAT_CAP` in `native/include/cambus_shm_abi.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShmFormatCap {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub fourcc: u32,
    pub flags: u32,
}

/// Control properties matching `CAMBUS_CONTROL_PROPS` in `native/include/cambus_shm_abi.h`.
#[repr(C, align(64))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShmControlProps {
    pub brightness: i32,
    pub contrast: i32,
    pub hue: i32,
    pub saturation: i32,
    pub sharpness: i32,
    pub gamma: i32,
    pub white_balance: i32,
    pub backlight_comp: i32,
    pub gain: i32,
    pub proc_amp_auto_mask: u32,

    pub exposure: i32,
    pub focus: i32,
    pub zoom: i32,
    pub pan: i32,
    pub tilt: i32,
    pub roll: i32,
    pub iris: i32,
    pub low_light_comp: i32,
    pub cam_ctrl_auto_mask: u32,

    pub _pad: [u8; 52],
}

impl Default for ShmControlProps {
    fn default() -> Self {
        Self {
            brightness: 128,
            contrast: 128,
            hue: 0,
            saturation: 128,
            sharpness: 128,
            gamma: 100,
            white_balance: 4500,
            backlight_comp: 0,
            gain: 0,
            proc_amp_auto_mask: CAMBUS_PROCAMP_AUTO_WHITE_BALANCE,
            exposure: -5,
            focus: 0,
            zoom: 100,
            pan: 0,
            tilt: 0,
            roll: 0,
            iris: 0,
            low_light_comp: 0, // AUTO_EXPOSURE_PRIORITY disabled -> smooth FPS lock
            cam_ctrl_auto_mask: CAMBUS_CAMCTRL_AUTO_EXPOSURE | CAMBUS_CAMCTRL_AUTO_FOCUS,
            _pad: [0u8; 52],
        }
    }
}

/// Shared-memory header matching `CAMBUS_SHM_HEADER` in `native/include/cambus_shm_abi.h`.
#[repr(C, align(64))]
pub struct ShmHeader {
    // Cache line 0 (offsets 0..63)
    pub magic: u32,
    pub version: u32,
    pub header_bytes: u32,
    pub max_slot_bytes: u32,
    pub latest_slot: AtomicI32,
    pub frame_counter: AtomicI32,
    pub server_alive: AtomicI32,
    pub active_consumers: AtomicI32,
    pub server_heartbeat_ms: AtomicU64,
    pub client_connected: AtomicI32,
    pub format_seq: AtomicI32,
    pub props_seq: AtomicI32,
    pub caps_count: u32,
    pub active_width: u32,
    pub active_height: u32,

    // Cache line 1 (offsets 64..127)
    pub active_fourcc: u32,
    pub active_fps_num: u32,
    pub active_fps_den: u32,
    pub requested_width: u32,
    pub requested_height: u32,
    pub requested_fourcc: u32,
    pub requested_fps_num: u32,
    pub requested_fps_den: u32,
    pub dropped_frames: u32,
    pub total_frames_rx: u32,
    pub rtt_us: u32,
    pub bitrate_kbps: u32,
    pub last_consumer_poll_ms: AtomicU64,
    pub _reserved1: [u32; 2],

    // Offsets 128..319
    pub meta: [ShmSlotMeta; CAMBUS_SLOTS],

    // Offsets 320..447
    pub props: ShmControlProps,

    // Offsets 448..831
    pub caps: [ShmFormatCap; CAMBUS_MAX_CAPS],

    // Offsets 832..4095
    pub _header_pad: [u8; CAMBUS_SHM_HEADER_SIZE - 832],
}

const _: () = {
    assert!(size_of::<ShmSlotMeta>() == 64);
    assert!(size_of::<ShmFormatCap>() == 24);
    assert!(size_of::<ShmControlProps>() == 128);
    assert!(size_of::<ShmHeader>() == CAMBUS_SHM_HEADER_SIZE);
    assert!(offset_of!(ShmHeader, last_consumer_poll_ms) == 112);
    assert!(offset_of!(ShmHeader, last_consumer_poll_ms) % 8 == 0);
    assert!(offset_of!(ShmHeader, _reserved1) == 120);
    assert!(offset_of!(ShmHeader, meta) == 128);
    assert!(offset_of!(ShmHeader, props) == 320);
    assert!(offset_of!(ShmHeader, caps) == 448);
};

#[inline]
pub fn checked_shm_total_size(max_slot_bytes: u32) -> Option<usize> {
    if max_slot_bytes == 0 || max_slot_bytes > CAMBUS_MAX_SAFE_SLOT_BYTES {
        return None;
    }
    let slots_bytes = CAMBUS_SLOTS.checked_mul(max_slot_bytes as usize)?;
    CAMBUS_SHM_HEADER_SIZE.checked_add(slots_bytes)
}

#[inline]
pub fn checked_shm_slot_offset(max_slot_bytes: u32, slot_idx: usize) -> Option<usize> {
    let slot = slot_idx % CAMBUS_SLOTS;
    let slot_off = slot.checked_mul(max_slot_bytes as usize)?;
    CAMBUS_SHM_HEADER_SIZE.checked_add(slot_off)
}

#[inline]
pub const fn shm_total_size(max_slot_bytes: u32) -> usize {
    CAMBUS_SHM_HEADER_SIZE + (CAMBUS_SLOTS * max_slot_bytes as usize)
}

#[inline]
pub const fn shm_slot_offset(max_slot_bytes: u32, slot_idx: usize) -> usize {
    CAMBUS_SHM_HEADER_SIZE + ((slot_idx % CAMBUS_SLOTS) * max_slot_bytes as usize)
}
