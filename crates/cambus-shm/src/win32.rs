use std::ptr::NonNull;
use std::sync::atomic::{fence, Ordering};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use crate::abi::{
    checked_shm_slot_offset, checked_shm_total_size, ShmControlProps, ShmFormatCap, ShmHeader,
    ShmSlotMeta, CAMBUS_DEFAULT_MAX_SLOT_BYTES, CAMBUS_FOURCC_NV12, CAMBUS_FRAME_EVENT_NAME,
    CAMBUS_MAX_CAPS, CAMBUS_MAX_DIM, CAMBUS_MIN_DIM, CAMBUS_SHM_HEADER_SIZE, CAMBUS_SHM_MAGIC,
    CAMBUS_SHM_NAME, CAMBUS_SHM_VERSION, CAMBUS_SLOTS, CAMBUS_SLOT_FLAG_PLACEHOLDER,
    CAMBUS_WAKE_EVENT_NAME,
};
use crate::placeholder::{checked_nv12_frame_size, generate_nv12_placeholder_into};
use crate::security::{
    build_restrictive_shm_sd, inspect_handle_sddl, verify_handle_owner_trusted,
};
use crate::ShmError;

/// Monotonic OS millisecond tick (`GetTickCount64`), matching C++ `cambus_dshow` consumer stamps.
#[inline]
pub fn monotonic_tick_ms() -> u64 {
    unsafe { GetTickCount64() }
}

#[derive(Debug, Clone)]
pub struct ShmMappingNames {
    pub ring_name: String,
    pub wake_event_name: String,
    pub frame_event_name: String,
}

