use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cambus_client::adaptive::AdaptiveController;
use cambus_client::config::{ClientAction, ClientConfig};
use cambus_client::packetize_access_unit;
use cambus_client::runtime::{
    harden_process_dll_search, safe_atomic_write, safe_open_append, unpair_all_peers, AuditLogger,
    ConsentStore, ReconnectBackoff, RotatingLogWriter, RuntimeError, SingleInstanceGuard,
    CLIENT_SINGLE_INSTANCE_MUTEX,
};
use cambus_media::EncodedAccessUnit;
use cambus_net::dpapi::{DpapiStore, TrustedPeer};
use cambus_net::LinkPlane;
use cambus_proto::{
    Direction, FecProfile, FrameReassembler, MediaCipher, ReassembleOutcome, SessionMediaKeys,
    TelemetryStats, MAX_UDP_PACKET_BYTES,
};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("cambus_cli_test_{tag}_{}_{}", std::process::id(), nanos))
}

#[test]
fn cli_config_parses_flags_and_defaults_safe() {
    let default_cfg = ClientConfig::default();
    assert!(!default_cfg.auto_accept_pairing);
    assert!(!default_cfg.accept_terms);

    let cfg = ClientConfig::from_args([
        "cambus-client".to_string(),
        "--server".to_string(),
        "192.168.1.50".to_string(),
        "--synthetic".to_string(),
        "--no-tray".to_string(),
        "--accept-terms".to_string(),
        "--auto-accept-pairing".to_string(),
        "--pair-pin".to_string(),
        "123456".to_string(),
    ])
    .expect("valid args");

    assert_eq!(cfg.action, ClientAction::Run);
    assert_eq!(cfg.server_addr.unwrap().to_string(), "192.168.1.50:47771");
    assert!(cfg.synthetic);
    assert!(cfg.no_tray);
    assert!(cfg.accept_terms);
    assert!(cfg.auto_accept_pairing);
    assert_eq!(cfg.expected_sas_pin.as_deref(), Some("123456"));
}

#[test]
fn adaptive_controller_aimd_and_fec_scaling() {
    let mut ctrl = AdaptiveController::new(LinkPlane::LanWifi);
    let initial = ctrl.bitrate_bps();
    let t0 = Instant::now();

    let lossy = TelemetryStats {
        pkt_loss_pct: 5.0,
        rtt_ms: 12.0,
        jitter_ms: 3.0,
        fec_recovered_pct: 4.0,
        rx_fps: 30.0,
        bitrate_kbps: initial / 1000,
    };
    let reduced = ctrl.on_telemetry(&lossy, t0).expect("bitrate decreased");
    assert!(reduced < initial);
    assert_eq!(ctrl.fec_profile(), FecProfile::LossyWifi);

    let clean = TelemetryStats {
        pkt_loss_pct: 0.0,
        rtt_ms: 10.0,
        jitter_ms: 1.0,
        fec_recovered_pct: 0.0,
        rx_fps: 30.0,
        bitrate_kbps: reduced / 1000,
    };
    assert_eq!(ctrl.on_telemetry(&clean, t0 + Duration::from_secs(1)), None);
    let increased = ctrl
        .on_telemetry(&clean, t0 + Duration::from_secs(3))
        .expect("bitrate increased after 2s clean");
    assert_eq!(increased, reduced + 500_000);
}

#[test]
fn packetize_encrypt_and_reassemble_with_loss() {
    let keys = SessionMediaKeys::derive_from_secret(&[0x42u8; 32], 0);
    let tx_cipher = MediaCipher::from_session_keys(&keys, Direction::ClientToServer);
    let rx_cipher = MediaCipher::from_session_keys(&keys, Direction::ClientToServer);

    let payload = vec![0xABu8; 5600];
    let au = EncodedAccessUnit {
        data: payload.clone(),
        width: 1280,
        height: 720,
        pts_us: 33_333,
        is_keyframe: true,
        config_changed: false,
    };

    let packets = packetize_access_unit(7, &au, FecProfile::LossyWifi, &tx_cipher)
        .expect("packetize");
    assert!(packets.len() >= 8);
    assert!(packets.iter().all(|p| p.len() <= MAX_UDP_PACKET_BYTES));

    let mut reassembler = FrameReassembler::default();
    let now = Instant::now();
    let mut assembled = None;
    for (i, pkt) in packets.into_iter().enumerate() {
        if i == 1 || i == 2 {
            continue;
        }
        let (hdr, pt) = rx_cipher.decrypt_packet(&pkt).expect("decrypt");
        if let ReassembleOutcome::FrameReady { frame, .. } =
            reassembler.push_shard(&hdr, pt, now).expect("push")
        {
            assembled = Some(frame);
            break;
        }
    }

    let frame = assembled.expect("FEC should reconstruct dropped burst");
    assert_eq!(frame.frame_id, 7);
    assert!(frame.is_keyframe);
    assert!(frame.fec_recovered);
    assert_eq!(frame.data, payload);
}

