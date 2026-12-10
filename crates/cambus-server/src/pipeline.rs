use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cambus_media::{D3d11Context, H264Decoder, H264DecoderConfig, MediaError, MfRuntimeGuard};
use cambus_net::dpapi::AuditEventKind;
use cambus_net::{
    boost_distribution_thread, build_signed_beacon, check_wlan_concurrency,
    keep_system_awake, register_headless_custom_pairing, BoundMediaSocket, ControlListener,
    ControlSession, ControlTransportConfig, DiscoveryService, DpapiStore, NetError,
    PairingVerifier, ProcessPowerThrottlingGuard, WifiDirectConfig, WifiDirectPublisher,
};
use cambus_proto::{
    sanitize_display_name, CameraPropId, ControlMsg, Direction, FrameReassembler, MediaCipher,
    NodeRole, ReassembleOutcome, ReplayWindow, SessionMediaKeys, StreamFormat, TelemetryStats,
};
use cambus_shm::{
    ShmControlProps, ShmFormatCap, ShmWriter, CAMBUS_CAMCTRL_AUTO_EXPOSURE,
    CAMBUS_CAMCTRL_AUTO_FOCUS, CAMBUS_CAMCTRL_AUTO_IRIS, CAMBUS_CAMCTRL_AUTO_PAN,
    CAMBUS_CAMCTRL_AUTO_ROLL, CAMBUS_CAMCTRL_AUTO_TILT, CAMBUS_CAMCTRL_AUTO_ZOOM,
    CAMBUS_CAMCTRL_LOW_LIGHT_COMP, CAMBUS_FOURCC_NV12, CAMBUS_PROCAMP_AUTO_BACKLIGHT,
    CAMBUS_PROCAMP_AUTO_BRIGHTNESS, CAMBUS_PROCAMP_AUTO_CONTRAST, CAMBUS_PROCAMP_AUTO_GAIN,
    CAMBUS_PROCAMP_AUTO_GAMMA, CAMBUS_PROCAMP_AUTO_HUE, CAMBUS_PROCAMP_AUTO_SATURATION,
    CAMBUS_PROCAMP_AUTO_SHARPNESS, CAMBUS_PROCAMP_AUTO_WHITE_BALANCE,
};

use crate::config::ServerConfig;
use crate::dshow::{detect_dshow_status, register_dshow_dlls};
use crate::runtime::{unpair_all_peers, AuditLogger};
use crate::tray::{confirm_sas_dialog, ServerTrayActions, ServerTrayController, ServerVisualState};

#[derive(Debug, Clone, Default)]
pub struct ReceiverMetrics {
    pub packets_rx: u64,
    pub bytes_rx: u64,
    pub dropped_auth: u64,
    pub dropped_replay: u64,
    pub dropped_late: u64,
    pub duplicate_shards: u64,
    pub fec_recovered_frames: u64,
    pub evicted_frames: u64,
    pub decoded_frames: u64,
    pub shm_published_frames: u64,
    pub max_in_flight_seen: usize,
}

#[derive(Debug, Clone)]
pub struct DatagramOutcome {
    pub decoded_frames: usize,
    pub pli_frame_id: Option<u32>,
    pub fec_recovered: bool,
    pub last_frame_id: Option<u32>,
}

/// Server-side `CamBus-RTM` UDP receiver:
/// `ChaCha20-Poly1305 AEAD (28B AAD)` -> `ReplayWindow` -> bounded 1-frame eviction
/// `FrameReassembler` -> `D3D11VA` `H264Decoder` -> `ShmWriter` triple-buffer.
pub struct ServerMediaReceiver {
    media_keys: SessionMediaKeys,
    cipher: MediaCipher,
    next_keys: SessionMediaKeys,
    next_cipher: MediaCipher,
    replay: ReplayWindow,
    reassembler: FrameReassembler,
    decoder: H264Decoder,
    metrics: ReceiverMetrics,
}

impl ServerMediaReceiver {
    pub fn new(
        media_keys: &SessionMediaKeys,
        d3d: Option<D3d11Context>,
        decoder_cfg: H264DecoderConfig,
    ) -> Result<Self, cambus_media::MediaError> {
        let decoder = H264Decoder::new(d3d, decoder_cfg)?;
        let next_keys = media_keys.rotate();
        Ok(Self {
            media_keys: media_keys.clone(),
            cipher: MediaCipher::from_session_keys(media_keys, Direction::ClientToServer),
            next_cipher: MediaCipher::from_session_keys(&next_keys, Direction::ClientToServer),
            next_keys,
            replay: ReplayWindow::default(),
            reassembler: FrameReassembler::default(),
            decoder,
            metrics: ReceiverMetrics::default(),
        })
    }

    pub fn key_epoch(&self) -> u32 {
        self.media_keys.key_epoch
    }