impl Default for ShmMappingNames {
    fn default() -> Self {
        Self {
            ring_name: CAMBUS_SHM_NAME.to_string(),
            wake_event_name: CAMBUS_WAKE_EVENT_NAME.to_string(),
            frame_event_name: CAMBUS_FRAME_EVENT_NAME.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShmFrameView {
    pub frame_counter: i32,
    pub slot_idx: usize,
    pub meta: ShmSlotMeta,
    pub len: usize,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_win32_err(op: &'static str) -> ShmError {
    let code = unsafe { GetLastError().0 };
    ShmError::Win32 { op, code }
}

struct MappingHandles {
    h_map: HANDLE,
    h_wake_event: HANDLE,
    h_frame_event: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    base: NonNull<u8>,
    total_size: usize,
}

unsafe impl Send for MappingHandles {}
unsafe impl Sync for MappingHandles {}

impl Drop for MappingHandles {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            if !self.h_frame_event.is_invalid() && !self.h_frame_event.0.is_null() {
                let _ = CloseHandle(self.h_frame_event);
            }
            if !self.h_wake_event.is_invalid() && !self.h_wake_event.0.is_null() {
                let _ = CloseHandle(self.h_wake_event);
            }
            if !self.h_map.is_invalid() && !self.h_map.0.is_null() {
                let _ = CloseHandle(self.h_map);
            }
        }
    }
}

/// Producer side (`cambus-server.exe`) owning or attaching to `Local\CamBusRing`.
pub struct ShmWriter {
    mapping: MappingHandles,
    max_slot_bytes: u32,
}

impl ShmWriter {
    pub fn create() -> Result<Self, ShmError> {
        Self::open_or_create_default()
    }

    pub fn create_named(
        names: &ShmMappingNames,
        max_slot_bytes: u32,
    ) -> Result<Self, ShmError> {
        Self::open_or_create(names, max_slot_bytes)
    }

    pub fn open_or_create_default() -> Result<Self, ShmError> {
        Self::open_or_create(&ShmMappingNames::default(), CAMBUS_DEFAULT_MAX_SLOT_BYTES)
    }

    pub fn open_or_create(
        names: &ShmMappingNames,
        max_slot_bytes: u32,
    ) -> Result<Self, ShmError> {
        let total_size = checked_shm_total_size(max_slot_bytes).ok_or(ShmError::InvalidHeader)?;
        let ring_w = to_wide_null(&names.ring_name);
        let wake_w = to_wide_null(&names.wake_event_name);
        let frame_w = to_wide_null(&names.frame_event_name);
        let sd = build_restrictive_shm_sd()?;
        let sa = sd.as_security_attributes();

        let h_map = unsafe {
            let size_u64 = total_size as u64;
            let hi = (size_u64 >> 32) as u32;
            let lo = (size_u64 & 0xFFFF_FFFF) as u32;
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&sa),
                PAGE_READWRITE,
                hi,
                lo,
                PCWSTR(ring_w.as_ptr()),
            )
            .map_err(|_| last_win32_err("CreateFileMappingW"))?
        };
        let already_existed = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
        if already_existed {
            if let Err(e) = verify_handle_owner_trusted(h_map) {
                unsafe {
                    let _ = CloseHandle(h_map);
                }
                return Err(e);
            }
        }

        let view = unsafe { MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, total_size) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(h_map);
            }
            return Err(last_win32_err("MapViewOfFile"));
        }

        let h_wake_event = unsafe {
            CreateEventW(Some(&sa), false, false, PCWSTR(wake_w.as_ptr()))
        }
        .map_err(|_| {
            unsafe {
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(h_map);
            }
            last_win32_err("CreateEventW(wake)")
        })?;
        if unsafe { GetLastError() == ERROR_ALREADY_EXISTS } {
            if let Err(e) = verify_handle_owner_trusted(h_wake_event) {
                unsafe {
                    let _ = CloseHandle(h_wake_event);
                    let _ = UnmapViewOfFile(view);
                    let _ = CloseHandle(h_map);
                }
                return Err(e);
            }
        }

        let h_frame_event = unsafe {
            CreateEventW(Some(&sa), false, false, PCWSTR(frame_w.as_ptr()))
        }
        .map_err(|_| {
            unsafe {
                let _ = CloseHandle(h_wake_event);
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(h_map);
            }
            last_win32_err("CreateEventW(frame)")
        })?;
        if unsafe { GetLastError() == ERROR_ALREADY_EXISTS } {
            if let Err(e) = verify_handle_owner_trusted(h_frame_event) {
                unsafe {
                    let _ = CloseHandle(h_frame_event);
                    let _ = CloseHandle(h_wake_event);
                    let _ = UnmapViewOfFile(view);
                    let _ = CloseHandle(h_map);
                }
                return Err(e);
            }
        }

        let base = NonNull::new(view.Value as *mut u8).expect("checked non-null");
        let mapping = MappingHandles {
            h_map,
            h_wake_event,
            h_frame_event,
            view,
            base,
            total_size,
        };

        let writer = Self {
            mapping,
            max_slot_bytes,
        };

        unsafe {
            let hdr_ptr = writer.mapping.base.as_ptr() as *mut ShmHeader;
            if !already_existed || (*hdr_ptr).magic != CAMBUS_SHM_MAGIC {
                std::ptr::write_bytes(hdr_ptr, 0, 1);
                (*hdr_ptr).magic = CAMBUS_SHM_MAGIC;
                (*hdr_ptr).version = CAMBUS_SHM_VERSION;
                (*hdr_ptr).header_bytes = CAMBUS_SHM_HEADER_SIZE as u32;
                (*hdr_ptr).max_slot_bytes = max_slot_bytes;
                (*hdr_ptr).props = ShmControlProps::default();
                (*hdr_ptr).active_width = 1280;
                (*hdr_ptr).active_height = 720;
                (*hdr_ptr).active_fourcc = CAMBUS_FOURCC_NV12;
                (*hdr_ptr).active_fps_num = 30;
                (*hdr_ptr).active_fps_den = 1;
                (*hdr_ptr).latest_slot.store(0, Ordering::Release);
                (*hdr_ptr).frame_counter.store(0, Ordering::Release);
            }
            (*hdr_ptr).server_alive.store(1, Ordering::Release);
        }

        Ok(writer)
    }

    #[inline]
    pub fn header(&self) -> &ShmHeader {
        unsafe { &*(self.mapping.base.as_ptr() as *const ShmHeader) }
    }

    #[inline]
    pub fn header_mut_ptr(&mut self) -> *mut ShmHeader {
        self.mapping.base.as_ptr() as *mut ShmHeader
    }

    #[inline]
    fn header_mut(&mut self) -> &mut ShmHeader {
        unsafe { &mut *(self.mapping.base.as_ptr() as *mut ShmHeader) }
    }

    pub fn publish_frame(
        &mut self,
        width: u32,
        height: u32,
        fourcc: u32,
        stride: u32,
        payload: &[u8],
        client_pts_us: u64,
        flags: u32,
    ) -> Result<i32, ShmError> {
        if !(CAMBUS_MIN_DIM..=CAMBUS_MAX_DIM).contains(&width)
            || !(CAMBUS_MIN_DIM..=CAMBUS_MAX_DIM).contains(&height)
        {
            return Err(ShmError::InvalidDimensions { width, height });
        }
        if fourcc == CAMBUS_FOURCC_NV12 {
            let expected = checked_nv12_frame_size(width, height)
                .ok_or(ShmError::InvalidDimensions { width, height })?;
            if payload.len() < expected {
                return Err(ShmError::CorruptSlotMeta {
                    payload_bytes: payload.len().min(u32::MAX as usize) as u32,
                    max_slot_bytes: self.max_slot_bytes,
                });
            }
        }
        let cap = self.max_slot_bytes as usize;
        if payload.len() > cap {
            return Err(ShmError::PayloadTooLarge {
                size: payload.len(),
                capacity: cap,
            });
        }

        let current_latest = self.header().latest_slot.load(Ordering::Acquire);
        let next_slot = ((current_latest.rem_euclid(CAMBUS_SLOTS as i32)) as usize + 1) % CAMBUS_SLOTS;
        let slot_off = checked_shm_slot_offset(self.max_slot_bytes, next_slot)
            .ok_or(ShmError::InvalidHeader)?;
        if slot_off.checked_add(payload.len()).map_or(true, |end| end > self.mapping.total_size) {
            return Err(ShmError::PayloadTooLarge {
                size: payload.len(),
                capacity: cap,
            });
        }

        unsafe {
            let slot_ptr = self.mapping.base.as_ptr().add(slot_off);
            std::ptr::copy_nonoverlapping(payload.as_ptr(), slot_ptr, payload.len());
        }

        let meta = ShmSlotMeta {
            width,
            height,
            fourcc,
            stride,
            payload_bytes: payload.len() as u32,
            flags,
            client_pts_us,
            _pad: [0u8; 32],
        };

        {
            let hdr = self.header_mut();
            hdr.meta[next_slot] = meta;
            hdr.active_width = width;
            hdr.active_height = height;
            hdr.active_fourcc = fourcc;
            hdr.total_frames_rx = hdr.total_frames_rx.wrapping_add(1);
        }

        fence(Ordering::Release);
        self.header()
            .latest_slot
            .store(next_slot as i32, Ordering::Release);
        let seq = self.header().frame_counter.fetch_add(1, Ordering::AcqRel) + 1;

        unsafe {
            let _ = SetEvent(self.mapping.h_frame_event);
        }

        Ok(seq)
    }

    pub fn publish_placeholder(
        &mut self,
        width: u32,
        height: u32,
        label: &str,
        frame_idx: u32,
    ) -> Result<i32, ShmError> {
        let needed = checked_nv12_frame_size(width, height)
            .ok_or(ShmError::InvalidDimensions { width, height })?;
        let cap = self.max_slot_bytes as usize;
        if needed > cap {
            return Err(ShmError::PayloadTooLarge {
                size: needed,
                capacity: cap,
            });
        }

        let current_latest = self.header().latest_slot.load(Ordering::Acquire);
        let next_slot = ((current_latest.rem_euclid(CAMBUS_SLOTS as i32)) as usize + 1) % CAMBUS_SLOTS;
        let slot_off = checked_shm_slot_offset(self.max_slot_bytes, next_slot)
            .ok_or(ShmError::InvalidHeader)?;
        if slot_off.checked_add(needed).map_or(true, |end| end > self.mapping.total_size) {
            return Err(ShmError::PayloadTooLarge {
                size: needed,
                capacity: cap,
            });
        }

        unsafe {
            let slot_slice =
                std::slice::from_raw_parts_mut(self.mapping.base.as_ptr().add(slot_off), needed);
            generate_nv12_placeholder_into(width, height, label, frame_idx, slot_slice);
        }

        let meta = ShmSlotMeta {
            width,
            height,
            fourcc: CAMBUS_FOURCC_NV12,
            stride: width,
            payload_bytes: needed as u32,
            flags: CAMBUS_SLOT_FLAG_PLACEHOLDER,
            client_pts_us: 0,
            _pad: [0u8; 32],
        };

        {
            let hdr = self.header_mut();
            hdr.meta[next_slot] = meta;
            hdr.active_width = width;
            hdr.active_height = height;
            hdr.active_fourcc = CAMBUS_FOURCC_NV12;
        }

        fence(Ordering::Release);
        self.header()
            .latest_slot
            .store(next_slot as i32, Ordering::Release);
        let seq = self.header().frame_counter.fetch_add(1, Ordering::AcqRel) + 1;

        unsafe {
            let _ = SetEvent(self.mapping.h_frame_event);
        }

        Ok(seq)
    }

    pub fn active_consumers(&self) -> i32 {
        self.header().active_consumers.load(Ordering::Acquire)
    }

    /// Returns `active_consumers` if a consumer polled within `stale_ms`, otherwise
    /// heals crashed/orphaned consumer refcounts back to `0`.
    pub fn effective_active_consumers(&self, stale_ms: u64) -> i32 {
        self.effective_active_consumers_at(monotonic_tick_ms(), stale_ms)
    }

    pub fn effective_active_consumers_at(&self, now_ms: u64, stale_ms: u64) -> i32 {
        let hdr = self.header();
        let raw = hdr.active_consumers.load(Ordering::Acquire);
        if raw <= 0 {
            return 0;
        }
        let last_poll = hdr.last_consumer_poll_ms.load(Ordering::Acquire);
        if last_poll == 0 || now_ms.saturating_sub(last_poll) > stale_ms {
            // Re-verify timestamp before resetting so a concurrent live acquire/poll isn't clobbered.
            if hdr.last_consumer_poll_ms.load(Ordering::Acquire) == last_poll {
                let _ = hdr.active_consumers.compare_exchange(
                    raw,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            return 0;
        }
        raw
    }

    pub fn set_client_connected(&self, connected: bool) {
        self.header()
            .client_connected
            .store(i32::from(connected), Ordering::Release);
    }

    pub fn set_caps(&mut self, caps: &[ShmFormatCap]) {
        let count = caps.len().min(CAMBUS_MAX_CAPS);
        let hdr = self.header_mut();
        hdr.caps_count = count as u32;
        for (dst, src) in hdr.caps[..count].iter_mut().zip(caps[..count].iter()) {
            *dst = *src;
        }
    }

    pub fn set_active_fps(&mut self, fps_num: u32, fps_den: u32) {
        let hdr = self.header_mut();
        hdr.active_fps_num = fps_num;
        hdr.active_fps_den = fps_den;
    }

    pub fn update_telemetry(&mut self, rtt_us: u32, bitrate_kbps: u32, dropped_frames: u32) {
        let hdr = self.header_mut();
        hdr.rtt_us = rtt_us;
        hdr.bitrate_kbps = bitrate_kbps;
        hdr.dropped_frames = dropped_frames;
    }

    pub fn heartbeat(&self, now_ms: u64) {
        self.header()
            .server_heartbeat_ms
            .store(now_ms, Ordering::Release);
    }

    pub fn read_control_props(&self) -> (i32, ShmControlProps) {
        let hdr = self.header();
        let seq = hdr.props_seq.load(Ordering::Acquire);
        (seq, hdr.props)
    }

    pub fn write_control_props(&mut self, props: &ShmControlProps) {
        self.header_mut().props = *props;
        fence(Ordering::Release);
    }

    pub fn read_requested_format(&self) -> (i32, u32, u32, u32, u32, u32) {
        let hdr = self.header();
        let seq = hdr.format_seq.load(Ordering::Acquire);
        (
            seq,
            hdr.requested_width,
            hdr.requested_height,
            hdr.requested_fourcc,
            hdr.requested_fps_num,
            hdr.requested_fps_den,
        )
    }

    pub fn wait_wake_event(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.mapping.h_wake_event, timeout_ms) == WAIT_OBJECT_0 }
    }

    pub fn signal_wake_event(&self) {
        unsafe {
            let _ = SetEvent(self.mapping.h_wake_event);
        }
    }

    pub fn mapping_sddl(&self) -> Result<String, ShmError> {
        inspect_handle_sddl(self.mapping.h_map)
    }
}

