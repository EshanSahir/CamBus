use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cambus_client::packetize_access_unit;
use cambus_media::capture::CameraCaptureSession;
use cambus_media::{
    generate_synthetic_nv12, nv12_mae, D3d11Context, H264DecoderConfig, H264Encoder,
    H264EncoderConfig, MfRuntimeGuard, Nv12Frame, RateControlMode,
};
use cambus_net::control::AutoAcceptPairing;
use cambus_net::{
    boost_distribution_thread, connect_control, keep_system_awake, BoundMediaSocket,
    ControlListener, ControlTransportConfig, ProcessPowerThrottlingGuard, TrustStore,
};
use cambus_proto::{
    Direction, FecProfile, MediaCipher, NodeIdentity, SessionMediaKeys,
};
use cambus_server::{ReceiverMetrics, ServerMediaReceiver};
use cambus_shm::{
    ShmMappingNames, ShmReader, ShmWriter, CAMBUS_DEFAULT_MAX_SLOT_BYTES, CAMBUS_FOURCC_NV12,
};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct LoopbackOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames: usize,
    pub warmup_frames: usize,
    pub pace_to_fps: bool,
    pub duration_secs: Option<u64>,
    pub bitrate_bps: u32,
    pub random_loss_pct: f64,
    pub burst_drop_len: usize,
    pub burst_every_n_frames: usize,
    pub fec_profile: FecProfile,
    pub prefer_physical_capture: bool,
    pub force_software_codecs: bool,
}

impl Default for LoopbackOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            frames: 90,
            warmup_frames: 5,
            pace_to_fps: false,
            duration_secs: None,
            bitrate_bps: 4_000_000,
            random_loss_pct: 5.0,
            burst_drop_len: 3,
            burst_every_n_frames: 25,
            fec_profile: FecProfile::LossyWifi,
            prefer_physical_capture: false,
            force_software_codecs: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LoopbackReport {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames_submitted: usize,
    pub frames_decoded_shm: usize,
    pub packets_sent: u64,
    pub packets_dropped_simulated: u64,
    pub packets_received: u64,
    pub fec_recovered_frames: u64,
    pub evicted_incomplete_frames: u64,
    pub pli_triggered: u64,
    pub max_in_flight_frames: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
    pub mean_mae: f64,
    pub encoder_backend: String,
    pub encoder_is_hardware: bool,
    pub decoder_backend: String,
    pub decoder_is_hardware: bool,
    pub start_rss_mb: f64,
    pub peak_rss_mb: f64,
    pub end_rss_mb: f64,
    pub receiver_metrics: ReceiverMetricsSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReceiverMetricsSummary {
    pub packets_rx: u64,
    pub dropped_auth: u64,
    pub dropped_replay: u64,
    pub dropped_late: u64,
    pub duplicate_shards: u64,
    pub fec_recovered_frames: u64,
    pub evicted_frames: u64,
    pub decoded_frames: u64,
    pub shm_published_frames: u64,
}

impl From<&ReceiverMetrics> for ReceiverMetricsSummary {
    fn from(m: &ReceiverMetrics) -> Self {
        Self {
            packets_rx: m.packets_rx,
            dropped_auth: m.dropped_auth,
            dropped_replay: m.dropped_replay,
            dropped_late: m.dropped_late,
            duplicate_shards: m.duplicate_shards,
            fec_recovered_frames: m.fec_recovered_frames,
            evicted_frames: m.evicted_frames,
            decoded_frames: m.decoded_frames,
            shm_published_frames: m.shm_published_frames,
        }
    }
}

/// Deterministic xorshift64 PRNG for repeatable 5% random + burst drop simulation.
struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_pct(&mut self) -> f64 {
        ((self.next_u64() % 10_000) as f64) / 100.0
    }
}

pub fn unique_shm_names(tag: &str) -> ShmMappingNames {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    ShmMappingNames {
        ring_name: format!("Local\\CamBusRing_{tag}_{pid}_{nanos}"),
        wake_event_name: format!("Local\\CamBusWakeEvent_{tag}_{pid}_{nanos}"),
        frame_event_name: format!("Local\\CamBusFrameEvent_{tag}_{pid}_{nanos}"),
    }
}

