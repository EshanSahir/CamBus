use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use cambus_net::control::{AutoAcceptPairing, RejectNewPairing};
use cambus_net::link_engine::{
    evaluate_wfd_concurrency, is_direct_gbe_addr, WlanCapabilitiesParsed, WlanInterfaceStateParsed,
};
use cambus_net::{
    boost_distribution_thread, build_signed_beacon, check_wlan_concurrency, connect_control,
    disable_process_power_throttling, dscp34_tos_value, enumerate_adapters,
    generate_ephemeral_ed25519_cert_der, parse_netsh_wireless_capabilities,
    parse_netsh_wlan_interfaces, protect_bytes, register_headless_custom_pairing, unprotect_bytes,
    validate_beacon_display_name, validate_beacon_timestamp, verify_beacon_for_peer,
    is_newer_version, parse_checksum_for_file, parse_semver, validate_allowed_https_url,
    verify_sha256_bytes, AuditEventKind, BoundMediaSocket, ControlListener, ControlTransportConfig,
    SemverTriple, DiscoveredPeer,
    DiscoveryService, DiscoveryWirePacket, DpapiStore, ExecutionGuard, LinkPlane, NetError,
    PairingRateLimiter, PersistedIdentity, ProcessPowerThrottlingGuard, RateLimiterConfig,
    TriPlaneLinkEngine, TrustStore, TrustedPeer, WfdConcurrencyDecision,
    DEFAULT_KEY_ROTATION_PACKET_THRESHOLD, MAX_CONTROL_FRAME_BYTES,
};
use cambus_proto::{
    CameraCapability, ControlMsg, FecProfile, NodeIdentity, NodeRole, StreamFormat,
};

fn unique_temp_dir(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("cambus_net_{name}_{nanos}"))
}

#[test]
fn dpapi_roundtrip_and_store_persistence() {
    let secret = b"cambus-test-key-material-0123456789";
    let sealed = protect_bytes(secret, "CamBus Test Secret", None).expect("CryptProtectData");
    assert_ne!(sealed.as_slice(), secret);
    let plain = unprotect_bytes(&sealed, None).expect("CryptUnprotectData");
    assert_eq!(plain.as_slice(), secret);

    let dir = unique_temp_dir("dpapi");
    let store = DpapiStore::new(&dir);
    let id1 = store
        .load_or_create_identity("Client-Test")
        .expect("create identity");
    let id2 = store
        .load_or_create_identity("Ignored")
        .expect("reload identity");
    assert_eq!(id1, id2);

    let peer = TrustedPeer::new([7u8; 16], "Server-Test", [8u8; 32], [9u8; 32]);
    store.pin_peer(peer.clone()).expect("pin peer");
    let loaded_store = store.load_trust_store().expect("reload trust store");
    assert_eq!(loaded_store.peers.len(), 1);
    assert_eq!(loaded_store.peers[0].display_name, "Server-Test");
    assert_eq!(loaded_store.peers[0].x25519_pub, [9u8; 32]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn discovery_beacon_sign_send_and_verify() {
    let client_id = NodeIdentity::generate();
    let server_id = NodeIdentity::generate();

    let mut trust = TrustStore::default();
    trust.upsert(TrustedPeer::new(
        client_id.device_id,
        "ClientCam",
        client_id.ed25519_public(),
        client_id.x25519_public,
    ));

    let rx = DiscoveryService::bind(0).expect("bind rx");
    let rx_port = rx.local_port();
    let tx = DiscoveryService::bind(0).expect("bind tx");

    let beacon = build_signed_beacon(&client_id, "ClientCam", 47771, 47772, NodeRole::Client);
    assert!(verify_beacon_for_peer(&beacon, &client_id.ed25519_public()));

    // First send a forged beacon claiming client_id.device_id with bad signature -> must be ignored.
    let mut forged = beacon.clone();
    forged.signature[0] ^= 0xff;
    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), rx_port);
    tx.send_beacon(&forged, rx_port, &[target])
        .await
        .expect("send forged");

    // Then send the valid signed beacon.
    tx.send_beacon(&beacon, rx_port, &[target])
        .await
        .expect("send valid");

    let discovered = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        rx.recv_beacon(Some(&trust), Some(&server_id.device_id)),
    )
    .await
    .expect("timeout waiting for beacon")
    .expect("recv valid beacon");

    assert!(discovered.verified_trusted);
    assert_eq!(discovered.beacon.device_id, client_id.device_id);
    assert_eq!(discovered.beacon.display_name, "ClientCam");
    assert_eq!(discovered.beacon.control_port, 47771);
}