    pub fn rotate_keys(&mut self) -> u32 {
        let promoted_keys = self.next_keys.clone();
        let next_next_keys = promoted_keys.rotate();
        self.media_keys = promoted_keys;
        self.cipher = MediaCipher::from_session_keys(&self.media_keys, Direction::ClientToServer);
        self.next_keys = next_next_keys;
        self.next_cipher =
            MediaCipher::from_session_keys(&self.next_keys, Direction::ClientToServer);
        self.replay = ReplayWindow::default();
        self.media_keys.key_epoch
    }

    pub fn metrics(&self) -> &ReceiverMetrics {
        &self.metrics
    }

    pub fn decoder_backend(&self) -> &str {
        self.decoder.backend_name()
    }

    pub fn decoder_is_hardware(&self) -> bool {
        self.decoder.is_hardware()
    }

    pub fn in_flight_count(&self) -> usize {
        self.reassembler.in_flight_count()
    }

    pub fn poll_expired(&mut self, now: Instant) -> Option<u32> {
        let dropped = self.reassembler.poll_expired(now);
        if dropped.is_some() {
            self.metrics.evicted_frames += 1;
        }
        dropped
    }

    pub fn process_datagram_shared(
        &mut self,
        packet: &[u8],
        shm_mutex: &Mutex<ShmWriter>,
        now: Instant,
    ) -> Result<DatagramOutcome, cambus_media::MediaError> {
        self.metrics.packets_rx += 1;
        self.metrics.bytes_rx += packet.len() as u64;

        let (hdr, plaintext) = match self.cipher.decrypt_packet(packet) {
            Ok(v) => v,
            Err(_) => match self.next_cipher.decrypt_packet(packet) {
                Ok(v) => {
                    let new_epoch = self.rotate_keys();
                    tracing::info!("Rotated Server MediaCipher to key_epoch={new_epoch}");
                    v
                }
                Err(_) => {
                    self.metrics.dropped_auth += 1;
                    return Ok(DatagramOutcome {
                        decoded_frames: 0,
                        pli_frame_id: None,
                        fec_recovered: false,
                        last_frame_id: None,
                    });
                }
            },
        };

        if self.replay.accept(hdr.frame_id, hdr.slice_idx).is_err() {
            self.metrics.dropped_replay += 1;
            return Ok(DatagramOutcome {
                decoded_frames: 0,
                pli_frame_id: None,
                fec_recovered: false,
                last_frame_id: None,
            });
        }

        let outcome = match self.reassembler.push_shard(&hdr, plaintext, now) {
            Ok(o) => o,
            Err(_) => {
                return Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: None,
                    fec_recovered: false,
                    last_frame_id: None,
                });
            }
        };
        self.metrics.max_in_flight_seen = self
            .metrics
            .max_in_flight_seen
            .max(self.reassembler.in_flight_count());

        match outcome {
            ReassembleOutcome::Pending => Ok(DatagramOutcome {
                decoded_frames: 0,
                pli_frame_id: None,
                fec_recovered: false,
                last_frame_id: None,
            }),
            ReassembleOutcome::DroppedLate => {
                self.metrics.dropped_late += 1;
                Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: None,
                    fec_recovered: false,
                    last_frame_id: None,
                })
            }
            ReassembleOutcome::DuplicateShard => {
                self.metrics.duplicate_shards += 1;
                Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: None,
                    fec_recovered: false,
                    last_frame_id: None,
                })
            }
            ReassembleOutcome::EvictedIncomplete { dropped_frame_id } => {
                self.metrics.evicted_frames += 1;
                Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: Some(dropped_frame_id),
                    fec_recovered: false,
                    last_frame_id: None,
                })
            }
            ReassembleOutcome::FrameReady {
                frame,
                evicted_incomplete,
            } => {
                self.replay.mark_frame_completed(frame.frame_id);
                if frame.fec_recovered {
                    self.metrics.fec_recovered_frames += 1;
                }
                if evicted_incomplete.is_some() {
                    self.metrics.evicted_frames += 1;
                }
                let mut pli_needed = evicted_incomplete;
                let mut guard = shm_mutex.lock().unwrap();
                let (_, req_w, req_h, _, _, _) = guard.read_requested_format();
                let target_dims = if req_w >= 320 && req_h >= 240 {
                    Some((req_w, req_h))
                } else {
                    None
                };
                let published = match self.decoder.decode_into_shm(
                    &frame.data,
                    frame.pts_us,
                    &mut guard,
                    target_dims,
                    frame.is_keyframe,
                ) {
                    Ok(n) => n,
                    Err(e) if e.is_device_lost() => {
                        tracing::warn!("Server decoder GPU TDR/DeviceLost ({e}); rebuilding D3D11VA pipeline");
                        let _ = self.decoder.rebuild(None);
                        pli_needed = Some(frame.frame_id);
                        0
                    }
                    Err(MediaError::CorruptedBitstream(reason)) => {
                        tracing::warn!("Corrupted Annex-B frame {} dropped ({reason}); requesting PLI", frame.frame_id);
                        pli_needed = Some(frame.frame_id);
                        0
                    }
                    Err(e) => return Err(e),
                };
                drop(guard);
                if published > 0 {
                    self.metrics.decoded_frames += published as u64;
                    self.metrics.shm_published_frames += published as u64;
                }
                Ok(DatagramOutcome {
                    decoded_frames: published,
                    pli_frame_id: pli_needed,
                    fec_recovered: frame.fec_recovered,
                    last_frame_id: Some(frame.frame_id),
                })
            }
        }
    }

    pub fn process_datagram(
        &mut self,
        packet: &[u8],
        shm: &mut ShmWriter,
        target_dims: Option<(u32, u32)>,
        now: Instant,
    ) -> Result<DatagramOutcome, cambus_media::MediaError> {
        self.metrics.packets_rx += 1;
        self.metrics.bytes_rx += packet.len() as u64;

        let (hdr, plaintext) = match self.cipher.decrypt_packet(packet) {
            Ok(v) => v,
            Err(_) => match self.next_cipher.decrypt_packet(packet) {
                Ok(v) => {
                    let new_epoch = self.rotate_keys();
                    tracing::info!("Rotated Server MediaCipher to key_epoch={new_epoch}");
                    v
                }
                Err(_) => {
                    self.metrics.dropped_auth += 1;
                    return Ok(DatagramOutcome {
                        decoded_frames: 0,
                        pli_frame_id: None,
                        fec_recovered: false,
                        last_frame_id: None,
                    });
                }
            },
        };

        if self.replay.accept(hdr.frame_id, hdr.slice_idx).is_err() {
            self.metrics.dropped_replay += 1;
            return Ok(DatagramOutcome {
                decoded_frames: 0,
                pli_frame_id: None,
                fec_recovered: false,
                last_frame_id: None,
            });
        }

        let outcome = match self.reassembler.push_shard(&hdr, plaintext, now) {
            Ok(o) => o,
            Err(_) => {
                return Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: None,
                    fec_recovered: false,
                    last_frame_id: None,
                });
            }
        };
        self.metrics.max_in_flight_seen = self
            .metrics
            .max_in_flight_seen
            .max(self.reassembler.in_flight_count());

        match outcome {
            ReassembleOutcome::Pending => Ok(DatagramOutcome {
                decoded_frames: 0,
                pli_frame_id: None,
                fec_recovered: false,
                last_frame_id: None,
            }),
            ReassembleOutcome::DroppedLate => {
                self.metrics.dropped_late += 1;
                Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: None,
                    fec_recovered: false,
                    last_frame_id: None,
                })
            }
            ReassembleOutcome::DuplicateShard => {
                self.metrics.duplicate_shards += 1;
                Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: None,
                    fec_recovered: false,
                    last_frame_id: None,
                })
            }
            ReassembleOutcome::EvictedIncomplete { dropped_frame_id } => {
                self.metrics.evicted_frames += 1;
                Ok(DatagramOutcome {
                    decoded_frames: 0,
                    pli_frame_id: Some(dropped_frame_id),
                    fec_recovered: false,
                    last_frame_id: None,
                })
            }
            ReassembleOutcome::FrameReady {
                frame,
                evicted_incomplete,
            } => {
                self.replay.mark_frame_completed(frame.frame_id);
                if frame.fec_recovered {
                    self.metrics.fec_recovered_frames += 1;
                }
                if evicted_incomplete.is_some() {
                    self.metrics.evicted_frames += 1;
                }
                let mut pli_needed = evicted_incomplete;
                let published = match self.decoder.decode_into_shm(
                    &frame.data,
                    frame.pts_us,
                    shm,
                    target_dims,
                    frame.is_keyframe,
                ) {
                    Ok(n) => n,
                    Err(e) if e.is_device_lost() => {
                        tracing::warn!("Server decoder GPU TDR/DeviceLost ({e}); rebuilding D3D11VA pipeline");
                        let _ = self.decoder.rebuild(None);
                        pli_needed = Some(frame.frame_id);
                        0
                    }
                    Err(MediaError::CorruptedBitstream(reason)) => {
                        tracing::warn!("Corrupted Annex-B frame {} dropped ({reason}); requesting PLI", frame.frame_id);
                        pli_needed = Some(frame.frame_id);
                        0
                    }
                    Err(e) => return Err(e),
                };
                if published > 0 {
                    self.metrics.decoded_frames += published as u64;
                    self.metrics.shm_published_frames += published as u64;
                }
                Ok(DatagramOutcome {
                    decoded_frames: published,
                    pli_frame_id: pli_needed,
                    fec_recovered: frame.fec_recovered,
                    last_frame_id: Some(frame.frame_id),
                })
            }
        }
    }
}