/// Performs a genuine TCP TLS 1.3 + `Noise_IK` handshake over loopback to derive `SessionMediaKeys`.
pub async fn derive_loopback_noise_keys() -> Result<SessionMediaKeys, String> {
    let srv_id = NodeIdentity::generate();
    let cli_id = NodeIdentity::generate();
    let listener = ControlListener::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        srv_id,
        ControlTransportConfig {
            use_tls13: true,
            display_name: "Loopback-Server".into(),
        },
    )
    .await
    .map_err(|e| format!("ControlListener::bind: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;

    let mut srv_trust = TrustStore::default();
    let srv_task = tokio::spawn(async move {
        listener
            .accept(None, &mut srv_trust, &AutoAcceptPairing)
            .await
    });

    let cli_sess = connect_control(
        addr,
        &cli_id,
        &ControlTransportConfig {
            use_tls13: true,
            display_name: "Loopback-Client".into(),
        },
        None,
        None,
        None,
        &AutoAcceptPairing,
    )
    .await
    .map_err(|e| format!("connect_control: {e}"))?;

    let srv_sess = srv_task
        .await
        .map_err(|e| format!("srv_task join: {e}"))?
        .map_err(|e| format!("listener.accept: {e}"))?;

    assert_eq!(cli_sess.media_keys(), srv_sess.media_keys());
    Ok(cli_sess.media_keys().clone())
}

pub fn run_loopback_benchmark(opts: &LoopbackOptions) -> Result<LoopbackReport, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    let media_keys = rt.block_on(derive_loopback_noise_keys())?;

    let _mf = MfRuntimeGuard::new().map_err(|e| format!("MfRuntimeGuard: {e}"))?;
    let _exec_guard = keep_system_awake().ok();
    let _throttle_guard = ProcessPowerThrottlingGuard::disable().ok();
    let _mmcss_guard = boost_distribution_thread().ok();
    let d3d_enc = if opts.force_software_codecs {
        None
    } else {
        D3d11Context::new_default().ok()
    };
    let d3d_dec = if opts.force_software_codecs {
        None
    } else {
        D3d11Context::new_default().ok()
    };

    let mut physical_cam = if opts.prefer_physical_capture {
        CameraCaptureSession::open(
            None,
            opts.width,
            opts.height,
            opts.fps,
            d3d_enc.clone(),
            true,
        )
        .ok()
    } else {
        None
    };

    let enc_cfg = H264EncoderConfig {
        width: opts.width,
        height: opts.height,
        fps: opts.fps,
        bitrate_bps: opts.bitrate_bps,
        rate_control: RateControlMode::Cbr,
        prefer_intra_refresh: true,
        intra_refresh_frames: 12,
        gop_seconds: 2,
        force_software: opts.force_software_codecs,
    };
    let mut encoder =
        H264Encoder::new(d3d_enc, enc_cfg).map_err(|e| format!("H264Encoder::new: {e}"))?;

    let dec_cfg = H264DecoderConfig {
        width: opts.width,
        height: opts.height,
        fps: opts.fps,
        force_software: opts.force_software_codecs,
    };
    let mut receiver = ServerMediaReceiver::new(&media_keys, d3d_dec, dec_cfg)
        .map_err(|e| format!("ServerMediaReceiver::new: {e}"))?;

    let shm_names = unique_shm_names("e2e");
    let mut shm_writer = ShmWriter::open_or_create(&shm_names, CAMBUS_DEFAULT_MAX_SLOT_BYTES)
        .map_err(|e| format!("ShmWriter::open_or_create: {e}"))?;
    let mut shm_reader =
        ShmReader::open(&shm_names).map_err(|e| format!("ShmReader::open: {e}"))?;
    shm_reader.acquire_consumer();

    // Bind real UDP loopback sockets via BoundMediaSocket (bind() before qWave).
    let rx_bound = BoundMediaSocket::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        None,
    )
    .map_err(|e| format!("BoundMediaSocket::bind(rx): {e}"))?;
    let rx_addr = rx_bound
        .local_addr()
        .map_err(|e| format!("rx local_addr: {e}"))?;
    let tx_bound = BoundMediaSocket::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Some(rx_addr),
    )
    .map_err(|e| format!("BoundMediaSocket::bind(tx): {e}"))?;

    let rx_sock: &UdpSocket = rx_bound.std_socket();
    let tx_sock: &UdpSocket = tx_bound.std_socket();
    rx_sock
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;

    let cipher = MediaCipher::from_session_keys(&media_keys, Direction::ClientToServer);
    let mut rng = XorShift64(0x5EED_CAFE_BABE_1234);

    let start_rss = current_process_rss_bytes();
    let mut peak_rss = start_rss;
    let bench_start = Instant::now();

    let mut latencies_ms = Vec::with_capacity(opts.frames);
    let mut mae_samples = Vec::new();
    let mut packets_sent = 0u64;
    let mut packets_dropped_sim = 0u64;
    let mut pli_triggered = 0u64;
    let mut frames_decoded_shm = 0usize;
    let mut last_shm_counter = shm_reader
        .header()
        .frame_counter
        .load(std::sync::atomic::Ordering::Acquire);
    let mut shm_buf = Vec::new();
    let mut udp_buf = vec![0u8; 2048];
    let mut frame_idx = 0usize;
    let mut wire_frame_id = 1u32;
    let total_target_frames = opts.warmup_frames + opts.frames;
    let frame_interval = Duration::from_secs_f64(1.0 / opts.fps.max(1) as f64);
    let mut next_pace_tick = Instant::now();

    loop {
        if let Some(secs) = opts.duration_secs {
            if bench_start.elapsed() >= Duration::from_secs(secs) {
                break;
            }
        } else if frame_idx >= total_target_frames {
            break;
        }

        if opts.pace_to_fps {
            let now = Instant::now();
            if now < next_pace_tick {
                std::thread::sleep(next_pace_tick - now);
            }
            next_pace_tick = Instant::now() + frame_interval;
        }

        let pts_us = (frame_idx as u64) * (1_000_000 / opts.fps.max(1) as u64);

        let (src_nv12_opt, t_frame_start, aus) = if let Some(ref mut cam) = physical_cam {
            let t0 = Instant::now();
            match cam.read_frame() {
                Ok(Some(captured)) => {
                    let enc_res = if let Some(ref tex) = captured.gpu_texture {
                        encoder.encode_texture(tex, captured.pts_us)
                    } else if let Some(ref nv12) = captured.cpu_nv12 {
                        encoder.encode_nv12(nv12)
                    } else {
                        Ok(Vec::new())
                    };
                    (captured.cpu_nv12, t0, enc_res.map_err(|e| format!("encode: {e}"))?)
                }
                _ => {
                    let f = generate_synthetic_nv12(opts.width, opts.height, frame_idx as u64, pts_us);
                    let t0 = Instant::now();
                    let enc = encoder
                        .encode_nv12(&f)
                        .map_err(|e| format!("encode synthetic: {e}"))?;
                    (Some(f), t0, enc)
                }
            }
        } else {
            let f = generate_synthetic_nv12(opts.width, opts.height, frame_idx as u64, pts_us);
            let t0 = Instant::now();
            let enc = encoder
                .encode_nv12(&f)
                .map_err(|e| format!("encode synthetic: {e}"))?;
            (Some(f), t0, enc)
        };

        for au in aus {
            let fid = wire_frame_id;
            wire_frame_id = wire_frame_id.wrapping_add(1).max(1);
            let packets = packetize_access_unit(fid, &au, opts.fec_profile, &cipher)
                .map_err(|e| format!("packetize: {e}"))?;

            let burst_this_frame = opts.random_loss_pct > 0.0
                && opts.burst_drop_len > 0
                && opts.burst_every_n_frames > 0
                && (frame_idx % opts.burst_every_n_frames == 5)
                && packets.len() > opts.burst_drop_len + 2;
            let burst_start = if burst_this_frame { 1usize } else { usize::MAX };
            let burst_end = burst_start.saturating_add(opts.burst_drop_len);

            for (p_idx, pkt) in packets.iter().enumerate() {
                packets_sent += 1;
                let drop_burst = p_idx >= burst_start && p_idx < burst_end;
                let drop_random = opts.random_loss_pct > 0.0 && rng.next_pct() < opts.random_loss_pct;
                if drop_burst || drop_random {
                    packets_dropped_sim += 1;
                    continue;
                }
                tx_sock
                    .send_to(pkt, rx_addr)
                    .map_err(|e| format!("udp send_to: {e}"))?;
            }
        }

        // Drain UDP socket on server side & push into ServerMediaReceiver -> ShmWriter.
        let drain_deadline = Instant::now() + Duration::from_millis(2);
        loop {
            match rx_sock.recv_from(&mut udp_buf) {
                Ok((n, _)) => {
                    let out = receiver
                        .process_datagram(
                            &udp_buf[..n],
                            &mut shm_writer,
                            Some((opts.width, opts.height)),
                            Instant::now(),
                        )
                        .map_err(|e| format!("process_datagram: {e}"))?;

                    if out.pli_frame_id.is_some() {
                        pli_triggered += 1;
                        let _ = encoder.force_keyframe();
                    }

                    if out.decoded_frames > 0 {
                        if let Ok(Some(view)) =
                            shm_reader.read_latest_frame(&mut last_shm_counter, &mut shm_buf)
                        {
                            assert_eq!(view.meta.fourcc, CAMBUS_FOURCC_NV12);
                            assert_eq!(view.meta.width, opts.width);
                            assert_eq!(view.meta.height, opts.height);
                            assert_eq!(view.meta.stride, opts.width);
                            frames_decoded_shm += 1;
                            if frame_idx >= opts.warmup_frames {
                                latencies_ms.push(t_frame_start.elapsed().as_secs_f64() * 1000.0);
                            }

                            if frame_idx < 30 {
                                if let Some(ref src) = src_nv12_opt {
                                    if let Ok(dec_frame) =
                                        Nv12Frame::new(opts.width, opts.height, pts_us, shm_buf.clone())
                                    {
                                        if let Some(mae) = nv12_mae(src, &dec_frame) {
                                            mae_samples.push(mae);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if receiver.in_flight_count() == 0 || Instant::now() >= drain_deadline {
                        break;
                    }
                    std::thread::yield_now();
                }
                Err(e) => return Err(format!("udp recv_from: {e}")),
            }
        }

        if let Some(_dropped) = receiver.poll_expired(Instant::now()) {
            pli_triggered += 1;
            let _ = encoder.force_keyframe();
        }

        if frame_idx % 20 == 0 {
            peak_rss = peak_rss.max(current_process_rss_bytes());
        }
        frame_idx += 1;
    }

    // Flush any final frames.
    if let Ok(tail) = encoder.flush() {
        for au in tail {
            let fid = wire_frame_id;
            wire_frame_id = wire_frame_id.wrapping_add(1).max(1);
            if let Ok(packets) = packetize_access_unit(fid, &au, opts.fec_profile, &cipher) {
                for pkt in packets {
                    packets_sent += 1;
                    let _ = tx_sock.send_to(&pkt, rx_addr);
                }
            }
        }
        while let Ok((n, _)) = rx_sock.recv_from(&mut udp_buf) {
            if let Ok(out) = receiver.process_datagram(
                &udp_buf[..n],
                &mut shm_writer,
                Some((opts.width, opts.height)),
                Instant::now(),
            ) {
                if out.decoded_frames > 0 {
                    if let Ok(Some(_)) =
                        shm_reader.read_latest_frame(&mut last_shm_counter, &mut shm_buf)
                    {
                        frames_decoded_shm += 1;
                    }
                }
            }
        }
    }

    shm_reader.release_consumer();
    let end_rss = current_process_rss_bytes();
    peak_rss = peak_rss.max(end_rss);

    latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50_ms = percentile(&latencies_ms, 0.50);
    let p95_ms = percentile(&latencies_ms, 0.95);
    let p99_ms = percentile(&latencies_ms, 0.99);
    let max_ms = latencies_ms.last().copied().unwrap_or(0.0);
    let mean_ms = if latencies_ms.is_empty() {
        0.0
    } else {
        latencies_ms.iter().sum::<f64>() / latencies_ms.len() as f64
    };
    let mean_mae = if mae_samples.is_empty() {
        0.0
    } else {
        mae_samples.iter().sum::<f64>() / mae_samples.len() as f64
    };

    let m = receiver.metrics().clone();

    Ok(LoopbackReport {
        width: opts.width,
        height: opts.height,
        fps: opts.fps,
        frames_submitted: frame_idx,
        frames_decoded_shm,
        packets_sent,
        packets_dropped_simulated: packets_dropped_sim,
        packets_received: m.packets_rx,
        fec_recovered_frames: m.fec_recovered_frames,
        evicted_incomplete_frames: m.evicted_frames,
        pli_triggered,
        max_in_flight_frames: m.max_in_flight_seen,
        p50_ms,
        p95_ms,
        p99_ms,
        max_ms,
        mean_ms,
        mean_mae,
        encoder_backend: encoder.backend_name().to_string(),
        encoder_is_hardware: encoder.is_hardware(),
        decoder_backend: receiver.decoder_backend().to_string(),
        decoder_is_hardware: receiver.decoder_is_hardware(),
        start_rss_mb: start_rss as f64 / (1024.0 * 1024.0),
        peak_rss_mb: peak_rss as f64 / (1024.0 * 1024.0),
        end_rss_mb: end_rss as f64 / (1024.0 * 1024.0),
        receiver_metrics: ReceiverMetricsSummary::from(&m),
    })
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub fn current_process_rss_bytes() -> usize {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    if ok.is_ok() {
        counters.WorkingSetSize
    } else {
        0
    }
}