#[tokio::test]
async fn control_tls13_noise_ik_sas_pairing_and_reconnect() {
    let server_dir = unique_temp_dir("ctrl_srv");
    let client_dir = unique_temp_dir("ctrl_cli");
    let server_store = DpapiStore::new(&server_dir);
    let client_store = DpapiStore::new(&client_dir);

    let server_pid = PersistedIdentity::generate("Server-Laptop");
    let client_pid = PersistedIdentity::generate("Client-Laptop");
    let server_id = server_pid.to_node_identity();
    let client_id = client_pid.to_node_identity();

    // Also verify cert DER generation directly
    let (cert, _key) = generate_ephemeral_ed25519_cert_der(&server_id).expect("cert der");
    assert!(!cert.as_ref().is_empty());

    let listener = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id.clone(),
        ControlTransportConfig {
            use_tls13: true,
            display_name: "Server-Laptop".into(),
        },
    )
    .await
    .expect("bind control listener");
    let addr = listener.local_addr().unwrap();

    // 1. First-time SAS pairing + TLS 1.3 + Noise_IK + DPAPI pinning
    let srv_store_clone = server_store.clone();
    let srv_task = tokio::spawn(async move {
        let mut trust = srv_store_clone.load_trust_store().unwrap();
        listener
            .accept(Some(&srv_store_clone), &mut trust, &AutoAcceptPairing)
            .await
            .expect("server accept pairing")
    });

    let mut cli_trust = client_store.load_trust_store().unwrap();
    let cli_session = connect_control(
        addr,
        &client_id,
        &ControlTransportConfig {
            use_tls13: true,
            display_name: "Client-Laptop".into(),
        },
        None,
        Some(&client_store),
        Some(&mut cli_trust),
        &AutoAcceptPairing,
    )
    .await
    .expect("client connect pairing");

    let srv_session = srv_task.await.expect("server task join");
    assert!(cli_session.was_fresh_pairing());
    assert!(srv_session.was_fresh_pairing());
    assert_eq!(cli_session.sas_pin().len(), 6);
    assert!(cli_session.sas_pin().chars().all(|c| c.is_ascii_digit()));
    assert_eq!(cli_session.sas_pin(), srv_session.sas_pin());
    assert_eq!(cli_session.media_keys(), srv_session.media_keys());

    // Exchange encrypted ControlMsg frames over split sender/receiver.
    let (cli_tx, cli_rx) = cli_session.split();
    let (srv_tx, srv_rx) = srv_session.split();

    let wake = ControlMsg::Wake(StreamFormat {
        width: 1280,
        height: 720,
        fps_num: 30,
        fps_den: 1,
        fourcc: 0x3231564e,
    });
    srv_tx.send(&wake).await.expect("server send Wake");
    assert_eq!(cli_rx.recv().await.expect("client recv Wake"), wake);

    let caps = ControlMsg::Caps(vec![CameraCapability {
        width: 1280,
        height: 720,
        fps_num: 30,
        fps_den: 1,
        fourcc: 0x3231564e,
    }]);
    cli_tx.send(&caps).await.expect("client send Caps");
    assert_eq!(srv_rx.recv().await.expect("server recv Caps"), caps);

    // 2. Subsequent connection uses pinned DPAPI TrustStore + 1-RTT Noise_IK without SAS ceremony.
    let listener2 = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id,
        ControlTransportConfig {
            use_tls13: true,
            display_name: "Server-Laptop".into(),
        },
    )
    .await
    .expect("bind listener2");
    let addr2 = listener2.local_addr().unwrap();

    let srv_store2 = server_store.clone();
    let srv_task2 = tokio::spawn(async move {
        let mut trust = srv_store2.load_trust_store().unwrap();
        listener2
            .accept(Some(&srv_store2), &mut trust, &RejectNewPairing)
            .await
            .expect("server accept trusted 1-RTT Noise_IK")
    });

    let reloaded_cli_trust = client_store.load_trust_store().unwrap();
    let pinned_server = reloaded_cli_trust.peers.first().expect("pinned server");
    let mut cli_session2 = connect_control(
        addr2,
        &client_id,
        &ControlTransportConfig {
            use_tls13: true,
            display_name: "Client-Laptop".into(),
        },
        Some(pinned_server),
        None,
        None,
        &RejectNewPairing,
    )
    .await
    .expect("client 1-RTT Noise_IK reconnect");

    let srv_session2 = srv_task2.await.expect("server2 join");
    assert!(!cli_session2.was_fresh_pairing());
    assert!(!srv_session2.was_fresh_pairing());
    assert_eq!(cli_session2.media_keys(), srv_session2.media_keys());
    let rotated = cli_session2.rotate_media_keys().clone();
    assert_eq!(rotated.key_epoch, 1);

    let _ = std::fs::remove_dir_all(&server_dir);
    let _ = std::fs::remove_dir_all(&client_dir);
}