#[test]
fn single_instance_mutex_blocks_duplicate_and_releases_on_drop() {
    assert_eq!(
        CLIENT_SINGLE_INSTANCE_MUTEX,
        "Local\\CamBusClientSingleInstance"
    );
    let unique = format!(
        "Local\\CamBusClientTest_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let g1 = SingleInstanceGuard::acquire(&unique).expect("first acquire");
    let dup = SingleInstanceGuard::acquire(&unique);
    assert!(matches!(dup, Err(RuntimeError::AlreadyRunning(_))));
    drop(g1);
    let g2 = SingleInstanceGuard::acquire(&unique).expect("re-acquire after drop");
    drop(g2);
}

#[test]
fn consent_gate_blocks_unconsented_and_persists_on_accept() {
    let dir = temp_dir("consent");
    let store = ConsentStore::new(&dir);
    assert!(!store.is_accepted());

    let blocked = store.ensure_consent(false, false);
    assert!(matches!(blocked, Err(RuntimeError::ConsentRequired)));

    let accepted = store.ensure_consent(true, false).expect("accept via flag");
    assert_eq!(accepted.accepted_via, "cli_flag");
    assert!(store.is_accepted());

    // Subsequent runs without --accept-terms succeed once persisted.
    let reloaded = store
        .ensure_consent(false, false)
        .expect("persisted consent");
    assert_eq!(reloaded, accepted);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unpair_all_audit_and_log_rotation() {
    let dir = temp_dir("audit_rot");
    let dpapi = DpapiStore::new(&dir);
    dpapi
        .pin_peer(TrustedPeer::new([1u8; 16], "SrvA", [2u8; 32], [3u8; 32]))
        .expect("pin peer");
    let audit = AuditLogger::new(dir.join("logs"));
    let count = unpair_all_peers(&dpapi, &audit).expect("unpair all");
    assert_eq!(count, 1);
    assert!(dpapi.load_trust_store().unwrap().peers.is_empty());

    let audit_text = std::fs::read_to_string(audit.path()).expect("audit.log");
    assert!(audit_text.contains("RevokedAll"));

    let mut rot = RotatingLogWriter::new(dir.join("logs"), "client_test", 1024);
    for i in 0..80 {
        rot.write_line(&format!("log line {i} padding-0123456789abcdef0123456789abcdef"));
    }
    assert!(dir.join("logs\\client_test.log").exists());
    assert!(dir.join("logs\\client_test.log.1").exists());
    assert!(dir.join("logs\\client_test.log.2").exists());
    assert!(!dir.join("logs\\client_test.log.3").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconnect_backoff_scales_and_resets() {
    let mut b = ReconnectBackoff::default();
    assert_eq!(b.next_delay(), Duration::from_millis(500));
    assert_eq!(b.next_delay(), Duration::from_secs(1));
    assert_eq!(b.next_delay(), Duration::from_secs(2));
    assert_eq!(b.next_delay(), Duration::from_secs(4));
    assert_eq!(b.next_delay(), Duration::from_secs(5));
    assert_eq!(b.next_delay(), Duration::from_secs(5));
    b.reset();
    assert_eq!(b.next_delay(), Duration::from_millis(500));
}

#[test]
fn symlink_and_reparse_point_rejected_for_local_storage() {
    harden_process_dll_search();
    let dir = temp_dir("reparse");
    let real_target = dir.join("real_target");
    let junction_dir = dir.join("junction_cam");
    std::fs::create_dir_all(&real_target).unwrap();

    // Directory junction (/J) works without admin privilege on Windows and sets FILE_ATTRIBUTE_REPARSE_POINT.
    let status = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&junction_dir)
        .arg(&real_target)
        .status()
        .expect("mklink /J");
    assert!(status.success(), "mklink /J should succeed");

    let consent = ConsentStore::new(&junction_dir);
    let err = consent.accept("cli_flag").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    let log_err = safe_open_append(&dir, &junction_dir.join("audit.log")).unwrap_err();
    assert_eq!(log_err.kind(), std::io::ErrorKind::PermissionDenied);

    let write_err = safe_atomic_write(&dir, &junction_dir.join("x.json"), b"{}").unwrap_err();
    assert_eq!(write_err.kind(), std::io::ErrorKind::PermissionDenied);

    let _ = std::fs::remove_dir(&junction_dir);
    let _ = std::fs::remove_dir_all(&dir);
}
