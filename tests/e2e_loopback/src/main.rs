use cambus_proto::FecProfile;
use e2e_loopback::{run_loopback_benchmark, LoopbackOptions};

fn main() {
    let mut opts = LoopbackOptions {
        pace_to_fps: true,
        warmup_frames: 5,
        ..Default::default()
    };
    let mut json_out = false;
    let mut max_p95_ms: Option<f64> = Some(20.0);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--width" => opts.width = args.next().unwrap().parse().unwrap(),
            "--height" => opts.height = args.next().unwrap().parse().unwrap(),
            "--fps" => opts.fps = args.next().unwrap().parse().unwrap(),
            "--frames" => opts.frames = args.next().unwrap().parse().unwrap(),
            "--warmup" => opts.warmup_frames = args.next().unwrap().parse().unwrap(),
            "--unpaced" => opts.pace_to_fps = false,
            "--seconds" => opts.duration_secs = Some(args.next().unwrap().parse().unwrap()),
            "--bitrate-kbps" => opts.bitrate_bps = args.next().unwrap().parse::<u32>().unwrap() * 1000,
            "--loss-pct" => opts.random_loss_pct = args.next().unwrap().parse().unwrap(),
            "--burst" => opts.burst_drop_len = args.next().unwrap().parse().unwrap(),
            "--capture" => opts.prefer_physical_capture = true,
            "--software" => opts.force_software_codecs = true,
            "--fec-gbe" => opts.fec_profile = FecProfile::GbE,
            "--fec-normal" => opts.fec_profile = FecProfile::NormalWifi,
            "--fec-lossy" => opts.fec_profile = FecProfile::LossyWifi,
            "--max-p95-ms" => max_p95_ms = Some(args.next().unwrap().parse().unwrap()),
            "--no-assert-p95" => max_p95_ms = None,
            "--json" => json_out = true,
            "-h" | "--help" => {
                println!(
                    "Usage: e2e_loopback [--width W] [--height H] [--fps F] [--frames N] [--seconds S] [--loss-pct P] [--burst B] [--capture] [--software] [--json]"
                );
                return;
            }
            other => {
                eprintln!("Unknown option: {other}");
                std::process::exit(2);
            }
        }
    }

    let report = match run_loopback_benchmark(&opts) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("e2e_loopback failed: {e}");
            std::process::exit(1);
        }
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        println!(
            "CamBus E2E Loopback {}x{}@{} | enc={} (hw={}) | dec={} (hw={})",
            report.width,
            report.height,
            report.fps,
            report.encoder_backend,
            report.encoder_is_hardware,
            report.decoder_backend,
            report.decoder_is_hardware
        );
        println!(
            "  frames: submitted={} decoded_shm={} | pkts: tx={} dropped_sim={} rx={}",
            report.frames_submitted,
            report.frames_decoded_shm,
            report.packets_sent,
            report.packets_dropped_simulated,
            report.packets_received
        );
        println!(
            "  FEC recovered={} | evicted={} | PLI={} | max_in_flight={}",
            report.fec_recovered_frames,
            report.evicted_incomplete_frames,
            report.pli_triggered,
            report.max_in_flight_frames
        );
        println!(
            "  latency(ms): p50={:.2} p95={:.2} p99={:.2} max={:.2} mean={:.2} | MAE={:.2}",
            report.p50_ms,
            report.p95_ms,
            report.p99_ms,
            report.max_ms,
            report.mean_ms,
            report.mean_mae
        );
        println!(
            "  memory(MB): start={:.2} peak={:.2} end={:.2}",
            report.start_rss_mb, report.peak_rss_mb, report.end_rss_mb
        );
    }

    assert!(
        report.max_in_flight_frames <= 2,
        "queue exceeded 2-frame bound: {}",
        report.max_in_flight_frames
    );
    if let Some(limit) = max_p95_ms {
        if report.p95_ms > limit {
            eprintln!(
                "FAIL: p95 latency {:.2} ms exceeded limit {:.2} ms",
                report.p95_ms, limit
            );
            std::process::exit(3);
        }
    }
}