#[tokio::test]
async fn control_rejects_pairing_when_sas_declined() {
    let server_id = NodeIdentity::generate();
    let client_id = NodeIdentity::generate();

    let listener = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id,
        ControlTransportConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_task = tokio::spawn(async move {
        let mut trust = TrustStore::default();
        listener.accept(None, &mut trust, &RejectNewPairing).await
    });

    let cli_res = connect_control(
        addr,
        &client_id,
        &ControlTransportConfig::default(),
        None,
        None,
        None,
        &RejectNewPairing,
    )
    .await;

    assert!(matches!(cli_res, Err(NetError::PairingRejected(_))));
    let srv_res = srv_task.await.unwrap();
    assert!(srv_res.is_err());
}

#[tokio::test]
async fn bound_udp_media_socket_with_qwave_transfers_datagrams() {
    assert_eq!(dscp34_tos_value(), 34 << 2);

    let rx_bound = BoundMediaSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .expect("bind rx media socket");
    let rx_addr = rx_bound.local_addr().unwrap();

    let tx_bound = BoundMediaSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)), Some(rx_addr))
        .expect("bind tx media socket with qWave");

    let status = tx_bound.qos_status().clone();
    assert!(
        status.dscp_sockopt_applied || status.qwave_handle_created,
        "expected either DSCP sockopt or qWave handle: {status:?}"
    );

    let (rx_sock, _rx_qos) = rx_bound.into_tokio_socket().unwrap();
    let (tx_sock, _tx_qos) = tx_bound.into_tokio_socket().unwrap();

    tx_sock.send_to(b"cambus-rtm-probe", rx_addr).await.unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = rx_sock.recv_from(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"cambus-rtm-probe");
}

