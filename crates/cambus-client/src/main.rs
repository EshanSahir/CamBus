use cambus_client::config::{ClientAction, ClientConfig};
use cambus_client::runtime::{
    collect_diagnostics_bundle, harden_process_dll_search, show_already_running_dialog,
    unpair_all_peers, AuditLogger, ConsentStore, RuntimeError, SingleInstanceGuard,
    CLIENT_SINGLE_INSTANCE_MUTEX,
};
use cambus_client::{init_simple_logging, run_client_daemon};
use cambus_media::capture::enumerate_capture_devices;
use cambus_media::d3d11::enumerate_dxgi_adapters;
use cambus_media::MfRuntimeGuard;
use cambus_net::{
    check_for_update, check_wlan_concurrency, default_updates_dir, download_and_verify_update,
    enumerate_adapters, launch_silent_installer, DpapiStore,
};

fn main() {
    harden_process_dll_search();
    init_simple_logging();

    let cfg = match ClientConfig::from_args(std::env::args()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}\n\n{}", ClientConfig::usage());
            std::process::exit(2);
        }
    };

    match cfg.action {
        ClientAction::Help => {
            println!("{}", ClientConfig::usage());
        }
        ClientAction::ListCameras => {
            if let Err(e) = print_cameras() {
                eprintln!("Failed to enumerate cameras: {e}");
                std::process::exit(1);
            }
        }
        ClientAction::Status => {
            print_status(&cfg);
        }
        ClientAction::Diagnostics => {
            print_diagnostics(&cfg);
        }
        ClientAction::UnpairAll => {
            let store = DpapiStore::with_default_dir();
            let audit = AuditLogger::with_default_dir();
            match unpair_all_peers(&store, &audit) {
                Ok(n) => println!("Revoked {n} paired server(s) from {}", store.peers_path().display()),
                Err(e) => {
                    eprintln!("Failed to unpair peers: {e}");
                    std::process::exit(1);
                }
            }
        }
        ClientAction::CheckUpdate => {
            run_check_update_cli();
        }
        ClientAction::Update => {
            run_self_update_cli();
        }
        ClientAction::Run => {
            let _single_instance = match SingleInstanceGuard::acquire(CLIENT_SINGLE_INSTANCE_MUTEX)
            {
                Ok(g) => g,
                Err(RuntimeError::AlreadyRunning(name)) => {
                    eprintln!("Error: CamBus Client is already running (mutex {name}).");
                    if !cfg.no_tray {
                        show_already_running_dialog("CamBus Client");
                    }
                    std::process::exit(3);
                }
                Err(e) => {
                    eprintln!("Failed to acquire single-instance mutex: {e}");
                    std::process::exit(1);
                }
            };

            let consent = ConsentStore::with_default_dir();
            if let Err(e) = consent.ensure_consent(cfg.accept_terms, !cfg.no_tray) {
                eprintln!("Consent required: {e}");
                std::process::exit(4);
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            if let Err(e) = rt.block_on(run_client_daemon(cfg)) {
                eprintln!("cambus-client exited with error: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn print_cameras() -> Result<(), Box<dyn std::error::Error>> {
    let _mf = MfRuntimeGuard::new()?;
    let devices = enumerate_capture_devices()?;
    if devices.is_empty() {
        println!("No physical video capture devices found (use --synthetic for test mode).");
        return Ok(());
    }
    for (idx, dev) in devices.iter().enumerate() {
        println!("[{idx}] {} ({})", dev.friendly_name, dev.symbolic_link);
        for cap in &dev.capabilities {
            println!(
                "    - {}x{} @ {:.2} fps ({})",
                cap.width,
                cap.height,
                cap.fps,
                cap.subtype.name()
            );
        }
    }
    Ok(())
}

fn print_status(cfg: &ClientConfig) {
    let store = DpapiStore::with_default_dir();
    println!("DPAPI Store: {}", store.base_dir().display());
    match store.load_or_create_identity(&cfg.display_name) {
        Ok(id) => println!(
            "Identity: '{}' (device_id={:02x?})",
            id.display_name,
            &id.device_id[..4]
        ),
        Err(e) => println!("Identity error: {e}"),
    }
    match store.load_trust_store() {
        Ok(ts) => {
            println!("Trusted Peers: {}", ts.peers.len());
            for p in &ts.peers {
                println!("  - {} (device_id={:02x?})", p.display_name, &p.device_id[..4]);
            }
        }
        Err(e) => println!("TrustStore error: {e}"),
    }
    if let Ok(adapters) = enumerate_adapters() {
        println!("Up Network Adapters:");
        for a in adapters.into_iter().filter(|a| a.is_up) {
            println!(
                "  - {} (eth={}, wifi={}, gbe_ll={}, v4={:?}, v6={:?})",
                a.friendly_name,
                a.is_ethernet(),
                a.is_wifi(),
                a.has_direct_gbe_link_local(),
                a.ipv4_addrs,
                a.ipv6_addrs
            );
        }
    }
    let wlan = check_wlan_concurrency();
    println!("WLAN Concurrency: {:?}", wlan.decision);
}

fn print_diagnostics(cfg: &ClientConfig) {
    println!("=== CamBus Client Diagnostics ===");
    if let Ok(exe) = std::env::current_exe() {
        println!("Executable: {}", exe.display());
    }
    let store = DpapiStore::with_default_dir();
    print!("{}", collect_diagnostics_bundle(store.base_dir()));
    print_status(cfg);
    if let Ok(gpus) = enumerate_dxgi_adapters() {
        println!("DXGI Adapters:");
        for g in gpus {
            println!(
                "  - [{}] {} (VEN_{:04X}, sw={})",
                g.index, g.description, g.vendor_id, g.is_software
            );
        }
    }
    let _ = print_cameras();
}

fn run_check_update_cli() {
    let current = env!("CARGO_PKG_VERSION");
    match check_for_update(current) {
        Ok(Some(info)) => {
            println!(
                "Update available: CamBus {} -> {} ({})",
                current, info.version, info.release_url
            );
            println!("Installer: {}", info.installer_url);
        }
        Ok(None) => {
            println!("CamBus {} is already up to date.", current);
        }
        Err(e) => {
            eprintln!("Update check failed: {e}");
            std::process::exit(1);
        }
    }
}

fn run_self_update_cli() {
    let current = env!("CARGO_PKG_VERSION");
    match check_for_update(current) {
        Ok(Some(info)) => {
            println!(
                "Downloading CamBus {} ({})...",
                info.version, info.installer_name
            );
            let dir = default_updates_dir();
            match download_and_verify_update(&info, &dir) {
                Ok(path) => {
                    println!("SHA-256 verified: {}", path.display());
                    if let Err(e) = launch_silent_installer(&path) {
                        eprintln!("Failed to launch installer: {e}");
                        std::process::exit(1);
                    }
                    println!("Silent installer launched; CamBus will restart shortly.");
                }
                Err(e) => {
                    eprintln!("Update download/verification failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Ok(None) => {
            println!("CamBus {} is already up to date.", current);
        }
        Err(e) => {
            eprintln!("Update check failed: {e}");
            std::process::exit(1);
        }
    }
}
