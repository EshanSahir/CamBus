use std::time::{Instant, SystemTime, UNIX_EPOCH};

use cambus_media::{H264DecoderConfig, MfRuntimeGuard};
use cambus_net::dpapi::{DpapiStore, TrustedPeer};
use cambus_proto::{
    CameraPropId, CodecFormat, Direction, MediaCipher, RtmHeader, SessionMediaKeys, RTM_VERSION,
};
use cambus_server::config::{ServerAction, ServerConfig};
use cambus_server::dshow::{detect_dshow_status, find_dshow_dll_from};
use cambus_server::runtime::{
    unpair_all_peers, AuditLogger, ConsentStore, RuntimeError, SingleInstanceGuard,
    SERVER_SINGLE_INSTANCE_MUTEX,
};
use cambus_server::{apply_prop_to_shm, diff_control_props, ServerMediaReceiver};
use cambus_shm::{
    ShmControlProps, ShmMappingNames, ShmReader, ShmWriter, CAMBUS_DEFAULT_MAX_SLOT_BYTES,
};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("cambus_srv_test_{tag}_{}_{}", std::process::id(), nanos))
}

#[test]
fn server_cli_parses_flags_and_defaults_safe() {
    let default_cfg = ServerConfig::default();
    assert!(!default_cfg.auto_accept_pairing);
    assert!(!default_cfg.accept_terms);

    let cfg = ServerConfig::from_args([
        "cambus-server".to_string(),
        "--no-tray".to_string(),
        "--accept-terms".to_string(),
        "--auto-accept-pairing".to_string(),
        "--enable-wfd".to_string(),
        "--check-dshow".to_string(),
    ])
    .expect("valid args");

    assert_eq!(cfg.action, ServerAction::CheckDshow);
    assert!(cfg.no_tray);
    assert!(cfg.accept_terms);
    assert!(cfg.auto_accept_pairing);
    assert!(cfg.enable_wfd);
}

#[test]
fn detect_dshow_finds_built_dlls() {
    let status = detect_dshow_status();
    assert!(
        status.x64_dll.is_some(),
        "expected cambus_dshow_x64.dll to be detected in native/cambus_dshow/build"
    );
    assert!(
        status.x86_dll.is_some(),
        "expected cambus_dshow_x86.dll to be detected in native/cambus_dshow/build"
    );
}