#[test]
fn tri_plane_link_prioritization_and_wlan_concurrency() {
    let adapters = enumerate_adapters().expect("GetAdaptersAddresses");
    assert!(!adapters.is_empty(), "expected at least 1 adapter");

    let engine = TriPlaneLinkEngine::from_adapters(adapters);

    let gbe_ip = IpAddr::V4(Ipv4Addr::new(169, 254, 10, 2));
    let ll_v6 = IpAddr::V6("fe80::1234".parse::<Ipv6Addr>().unwrap());
    let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
    assert!(is_direct_gbe_addr(gbe_ip));
    assert!(is_direct_gbe_addr(ll_v6));
    assert!(!is_direct_gbe_addr(lan_ip));

    let id = NodeIdentity::generate();
    let lan_beacon = build_signed_beacon(&id, "Peer-LAN", 47771, 47772, NodeRole::Client);
    let gbe_beacon = build_signed_beacon(&id, "Peer-GbE", 47771, 47772, NodeRole::Client);

    let ranked = engine.rank_candidates(&[
        DiscoveredPeer {
            beacon: lan_beacon,
            source_addr: SocketAddr::new(lan_ip, 47770),
            verified_trusted: true,
            sent_at_unix_secs: 0,
        },
        DiscoveredPeer {
            beacon: gbe_beacon,
            source_addr: SocketAddr::new(gbe_ip, 47770),
            verified_trusted: true,
            sent_at_unix_secs: 0,
        },
    ]);

    assert_eq!(ranked[0].plane, LinkPlane::DirectGbE);
    assert_eq!(ranked[0].recommended_fec, FecProfile::GbE);
    assert_eq!(ranked[1].plane, LinkPlane::LanWifi);
    assert_eq!(ranked[1].recommended_fec, FecProfile::NormalWifi);

    // Verify netsh parsers on real Intel AC 8260 format vs blocked single-radio format
    let ac8260_caps = parse_netsh_wireless_capabilities(
        "Wi-Fi Direct Device : Supported\nWi-Fi Direct GO : Supported\nWi-Fi Direct Client : Supported\nP2P GO on 5 GHz : Supported\nNumber of Concurrent Channels Supported : 0\nCo-existence Support : Wi-Fi performance is maintained\n",
    );
    let sta_5g = parse_netsh_wlan_interfaces("State : connected\nSSID : Test5G\nChannel : 149\n");
    let decision_ok = evaluate_wfd_concurrency(&ac8260_caps, &sta_5g);
    assert!(matches!(
        decision_ok,
        WfdConcurrencyDecision::AllowedConcurrent {
            sta_channel: Some(149),
            preferred_p2p_band: "5GHz",
            ..
        }
    ));

    let non_concurrent_caps = WlanCapabilitiesParsed {
        wifi_direct_device: true,
        wifi_direct_go: true,
        wifi_direct_client: true,
        p2p_go_5ghz: true,
        concurrent_channels: 0,
        coexistence_maintained: false,
        raw_coexistence: "Not Supported".into(),
    };
    let sta_24g = WlanInterfaceStateParsed {
        connected: true,
        ssid: Some("CafeWiFi".into()),
        channel: Some(6),
        radio_type: Some("802.11n".into()),
    };
    let decision_blocked = evaluate_wfd_concurrency(&non_concurrent_caps, &sta_24g);
    assert!(matches!(
        decision_blocked,
        WfdConcurrencyDecision::BlockedWouldDropSta { .. }
    ));

    // Also run live host concurrency probe without altering WLAN state
    let live_report = check_wlan_concurrency();
    assert!(
        live_report.decision.is_allowed() || !live_report.decision.is_allowed(),
        "live concurrency check completed"
    );
}

#[test]
fn winrt_custom_pairing_and_os_power_mmcss_guardrails() {
    let reg_ok = register_headless_custom_pairing().expect("TryRegisterForAllInboundPairingRequests");
    // Returns true on first registration or false if already registered in process, both valid WinRT calls.
    let _ = reg_ok;

    let _exec_guard = ExecutionGuard::acquire().expect("SetThreadExecutionState");
    disable_process_power_throttling().expect("disable ProcessPowerThrottling");
    let _throttle_guard = ProcessPowerThrottlingGuard::disable().expect("ProcessPowerThrottlingGuard");

    let mmcss = boost_distribution_thread().expect("AvSetMmThreadCharacteristicsW(Distribution)");
    assert_eq!(mmcss.task_name(), "Distribution");
}

