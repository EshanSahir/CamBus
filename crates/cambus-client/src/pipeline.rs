use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cambus_media::capture::{enumerate_capture_devices, CameraCaptureSession};
use cambus_media::{
    generate_synthetic_nv12, D3d11Context, EncodedAccessUnit, H264Encoder, H264EncoderConfig,
    MediaError, MfRuntimeGuard, PropertyKind, PropertyValue, RateControlMode,
};
use cambus_net::dpapi::AuditEventKind;
use cambus_net::{
    boost_distribution_thread, connect_control, keep_system_awake, BoundMediaSocket,
    ControlSession, ControlTransportConfig, DiscoveryService, DpapiStore, LinkPlane, NetError,
    PairingVerifier, ProcessPowerThrottlingGuard, TriPlaneLinkEngine,
};
use cambus_proto::{
    sanitize_display_name, CameraCapability, CameraPropId, CodecFormat, ControlMsg, Direction,
    FecEncoder, FecProfile, MediaCipher, NodeRole, ProtoError, RtmHeader, SessionMediaKeys,
    StreamFormat, FLAG_CONFIG_CHANGE, FLAG_FEC_PARITY, FLAG_KEYFRAME, RTM_VERSION,
};
use cambus_shm::CAMBUS_FOURCC_NV12;
use tokio::sync::Notify;

use crate::adaptive::AdaptiveController;
use crate::config::ClientConfig;
use crate::runtime::{unpair_all_peers, AuditLogger, ReconnectBackoff};
use crate::tray::{confirm_sas_dialog, ClientTrayActions, ClientTrayController, ClientVisualState};

/// Packetizes and encrypts a single encoded H.264 Annex-B access unit into MTU-safe (`<= 1180B`)
/// `CamBus-RTM` UDP datagrams with systematic GF(2^8) FEC and ChaCha20-Poly1305 AEAD.
pub fn packetize_access_unit(
    frame_id: u32,
    au: &EncodedAccessUnit,
    fec_profile: FecProfile,
    cipher: &MediaCipher,
) -> Result<Vec<Vec<u8>>, ProtoError> {
    let encoded = FecEncoder::encode_frame(&au.data, fec_profile)?;
    let total = encoded.data_shards.len() + encoded.parity_shards.len();
    let mut packets = Vec::with_capacity(total);

    let mut base_flags = 0u8;
    if au.is_keyframe {
        base_flags |= FLAG_KEYFRAME;
    }
    if au.config_changed {
        base_flags |= FLAG_CONFIG_CHANGE;
    }

    let width = u16::try_from(au.width).unwrap_or(u16::MAX);
    let height = u16::try_from(au.height).unwrap_or(u16::MAX);

    for (idx, shard) in encoded.data_shards.iter().enumerate() {
        let hdr = RtmHeader {
            version: RTM_VERSION,
            flags: base_flags,
            codec: CodecFormat::H264AnnexB,
            frame_id,
            slice_idx: idx as u16,
            data_count: encoded.data_count,
            fec_count: encoded.fec_count,
            width,
            height,
            reserved: encoded.last_shard_len,
            pts_us: au.pts_us,
        };
        packets.push(cipher.encrypt_packet(&hdr, shard)?);
    }

    for (p_idx, parity) in encoded.parity_shards.iter().enumerate() {
        let hdr = RtmHeader {
            version: RTM_VERSION,
            flags: base_flags | FLAG_FEC_PARITY,
            codec: CodecFormat::H264AnnexB,
            frame_id,
            slice_idx: encoded.data_count + p_idx as u16,
            data_count: encoded.data_count,
            fec_count: encoded.fec_count,
            width,
            height,
            reserved: encoded.last_shard_len,
            pts_us: au.pts_us,
        };
        packets.push(cipher.encrypt_packet(&hdr, parity)?);
    }

    Ok(packets)
}

#[derive(Debug)]
enum WorkerCommand {
    Wake(StreamFormat),
    Sleep,
    SetFormat(StreamFormat),
    ForceKeyframe,
    SetBitrate(u32),
    SetFecProfile(FecProfile),
    SetLockSmoothFps(bool),
    PropGet {
        prop: CameraPropId,
    },
    PropSet {
        prop: CameraPropId,
        value: i32,
        auto_flag: bool,
    },
    Shutdown,
}

struct SharedControlSignals {
    panic_killed: AtomicBool,
    quit_requested: AtomicBool,
    lock_smooth_fps: AtomicBool,
    wake_notify: Notify,
    worker_tx: std::sync::Mutex<Option<mpsc::Sender<WorkerCommand>>>,
}

