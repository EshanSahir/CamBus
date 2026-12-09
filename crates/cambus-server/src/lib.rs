pub mod config;
pub mod dshow;
pub mod pipeline;
pub mod runtime;
pub mod tray;

pub use config::{ServerAction, ServerConfig};
pub use dshow::{
    detect_dshow_status, find_dshow_dll, find_dshow_dll_from, register_dshow_dlls,
    unregister_dshow_dlls, DshowStatus,
};
pub use pipeline::{
    apply_prop_to_shm, diff_control_props, run_server_daemon, DatagramOutcome, ReceiverMetrics,
    ServerMediaReceiver,
};
pub use runtime::{
    collect_diagnostics_bundle, default_logs_dir, harden_process_dll_search,
    init_hardened_logging, safe_atomic_write, safe_open_append, unpair_all_peers,
    verify_no_reparse_point_chain, AuditLogger, ConsentRecord, ConsentStore, ReconnectBackoff,
    RotatingLogWriter, RuntimeError, SingleInstanceGuard, SERVER_SINGLE_INSTANCE_MUTEX,
};
pub use tray::{ServerTrayActions, ServerTrayController, ServerVisualState};

pub fn init_simple_logging() {
    init_hardened_logging("cambus-server", default_logs_dir());
}