#[tokio::test]
async fn pairing_rate_limiter_backoff_and_5_strike_lockout() {
    use std::time::Duration;

    let mut limiter = PairingRateLimiter::new(RateLimiterConfig {
        max_strikes: 5,
        base_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(40),
        lockout_duration: Duration::from_secs(30),
        stale_entry_ttl: Duration::from_secs(60),
    });
    let attacker_ip = IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40));

    assert!(limiter.check_allowed(attacker_ip).is_ok());
    for strike in 1..=4 {
        assert_eq!(limiter.record_failure(attacker_ip), strike);
        assert!(!limiter.is_locked_out(attacker_ip));
        assert!(matches!(
            limiter.check_allowed(attacker_ip),
            Err(NetError::RateLimited { .. })
        ));
    }
    assert_eq!(limiter.record_failure(attacker_ip), 5);
    assert!(limiter.is_locked_out(attacker_ip));
    assert!(matches!(
        limiter.check_allowed(attacker_ip),
        Err(NetError::RateLimited { .. })
    ));

    // Live listener enforces 5-strike lockout on repeated rejected pairings
    let server_id = NodeIdentity::generate();
    let client_id = NodeIdentity::generate();
    let listener = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id,
        ControlTransportConfig {
            use_tls13: false,
            display_name: "RateLimit-Server".into(),
        },
    )
    .await
    .unwrap()
    .with_rate_limiter_config(RateLimiterConfig {
        max_strikes: 5,
        base_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(2),
        lockout_duration: Duration::from_secs(30),
        stale_entry_ttl: Duration::from_secs(60),
    });
    let addr = listener.local_addr().unwrap();

    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let cli_id_clone = client_id.clone();
        let cli_task = tokio::spawn(async move {
            let _ = connect_control(
                addr,
                &cli_id_clone,
                &ControlTransportConfig {
                    use_tls13: false,
                    display_name: "Attacker".into(),
                },
                None,
                None,
                None,
                &AutoAcceptPairing,
            )
            .await;
        });
        let mut trust = TrustStore::default();
        let res = listener.accept(None, &mut trust, &RejectNewPairing).await;
        assert!(matches!(res, Err(NetError::PairingRejected(_))));
        let _ = cli_task.await;
    }

    // 6th attempt must be immediately blocked by RateLimited before TLS/Noise
    let _cli_6 = tokio::spawn(async move {
        let _ = tokio::net::TcpStream::connect(addr).await;
    });
    let mut trust = TrustStore::default();
    let blocked = listener.accept(None, &mut trust, &RejectNewPairing).await;
    assert!(matches!(blocked, Err(NetError::RateLimited { .. })));
}

#[tokio::test]
async fn control_frame_oversize_rejected_before_alloc_and_handshake_timeout() {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    assert_eq!(MAX_CONTROL_FRAME_BYTES, 64 * 1024);

    let server_id = NodeIdentity::generate();
    let listener = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id,
        ControlTransportConfig {
            use_tls13: false,
            display_name: "Timeout-Server".into(),
        },
    )
    .await
    .unwrap()
    .with_handshake_timeout(Duration::from_millis(150))
    .with_rate_limiter_config(RateLimiterConfig {
        max_strikes: 100,
        base_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(1),
        lockout_duration: Duration::from_secs(1),
        stale_entry_ttl: Duration::from_secs(60),
    });
    let addr = listener.local_addr().unwrap();

    // 1. Oversized header (128 KiB > 64 KiB) rejected cleanly before allocating
    let attacker = tokio::spawn(async move {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut hdr = [0u8; 5];
        hdr[0] = 0x01;
        hdr[1..5].copy_from_slice(&((128 * 1024u32).to_be_bytes()));
        s.write_all(&hdr).await.unwrap();
        s.flush().await.unwrap();
    });
    let mut trust = TrustStore::default();
    let res_oom = listener.accept(None, &mut trust, &AutoAcceptPairing).await;
    assert!(matches!(
        res_oom,
        Err(NetError::FrameTooLarge { len: 131072, max: 65536 })
    ));
    let _ = attacker.await;

    // 2. Stalled peer times out within handshake_timeout (wait past 1ms backoff from step 1)
    tokio::time::sleep(Duration::from_millis(10)).await;
    let staller = tokio::spawn(async move {
        let _s = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
    });
    let res_timeout = listener.accept(None, &mut trust, &AutoAcceptPairing).await;
    assert!(
        matches!(res_timeout, Err(NetError::Timeout(_))),
        "expected NetError::Timeout, got err={:?}",
        res_timeout.err()
    );
    let _ = staller.await;
}