impl SharedControlSignals {
    fn new(lock_smooth_fps: bool) -> Self {
        Self {
            panic_killed: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            lock_smooth_fps: AtomicBool::new(lock_smooth_fps),
            wake_notify: Notify::new(),
            worker_tx: std::sync::Mutex::new(None),
        }
    }

    fn send_worker(&self, cmd: WorkerCommand) {
        if let Ok(guard) = self.worker_tx.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(cmd);
            }
        }
    }
}

impl ClientTrayActions for SharedControlSignals {
    fn on_panic_kill(&self) {
        self.panic_killed.store(true, Ordering::Release);
        self.send_worker(WorkerCommand::Sleep);
        self.wake_notify.notify_waiters();
    }

    fn on_toggle_fps_lock(&self, enabled: bool) {
        self.lock_smooth_fps.store(enabled, Ordering::Release);
        self.send_worker(WorkerCommand::SetLockSmoothFps(enabled));
    }

    fn on_unpair_all(&self) -> usize {
        let store = DpapiStore::with_default_dir();
        let audit = AuditLogger::with_default_dir();
        unpair_all_peers(&store, &audit).unwrap_or(0)
    }

    fn on_quit(&self) {
        self.quit_requested.store(true, Ordering::Release);
        self.send_worker(WorkerCommand::Shutdown);
        self.wake_notify.notify_waiters();
    }
}

struct InteractivePairingVerifier {
    use_gui: bool,
    auto_accept: bool,
    expected_pin: Option<String>,
}

impl PairingVerifier for InteractivePairingVerifier {
    fn confirm_sas(&self, peer_name: &str, _peer_device_id: &[u8; 16], sas_pin: &str) -> bool {
        if let Some(ref expected) = self.expected_pin {
            return expected == sas_pin;
        }
        if self.auto_accept {
            return true;
        }
        if self.use_gui {
            return confirm_sas_dialog(peer_name, sas_pin);
        }
        println!("\n[CamBus Pairing] Peer: {peer_name} | 6-digit SAS PIN: {sas_pin}");
        print!("Confirm SAS PIN matches server? [y/N]: ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_ok() {
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        } else {
            false
        }
    }
}

/// Runs the CamBus Client daemon until quit or Ctrl+C.
pub async fn run_client_daemon(cfg: ClientConfig) -> Result<(), Box<dyn std::error::Error>> {
    let store = DpapiStore::with_default_dir();
    let audit = AuditLogger::with_default_dir();
    let persisted = store.load_or_create_identity(&cfg.display_name)?;
    let identity = persisted.to_node_identity();

    let signals = Arc::new(SharedControlSignals::new(cfg.lock_smooth_fps));
    let mut tray = if cfg.no_tray {
        None
    } else {
        Some(ClientTrayController::start(
            cfg.show_live_badge,
            cfg.lock_smooth_fps,
            Arc::clone(&signals) as Arc<dyn ClientTrayActions>,
        ))
    };

    // Also install Ctrl+C handler for headless CLI exit.
    let ctrl_c_signals = Arc::clone(&signals);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            ctrl_c_signals.on_quit();
        }
    });

    let mut backoff = ReconnectBackoff::default();

    while !signals.quit_requested.load(Ordering::Acquire) {
        if let Some(ref t) = tray {
            t.update_status(ClientVisualState::Standby, "", "");
        }

        let mut trust_store = store.load_trust_store()?;
        let (target_ctrl_addr, selected_plane) = match resolve_server_target(
            &cfg,
            &trust_store,
            &identity.device_id,
            &signals,
        )
        .await
        {
            Ok(Some(v)) => v,
            Ok(None) => break, // quit requested
            Err(e) => {
                let delay = backoff.next_delay();
                tracing::warn!("Server discovery failed: {e}; retrying in {:?}...", delay);
                tokio::time::sleep(delay).await;
                continue;
            }
        };

        let verifier = InteractivePairingVerifier {
            use_gui: !cfg.no_tray,
            auto_accept: cfg.auto_accept_pairing,
            expected_pin: cfg.expected_sas_pin.clone(),
        };

        // Pick known peer if connecting to an already-pinned server IP or trust store match.
        let known_peer = if trust_store.peers.len() == 1 && cfg.server_addr.is_some() {
            Some(trust_store.peers[0].clone())
        } else {
            None
        };

        let transport_cfg = ControlTransportConfig {
            use_tls13: cfg.use_tls13,
            display_name: cfg.display_name.clone(),
        };

        let session = match connect_control(
            target_ctrl_addr,
            &identity,
            &transport_cfg,
            known_peer.as_ref(),
            Some(&store),
            Some(&mut trust_store),
            &verifier,
        )
        .await
        {
            Ok(s) => {
                backoff.reset();
                audit.record(&s.audit_metadata());
                s
            }
            Err(e) => {
                let kind = match &e {
                    NetError::RateLimited { .. } => AuditEventKind::RateLimited,
                    _ => AuditEventKind::PairingRejected,
                };
                audit.record_simple(kind, format!("connect to {target_ctrl_addr} failed: {e}"));
                let delay = backoff.next_delay();
                tracing::warn!("Control connect to {target_ctrl_addr} failed: {e}; retrying in {:?}", delay);
                tokio::time::sleep(delay).await;
                continue;
            }
        };

        let peer_name = sanitize_display_name(&session.peer().display_name);
        tracing::info!(
            "Connected to Server {} ({}) via {:?}",
            peer_name,
            session.remote_addr(),
            selected_plane
        );

        if let Some(ref t) = tray {
            t.update_status(ClientVisualState::ConnectedIdle, &peer_name, "");
        }

        if let Err(e) = run_connected_session(
            &cfg,
            session,
            selected_plane,
            Arc::clone(&signals),
            tray.as_ref(),
        )
        .await
        {
            tracing::warn!("Client session ended: {e}");
        }

        if signals.panic_killed.load(Ordering::Acquire) {
            if let Some(ref t) = tray {
                t.update_status(ClientVisualState::Killed, "", "");
            }
            break;
        }
    }

    if let Some(ref mut t) = tray {
        t.shutdown();
    }
    Ok(())
}