#[test]
fn installed_path_dll_discovery_prefers_exe_dir_with_spaces() {
    let dir = temp_dir("Test Install Dir");
    std::fs::create_dir_all(&dir).unwrap();
    let x64 = dir.join("cambus_dshow_x64.dll");
    let x86 = dir.join("cambus_dshow_x86.dll");
    std::fs::write(&x64, b"stub64").unwrap();
    std::fs::write(&x86, b"stub86").unwrap();

    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let found_x64 = find_dshow_dll_from("cambus_dshow_x64.dll", Some(&dir), None, Some(&manifest))
        .expect("found x64");
    let found_x86 = find_dshow_dll_from("cambus_dshow_x86.dll", Some(&dir), None, Some(&manifest))
        .expect("found x86");

    assert_eq!(found_x64, x64);
    assert_eq!(found_x86, x86);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn control_prop_diff_and_apply_roundtrip() {
    let prev = ShmControlProps::default();
    let mut next = prev;
    apply_prop_to_shm(&mut next, CameraPropId::Brightness, 200, false);
    apply_prop_to_shm(&mut next, CameraPropId::Zoom, 150, false);

    let diffs = diff_control_props(&prev, &next);
    assert_eq!(
        diffs,
        vec![
            (CameraPropId::Brightness, 200, false),
            (CameraPropId::Zoom, 150, false),
        ]
    );
}

#[test]
fn server_single_instance_consent_and_unpair_all() {
    assert_eq!(
        SERVER_SINGLE_INSTANCE_MUTEX,
        "Local\\CamBusServerSingleInstance"
    );
    let unique = format!(
        "Local\\CamBusServerTest_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let g1 = SingleInstanceGuard::acquire(&unique).expect("first acquire");
    assert!(matches!(
        SingleInstanceGuard::acquire(&unique),
        Err(RuntimeError::AlreadyRunning(_))
    ));
    drop(g1);
    let _g2 = SingleInstanceGuard::acquire(&unique).expect("re-acquire");

    let dir = temp_dir("consent_unpair");
    let consent = ConsentStore::new(&dir);
    assert!(matches!(
        consent.ensure_consent(false, false),
        Err(RuntimeError::ConsentRequired)
    ));
    consent.ensure_consent(true, false).expect("accept");

    let dpapi = DpapiStore::new(&dir);
    dpapi
        .pin_peer(TrustedPeer::new([9u8; 16], "CliA", [8u8; 32], [7u8; 32]))
        .unwrap();
    let audit = AuditLogger::new(dir.join("logs"));
    assert_eq!(unpair_all_peers(&dpapi, &audit).unwrap(), 1);
    assert!(dpapi.load_trust_store().unwrap().peers.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupted_annex_b_requests_pli_and_stale_consumer_heals() {
    let _mf = MfRuntimeGuard::new().unwrap();
    let keys = SessionMediaKeys::derive_from_secret(&[0x55u8; 32], 0);
    let cipher = MediaCipher::from_session_keys(&keys, Direction::ClientToServer);
    let mut receiver =
        ServerMediaReceiver::new(&keys, None, H264DecoderConfig { force_software: true, ..Default::default() })
            .unwrap();

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let names = ShmMappingNames {
        ring_name: format!("Local\\CamBusRing_SrvHard_{}_{}", std::process::id(), nanos),
        wake_event_name: format!("Local\\CamBusWake_SrvHard_{}_{}", std::process::id(), nanos),
        frame_event_name: format!("Local\\CamBusFrm_SrvHard_{}_{}", std::process::id(), nanos),
    };
    let mut writer = ShmWriter::open_or_create(&names, CAMBUS_DEFAULT_MAX_SLOT_BYTES).unwrap();
    let mut reader = ShmReader::open(&names).unwrap();

    // Consumer acquires then stalls beyond 3000ms -> effective_active_consumers_at heals to 0.
    reader.acquire_consumer();
    assert_eq!(writer.active_consumers(), 1);
    let poll_ts = writer.header().last_consumer_poll_ms.load(std::sync::atomic::Ordering::Acquire);
    assert_eq!(writer.effective_active_consumers_at(poll_ts + 3500, 3000), 0);
    assert_eq!(writer.active_consumers(), 0);

    // Corrupted Annex-B frame (no 00 00 00 01 start code) must NOT crash and should request PLI.
    let garbage = vec![0xDEu8, 0xAD, 0xBE, 0xEF, 0x11, 0x22, 0x33, 0x44];
    let hdr = RtmHeader {
        version: RTM_VERSION,
        flags: 0,
        codec: CodecFormat::H264AnnexB,
        frame_id: 42,
        slice_idx: 0,
        data_count: 1,
        fec_count: 0,
        width: 1280,
        height: 720,
        reserved: garbage.len() as u16,
        pts_us: 1000,
    };
    let pkt = cipher.encrypt_packet(&hdr, &garbage).unwrap();
    let out = receiver
        .process_datagram(&pkt, &mut writer, None, Instant::now())
        .expect("corrupted frame handled cleanly");
    assert_eq!(out.decoded_frames, 0);
    assert_eq!(out.pli_frame_id, Some(42));
}

#[test]
fn server_media_receiver_rotates_keys_seamlessly() {
    let _mf = MfRuntimeGuard::new().unwrap();
    let keys0 = SessionMediaKeys::derive_from_secret(&[0x77u8; 32], 0);
    let keys1 = keys0.rotate();
    let cipher0 = MediaCipher::from_session_keys(&keys0, Direction::ClientToServer);
    let cipher1 = MediaCipher::from_session_keys(&keys1, Direction::ClientToServer);

    let mut receiver = ServerMediaReceiver::new(
        &keys0,
        None,
        H264DecoderConfig {
            force_software: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(receiver.key_epoch(), 0);

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let names = ShmMappingNames {
        ring_name: format!("Local\\CamBusRing_KeyRot_{}_{}", std::process::id(), nanos),
        wake_event_name: format!("Local\\CamBusWake_KeyRot_{}_{}", std::process::id(), nanos),
        frame_event_name: format!("Local\\CamBusFrm_KeyRot_{}_{}", std::process::id(), nanos),
    };
    let mut writer = ShmWriter::open_or_create(&names, CAMBUS_DEFAULT_MAX_SLOT_BYTES).unwrap();

    // Packet under epoch 0
    let hdr0 = RtmHeader {
        version: RTM_VERSION,
        flags: 0,
        codec: CodecFormat::H264AnnexB,
        frame_id: 5,
        slice_idx: 0,
        data_count: 2,
        fec_count: 0,
        width: 1280,
        height: 720,
        reserved: 4,
        pts_us: 1000,
    };
    let pkt0 = cipher0.encrypt_packet(&hdr0, &[1, 2, 3, 4]).unwrap();
    receiver
        .process_datagram(&pkt0, &mut writer, None, Instant::now())
        .unwrap();
    assert_eq!(receiver.metrics().dropped_auth, 0);

    // Client rotates to epoch 1 with frame_id=1 -> Server promotes next_cipher seamlessly.
    let hdr1 = RtmHeader {
        frame_id: 1,
        ..hdr0
    };
    let pkt1 = cipher1.encrypt_packet(&hdr1, &[5, 6, 7, 8]).unwrap();
    receiver
        .process_datagram(&pkt1, &mut writer, None, Instant::now())
        .unwrap();
    assert_eq!(receiver.key_epoch(), 1);
    assert_eq!(receiver.metrics().dropped_auth, 0);

    // Old epoch 0 packet is now rejected as unauthenticated.
    let hdr0_late = RtmHeader {
        frame_id: 6,
        ..hdr0
    };
    let pkt0_late = cipher0.encrypt_packet(&hdr0_late, &[9, 9, 9, 9]).unwrap();
    receiver
        .process_datagram(&pkt0_late, &mut writer, None, Instant::now())
        .unwrap();
    assert_eq!(receiver.metrics().dropped_auth, 1);
}
