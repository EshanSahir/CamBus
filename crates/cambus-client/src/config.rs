use std::net::SocketAddr;

use cambus_net::{CONTROL_PORT, DISCOVERY_PORT, MEDIA_PORT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientAction {
    Run,
    ListCameras,
    Status,
    Diagnostics,
    UnpairAll,
    CheckUpdate,
    Update,
    Help,
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub action: ClientAction,
    pub display_name: String,
    pub server_addr: Option<SocketAddr>,
    pub camera_selector: Option<String>,
    pub discovery_port: u16,
    pub control_port: u16,
    pub media_port: u16,
    pub synthetic: bool,
    pub lock_smooth_fps: bool,
    pub no_tray: bool,
    pub show_live_badge: bool,
    pub auto_accept_pairing: bool,
    pub accept_terms: bool,
    pub expected_sas_pin: Option<String>,
    pub use_tls13: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "CamBus-Client".to_string());
        Self {
            action: ClientAction::Run,
            display_name: host,
            server_addr: None,
            camera_selector: None,
            discovery_port: DISCOVERY_PORT,
            control_port: CONTROL_PORT,
            media_port: MEDIA_PORT,
            synthetic: false,
            lock_smooth_fps: true,
            no_tray: false,
            show_live_badge: true,
            auto_accept_pairing: false,
            accept_terms: false,
            expected_sas_pin: None,
            use_tls13: true,
        }
    }
}

impl ClientConfig {
    pub fn from_args<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut cfg = Self::default();
        let mut iter = args.into_iter();
        let _exe = iter.next();

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-h" | "--help" => cfg.action = ClientAction::Help,
                "--list-cameras" => cfg.action = ClientAction::ListCameras,
                "--status" => cfg.action = ClientAction::Status,
                "--diagnostics" => cfg.action = ClientAction::Diagnostics,
                "--unpair-all" => cfg.action = ClientAction::UnpairAll,
                "--check-update" => cfg.action = ClientAction::CheckUpdate,
                "--update" => cfg.action = ClientAction::Update,
                "--server" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--server requires <ip:port> or <ip>".to_string())?;
                    let addr = parse_socket_addr_with_default_port(&v, cfg.control_port)?;
                    cfg.server_addr = Some(addr);
                }
                "--camera" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--camera requires <index|symbolic_link>".to_string())?;
                    cfg.camera_selector = Some(v);
                }
                "--name" => {
                    cfg.display_name = iter
                        .next()
                        .ok_or_else(|| "--name requires <display_name>".to_string())?;
                }
                "--discovery-port" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--discovery-port requires <u16>".to_string())?;
                    cfg.discovery_port = v
                        .parse::<u16>()
                        .map_err(|_| format!("invalid discovery port: {v}"))?;
                }
                "--control-port" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--control-port requires <u16>".to_string())?;
                    cfg.control_port = v
                        .parse::<u16>()
                        .map_err(|_| format!("invalid control port: {v}"))?;
                }
                "--media-port" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--media-port requires <u16>".to_string())?;
                    cfg.media_port = v
                        .parse::<u16>()
                        .map_err(|_| format!("invalid media port: {v}"))?;
                }
                "--pair-pin" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--pair-pin requires <6-digit-pin>".to_string())?;
                    cfg.expected_sas_pin = Some(v);
                }
                "--synthetic" => cfg.synthetic = true,
                "--no-lock-fps" => cfg.lock_smooth_fps = false,
                "--no-tray" => cfg.no_tray = true,
                "--no-badge" => cfg.show_live_badge = false,
                "--accept-terms" => cfg.accept_terms = true,
                "--auto-accept-pairing" => cfg.auto_accept_pairing = true,
                "--no-tls" => cfg.use_tls13 = false,
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(cfg)
    }

    pub fn usage() -> &'static str {
        "\
CamBus Client (Camera Provider)
Usage: cambus-client [OPTIONS]

Options:
  --server <ip[:port]>       Connect directly to server (default port 47771); auto-discovers if omitted
  --camera <idx|symlink>     Select physical camera by index or MF symbolic link
  --name <display_name>      Override device display name advertised in discovery/pairing
  --synthetic                Use synthetic NV12 moving pattern instead of a physical webcam
  --no-lock-fps              Allow AUTO_EXPOSURE_PRIORITY=1 in low light (default locks smooth FPS)
  --accept-terms             Record acceptance of EULA.txt & PRIVACY.md (required for headless CLI)
  --auto-accept-pairing      TEST-ONLY: auto-confirm 6-digit SAS pairing without prompt
  --pair-pin <6-digits>      Accept pairing only if the Noise_IK SAS matches this 6-digit PIN
  --discovery-port <port>    UDP discovery port (default 47770)
  --control-port <port>      TCP control port (default 47771)
  --media-port <port>        UDP media port (default 47772)
  --no-tray                  Run headless without system tray icon, corner badge, or global hotkey
  --no-badge                 Hide floating 'CAM LIVE -> Server' OSD (red tray icon remains active)
  --no-tls                   Disable outer TLS 1.3 wrapper (keeps inner Noise_IK + ChaCha20-Poly1305)
  --list-cameras             Enumerate physical cameras + native Media Foundation modes and exit
  --status                   Print local identity, paired peers, and tri-plane network status
  --diagnostics              Print full diagnostics bundle (consent, logs, panic history, hardware)
  --unpair-all               Revoke all paired peers from DPAPI trust store and exit
  --check-update             Check GitHub Releases for a newer CamBus version and exit
  --update                   Download, SHA-256 verify, and silently install the latest release
  -h, --help                 Show this help message"
    }
}

pub fn parse_socket_addr_with_default_port(
    input: &str,
    default_port: u16,
) -> Result<SocketAddr, String> {
    if let Ok(addr) = input.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = input.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, default_port));
    }
    Err(format!("invalid socket address '{input}'"))
}