async fn resolve_server_target(
    cfg: &ClientConfig,
    trust_store: &cambus_net::TrustStore,
    local_device_id: &[u8; 16],
    signals: &Arc<SharedControlSignals>,
) -> Result<Option<(SocketAddr, LinkPlane)>, Box<dyn std::error::Error>> {
    if let Some(addr) = cfg.server_addr {
        let engine = TriPlaneLinkEngine::probe().ok();
        let plane = engine
            .as_ref()
            .and_then(|e| e.rank_candidates(&[]).into_iter().next().map(|c| c.plane))
            .unwrap_or(LinkPlane::LanWifi);
        return Ok(Some((addr, plane)));
    }

    let discovery = DiscoveryService::bind_with_fallback(cfg.discovery_port)?;
    let engine = TriPlaneLinkEngine::probe()?;
    tracing::info!(
        "Listening for CamBus Server discovery beacons on UDP:{}...",
        discovery.local_port()
    );

    loop {
        if signals.quit_requested.load(Ordering::Acquire) {
            return Ok(None);
        }
        tokio::select! {
            _ = signals.wake_notify.notified() => {
                if signals.quit_requested.load(Ordering::Acquire) {
                    return Ok(None);
                }
            }
            res = discovery.recv_beacon(Some(trust_store), Some(local_device_id)) => {
                let peer = res?;
                if peer.beacon.role != NodeRole::Server {
                    continue;
                }
                let candidates = engine.rank_candidates(&[peer]);
                if let Some(best) = candidates.into_iter().next() {
                    return Ok(Some((best.control_addr, best.plane)));
                }
            }
        }
    }
}