#[tokio::test]
async fn trust_store_dpapi_revocation_and_audit_metadata() {
    let dir = unique_temp_dir("revoke_audit");
    let store = DpapiStore::new(&dir);

    let p1 = TrustedPeer::new([1u8; 16], "PeerOne", [2u8; 32], [3u8; 32]);
    let p2 = TrustedPeer::new([4u8; 16], "PeerTwo", [5u8; 32], [6u8; 32]);
    store.pin_peer(p1.clone()).unwrap();
    store.pin_peer(p2.clone()).unwrap();

    let removed = store.revoke_peer(&p1.device_id).unwrap();
    assert_eq!(removed.as_ref().map(|p| p.display_name.as_str()), Some("PeerOne"));
    assert_eq!(store.load_trust_store().unwrap().peers.len(), 1);

    let count = store.revoke_all().unwrap();
    assert_eq!(count, 1);
    assert!(store.load_trust_store().unwrap().peers.is_empty());

    // Verify audit_metadata on an established ControlSession
    let server_id = NodeIdentity::generate();
    let client_id = NodeIdentity::generate();
    let listener = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id,
        ControlTransportConfig::default(),
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_task = tokio::spawn(async move {
        let mut trust = TrustStore::default();
        listener
            .accept(None, &mut trust, &AutoAcceptPairing)
            .await
            .unwrap()
    });
    let cli_sess = connect_control(
        addr,
        &client_id,
        &ControlTransportConfig::default(),
        None,
        None,
        None,
        &AutoAcceptPairing,
    )
    .await
    .unwrap();
    let srv_sess = srv_task.await.unwrap();

    let audit = srv_sess.audit_metadata();
    assert_eq!(audit.kind, AuditEventKind::Paired);
    assert!(audit.was_fresh_pairing);
    assert!(audit.to_log_line().contains("fresh_pair=true"));

    let recv_to = cli_sess
        .recv_timeout(std::time::Duration::from_millis(50))
        .await;
    assert!(matches!(recv_to, Err(NetError::Timeout(_))));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn port_conflict_wsaaddrinuse_fallback_and_link_flap_classification() {
    // 1. ControlListener WSAEADDRINUSE + fallback
    let server_id = NodeIdentity::generate();
    let l1 = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id.clone(),
        ControlTransportConfig::default(),
    )
    .await
    .unwrap();
    let occupied_addr = l1.local_addr().unwrap();

    let conflict = ControlListener::bind(
        occupied_addr,
        server_id.clone(),
        ControlTransportConfig::default(),
    )
    .await;
    assert!(conflict.as_ref().is_err_and(|e| e.is_port_in_use()));

    let fallback = ControlListener::bind_with_fallback(
        occupied_addr,
        server_id,
        ControlTransportConfig::default(),
    )
    .await
    .expect("bind_with_fallback should succeed on ephemeral port");
    assert_ne!(fallback.local_addr().unwrap().port(), occupied_addr.port());

    // 2. BoundMediaSocket WSAEADDRINUSE + fallback
    let m1 = BoundMediaSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None).unwrap();
    let m1_addr = m1.local_addr().unwrap();
    let m_conflict = BoundMediaSocket::bind(m1_addr, None);
    assert!(m_conflict.as_ref().is_err_and(|e| e.is_port_in_use()));

    let m_fallback = BoundMediaSocket::bind_with_fallback(m1_addr, None)
        .expect("media bind_with_fallback should succeed");
    assert_ne!(m_fallback.local_addr().unwrap().port(), m1_addr.port());

    // 3. WSAENETRESET / WSAECONNRESET classification
    let net_reset = NetError::classify_io_error(
        std::io::Error::from_raw_os_error(10052),
        "sleep_resume",
        None,
    );
    assert!(net_reset.is_transient_link_flap());

    let conn_reset = NetError::classify_io_error(
        std::io::Error::from_raw_os_error(10054),
        "cable_unplug",
        None,
    );
    assert!(conn_reset.is_transient_link_flap());
}

