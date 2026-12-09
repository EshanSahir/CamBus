use cambus_media::d3d11::enumerate_dxgi_adapters;
use cambus_net::{
    check_for_update, check_wlan_concurrency, default_updates_dir, download_and_verify_update,
    enumerate_adapters, launch_silent_installer, DpapiStore,
};
use cambus_server::config::{ServerAction, ServerConfig};
use cambus_server::dshow::{detect_dshow_status, register_dshow_dlls, unregister_dshow_dlls};
use cambus_server::runtime::{
    collect_diagnostics_bundle, harden_process_dll_search, show_already_running_dialog,
    unpair_all_peers, AuditLogger, ConsentStore, RuntimeError, SingleInstanceGuard,
    SERVER_SINGLE_INSTANCE_MUTEX,
};
use cambus_server::{init_simple_logging, run_server_daemon};

fn main() {
    harden_process_dll_search();
    init_simple_logging();

    let cfg = match ServerConfig::from_args(std::env::args()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}\n\n{}", ServerConfig::usage());
            std::process::exit(2);
        }
    };

    match cfg.action {
        ServerAction::Help => {
            println!("{}", ServerConfig::usage());
        }
        ServerAction::CheckDshow => {
            let st = detect_dshow_status();
            println!("{}", st.summary_line());
            println!(
                "  x64: hklm={} hkcu={}",
                st.x64_registered_hklm, st.x64_registered_hkcu
            );
            println!(
                "  x86: hklm={} hkcu={}",
                st.x86_registered_hklm, st.x86_registered_hkcu
            );
        }
        ServerAction::RegisterDshow => match register_dshow_dlls() {
            Ok(st) => println!("Registered: {}", st.summary_line()),
            Err(e) => {
                eprintln!("Registration failed: {e}");
                std::process::exit(1);
            }
        },
        ServerAction::UnregisterDshow => match unregister_dshow_dlls() {
            Ok(st) => println!("Unregistered: {}", st.summary_line()),
            Err(e) => {
                eprintln!("Unregistration failed: {e}");
                std::process::exit(1);
            }
        },
        ServerAction::Status => {
            print_status(&cfg);
        }
        ServerAction::Diagnostics => {
            print_diagnostics(&cfg);
        }
        ServerAction::UnpairAll => {
            let store = DpapiStore::with_default_dir();
            let audit = AuditLogger::with_default_dir();
            match unpair_all_peers(&store, &audit) {
                Ok(n) => println!("Revoked {n} paired client(s) from {}", store.peers_path().display()),
                Err(e) => {
                    eprintln!("Failed to unpair peers: {e}");
                    std::process::exit(1);
                }
            }
        }
        ServerAction::CheckUpdate => {
            run_check_update_cli();
        }
        ServerAction::Update => {
            run_self_update_cli();
        }
        ServerAction::Run => {
            let _single_instance = match SingleInstanceGuard::acquire(SERVER_SINGLE_INSTANCE_MUTEX)
            {
                Ok(g) => g,
                Err(RuntimeError::AlreadyRunning(name)) => {
                    eprintln!("Error: CamBus Server is already running (mutex {name}).");
                    if !cfg.no_tray {
                        show_already_running_dialog("CamBus Server");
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
            if let Err(e) = rt.block_on(run_server_daemon(cfg)) {
                eprintln!("cambus-server exited with error: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn print_status(cfg: &ServerConfig) {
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
    let dshow = detect_dshow_status();
    println!("DirectShow: {}", dshow.summary_line());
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

fn print_diagnostics(cfg: &ServerConfig) {
    println!("=== CamBus Server Diagnostics ===");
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