async fn run_connected_session(
    cfg: &ClientConfig,
    session: ControlSession,
    plane: LinkPlane,
    signals: Arc<SharedControlSignals>,
    tray: Option<&ClientTrayController>,
) -> Result<(), Box<dyn std::error::Error>> {
    let peer_name = sanitize_display_name(&session.peer().display_name);
    let media_peer = SocketAddr::new(session.remote_addr().ip(), cfg.media_port);
    let media_keys = session.media_keys().clone();

    let bind_ip: IpAddr = if media_peer.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
    };
    let bound_media = BoundMediaSocket::bind_with_fallback(
        SocketAddr::new(bind_ip, 0),
        Some(media_peer),
    )?;
    let qos = bound_media.qos_status().clone();
    tracing::info!("Client UDP media socket bound ({})", qos.note);
    let (udp_sock, _qos_guard) = bound_media.into_tokio_socket()?;
    let udp_sock = Arc::new(udp_sock);

    let (ctrl_tx, ctrl_rx) = session.split();
    let ctrl_tx = Arc::new(ctrl_tx);

    // Probe and advertise physical camera capabilities (or synthetic defaults).
    let caps = probe_advertised_capabilities(cfg);
    ctrl_tx.send(&ControlMsg::Caps(caps)).await?;

    let (worker_tx, worker_rx) = mpsc::channel::<WorkerCommand>();
    *signals.worker_tx.lock().unwrap() = Some(worker_tx.clone());

    let (ctrl_out_tx, mut ctrl_out_rx) = tokio::sync::mpsc::unbounded_channel::<ControlMsg>();
    let (udp_pkt_tx, mut udp_pkt_rx) = tokio::sync::mpsc::channel::<(Vec<u8>, bool)>(256);

    let media_cfg = cfg.clone();
    let signals_worker = Arc::clone(&signals);
    let worker_handle = std::thread::Builder::new()
        .name("cambus-client-media".into())
        .spawn(move || {
            run_media_worker_thread(
                media_cfg,
                plane,
                media_keys,
                worker_rx,
                udp_pkt_tx,
                ctrl_out_tx,
                signals_worker,
            );
        })?;

    // Task 1: Forward outbound ControlMsg from media worker to TCP control socket.
    let ctrl_tx_fwd = Arc::clone(&ctrl_tx);
    let fwd_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            if ctrl_tx_fwd.send(&msg).await.is_err() {
                break;
            }
        }
    });

    // Task 2: Send encrypted CamBus-RTM UDP packets with 50-150us micro-pacing on large bursts.
    let udp_send_sock = Arc::clone(&udp_sock);
    let udp_task = tokio::spawn(async move {
        while let Some((pkt, pace)) = udp_pkt_rx.recv().await {
            let _ = udp_send_sock.send_to(&pkt, media_peer).await;
            if pace {
                tokio::time::sleep(Duration::from_micros(75)).await;
            }
        }
    });

    // Dedicated cancel-safe reader task so tokio::select! timer ticks never cancel read_wire_frame().
    let (ctrl_in_tx, mut ctrl_in_rx) = tokio::sync::mpsc::channel::<ControlMsg>(64);
    let ctrl_reader_task = tokio::spawn(async move {
        loop {
            match ctrl_rx.recv().await {
                Ok(msg) => {
                    if ctrl_in_tx.send(msg).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::debug!("Client control reader closed: {e}");
                    break;
                }
            }
        }
    });

    // Task 3: Periodic heartbeat & watchdog.
    let mut adaptive = AdaptiveController::new(plane);
    let mut hb_interval = tokio::time::interval(Duration::from_millis(500));
    let mut last_server_msg = Instant::now();
    let mut streaming = false;

    loop {
        if signals.panic_killed.load(Ordering::Acquire) {
            let _ = ctrl_tx
                .send(&ControlMsg::Kill {
                    reason: "Client panic hotkey (Ctrl+Alt+Backspace)".into(),
                })
                .await;
            let _ = worker_tx.send(WorkerCommand::Sleep);
            break;
        }
        if signals.quit_requested.load(Ordering::Acquire) {
            let _ = worker_tx.send(WorkerCommand::Shutdown);
            break;
        }

        tokio::select! {
            _ = signals.wake_notify.notified() => {}
            _ = hb_interval.tick() => {
                let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
                if ctrl_tx.send(&ControlMsg::Heartbeat { timestamp_us: ts }).await.is_err() {
                    break;
                }
                if streaming && last_server_msg.elapsed() > Duration::from_secs(3) {
                    tracing::warn!("Server heartbeat lost (>3s); closing physical webcam for privacy");
                    let _ = worker_tx.send(WorkerCommand::Sleep);
                    streaming = false;
                    if let Some(t) = tray {
                        t.update_status(ClientVisualState::ConnectedIdle, &peer_name, "");
                    }
                }
            }
            msg_opt = ctrl_in_rx.recv() => {
                let msg = match msg_opt {
                    Some(m) => m,
                    None => {
                        tracing::info!("Control channel closed by Server");
                        break;
                    }
                };
                last_server_msg = Instant::now();
                match msg {
                    ControlMsg::Wake(fmt) => {
                        if signals.panic_killed.load(Ordering::Acquire) {
                            continue;
                        }
                        tracing::info!("Wake requested: {}x{}@{}/{}", fmt.width, fmt.height, fmt.fps_num, fmt.fps_den);
                        streaming = true;
                        let _ = worker_tx.send(WorkerCommand::Wake(fmt));
                        if let Some(t) = tray {
                            let fps = fmt.fps_num / fmt.fps_den.max(1);
                            t.update_status(
                                ClientVisualState::LiveStreaming,
                                &peer_name,
                                &format!("{}x{}@{fps}", fmt.width, fmt.height),
                            );
                        }
                    }
                    ControlMsg::Sleep => {
                        tracing::info!("Sleep requested: closing physical webcam");
                        streaming = false;
                        let _ = worker_tx.send(WorkerCommand::Sleep);
                        if let Some(t) = tray {
                            t.update_status(ClientVisualState::ConnectedIdle, &peer_name, "");
                        }
                    }
                    ControlMsg::SetFormat(fmt) => {
                        let _ = worker_tx.send(WorkerCommand::SetFormat(fmt));
                        if streaming {
                            if let Some(t) = tray {
                                let fps = fmt.fps_num / fmt.fps_den.max(1);
                                t.update_status(
                                    ClientVisualState::LiveStreaming,
                                    &peer_name,
                                    &format!("{}x{}@{fps}", fmt.width, fmt.height),
                                );
                            }
                        }
                    }
                    ControlMsg::Pli { .. } => {
                        let _ = worker_tx.send(WorkerCommand::ForceKeyframe);
                    }
                    ControlMsg::PropGet { prop } => {
                        let _ = worker_tx.send(WorkerCommand::PropGet { prop });
                    }
                    ControlMsg::PropSet { prop, value, auto_flag } => {
                        let _ = worker_tx.send(WorkerCommand::PropSet { prop, value, auto_flag });
                    }
                    ControlMsg::Telemetry(stats) => {
                        let prev_fec = adaptive.fec_profile();
                        if let Some(new_bps) = adaptive.on_telemetry(&stats, Instant::now()) {
                            let _ = worker_tx.send(WorkerCommand::SetBitrate(new_bps));
                        }
                        if adaptive.fec_profile() != prev_fec {
                            let _ = worker_tx.send(WorkerCommand::SetFecProfile(adaptive.fec_profile()));
                        }
                    }
                    ControlMsg::Kill { reason } => {
                        let clean_reason = sanitize_display_name(&reason);
                        tracing::warn!("Kill received from server: {clean_reason}");
                        let _ = worker_tx.send(WorkerCommand::Sleep);
                        break;
                    }
                    ControlMsg::Heartbeat { .. } | ControlMsg::Ack { .. } => {}
                    _ => {}
                }
            }
        }
    }

    let _ = worker_tx.send(WorkerCommand::Shutdown);
    *signals.worker_tx.lock().unwrap() = None;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = worker_handle.join();
    })
    .await;
    ctrl_reader_task.abort();
    fwd_task.abort();
    udp_task.abort();
    Ok(())
}