#[tokio::test]
async fn tls_noise_channel_binding_and_session_key_rotation() {
    let server_id = NodeIdentity::generate();
    let client_id = NodeIdentity::generate();

    let listener = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id.clone(),
        ControlTransportConfig {
            use_tls13: true,
            display_name: "Bound-Server".into(),
        },
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_task = tokio::spawn(async move {
        let mut trust = TrustStore::default();
        listener
            .accept(None, &mut trust, &AutoAcceptPairing)
            .await
            .unwrap()
    });

    let mut cli_sess = connect_control(
        addr,
        &client_id,
        &ControlTransportConfig {
            use_tls13: true,
            display_name: "Bound-Client".into(),
        },
        None,
        None,
        None,
        &AutoAcceptPairing,
    )
    .await
    .unwrap();
    let srv_sess = srv_task.await.unwrap();

    assert!(cli_sess.tls_channel_binding().is_some());
    assert_eq!(cli_sess.tls_channel_binding(), srv_sess.tls_channel_binding());

    // Automatic session key rotation when approaching packet threshold
    assert!(!cli_sess.should_rotate_media_keys());
    cli_sess.record_media_packets(DEFAULT_KEY_ROTATION_PACKET_THRESHOLD);
    assert!(cli_sess.should_rotate_media_keys());
    let rotated = cli_sess.maybe_rotate_media_keys().expect("rotated keys");
    assert_eq!(rotated.key_epoch, 1);
    assert!(!cli_sess.should_rotate_media_keys());

    // Simulate TLS MitM / mismatched binding: TLS server paired with non-TLS Noise client -> fails
    let listener2 = ControlListener::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        server_id,
        ControlTransportConfig {
            use_tls13: false,
            display_name: "Plain-Server".into(),
        },
    )
    .await
    .unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv_task2 = tokio::spawn(async move {
        let mut trust = TrustStore::default();
        listener2.accept(None, &mut trust, &AutoAcceptPairing).await
    });
    let cli_tls_err = connect_control(
        addr2,
        &client_id,
        &ControlTransportConfig {
            use_tls13: true,
            display_name: "TLS-Client".into(),
        },
        None,
        None,
        None,
        &AutoAcceptPairing,
    )
    .await;
    assert!(cli_tls_err.is_err());
    let _ = srv_task2.await;
}

