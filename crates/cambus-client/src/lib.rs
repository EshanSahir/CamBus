pub mod adaptive;
pub mod config;
pub mod pipeline;
pub mod runtime;
pub mod tray;

pub use adaptive::AdaptiveController;
pub use config::{ClientAction, ClientConfig};
pub use pipeline::{packetize_access_unit, run_client_daemon};
pub use runtime::{
    collect_diagnostics_bundle, default_logs_dir, harden_process_dll_search,
    init_hardened_logging, safe_atomic_write, safe_open_append, unpair_all_peers,
    verify_no_reparse_point_chain, AuditLogger, ConsentRecord, ConsentStore, ReconnectBackoff,
    RotatingLogWriter, RuntimeError, SingleInstanceGuard, CLIENT_SINGLE_INSTANCE_MUTEX,
};
pub use tray::{ClientTrayActions, ClientTrayController, ClientVisualState};

pub fn init_simple_logging() {
    init_hardened_logging("cambus-client", default_logs_dir());
}