fn probe_advertised_capabilities(cfg: &ClientConfig) -> Vec<CameraCapability> {
    if !cfg.synthetic {
        if let Ok(_mf) = MfRuntimeGuard::new() {
            if let Ok(devices) = enumerate_capture_devices() {
                if let Some(dev) = select_camera_info(&devices, cfg.camera_selector.as_deref()) {
                    let mut caps: Vec<CameraCapability> =
                        dev.capabilities.iter().take(16).map(|c| c.to_proto()).collect();
                    if !caps.is_empty() {
                        return caps;
                    }
                    caps.push(CameraCapability {
                        width: 1280,
                        height: 720,
                        fps_num: 30,
                        fps_den: 1,
                        fourcc: CAMBUS_FOURCC_NV12,
                    });
                    return caps;
                }
            }
        }
    }
    vec![
        CameraCapability {
            width: 1280,
            height: 720,
            fps_num: 30,
            fps_den: 1,
            fourcc: CAMBUS_FOURCC_NV12,
        },
        CameraCapability {
            width: 1920,
            height: 1080,
            fps_num: 30,
            fps_den: 1,
            fourcc: CAMBUS_FOURCC_NV12,
        },
    ]
}

fn select_camera_info<'a>(
    devices: &'a [cambus_media::CameraDeviceInfo],
    selector: Option<&str>,
) -> Option<&'a cambus_media::CameraDeviceInfo> {
    if let Some(sel) = selector {
        if let Ok(idx) = sel.parse::<usize>() {
            return devices.get(idx);
        }
        return devices
            .iter()
            .find(|d| d.symbolic_link == sel || d.friendly_name.eq_ignore_ascii_case(sel));
    }
    devices.first()
}

struct ActiveCaptureState {
    session: Option<CameraCaptureSession>,
    encoder: H264Encoder,
    width: u32,
    height: u32,
    fps: u32,
    synthetic_idx: u64,
    next_tick: Instant,
    _exec_guard: Option<cambus_net::ExecutionGuard>,
    _throttle_guard: Option<cambus_net::ProcessPowerThrottlingGuard>,
    _mmcss_guard: Option<cambus_net::MmcssThreadGuard>,
}

