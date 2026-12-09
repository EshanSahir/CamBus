use std::mem::{offset_of, size_of};
use std::sync::atomic::AtomicU32;
use std::thread;

use cambus_shm::{
    checked_nv12_frame_size, checked_shm_total_size, generate_nv12_placeholder, nv12_frame_size,
    ShmControlProps, ShmError, ShmFormatCap, ShmHeader, ShmMappingNames, ShmReader, ShmSlotMeta,
    ShmWriter, CAMBUS_DEFAULT_MAX_SLOT_BYTES, CAMBUS_FOURCC_NV12, CAMBUS_SHM_HEADER_SIZE,
    CAMBUS_SHM_MAGIC, CAMBUS_SLOTS,
};

static TEST_SEQ: AtomicU32 = AtomicU32::new(1);

fn unique_names() -> ShmMappingNames {
    let id = TEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    ShmMappingNames {
        ring_name: format!("Local\\CamBusTestRing_{pid}_{id}"),
        wake_event_name: format!("Local\\CamBusTestWake_{pid}_{id}"),
        frame_event_name: format!("Local\\CamBusTestFrame_{pid}_{id}"),
    }
}

#[test]
fn abi_layout_matches_c_header() {
    assert_eq!(size_of::<ShmSlotMeta>(), 64);
    assert_eq!(size_of::<ShmFormatCap>(), 24);
    assert_eq!(size_of::<ShmControlProps>(), 128);
    assert_eq!(size_of::<ShmHeader>(), CAMBUS_SHM_HEADER_SIZE);
    assert_eq!(offset_of!(ShmHeader, last_consumer_poll_ms), 112);
    assert_eq!(offset_of!(ShmHeader, last_consumer_poll_ms) % 8, 0);
    assert_eq!(offset_of!(ShmHeader, _reserved1), 120);
    assert_eq!(offset_of!(ShmHeader, meta), 128);
    assert_eq!(offset_of!(ShmHeader, props), 320);
    assert_eq!(offset_of!(ShmHeader, caps), 448);
    assert_eq!(CAMBUS_SLOTS, 3);
}

#[test]
fn shm_writer_reader_roundtrip_and_wake_events() {
    let names = unique_names();
    let mut writer = ShmWriter::open_or_create(&names, 1024 * 1024).unwrap();
    assert_eq!(writer.header().magic, CAMBUS_SHM_MAGIC);

    let mut reader = ShmReader::open(&names).unwrap();
    assert_eq!(reader.acquire_consumer(), 1);
    assert!(writer.wait_wake_event(500));
    assert_eq!(writer.active_consumers(), 1);

    // Control properties & requested format signaling
    let mut props = ShmControlProps::default();
    props.brightness = 200;
    props.low_light_comp = 0;
    reader.update_control_props(&props);
    assert!(writer.wait_wake_event(500));
    let (p_seq, read_props) = writer.read_control_props();
    assert_eq!(p_seq, 1);
    assert_eq!(read_props.brightness, 200);

    reader.set_requested_format(1920, 1080, CAMBUS_FOURCC_NV12, 30, 1);
    assert!(writer.wait_wake_event(500));
    let (f_seq, rw, rh, rfcc, fps_n, fps_d) = writer.read_requested_format();
    assert_eq!(f_seq, 1);
    assert_eq!((rw, rh, rfcc, fps_n, fps_d), (1920, 1080, CAMBUS_FOURCC_NV12, 30, 1));

    // Publish placeholder + live frames
    let seq1 = writer
        .publish_placeholder(640, 480, "CAMBUS CONNECTING...", 1)
        .unwrap();
    assert_eq!(seq1, 1);
    assert!(reader.wait_frame_event(500));

    let mut last_seen = 0;
    let mut buf = Vec::new();
    let view1 = reader
        .read_latest_frame(&mut last_seen, &mut buf)
        .unwrap()
        .unwrap();
    assert_eq!(view1.meta.width, 640);
    assert_eq!(view1.meta.height, 480);
    assert_eq!(view1.len, nv12_frame_size(640, 480));

    let frame2 = vec![0x7Au8; nv12_frame_size(320, 240)];
    let seq2 = writer
        .publish_frame(320, 240, CAMBUS_FOURCC_NV12, 320, &frame2, 9999, 1)
        .unwrap();
    assert_eq!(seq2, 2);
    let view2 = reader
        .read_latest_frame(&mut last_seen, &mut buf)
        .unwrap()
        .unwrap();
    assert_eq!(view2.meta.client_pts_us, 9999);
    assert_eq!(buf, frame2);

    // Releasing consumer decrements refcount and signals wake event
    assert_eq!(reader.release_consumer(), 0);
    assert!(writer.wait_wake_event(500));
    assert_eq!(writer.active_consumers(), 0);
}