impl Drop for ShmWriter {
    fn drop(&mut self) {
        self.header().server_alive.store(0, Ordering::Release);
    }
}

/// Consumer side (`cambus_dshow` / Rust reader) attaching to `Local\CamBusRing`.
pub struct ShmReader {
    mapping: MappingHandles,
    max_slot_bytes: u32,
    acquired_ref: bool,
}

impl ShmReader {
    pub fn open_default() -> Result<Self, ShmError> {
        Self::open(&ShmMappingNames::default())
    }

    pub fn open(names: &ShmMappingNames) -> Result<Self, ShmError> {
        let ring_w = to_wide_null(&names.ring_name);
        let wake_w = to_wide_null(&names.wake_event_name);
        let frame_w = to_wide_null(&names.frame_event_name);

        let h_map = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(ring_w.as_ptr())) }
            .map_err(|_| last_win32_err("OpenFileMappingW"))?;
        if let Err(e) = verify_handle_owner_trusted(h_map) {
            unsafe {
                let _ = CloseHandle(h_map);
            }
            return Err(e);
        }

        // First map header to read `max_slot_bytes`
        let hdr_view =
            unsafe { MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, CAMBUS_SHM_HEADER_SIZE) };
        if hdr_view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(h_map);
            }
            return Err(last_win32_err("MapViewOfFile(header)"));
        }

        let (magic, version, header_bytes, max_slot_bytes) = unsafe {
            let hdr = &*(hdr_view.Value as *const ShmHeader);
            (hdr.magic, hdr.version, hdr.header_bytes, hdr.max_slot_bytes)
        };
        unsafe {
            let _ = UnmapViewOfFile(hdr_view);
        }

        let total_size = checked_shm_total_size(max_slot_bytes).ok_or_else(|| {
            unsafe {
                let _ = CloseHandle(h_map);
            }
            ShmError::InvalidHeader
        })?;

        if magic != CAMBUS_SHM_MAGIC
            || version != CAMBUS_SHM_VERSION
            || header_bytes as usize != CAMBUS_SHM_HEADER_SIZE
        {
            unsafe {
                let _ = CloseHandle(h_map);
            }
            return Err(ShmError::InvalidHeader);
        }

        let view = unsafe { MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, total_size) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(h_map);
            }
            return Err(last_win32_err("MapViewOfFile(full)"));
        }

        let sd = build_restrictive_shm_sd()?;
        let sa = sd.as_security_attributes();

        let h_wake_event =
            unsafe { CreateEventW(Some(&sa), false, false, PCWSTR(wake_w.as_ptr())) }.map_err(
                |_| {
                    unsafe {
                        let _ = UnmapViewOfFile(view);
                        let _ = CloseHandle(h_map);
                    }
                    last_win32_err("CreateEventW(wake)")
                },
            )?;
        if unsafe { GetLastError() == ERROR_ALREADY_EXISTS } {
            if let Err(e) = verify_handle_owner_trusted(h_wake_event) {
                unsafe {
                    let _ = CloseHandle(h_wake_event);
                    let _ = UnmapViewOfFile(view);
                    let _ = CloseHandle(h_map);
                }
                return Err(e);
            }
        }

        let h_frame_event =
            unsafe { CreateEventW(Some(&sa), false, false, PCWSTR(frame_w.as_ptr())) }.map_err(
                |_| {
                    unsafe {
                        let _ = CloseHandle(h_wake_event);
                        let _ = UnmapViewOfFile(view);
                        let _ = CloseHandle(h_map);
                    }
                    last_win32_err("CreateEventW(frame)")
                },
            )?;
        if unsafe { GetLastError() == ERROR_ALREADY_EXISTS } {
            if let Err(e) = verify_handle_owner_trusted(h_frame_event) {
                unsafe {
                    let _ = CloseHandle(h_frame_event);
                    let _ = CloseHandle(h_wake_event);
                    let _ = UnmapViewOfFile(view);
                    let _ = CloseHandle(h_map);
                }
                return Err(e);
            }
        }

        let base = NonNull::new(view.Value as *mut u8).expect("checked non-null");
        Ok(Self {
            mapping: MappingHandles {
                h_map,
                h_wake_event,
                h_frame_event,
                view,
                base,
                total_size,
            },
            max_slot_bytes,
            acquired_ref: false,
        })
    }

    #[inline]
    pub fn header(&self) -> &ShmHeader {
        unsafe { &*(self.mapping.base.as_ptr() as *const ShmHeader) }
    }

    #[inline]
    pub fn header_mut_ptr(&mut self) -> *mut ShmHeader {
        self.mapping.base.as_ptr() as *mut ShmHeader
    }

    #[inline]
    fn header_mut(&mut self) -> &mut ShmHeader {
        unsafe { &mut *(self.mapping.base.as_ptr() as *mut ShmHeader) }
    }

    pub fn touch_consumer_poll(&self) {
        self.touch_consumer_poll_at(monotonic_tick_ms());
    }

    pub fn touch_consumer_poll_at(&self, now_ms: u64) {
        self.header()
            .last_consumer_poll_ms
            .store(now_ms, Ordering::Release);
    }

    pub fn acquire_consumer(&mut self) -> i32 {
        self.touch_consumer_poll();
        if self.acquired_ref {
            return self.header().active_consumers.load(Ordering::Acquire);
        }
        let count = self.header().active_consumers.fetch_add(1, Ordering::AcqRel) + 1;
        self.acquired_ref = true;
        unsafe {
            let _ = SetEvent(self.mapping.h_wake_event);
        }
        count
    }

    pub fn release_consumer(&mut self) -> i32 {
        if !self.acquired_ref {
            return self.header().active_consumers.load(Ordering::Acquire);
        }
        let prev = self.header().active_consumers.fetch_sub(1, Ordering::AcqRel);
        self.acquired_ref = false;
        unsafe {
            let _ = SetEvent(self.mapping.h_wake_event);
        }
        (prev - 1).max(0)
    }

    /// Double-fetch safe triple-buffer read. Returns `Ok(None)` if no new frame has been
    /// published since `last_seen_counter`.
    pub fn read_latest_frame(
        &self,
        last_seen_counter: &mut i32,
        out_buf: &mut Vec<u8>,
    ) -> Result<Option<ShmFrameView>, ShmError> {
        self.touch_consumer_poll();
        let hdr = self.header();
        for _attempt in 0..4 {
            let counter1 = hdr.frame_counter.load(Ordering::Acquire);
            if counter1 <= 0 || counter1 == *last_seen_counter {
                return Ok(None);
            }

            let raw_slot = hdr.latest_slot.load(Ordering::Acquire);
            let slot_idx = (raw_slot.rem_euclid(CAMBUS_SLOTS as i32)) as usize;
            fence(Ordering::Acquire);

            // Local stack copy of slot metadata (anti-TOCTOU)
            let meta = hdr.meta[slot_idx];
            if !(CAMBUS_MIN_DIM..=CAMBUS_MAX_DIM).contains(&meta.width)
                || !(CAMBUS_MIN_DIM..=CAMBUS_MAX_DIM).contains(&meta.height)
            {
                return Err(ShmError::InvalidDimensions {
                    width: meta.width,
                    height: meta.height,
                });
            }
            if meta.payload_bytes == 0 || meta.payload_bytes > self.max_slot_bytes {
                return Err(ShmError::CorruptSlotMeta {
                    payload_bytes: meta.payload_bytes,
                    max_slot_bytes: self.max_slot_bytes,
                });
            }

            let len = meta.payload_bytes as usize;
            if meta.fourcc == CAMBUS_FOURCC_NV12 {
                let expected = checked_nv12_frame_size(meta.width, meta.height).ok_or(
                    ShmError::InvalidDimensions {
                        width: meta.width,
                        height: meta.height,
                    },
                )?;
                if len < expected {
                    return Err(ShmError::CorruptSlotMeta {
                        payload_bytes: meta.payload_bytes,
                        max_slot_bytes: self.max_slot_bytes,
                    });
                }
            }

            let off = checked_shm_slot_offset(self.max_slot_bytes, slot_idx).ok_or(
                ShmError::CorruptSlotMeta {
                    payload_bytes: meta.payload_bytes,
                    max_slot_bytes: self.max_slot_bytes,
                },
            )?;
            let end = off.checked_add(len).ok_or(ShmError::CorruptSlotMeta {
                payload_bytes: meta.payload_bytes,
                max_slot_bytes: self.max_slot_bytes,
            })?;
            if end > self.mapping.total_size {
                return Err(ShmError::CorruptSlotMeta {
                    payload_bytes: meta.payload_bytes,
                    max_slot_bytes: self.max_slot_bytes,
                });
            }

            out_buf.resize(len, 0);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.mapping.base.as_ptr().add(off),
                    out_buf.as_mut_ptr(),
                    len,
                );
            }

            fence(Ordering::Acquire);
            let counter2 = hdr.frame_counter.load(Ordering::Acquire);
            // With 3 slots, writer overwrites `slot_idx` only on the 3rd publish after `counter1`.
            if counter2.wrapping_sub(counter1) < (CAMBUS_SLOTS as i32 - 1) {
                *last_seen_counter = counter1;
                return Ok(Some(ShmFrameView {
                    frame_counter: counter1,
                    slot_idx,
                    meta,
                    len,
                }));
            }
        }
        Err(ShmError::TornRead)
    }

    pub fn set_requested_format(
        &mut self,
        width: u32,
        height: u32,
        fourcc: u32,
        fps_num: u32,
        fps_den: u32,
    ) {
        {
            let hdr = self.header_mut();
            hdr.requested_width = width;
            hdr.requested_height = height;
            hdr.requested_fourcc = fourcc;
            hdr.requested_fps_num = fps_num;
            hdr.requested_fps_den = fps_den;
        }
        fence(Ordering::Release);
        self.header().format_seq.fetch_add(1, Ordering::AcqRel);
        unsafe {
            let _ = SetEvent(self.mapping.h_wake_event);
        }
    }

    pub fn update_control_props(&mut self, props: &ShmControlProps) {
        self.header_mut().props = *props;
        fence(Ordering::Release);
        self.header().props_seq.fetch_add(1, Ordering::AcqRel);
        unsafe {
            let _ = SetEvent(self.mapping.h_wake_event);
        }
    }

    pub fn read_caps(&self) -> Vec<ShmFormatCap> {
        let hdr = self.header();
        let count = (hdr.caps_count as usize).min(CAMBUS_MAX_CAPS);
        hdr.caps[..count].to_vec()
    }

    pub fn wait_frame_event(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.mapping.h_frame_event, timeout_ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for ShmReader {
    fn drop(&mut self) {
        let _ = self.release_consumer();
    }
}