fn run_media_worker_thread(
    cfg: ClientConfig,
    plane: LinkPlane,
    mut media_keys: SessionMediaKeys,
    rx: mpsc::Receiver<WorkerCommand>,
    udp_tx: tokio::sync::mpsc::Sender<(Vec<u8>, bool)>,
    ctrl_tx: tokio::sync::mpsc::UnboundedSender<ControlMsg>,
    signals: Arc<SharedControlSignals>,
) {
    let _mf = match MfRuntimeGuard::new() {
        Ok(g) => g,
        Err(e) => {
            tracing::error!("MfRuntimeGuard failed: {e}");
            return;
        }
    };
    let mut d3d = D3d11Context::new_default().ok();

    let mut cipher = MediaCipher::from_session_keys(&media_keys, Direction::ClientToServer);
    let mut last_key_rotation = Instant::now();
    let mut packets_under_key: u64 = 0;

    let mut active: Option<ActiveCaptureState> = None;
    let mut fec_profile = AdaptiveController::new(plane).fec_profile();
    let mut bitrate_bps = AdaptiveController::new(plane).bitrate_bps();
    let mut frame_id = 1u32;
    let mut hw_backoff = ReconnectBackoff::default();

    loop {
        // Drain pending commands (block if sleeping/idle).
        let cmd_res = if active.is_some() {
            rx.try_recv().map(Some).or_else(|e| match e {
                mpsc::TryRecvError::Empty => Ok(None),
                mpsc::TryRecvError::Disconnected => Err(()),
            })
        } else {
            rx.recv().map(Some).map_err(|_| ())
        };

        let Ok(maybe_cmd) = cmd_res else {
            break;
        };

        if let Some(cmd) = maybe_cmd {
            match cmd {
                WorkerCommand::Shutdown => break,
                WorkerCommand::Sleep => {
                    active = None;
                    continue;
                }
                WorkerCommand::Wake(fmt) => {
                    let fps = (fmt.fps_num / fmt.fps_den.max(1)).clamp(1, 60);
                    let lock_fps = signals.lock_smooth_fps.load(Ordering::Acquire);
                    match open_active_capture(
                        &cfg,
                        d3d.clone(),
                        fmt.width.max(320),
                        fmt.height.max(240),
                        fps,
                        bitrate_bps,
                        lock_fps,
                    ) {
                        Ok(state) => active = Some(state),
                        Err(e) => tracing::error!("Failed to open capture/encoder: {e}"),
                    }
                }
                WorkerCommand::SetFormat(fmt) => {
                    let fps = (fmt.fps_num / fmt.fps_den.max(1)).clamp(1, 60);
                    if let Some(mut st) = active.take() {
                        if let Some(ref mut sess) = st.session {
                            let _ = sess.reconfigure(fmt.width, fmt.height, fps);
                        }
                        let enc_cfg = H264EncoderConfig {
                            width: fmt.width,
                            height: fmt.height,
                            fps,
                            bitrate_bps,
                            rate_control: RateControlMode::Cbr,
                            prefer_intra_refresh: true,
                            intra_refresh_frames: 12,
                            gop_seconds: 2,
                            force_software: false,
                        };
                        if let Ok(enc) = H264Encoder::new(d3d.clone(), enc_cfg) {
                            st.encoder = enc;
                            st.width = fmt.width;
                            st.height = fmt.height;
                            st.fps = fps;
                        }
                        active = Some(st);
                    }
                }
                WorkerCommand::ForceKeyframe => {
                    if let Some(ref mut st) = active {
                        let _ = st.encoder.force_keyframe();
                    }
                }
                WorkerCommand::SetBitrate(bps) => {
                    bitrate_bps = bps;
                    if let Some(ref mut st) = active {
                        let _ = st.encoder.set_bitrate(bps);
                    }
                }
                WorkerCommand::SetFecProfile(p) => {
                    fec_profile = p;
                }
                WorkerCommand::SetLockSmoothFps(enabled) => {
                    if let Some(ref st) = active {
                        if let Some(ref sess) = st.session {
                            let _ = sess.control().set_low_light_fps_lock(enabled);
                        }
                    }
                }
                WorkerCommand::PropGet { prop } => {
                    let msg = handle_prop_get(active.as_ref(), prop);
                    let _ = ctrl_tx.send(msg);
                }
                WorkerCommand::PropSet {
                    prop,
                    value,
                    auto_flag,
                } => {
                    if let Some(msg) = handle_prop_set(active.as_ref(), prop, value, auto_flag) {
                        let _ = ctrl_tx.send(msg);
                    }
                }
            }
            continue;
        }

        if signals.panic_killed.load(Ordering::Acquire) {
            active = None;
            continue;
        }

        let Some(ref mut st) = active else {
            continue;
        };

        let mut needs_camera_reopen = false;
        let mut needs_gpu_rebuild = false;

        let aus = if let Some(ref mut sess) = st.session {
            match sess.read_frame() {
                Ok(Some(captured)) => {
                    hw_backoff.reset();
                    if let Some(ref tex) = captured.gpu_texture {
                        st.encoder.encode_texture(tex, captured.pts_us)
                    } else if let Some(ref nv12) = captured.cpu_nv12 {
                        st.encoder.encode_nv12(nv12)
                    } else {
                        Ok(Vec::new())
                    }
                }
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => {
                    if let Some(hint) = e.remediation_hint() {
                        tracing::warn!("Capture error: {e} ({hint})");
                    } else {
                        tracing::warn!("Capture read_frame error: {e}");
                    }
                    if e.is_device_lost() {
                        needs_gpu_rebuild = true;
                        Err(e)
                    } else if e.is_camera_recoverable() {
                        needs_camera_reopen = true;
                        Ok(Vec::new())
                    } else if matches!(e, MediaError::CameraPrivacyBlocked { .. }) {
                        // Drop physical handle; retry slowly so user can toggle Windows Privacy.
                        needs_camera_reopen = true;
                        Ok(Vec::new())
                    } else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                }
            }
        } else {
            let now = Instant::now();
            if now < st.next_tick {
                std::thread::sleep((st.next_tick - now).min(Duration::from_millis(5)));
                continue;
            }
            let interval = Duration::from_secs_f64(1.0 / st.fps.max(1) as f64);
            st.next_tick = now + interval;
            let pts_us = st.synthetic_idx * (1_000_000 / st.fps.max(1) as u64);
            let frame = generate_synthetic_nv12(st.width, st.height, st.synthetic_idx, pts_us);
            st.synthetic_idx += 1;
            st.encoder.encode_nv12(&frame)
        };

        match aus {
            Ok(units) => {
                for au in units {
                    if last_key_rotation.elapsed() >= Duration::from_secs(600)
                        || packets_under_key >= (1u64 << 20)
                        || cipher.needs_key_rotation()
                    {
                        media_keys = media_keys.rotate();
                        cipher =
                            MediaCipher::from_session_keys(&media_keys, Direction::ClientToServer);
                        frame_id = 1;
                        packets_under_key = 0;
                        last_key_rotation = Instant::now();
                        let _ = ctrl_tx.send(ControlMsg::Ack {
                            seq: media_keys.key_epoch,
                        });
                    }
                    let fid = frame_id;
                    frame_id = frame_id.wrapping_add(1).max(1);
                    let pkts_res = match packetize_access_unit(fid, &au, fec_profile, &cipher) {
                        Err(ProtoError::NonceExhausted) => {
                            media_keys = media_keys.rotate();
                            cipher = MediaCipher::from_session_keys(
                                &media_keys,
                                Direction::ClientToServer,
                            );
                            frame_id = 2;
                            packets_under_key = 0;
                            last_key_rotation = Instant::now();
                            let _ = ctrl_tx.send(ControlMsg::Ack {
                                seq: media_keys.key_epoch,
                            });
                            packetize_access_unit(1, &au, fec_profile, &cipher)
                        }
                        other => other,
                    };
                    if let Ok(pkts) = pkts_res {
                        packets_under_key = packets_under_key.saturating_add(pkts.len() as u64);
                        let pace = pkts.len() > 10;
                        for pkt in pkts {
                            if udp_tx.blocking_send((pkt, pace)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                if e.is_device_lost() {
                    needs_gpu_rebuild = true;
                }
                tracing::warn!("Encode/GPU error: {e}");
            }
        }

        if needs_gpu_rebuild {
            let delay = hw_backoff.next_delay();
            tracing::warn!("GPU TDR/DeviceLost detected; rebuilding D3D11 + encoder in {:?}", delay);
            if let Some(ref mut sess) = st.session {
                sess.close();
            }
            st.session = None;
            std::thread::sleep(delay);
            if let Some(ref mut ctx) = d3d {
                let _ = ctx.rebuild();
            } else {
                d3d = D3d11Context::new_default().ok();
            }
            let _ = st.encoder.rebuild(d3d.clone());
            needs_camera_reopen = !cfg.synthetic;
        }

        if needs_camera_reopen && !signals.panic_killed.load(Ordering::Acquire) {
            if let Some(ref mut sess) = st.session {
                sess.close();
            }
            st.session = None;
            let delay = hw_backoff.next_delay();
            tracing::info!("Attempting webcam recovery reopen in {:?}...", delay);
            std::thread::sleep(delay);
            let symlink = resolve_camera_symlink(cfg.camera_selector.as_deref());
            let lock_fps = signals.lock_smooth_fps.load(Ordering::Acquire);
            match CameraCaptureSession::open(
                symlink.as_deref(),
                st.width,
                st.height,
                st.fps,
                d3d.clone(),
                lock_fps,
            ) {
                Ok(reopened) => {
                    tracing::info!("Physical webcam recovered: {}", reopened.friendly_name());
                    st.session = Some(reopened);
                    let _ = st.encoder.force_keyframe();
                    hw_backoff.reset();
                }
                Err(e) => {
                    tracing::warn!("Webcam reopen failed ({e}); keeping backoff active");
                }
            }
        }
    }
}

fn open_active_capture(
    cfg: &ClientConfig,
    d3d: Option<D3d11Context>,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    lock_fps: bool,
) -> Result<ActiveCaptureState, cambus_media::MediaError> {
    let session = if cfg.synthetic {
        None
    } else {
        let symlink = resolve_camera_symlink(cfg.camera_selector.as_deref());
        match CameraCaptureSession::open(
            symlink.as_deref(),
            width,
            height,
            fps,
            d3d.clone(),
            lock_fps,
        ) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("Physical webcam open failed ({e}); falling back to synthetic NV12");
                None
            }
        }
    };

    let (actual_w, actual_h, actual_fps) = if let Some(ref s) = session {
        let c = s.active_capability();
        (c.width, c.height, (c.fps_num / c.fps_den.max(1)).max(1))
    } else {
        (width, height, fps)
    };

    let enc_cfg = H264EncoderConfig {
        width: actual_w,
        height: actual_h,
        fps: actual_fps,
        bitrate_bps,
        rate_control: RateControlMode::Cbr,
        prefer_intra_refresh: true,
        intra_refresh_frames: 12,
        gop_seconds: 2,
        force_software: false,
    };
    let encoder = H264Encoder::new(d3d, enc_cfg)?;

    Ok(ActiveCaptureState {
        session,
        encoder,
        width: actual_w,
        height: actual_h,
        fps: actual_fps,
        synthetic_idx: 0,
        next_tick: Instant::now(),
        _exec_guard: keep_system_awake().ok(),
        _throttle_guard: ProcessPowerThrottlingGuard::disable().ok(),
        _mmcss_guard: boost_distribution_thread().ok(),
    })
}

fn resolve_camera_symlink(selector: Option<&str>) -> Option<String> {
    let sel = selector?;
    if let Ok(idx) = sel.parse::<usize>() {
        let devices = enumerate_capture_devices().ok()?;
        return devices.get(idx).map(|d| d.symbolic_link.clone());
    }
    Some(sel.to_string())
}

fn handle_prop_get(active: Option<&ActiveCaptureState>, prop: CameraPropId) -> ControlMsg {
    let kind = PropertyKind::from_proto(prop);
    if let Some(st) = active {
        if let Some(ref sess) = st.session {
            let ctrl = sess.control();
            if let Ok(val) = ctrl.get_property(kind) {
                let range = ctrl.get_property_range(kind).ok();
                return ControlMsg::PropValue {
                    prop,
                    value: val.value,
                    auto_flag: val.is_auto,
                    min: range.map(|r| r.min).unwrap_or(0),
                    max: range.map(|r| r.max).unwrap_or(255),
                    step: range.map(|r| r.step).unwrap_or(1),
                    default: range.map(|r| r.default).unwrap_or(val.value),
                };
            }
        }
    }
    ControlMsg::PropValue {
        prop,
        value: 0,
        auto_flag: true,
        min: 0,
        max: 255,
        step: 1,
        default: 0,
    }
}

fn handle_prop_set(
    active: Option<&ActiveCaptureState>,
    prop: CameraPropId,
    value: i32,
    auto_flag: bool,
) -> Option<ControlMsg> {
    let kind = PropertyKind::from_proto(prop);
    let st = active?;
    let sess = st.session.as_ref()?;
    let ctrl = sess.control();
    let _ = ctrl.set_property(
        kind,
        PropertyValue {
            value,
            is_auto: auto_flag,
        },
    );
    Some(handle_prop_get(Some(st), prop))
}
