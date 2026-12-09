use std::net::{IpAddr, SocketAddr};

use cambus_net::{CONTROL_PORT, DISCOVERY_PORT, MEDIA_PORT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerAction {
    Run,
    CheckDshow,
    RegisterDshow,
    UnregisterDshow,
    Status,
    Diagnostics,
    UnpairAll,
    CheckUpdate,
    Update,
    Help,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub action: ServerAction,
    pub display_name: String,
    pub bind_ip: IpAddr,
    pub discovery_port: u16,
    pub control_port: u16,
    pub media_port: u16,
    pub no_tray: bool,
    pub auto_accept_pairing: bool,
    pub accept_terms: bool,
    pub expected_sas_pin: Option<String>,
    pub enable_wfd: bool,
    pub use_tls13: bool,
    pub auto_register_dshow: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "CamBus-Server".to_string());
        Self {
            action: ServerAction::Run,
            display_name: host,
            bind_ip: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            discovery_port: DISCOVERY_PORT,
            control_port: CONTROL_PORT,
            media_port: MEDIA_PORT,
            no_tray: false,
            auto_accept_pairing: false,
            accept_terms: false,
            expected_sas_pin: None,
            enable_wfd: false,
            use_tls13: true,
            auto_register_dshow: true,
        }
    }
}

impl ServerConfig {
    pub fn from_args<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut cfg = Self::default();
        let mut iter = args.into_iter();
        let _exe = iter.next();

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-h" | "--help" => cfg.action = ServerAction::Help,
                "--check-dshow" => cfg.action = ServerAction::CheckDshow,
                "--register-dshow" => cfg.action = ServerAction::RegisterDshow,
                "--unregister-dshow" => cfg.action = ServerAction::UnregisterDshow,
                "--status" => cfg.action = ServerAction::Status,
                "--diagnostics" => cfg.action = ServerAction::Diagnostics,
                "--unpair-all" => cfg.action = ServerAction::UnpairAll,
                "--check-update" => cfg.action = ServerAction::CheckUpdate,
                "--update" => cfg.action = ServerAction::Update,
                "--name" => {
                    cfg.display_name = iter
                        .next()
                        .ok_or_else(|| "--name requires <display_name>".to_string())?;
                }
                "--bind-ip" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| "--bind-ip requires <ip>".to_string())?;
                    cfg.bind_ip = v
                        .parse::<IpAddr>()
                        .map_err(|_| format!("invalid bind IP: {v}"))?;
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
                "--no-tray" => cfg.no_tray = true,
                "--accept-terms" => cfg.accept_terms = true,
                "--auto-accept-pairing" => cfg.auto_accept_pairing = true,
                "--enable-wfd" => cfg.enable_wfd = true,
                "--no-tls" => cfg.use_tls13 = false,
                "--no-auto-register" => cfg.auto_register_dshow = false,
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(cfg)
    }

    pub fn control_bind_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_ip, self.control_port)
    }

    pub fn media_bind_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind_ip, self.media_port)
    }

    pub fn usage() -> &'static str {
        "\
CamBus Server (Virtual Camera Host)
Usage: cambus-server [OPTIONS]

Options:
  --name <display_name>      Override server display name advertised in discovery/pairing
  --bind-ip <ip>             Bind IP for TCP control & UDP media (default 0.0.0.0)
  --discovery-port <port>    UDP discovery port (default 47770)
  --control-port <port>      TCP control port (default 47771)
  --media-port <port>        UDP media port (default 47772)
  --accept-terms             Record acceptance of EULA.txt & PRIVACY.md (required for headless CLI)
  --auto-accept-pairing      TEST-ONLY: auto-confirm 6-digit SAS pairing without prompt
  --pair-pin <6-digits>      Accept pairing only if the Noise_IK SAS matches this 6-digit PIN
  --enable-wfd               Start headless Wi-Fi Direct publisher if WLAN supports concurrency
  --no-auto-register         Skip automatic HKCU DirectShow DLL check/registration on startup
  --no-tray                  Run headless without system tray UI
  --no-tls                   Disable outer TLS 1.3 wrapper (keeps inner Noise_IK + ChaCha20-Poly1305)
  --check-dshow              Check cambus_dshow_x64/x86.dll presence & COM registration and exit
  --register-dshow           Register cambus_dshow_x64.dll and cambus_dshow_x86.dll via regsvr32 and exit
  --unregister-dshow         Unregister cambus_dshow_x64.dll and cambus_dshow_x86.dll via regsvr32 and exit
  --status                   Print local identity, paired peers, and tri-plane network status
  --diagnostics              Print full diagnostics bundle (consent, logs, panic history, DShow, network)
  --unpair-all               Revoke all paired peers from DPAPI trust store and exit
  --check-update             Check GitHub Releases for a newer CamBus version and exit
  --update                   Download, SHA-256 verify, and silently install the latest release
  -h, --help                 Show this help message"
    }
}