struct ServerSignals {
    quit: AtomicBool,
}

impl ServerTrayActions for ServerSignals {
    fn on_unpair_all(&self) -> usize {
        let store = DpapiStore::with_default_dir();
        let audit = AuditLogger::with_default_dir();
        unpair_all_peers(&store, &audit).unwrap_or(0)
    }

    fn on_quit(&self) {
        self.quit.store(true, Ordering::Release);
    }
}

struct ServerPairingVerifier {
    use_gui: bool,
    auto_accept: bool,
    expected_pin: Option<String>,
}

impl PairingVerifier for ServerPairingVerifier {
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
        println!("\n[CamBus Server Pairing] Client: {peer_name} | 6-digit SAS PIN: {sas_pin}");
        print!("Accept pairing? [y/N]: ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_ok() {
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        } else {
            false
        }
    }
}

/// Runs the CamBus Server daemon until quit or Ctrl+C.
pub async fn run_server_daemon(cfg: ServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    // Detect & ensure DirectShow DLL visibility when kernel driver isn't active.
    let dshow_status = detect_dshow_status();
    tracing::info!("DirectShow status: {}", dshow_status.summary_line());
    if cfg.auto_register_dshow
        && !dshow_status.ks_driver_present
        && (!dshow_status.is_x64_registered() || !dshow_status.is_x86_registered())
    {
        if dshow_status.x64_dll.is_some() {
            match register_dshow_dlls() {
                Ok(updated) => tracing::info!("Auto-registered DirectShow: {}", updated.summary_line()),
                Err(e) => tracing::warn!("Auto-register DirectShow skipped/failed: {e}"),
            }
        }
    }

    let store = DpapiStore::with_default_dir();
    let audit = AuditLogger::with_default_dir();
    let persisted = store.load_or_create_identity(&cfg.display_name)?;
    let identity = persisted.to_node_identity();

    let shm = Arc::new(Mutex::new(ShmWriter::open_or_create_default()?));
    {
        let guard = shm.lock().unwrap();
        guard.set_client_connected(false);
        guard.heartbeat(now_ms());
    }

    let signals = Arc::new(ServerSignals {
        quit: AtomicBool::new(false),
    });
    let mut tray = if cfg.no_tray {
        None
    } else {
        Some(ServerTrayController::start(
            Arc::clone(&signals) as Arc<dyn ServerTrayActions>,
        ))
    };

    let ctrl_c_sig = Arc::clone(&signals);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            ctrl_c_sig.quit.store(true, Ordering::Release);
        }
    });

    // Optional concurrency-checked headless Wi-Fi Direct publisher.
    let mut _wfd_guard: Option<WifiDirectPublisher> = None;
    if cfg.enable_wfd {
        let concurrency = check_wlan_concurrency();
        if concurrency.decision.is_allowed() {
            let _ = register_headless_custom_pairing();
            match WifiDirectPublisher::start(WifiDirectConfig {
                group_owner_intent: 15,
                ..Default::default()
            }) {
                Ok(pub_wfd) => {
                    tracing::info!("Wi-Fi Direct advertisement started (intent=15)");
                    _wfd_guard = Some(pub_wfd);
                }
                Err(e) => tracing::warn!("Wi-Fi Direct publisher failed: {e}"),
            }
        } else {
            tracing::warn!(
                "Wi-Fi Direct disabled to protect active STA internet: {:?}",
                concurrency.decision
            );
        }
    }

    let listener = ControlListener::bind_with_fallback(
        cfg.control_bind_addr(),
        identity.clone(),
        ControlTransportConfig {
            use_tls13: cfg.use_tls13,
            display_name: cfg.display_name.clone(),
        },
    )
    .await?;
    let actual_ctrl_port = listener.local_addr()?.port();
    tracing::info!(
        "Control listener bound on {} (media UDP:{}, discovery UDP:{})",
        listener.local_addr()?,
        cfg.media_port,
        cfg.discovery_port
    );

    // Discovery beacon broadcaster task.
    let beacon_stop = Arc::new(AtomicBool::new(false));
    let beacon_stop_task = Arc::clone(&beacon_stop);
    let beacon_id = identity.clone();
    let beacon_name = cfg.display_name.clone();
    let beacon_ctrl_port = actual_ctrl_port;
    let beacon_media_port = cfg.media_port;
    let beacon_disc_port = cfg.discovery_port;
    let beacon_task = tokio::spawn(async move {
        if let Ok(disc) = DiscoveryService::bind_with_fallback(0) {
            let beacon = build_signed_beacon(
                &beacon_id,
                beacon_name,
                beacon_ctrl_port,
                beacon_media_port,
                NodeRole::Server,
            );
            while !beacon_stop_task.load(Ordering::Acquire) {
                let loopback = [SocketAddr::new(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    beacon_disc_port,
                )];
                let _ = disc.send_beacon(&beacon, beacon_disc_port, &loopback).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });

    // Placeholder & heartbeat pump in its own task so `listener.accept()` is never cancelled mid-TLS-handshake.
    let in_session = Arc::new(AtomicBool::new(false));
    let placeholder_stop = Arc::clone(&beacon_stop);
    let placeholder_in_session = Arc::clone(&in_session);
    let placeholder_shm = Arc::clone(&shm);
    let placeholder_task = tokio::spawn(async move {
        let mut placeholder_idx = 0u32;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        while !placeholder_stop.load(Ordering::Acquire) {
            tick.tick().await;
            if placeholder_in_session.load(Ordering::Acquire) {
                continue;
            }
            let mut guard = placeholder_shm.lock().unwrap();
            guard.heartbeat(now_ms());
            let consumers = guard.effective_active_consumers(3000);
            if consumers > 0 {
                let (_, w, h, _, _, _) = guard.read_requested_format();
                let w = if w >= 320 { w } else { 1280 };
                let h = if h >= 240 { h } else { 720 };
                let _ = guard.publish_placeholder(w, h, "Waiting for CamBus Client...", placeholder_idx);
                placeholder_idx = placeholder_idx.wrapping_add(1);
            }
        }
    });

    while !signals.quit.load(Ordering::Acquire) {
        if let Some(ref t) = tray {
            let consumers = shm.lock().unwrap().effective_active_consumers(3000);
            t.update_status(ServerVisualState::WaitingForClient, "", "", consumers, 0.0, 0);
        }

        let mut trust_store = store.load_trust_store()?;
        let verifier = ServerPairingVerifier {
            use_gui: !cfg.no_tray,
            auto_accept: cfg.auto_accept_pairing,
            expected_pin: cfg.expected_sas_pin.clone(),
        };

        match listener.accept(Some(&store), &mut trust_store, &verifier).await {
            Ok(session) => {
                audit.record(&session.audit_metadata());
                let clean_peer = sanitize_display_name(&session.peer().display_name);
                tracing::info!(
                    "Accepted CamBus Client '{}' from {}",
                    clean_peer,
                    session.remote_addr()
                );
                in_session.store(true, Ordering::Release);
                if let Err(e) = run_server_session(
                    &cfg,
                    session,
                    Arc::clone(&shm),
                    Arc::clone(&signals),
                    tray.as_ref(),
                )
                .await
                {
                    tracing::warn!("Server session ended: {e}");
                }
                in_session.store(false, Ordering::Release);
                let guard = shm.lock().unwrap();
                guard.set_client_connected(false);
            }
            Err(e) => {
                let kind = match &e {
                    NetError::RateLimited { .. } => AuditEventKind::RateLimited,
                    _ => AuditEventKind::PairingRejected,
                };
                audit.record_simple(kind, format!("control accept failed: {e}"));
                tracing::warn!("Control accept error: {e}");
            }
        }
    }

    beacon_stop.store(true, Ordering::Release);
    beacon_task.abort();
    placeholder_task.abort();
    if let Some(ref mut t) = tray {
        t.shutdown();
    }
    Ok(())
}

async fn run_server_session(
    cfg: &ServerConfig,
    session: ControlSession,
    shm: Arc<Mutex<ShmWriter>>,
    signals: Arc<ServerSignals>,
    tray: Option<&ServerTrayController>,
) -> Result<(), Box<dyn std::error::Error>> {
    let peer_name = sanitize_display_name(&session.peer().display_name);
    let media_keys = session.media_keys().clone();
    let peer_media_hint = SocketAddr::new(session.remote_addr().ip(), cfg.media_port);

    let bound_media = BoundMediaSocket::bind_with_fallback(
        cfg.media_bind_addr(),
        Some(peer_media_hint),
    )?;
    tracing::info!("Server UDP media socket bound ({})", bound_media.qos_status().note);
    let udp_std_sock = bound_media.std_socket().try_clone()?;
    udp_std_sock.set_read_timeout(Some(Duration::from_millis(2)))?;
    let _bound_media = bound_media;

    {
        let guard = shm.lock().unwrap();
        guard.set_client_connected(true);
        guard.heartbeat(now_ms());
    }

    let (ctrl_tx, ctrl_rx) = session.split();
    let ctrl_tx = Arc::new(ctrl_tx);

    // Spawn dedicated decode + SHM writer thread reading directly from the UDP socket (zero heap alloc / zero channel hop).
    let (pli_tx, mut pli_rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    let metrics_snapshot = Arc::new(Mutex::new(ReceiverMetrics::default()));
    let metrics_thread = Arc::clone(&metrics_snapshot);
    let shm_worker = Arc::clone(&shm);
    let decode_stop = Arc::new(AtomicBool::new(false));
    let decode_stop_thread = Arc::clone(&decode_stop);

    let decode_handle = std::thread::Builder::new()
        .name("cambus-server-decode".into())
        .spawn(move || {
            let _mf = match MfRuntimeGuard::new() {
                Ok(g) => g,
                Err(e) => {
                    tracing::error!("Server MfRuntimeGuard failed: {e}");
                    return;
                }
            };
            let _exec = keep_system_awake().ok();
            let _thr = ProcessPowerThrottlingGuard::disable().ok();
            let _mm = boost_distribution_thread().ok();

            let d3d = D3d11Context::new_default().ok();
            let mut rx_pipe = match ServerMediaReceiver::new(
                &media_keys,
                d3d,
                H264DecoderConfig::default(),
            ) {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!("ServerMediaReceiver init failed: {e}");
                    return;
                }
            };

            let mut pkt_buf = [0u8; 2048];
            let mut batch_pkts: u32 = 0;
            while !decode_stop_thread.load(Ordering::Acquire) {
                match udp_std_sock.recv_from(&mut pkt_buf) {
                    Ok((n, _src)) => {
                        if let Ok(out) =
                            rx_pipe.process_datagram_shared(&pkt_buf[..n], &shm_worker, Instant::now())
                        {
                            if let Some(fid) = out.pli_frame_id {
                                let _ = pli_tx.send(fid);
                            }
                            batch_pkts = batch_pkts.saturating_add(1);
                            if out.decoded_frames > 0 || batch_pkts >= 16 {
                                *metrics_thread.lock().unwrap() = rx_pipe.metrics().clone();
                                batch_pkts = 0;
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if batch_pkts > 0 {
                            *metrics_thread.lock().unwrap() = rx_pipe.metrics().clone();
                            batch_pkts = 0;
                        }
                        if let Some(fid) = rx_pipe.poll_expired(Instant::now()) {
                            let _ = pli_tx.send(fid);
                        }
                    }
                    Err(_) => {
                        if decode_stop_thread.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
        })?;

    // Task 2: Forward PLI requests from decode thread to Client over TCP.
    let ctrl_tx_pli = Arc::clone(&ctrl_tx);
    let pli_task = tokio::spawn(async move {
        while let Some(frame_id) = pli_rx.recv().await {
            if ctrl_tx_pli.send(&ControlMsg::Pli { frame_id }).await.is_err() {
                break;
            }
        }
    });

    let mut prev_consumers = 0i32;
    let (mut last_fmt_seq, _, _, _, _, _) = shm.lock().unwrap().read_requested_format();
    let (mut last_props_seq, mut prev_props) = shm.lock().unwrap().read_control_props();
    let mut last_client_msg = Instant::now();
    let mut prev_decoded_frames = 0u64;
    let mut prev_fec_frames = 0u64;
    let mut prev_evicted_frames = 0u64;
    let mut placeholder_idx = 0u32;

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
                    tracing::debug!("Server control reader closed: {e}");
                    break;
                }
            }
        }
    });

    let mut poll_tick = tokio::time::interval(Duration::from_millis(20));
    let mut telemetry_tick = tokio::time::interval(Duration::from_millis(200));
    let mut hb_tick = tokio::time::interval(Duration::from_millis(500));

    loop {
        if signals.quit.load(Ordering::Acquire) {
            let _ = ctrl_tx
                .send(&ControlMsg::Kill {
                    reason: "Server shutting down".into(),
                })
                .await;
            break;
        }

        tokio::select! {
            _ = poll_tick.tick() => {
                let mut guard = shm.lock().unwrap();
                guard.heartbeat(now_ms());
                let consumers = guard.effective_active_consumers(3000);
                let (fmt_seq, req_w, req_h, req_fcc, req_fps_n, req_fps_d) = guard.read_requested_format();
                let (props_seq, cur_props) = guard.read_control_props();

                let w = if req_w >= 320 { req_w } else { 1280 };
                let h = if req_h >= 240 { req_h } else { 720 };
                let fps_n = if req_fps_n > 0 { req_fps_n } else { 30 };
                let fps_d = if req_fps_d > 0 { req_fps_d } else { 1 };
                let fmt = StreamFormat {
                    width: w,
                    height: h,
                    fps_num: fps_n,
                    fps_den: fps_d,
                    fourcc: if req_fcc != 0 { req_fcc } else { CAMBUS_FOURCC_NV12 },
                };

                let wake_evt = if consumers > 0 && prev_consumers <= 0 {
                    Some(ControlMsg::Wake(fmt))
                } else if consumers <= 0 && prev_consumers > 0 {
                    Some(ControlMsg::Sleep)
                } else {
                    None
                };

                let fmt_evt = if consumers > 0 && fmt_seq != last_fmt_seq {
                    last_fmt_seq = fmt_seq;
                    Some(ControlMsg::SetFormat(fmt))
                } else {
                    last_fmt_seq = fmt_seq;
                    None
                };

                let prop_evts = if props_seq != last_props_seq {
                    last_props_seq = props_seq;
                    let diffs = diff_control_props(&prev_props, &cur_props);
                    prev_props = cur_props;
                    diffs
                } else {
                    Vec::new()
                };

                if consumers > 0 {
                    let rx_now = metrics_snapshot.lock().unwrap().decoded_frames;
                    if rx_now == 0 || last_client_msg.elapsed() > Duration::from_millis(1500) {
                        let label = if last_client_msg.elapsed() > Duration::from_millis(1500) {
                            "Client Disconnected - Reconnecting..."
                        } else {
                            "Connecting Remote Camera..."
                        };
                        let _ = guard.publish_placeholder(w, h, label, placeholder_idx);
                        placeholder_idx = placeholder_idx.wrapping_add(1);
                    }
                }
                prev_consumers = consumers;
                drop(guard);

                if let Some(m) = wake_evt {
                    if ctrl_tx.send(&m).await.is_err() {
                        break;
                    }
                }
                if let Some(m) = fmt_evt {
                    if ctrl_tx.send(&m).await.is_err() {
                        break;
                    }
                }
                for (prop, value, auto_flag) in prop_evts {
                    if ctrl_tx.send(&ControlMsg::PropSet { prop, value, auto_flag }).await.is_err() {
                        break;
                    }
                }
            }
            _ = telemetry_tick.tick() => {
                let m = metrics_snapshot.lock().unwrap().clone();
                let df = m.decoded_frames.saturating_sub(prev_decoded_frames);
                let ff = m.fec_recovered_frames.saturating_sub(prev_fec_frames);
                let ef = m.evicted_frames.saturating_sub(prev_evicted_frames);
                prev_decoded_frames = m.decoded_frames;
                prev_fec_frames = m.fec_recovered_frames;
                prev_evicted_frames = m.evicted_frames;

                let total_window = (df + ef).max(1) as f32;
                let loss_pct = (ef as f32 / total_window) * 100.0;
                let fec_pct = (ff as f32 / total_window) * 100.0;
                let rx_fps = (df as f32) * 5.0; // 200ms window -> Hz
                let bitrate_kbps = ((m.bytes_rx * 8) / 1000).min(u32::MAX as u64) as u32;

                let stats = TelemetryStats {
                    pkt_loss_pct: loss_pct,
                    rtt_ms: 2.0,
                    jitter_ms: 0.5,
                    fec_recovered_pct: fec_pct,
                    rx_fps,
                    bitrate_kbps,
                };

                {
                    let mut guard = shm.lock().unwrap();
                    guard.update_telemetry(
                        (stats.rtt_ms * 1000.0) as u32,
                        stats.bitrate_kbps,
                        m.evicted_frames as u32,
                    );
                }

                if let Some(t) = tray {
                    let st = if prev_consumers > 0 {
                        ServerVisualState::Streaming
                    } else {
                        ServerVisualState::ClientIdle
                    };
                    let hdr = shm.lock().unwrap();
                    let res = format!("{}x{}", hdr.header().active_width, hdr.header().active_height);
                    drop(hdr);
                    t.update_status(st, &peer_name, &res, prev_consumers, stats.rtt_ms, stats.bitrate_kbps);
                }

                if ctrl_tx.send(&ControlMsg::Telemetry(stats)).await.is_err() {
                    break;
                }
            }
            _ = hb_tick.tick() => {
                if ctrl_tx.send(&ControlMsg::Heartbeat { timestamp_us: now_us() }).await.is_err() {
                    break;
                }
                if last_client_msg.elapsed() > Duration::from_secs(4) {
                    tracing::warn!("Client control heartbeat timed out (>4s)");
                    break;
                }
            }
            msg_opt = ctrl_in_rx.recv() => {
                let msg = match msg_opt {
                    Some(m) => m,
                    None => {
                        tracing::info!("Control channel closed by Client");
                        break;
                    }
                };
                last_client_msg = Instant::now();
                match msg {
                    ControlMsg::Caps(caps) => {
                        let shm_caps: Vec<ShmFormatCap> = caps
                            .into_iter()
                            .map(|c| ShmFormatCap {
                                width: c.width,
                                height: c.height,
                                fps_num: c.fps_num,
                                fps_den: c.fps_den,
                                fourcc: c.fourcc,
                                flags: 0,
                            })
                            .collect();
                        shm.lock().unwrap().set_caps(&shm_caps);
                    }
                    ControlMsg::PropValue { prop, value, auto_flag, .. } => {
                        let mut guard = shm.lock().unwrap();
                        let (_, mut cur) = guard.read_control_props();
                        apply_prop_to_shm(&mut cur, prop, value, auto_flag);
                        guard.write_control_props(&cur);
                        prev_props = cur;
                    }
                    ControlMsg::Kill { reason } => {
                        let clean_reason = sanitize_display_name(&reason);
                        tracing::warn!("Client killed stream: {clean_reason}");
                        let mut guard = shm.lock().unwrap();
                        let _ = guard.publish_placeholder(1280, 720, "Camera Killed by Client", placeholder_idx);
                        break;
                    }
                    ControlMsg::Heartbeat { .. } | ControlMsg::Ack { .. } => {}
                    _ => {}
                }
            }
        }
    }

    decode_stop.store(true, Ordering::Release);
    ctrl_reader_task.abort();
    pli_task.abort();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = decode_handle.join();
    })
    .await;
    Ok(())
}

