use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use cambus_media::{D3d11Context, H264DecoderConfig, MfRuntimeGuard};
use cambus_proto::{
    CodecFormat, Direction, MediaCipher, RtmHeader, SessionMediaKeys, RTM_VERSION,
};
use cambus_server::ServerMediaReceiver;
use cambus_shm::{ShmReader, ShmWriter, CAMBUS_DEFAULT_MAX_SLOT_BYTES};
use e2e_loopback::{
    derive_loopback_noise_keys, run_loopback_benchmark, unique_shm_names, LoopbackOptions,
};

#[test]
fn e2e_720p_clean_loopback_pipeline() {
    let opts = LoopbackOptions {
        width: 1280,
        height: 720,
        fps: 30,
        frames: 60,
        random_loss_pct: 0.0,
        burst_drop_len: 0,
        ..Default::default()
    };

    let report = run_loopback_benchmark(&opts).expect("720p clean loopback");
    assert!(
        report.frames_decoded_shm >= 50,
        "expected >= 50 decoded SHM frames, got {}",
        report.frames_decoded_shm
    );
    assert!(
        report.max_in_flight_frames <= 2,
        "max_in_flight_frames {} exceeded 2",
        report.max_in_flight_frames
    );
    assert!(
        report.mean_mae < 18.0,
        "decoded NV12 MAE {} too high (possible RowPitch/stride shear)",
        report.mean_mae
    );
    assert!(
        report.p95_ms < 250.0,
        "debug-mode parallel test p95 latency unexpectedly high: {:.2} ms",
        report.p95_ms
    );
}

#[test]
fn e2e_720p_5pct_loss_and_3pkt_burst_fec_recovery() {
    let opts = LoopbackOptions {
        width: 1280,
        height: 720,
        fps: 30,
        frames: 90,
        random_loss_pct: 5.0,
        burst_drop_len: 3,
        burst_every_n_frames: 20,
        ..Default::default()
    };

    let report = run_loopback_benchmark(&opts).expect("720p lossy loopback");
    assert!(report.packets_dropped_simulated > 0, "expected simulated drops");
    assert!(
        report.fec_recovered_frames > 0,
        "expected FEC to recover dropped packets/bursts"
    );
    assert!(
        report.frames_decoded_shm >= 60,
        "expected >= 60 decoded frames under 5% loss, got {}",
        report.frames_decoded_shm
    );
    assert!(
        report.max_in_flight_frames <= 2,
        "max_in_flight_frames {} exceeded 2",
        report.max_in_flight_frames
    );
    assert!(
        report.mean_mae < 20.0,
        "decoded NV12 MAE {} too high under loss",
        report.mean_mae
    );
}

#[test]
fn e2e_1080p_5pct_loss_loopback() {
    let opts = LoopbackOptions {
        width: 1920,
        height: 1080,
        fps: 30,
        frames: 45,
        bitrate_bps: 6_000_000,
        random_loss_pct: 5.0,
        burst_drop_len: 3,
        burst_every_n_frames: 15,
        ..Default::default()
    };

    let report = run_loopback_benchmark(&opts).expect("1080p lossy loopback");
    assert!(
        report.frames_decoded_shm >= 30,
        "expected >= 30 decoded 1080p frames, got {}",
        report.frames_decoded_shm
    );
    assert!(
        report.max_in_flight_frames <= 2,
        "max_in_flight_frames {} exceeded 2",
        report.max_in_flight_frames
    );
}

#[test]
fn e2e_forged_replayed_udp_rejected_and_shm_wake_signaled() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let keys: SessionMediaKeys = rt.block_on(derive_loopback_noise_keys()).unwrap();

    let _mf = MfRuntimeGuard::new().unwrap();
    let d3d = D3d11Context::new_default().ok();
    let mut receiver =
        ServerMediaReceiver::new(&keys, d3d, H264DecoderConfig::default()).unwrap();

    let shm_names = unique_shm_names("sec");
    let mut writer =
        ShmWriter::open_or_create(&shm_names, CAMBUS_DEFAULT_MAX_SLOT_BYTES).unwrap();
    let mut reader = ShmReader::open(&shm_names).unwrap();

    // Verify demand wake signaling between ShmReader and ShmWriter.
    assert_eq!(writer.active_consumers(), 0);
    reader.acquire_consumer();
    assert_eq!(writer.active_consumers(), 1);
    assert!(writer.wait_wake_event(500));

    // Verify tampered AAD header and duplicate/replayed packets are rejected.
    let cipher = MediaCipher::from_session_keys(&keys, Direction::ClientToServer);
    let hdr = RtmHeader {
        version: RTM_VERSION,
        flags: 0,
        codec: CodecFormat::H264AnnexB,
        frame_id: 1,
        slice_idx: 0,
        data_count: 2, // incomplete so it stays pending
        fec_count: 0,
        width: 1280,
        height: 720,
        reserved: 8,
        pts_us: 1000,
    };
    let valid_pkt = cipher.encrypt_packet(&hdr, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();

    let sock_rx = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let sock_tx = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let dst = sock_rx.local_addr().unwrap();
    sock_rx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

    // 1) Tampered AAD header byte
    let mut forged = valid_pkt.clone();
    forged[5] ^= 0xFF;
    sock_tx.send_to(&forged, dst).unwrap();

    // 2) Valid packet followed by exact replay
    sock_tx.send_to(&valid_pkt, dst).unwrap();
    sock_tx.send_to(&valid_pkt, dst).unwrap();

    let mut buf = [0u8; 2048];
    for _ in 0..3 {
        let (n, _) = sock_rx.recv_from(&mut buf).unwrap();
        let _ = receiver
            .process_datagram(&buf[..n], &mut writer, None, Instant::now())
            .unwrap();
    }

    assert_eq!(receiver.metrics().dropped_auth, 1);
    assert_eq!(receiver.metrics().dropped_replay, 1);

    reader.release_consumer();
    assert_eq!(writer.active_consumers(), 0);
}