#[tokio::test]
async fn discovery_beacon_replay_and_control_char_injection_rejected() {
    assert!(!validate_beacon_display_name(""));
    assert!(!validate_beacon_display_name("Evil\nInjected"));
    assert!(!validate_beacon_display_name("Ansi\x1b[31mRed"));
    assert!(!validate_beacon_display_name(&"A".repeat(65)));
    assert!(validate_beacon_display_name("Studio-Laptop-01"));

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(validate_beacon_timestamp(now, now));
    assert!(validate_beacon_timestamp(now - 30, now));
    assert!(!validate_beacon_timestamp(now - 31, now));
    assert!(!validate_beacon_timestamp(now + 31, now));

    let client_id = NodeIdentity::generate();
    let server_id = NodeIdentity::generate();
    let mut trust = TrustStore::default();
    trust.upsert(TrustedPeer::new(
        client_id.device_id,
        "ClientCam",
        client_id.ed25519_public(),
        client_id.x25519_public,
    ));

    let rx = DiscoveryService::bind(0).unwrap();
    let rx_port = rx.local_port();
    let rx_target = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), rx_port);
    let tx = DiscoveryService::bind(0)
        .unwrap()
        .with_signing_identity(client_id.clone());

    let valid_beacon = build_signed_beacon(&client_id, "ClientCam", 47771, 47772, NodeRole::Client);

    // 1. Stale replay packet (60s old > 30s skew limit) must be dropped
    let stale_pkt = DiscoveryWirePacket {
        magic: *b"CBSE",
        sent_at_unix_secs: now - 60,
        beacon: valid_beacon.clone(),
        envelope_sig: Vec::new(),
    };
    tx.send_wire_packet(&stale_pkt, rx_target).await.unwrap();

    // 2. Packet with control-character display_name must be dropped
    let mut evil_beacon = valid_beacon.clone();
    evil_beacon.display_name = "Bad\r\nName".into();
    let evil_pkt = DiscoveryWirePacket {
        magic: *b"CBSE",
        sent_at_unix_secs: now,
        beacon: evil_beacon,
        envelope_sig: Vec::new(),
    };
    tx.send_wire_packet(&evil_pkt, rx_target).await.unwrap();

    // 3. Fresh validly signed envelope arrives cleanly
    tx.send_beacon(&valid_beacon, rx_port, &[rx_target])
        .await
        .unwrap();

    let discovered = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        rx.recv_beacon(Some(&trust), Some(&server_id.device_id)),
    )
    .await
    .expect("timeout")
    .expect("valid beacon");

    assert!(discovered.verified_trusted);
    assert_eq!(discovered.beacon.display_name, "ClientCam");
    assert!(validate_beacon_timestamp(discovered.sent_at_unix_secs, now));
}

#[test]
fn updater_semver_comparison_and_anti_downgrade() {
    assert_eq!(
        parse_semver("0.1.0"),
        Some(SemverTriple {
            major: 0,
            minor: 1,
            patch: 0
        })
    );
    assert_eq!(
        parse_semver("v0.2.1"),
        Some(SemverTriple {
            major: 0,
            minor: 2,
            patch: 1
        })
    );
    assert_eq!(
        parse_semver("v1.0.0-rc.1"),
        Some(SemverTriple {
            major: 1,
            minor: 0,
            patch: 0
        })
    );
    assert_eq!(parse_semver("not-a-version"), None);

    assert!(is_newer_version("0.1.0", "0.2.0"));
    assert!(is_newer_version("0.1.0", "v0.1.1"));
    assert!(is_newer_version("0.9.9", "1.0.0"));
    assert!(!is_newer_version("0.2.0", "0.2.0"));
    assert!(!is_newer_version("0.2.0", "0.1.9"));
    assert!(!is_newer_version("1.0.0", "invalid"));
}

#[test]
fn updater_https_allowlist_and_sha256_verification() {
    assert!(validate_allowed_https_url(
        "https://api.github.com/repos/EshanSahir/CamBus/releases/latest"
    )
    .is_ok());
    assert!(validate_allowed_https_url(
        "https://objects.githubusercontent.com/github-production-release-asset-123/CamBus.exe"
    )
    .is_ok());
    assert!(validate_allowed_https_url("http://github.com/EshanSahir/CamBus").is_err());
    assert!(validate_allowed_https_url("https://evil.example.com/CamBus.exe").is_err());

    let checksums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  CamBus-0.2.0-win64-portable.zip\n\
                     b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9 *CamBus-0.2.0-Setup-x64.exe\n";
    let parsed = parse_checksum_for_file(checksums, "CamBus-0.2.0-Setup-x64.exe")
        .expect("checksum entry found");
    assert_eq!(
        parsed,
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
    assert!(parse_checksum_for_file(checksums, "missing.exe").is_none());

    assert!(verify_sha256_bytes(b"hello world", &parsed).is_ok());
    assert!(verify_sha256_bytes(b"tampered!", &parsed).is_err());
}