pub fn diff_control_props(prev: &ShmControlProps, cur: &ShmControlProps) -> Vec<(CameraPropId, i32, bool)> {
    let mut diffs = Vec::new();
    let checks: [(&str, CameraPropId, i32, i32, bool, bool); 17] = [
        ("brightness", CameraPropId::Brightness, prev.brightness, cur.brightness, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_BRIGHTNESS) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_BRIGHTNESS) != 0),
        ("contrast", CameraPropId::Contrast, prev.contrast, cur.contrast, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_CONTRAST) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_CONTRAST) != 0),
        ("hue", CameraPropId::Hue, prev.hue, cur.hue, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_HUE) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_HUE) != 0),
        ("saturation", CameraPropId::Saturation, prev.saturation, cur.saturation, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_SATURATION) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_SATURATION) != 0),
        ("sharpness", CameraPropId::Sharpness, prev.sharpness, cur.sharpness, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_SHARPNESS) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_SHARPNESS) != 0),
        ("gamma", CameraPropId::Gamma, prev.gamma, cur.gamma, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_GAMMA) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_GAMMA) != 0),
        ("wb", CameraPropId::WhiteBalance, prev.white_balance, cur.white_balance, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_WHITE_BALANCE) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_WHITE_BALANCE) != 0),
        ("bl", CameraPropId::BacklightComp, prev.backlight_comp, cur.backlight_comp, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_BACKLIGHT) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_BACKLIGHT) != 0),
        ("gain", CameraPropId::Gain, prev.gain, cur.gain, (prev.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_GAIN) != 0, (cur.proc_amp_auto_mask & CAMBUS_PROCAMP_AUTO_GAIN) != 0),
        ("exposure", CameraPropId::Exposure, prev.exposure, cur.exposure, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_EXPOSURE) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_EXPOSURE) != 0),
        ("focus", CameraPropId::Focus, prev.focus, cur.focus, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_FOCUS) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_FOCUS) != 0),
        ("zoom", CameraPropId::Zoom, prev.zoom, cur.zoom, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_ZOOM) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_ZOOM) != 0),
        ("pan", CameraPropId::Pan, prev.pan, cur.pan, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_PAN) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_PAN) != 0),
        ("tilt", CameraPropId::Tilt, prev.tilt, cur.tilt, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_TILT) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_TILT) != 0),
        ("roll", CameraPropId::Roll, prev.roll, cur.roll, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_ROLL) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_ROLL) != 0),
        ("iris", CameraPropId::Iris, prev.iris, cur.iris, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_IRIS) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_AUTO_IRIS) != 0),
        ("llc", CameraPropId::LowLightComp, prev.low_light_comp, cur.low_light_comp, (prev.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_LOW_LIGHT_COMP) != 0, (cur.cam_ctrl_auto_mask & CAMBUS_CAMCTRL_LOW_LIGHT_COMP) != 0),
    ];

    for (_, id, old_v, new_v, old_a, new_a) in checks {
        if old_v != new_v || old_a != new_a {
            diffs.push((id, new_v, new_a));
        }
    }
    diffs
}