#[test]
fn shm_concurrent_stress_zero_tearing() {
    let names = unique_names();
    let mut writer = ShmWriter::open_or_create(&names, CAMBUS_DEFAULT_MAX_SLOT_BYTES).unwrap();
    let reader = ShmReader::open(&names).unwrap();

    let frame_size = nv12_frame_size(640, 360);
    let handle = thread::spawn(move || {
        let mut last = 0;
        let mut buf = Vec::new();
        let mut reads = 0u32;
        while last < 150 {
            match reader.read_latest_frame(&mut last, &mut buf) {
                Ok(Some(view)) => {
                    // Every byte in the frame was filled with `(frame_idx & 0xFF)`
                    let expected_byte = (view.meta.client_pts_us & 0xFF) as u8;
                    assert!(
                        buf.iter().all(|&b| b == expected_byte),
                        "tearing detected at frame {}",
                        view.meta.client_pts_us
                    );
                    reads += 1;
                }
                Ok(None) => thread::yield_now(),
                Err(cambus_shm::ShmError::TornRead) => thread::yield_now(),
                Err(e) => panic!("unexpected shm read error: {e}"),
            }
        }
        reads
    });

    for i in 1u64..=150 {
        let payload = vec![(i & 0xFF) as u8; frame_size];
        writer
            .publish_frame(640, 360, CAMBUS_FOURCC_NV12, 640, &payload, i, 0)
            .unwrap();
    }

    let reads = handle.join().unwrap();
    assert!(reads > 0);
}

#[test]
fn placeholder_generator_produces_valid_nv12() {
    let frame = generate_nv12_placeholder(1280, 720, "CAMBUS CONNECTING...", 5);
    assert_eq!(frame.len(), nv12_frame_size(1280, 720));
    // Verify text pixels are brighter than background
    let max_luma = *frame[..1280 * 720].iter().max().unwrap();
    let min_luma = *frame[..1280 * 720].iter().min().unwrap();
    assert!(max_luma >= 200);
    assert!(min_luma <= 30);
}

#[test]
fn consumer_crash_liveness_heals_stale_refcount() {
    let names = unique_names();
    let writer = ShmWriter::open_or_create(&names, 1024 * 1024).unwrap();
    let mut reader = ShmReader::open(&names).unwrap();

    assert_eq!(reader.acquire_consumer(), 1);
    reader.touch_consumer_poll_at(10_000);
    assert_eq!(writer.effective_active_consumers_at(11_500, 2_000), 1);

    // Simulate consumer process crashing without calling release_consumer():
    std::mem::forget(reader);

    // Once stale window passes, effective_active_consumers returns 0 and resets refcount.
    assert_eq!(writer.effective_active_consumers_at(12_001, 2_000), 0);
    assert_eq!(writer.active_consumers(), 0);
}

#[test]
fn shm_integer_overflow_and_corrupt_meta_rejected() {
    assert_eq!(checked_nv12_frame_size(u32::MAX, u32::MAX), None);
    assert_eq!(checked_nv12_frame_size(1281, 720), None);
    assert_eq!(checked_nv12_frame_size(8192, 4320), None);
    assert_eq!(checked_nv12_frame_size(8, 8), None);
    assert_eq!(checked_shm_total_size(0), None);
    assert_eq!(checked_shm_total_size(u32::MAX), None);

    let names = unique_names();
    let mut writer = ShmWriter::open_or_create(&names, 1024 * 1024).unwrap();
    assert!(matches!(
        writer.publish_placeholder(u32::MAX, u32::MAX, "BAD", 0),
        Err(ShmError::InvalidDimensions { .. })
    ));

    // Publish valid frame, then corrupt slot metadata in-place as a hostile/faulty writer would.
    writer
        .publish_placeholder(320, 240, "OK", 1)
        .unwrap();
    let reader = ShmReader::open(&names).unwrap();
    unsafe {
        let hdr_mut = writer.header_mut_ptr();
        let slot = ((*hdr_mut).latest_slot.load(std::sync::atomic::Ordering::Acquire) as usize) % 3;
        (*hdr_mut).meta[slot].payload_bytes = u32::MAX;
    }

    let mut last = 0;
    let mut buf = Vec::new();
    let res = reader.read_latest_frame(&mut last, &mut buf);
    assert!(matches!(res, Err(ShmError::CorruptSlotMeta { .. })));
    assert!(buf.is_empty());
}

#[test]
fn shm_dacl_and_anti_squat_owner_validation() {
    use cambus_shm::security::{current_process_user_sid, is_sid_trusted};
    use windows::Win32::Security::{CreateWellKnownSid, WinWorldSid, PSID};

    let names = unique_names();
    let writer = ShmWriter::create_named(&names, 1024 * 1024).unwrap();
    let sddl = writer.mapping_sddl().unwrap();
    // Protected DACL must restrict to SY, BA, and current user (never Everyone/WD).
    assert!(sddl.contains("D:P("), "expected protected DACL, got: {sddl}");
    assert!(sddl.contains(";;;SY)"), "expected SYSTEM ACE, got: {sddl}");
    assert!(sddl.contains(";;;BA)"), "expected Admins ACE, got: {sddl}");
    assert!(!sddl.contains(";;;WD)"), "Everyone/WD must not be granted access: {sddl}");

    // Opening existing mapping owned by current user succeeds (ERROR_ALREADY_EXISTS owner check).
    let writer2 = ShmWriter::open_or_create(&names, 1024 * 1024).unwrap();
    assert_eq!(writer2.header().magic, CAMBUS_SHM_MAGIC);

    // Current user SID is trusted; foreign/Everyone SID is rejected as untrusted.
    let mut cur_sid = current_process_user_sid().unwrap();
    assert!(is_sid_trusted(PSID(cur_sid.as_mut_ptr() as *mut _)).unwrap());

    let mut world_sid = vec![0u8; 68];
    let mut world_len = world_sid.len() as u32;
    unsafe {
        CreateWellKnownSid(
            WinWorldSid,
            None,
            PSID(world_sid.as_mut_ptr() as *mut _),
            &mut world_len,
        )
        .unwrap();
    }
    assert!(!is_sid_trusted(PSID(world_sid.as_mut_ptr() as *mut _)).unwrap());
}