pub fn apply_prop_to_shm(
    props: &mut ShmControlProps,
    prop: CameraPropId,
    value: i32,
    auto_flag: bool,
) {
    let set_mask = |mask: &mut u32, bit: u32, on: bool| {
        if on {
            *mask |= bit;
        } else {
            *mask &= !bit;
        }
    };
    match prop {
        CameraPropId::Brightness => {
            props.brightness = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_BRIGHTNESS, auto_flag);
        }
        CameraPropId::Contrast => {
            props.contrast = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_CONTRAST, auto_flag);
        }
        CameraPropId::Hue => {
            props.hue = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_HUE, auto_flag);
        }
        CameraPropId::Saturation => {
            props.saturation = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_SATURATION, auto_flag);
        }
        CameraPropId::Sharpness => {
            props.sharpness = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_SHARPNESS, auto_flag);
        }
        CameraPropId::Gamma => {
            props.gamma = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_GAMMA, auto_flag);
        }
        CameraPropId::WhiteBalance => {
            props.white_balance = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_WHITE_BALANCE, auto_flag);
        }
        CameraPropId::BacklightComp => {
            props.backlight_comp = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_BACKLIGHT, auto_flag);
        }
        CameraPropId::Gain => {
            props.gain = value;
            set_mask(&mut props.proc_amp_auto_mask, CAMBUS_PROCAMP_AUTO_GAIN, auto_flag);
        }
        CameraPropId::Exposure => {
            props.exposure = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_EXPOSURE, auto_flag);
        }
        CameraPropId::Focus => {
            props.focus = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_FOCUS, auto_flag);
        }
        CameraPropId::Zoom => {
            props.zoom = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_ZOOM, auto_flag);
        }
        CameraPropId::Pan => {
            props.pan = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_PAN, auto_flag);
        }
        CameraPropId::Tilt => {
            props.tilt = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_TILT, auto_flag);
        }
        CameraPropId::Roll => {
            props.roll = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_ROLL, auto_flag);
        }
        CameraPropId::Iris => {
            props.iris = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_AUTO_IRIS, auto_flag);
        }
        CameraPropId::LowLightComp => {
            props.low_light_comp = value;
            set_mask(&mut props.cam_ctrl_auto_mask, CAMBUS_CAMCTRL_LOW_LIGHT_COMP, auto_flag);
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}
