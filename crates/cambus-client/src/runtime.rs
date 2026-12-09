use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cambus_net::dpapi::{AuditEventKind, ConnectionAuditEvent};
use cambus_net::DpapiStore;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND};
use windows::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, SetDllDirectoryW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_TOPMOST, MB_YESNO,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Locks down the Windows DLL search path to `System32` only (immune to CWD/app-dir DLL planting).
pub fn harden_process_dll_search() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = SetDllDirectoryW(w!(""));
    }
}

pub fn check_not_reparse_point(path: &Path) -> Result<(), std::io::Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refusing symlink/reparse point at {}", path.display()),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn verify_no_reparse_point_chain(base_dir: &Path, target: &Path) -> Result<(), std::io::Error> {
    check_not_reparse_point(base_dir)?;
    if let Ok(rel) = target.strip_prefix(base_dir) {
        let mut cur = base_dir.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            check_not_reparse_point(&cur)?;
        }
    } else {
        check_not_reparse_point(target)?;
    }
    Ok(())
}

pub fn ensure_safe_dir_all(base_dir: &Path, dir: &Path) -> Result<(), std::io::Error> {
    verify_no_reparse_point_chain(base_dir, dir)?;
    fs::create_dir_all(dir)?;
    verify_no_reparse_point_chain(base_dir, dir)
}

pub fn safe_open_append(base_dir: &Path, target: &Path) -> Result<File, std::io::Error> {
    if let Some(parent) = target.parent() {
        ensure_safe_dir_all(base_dir, parent)?;
    }
    verify_no_reparse_point_chain(base_dir, target)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(target)?;
    let meta = file.metadata()?;
    if meta.file_type().is_symlink()
        || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing opened reparse point at {}", target.display()),
        ));
    }
    Ok(file)
}

pub fn safe_atomic_write(
    base_dir: &Path,
    target: &Path,
    data: &[u8],
) -> Result<(), std::io::Error> {
    if let Some(parent) = target.parent() {
        ensure_safe_dir_all(base_dir, parent)?;
    }
    verify_no_reparse_point_chain(base_dir, target)?;
    let tmp = target.with_extension("json.tmp");
    check_not_reparse_point(&tmp)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&tmp)?;
        let meta = f.metadata()?;
        if meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing temp reparse point at {}", tmp.display()),
            ));
        }
        f.write_all(data)?;
        f.flush()?;
    }
    if target.exists() {
        check_not_reparse_point(target)?;
        let _ = fs::remove_file(target);
    }
    fs::rename(&tmp, target)?;
    Ok(())
}

pub const CLIENT_SINGLE_INSTANCE_MUTEX: &str = "Local\\CamBusClientSingleInstance";
pub const CONSENT_VERSION: &str = "1.0";
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_LOG_FILES: usize = 3;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("another instance is already running (mutex '{0}')")]
    AlreadyRunning(String),
    #[error("informed consent required before running CamBus (review EULA.txt & PRIVACY.md, or pass --accept-terms)")]
    ConsentRequired,
    #[error("Win32 mutex error in {op}: {source}")]
    Win32 {
        op: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// RAII named Win32 mutex guard (`Local\CamBusClientSingleInstance`).
pub struct SingleInstanceGuard {
    handle: HANDLE,
    name: String,
}

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl SingleInstanceGuard {
    pub fn acquire(mutex_name: &str) -> Result<Self, RuntimeError> {
        let wide: Vec<u16> = mutex_name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.map_err(|e| {
            RuntimeError::Win32 {
                op: "CreateMutexW",
                source: e,
            }
        })?;
        let already_exists = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
        if already_exists {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(RuntimeError::AlreadyRunning(mutex_name.to_string()));
        }
        Ok(Self {
            handle,
            name: mutex_name.to_string(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn show_already_running_dialog(app_title: &str) {
    let title: Vec<u16> = app_title.encode_utf16().chain(std::iter::once(0)).collect();
    let msg: Vec<u16> = format!("{app_title} is already running in the system tray.")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = MessageBoxW(
            HWND::default(),
            PCWSTR(msg.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR | MB_TOPMOST,
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConsentRecord {
    pub version: String,
    pub accepted_at_unix: u64,
    pub accepted_via: String,
}

#[derive(Debug, Clone)]
pub struct ConsentStore {
    base_dir: PathBuf,
}

impl ConsentStore {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    pub fn with_default_dir() -> Self {
        Self::new(DpapiStore::default_user_dir())
    }

    pub fn path(&self) -> PathBuf {
        self.base_dir.join("consent.json")
    }

    pub fn load(&self) -> Option<ConsentRecord> {
        let data = fs::read(self.path()).ok()?;
        let rec: ConsentRecord = serde_json::from_slice(&data).ok()?;
        if rec.version == CONSENT_VERSION {
            Some(rec)
        } else {
            None
        }
    }

    pub fn is_accepted(&self) -> bool {
        self.load().is_some()
    }

    pub fn accept(&self, via: &str) -> Result<ConsentRecord, std::io::Error> {
        let rec = ConsentRecord {
            version: CONSENT_VERSION.to_string(),
            accepted_at_unix: now_unix_secs(),
            accepted_via: via.to_string(),
        };
        let bytes = serde_json::to_vec_pretty(&rec)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        safe_atomic_write(&self.base_dir, &self.path(), &bytes)?;
        Ok(rec)
    }

    pub fn ensure_consent(
        &self,
        accept_terms_flag: bool,
        allow_gui_prompt: bool,
    ) -> Result<ConsentRecord, RuntimeError> {
        if let Some(existing) = self.load() {
            return Ok(existing);
        }
        if accept_terms_flag {
            return Ok(self.accept("cli_flag")?);
        }
        if allow_gui_prompt && prompt_consent_dialog("CamBus Client") {
            return Ok(self.accept("gui_dialog")?);
        }
        Err(RuntimeError::ConsentRequired)
    }
}

fn prompt_consent_dialog(app_name: &str) -> bool {
    let title: Vec<u16> = format!("{app_name} — Informed Consent & Privacy")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let body: Vec<u16> = concat!(
        "CamBus streams live webcam video strictly over your local network between devices you pair.\n\n",
        "• Zero cloud servers, zero telemetry, zero analytics.\n",
        "• Physical webcam LED & solid red tray indicator activate whenever streaming.\n",
        "• You are responsible for complying with applicable recording & two-party consent laws.\n\n",
        "By clicking Yes, you accept the CamBus EULA (EULA.txt) and Privacy Policy (PRIVACY.md)."
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();
    let res = unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONINFORMATION | MB_TOPMOST,
        )
    };
    res == IDYES
}

pub fn default_logs_dir() -> PathBuf {
    DpapiStore::default_user_dir().join("logs")
}

/// Thread-safe rotating file writer (5 MiB max per file, 3 files retained).
pub struct RotatingLogWriter {
    dir: PathBuf,
    stem: String,
    max_bytes: u64,
    max_files: usize,
    current_size: u64,
    file: Option<File>,
}

impl RotatingLogWriter {
    pub fn new(dir: impl Into<PathBuf>, stem: impl Into<String>, max_bytes: u64) -> Self {
        let dir = dir.into();
        let stem = stem.into();
        let active = dir.join(format!("{stem}.log"));
        let current_size = fs::symlink_metadata(&active).map(|m| m.len()).unwrap_or(0);
        let file = safe_open_append(&dir, &active).ok();
        Self {
            dir,
            stem,
            max_bytes: max_bytes.max(1024),
            max_files: MAX_LOG_FILES,
            current_size,
            file,
        }
    }

    pub fn active_path(&self) -> PathBuf {
        self.dir.join(format!("{}.log", self.stem))
    }

    pub fn write_line(&mut self, line: &str) {
        let needed = line.len() as u64 + 1;
        if self.current_size + needed > self.max_bytes {
            self.rotate();
        }
        if let Some(ref mut f) = self.file {
            if writeln!(f, "{line}").is_ok() {
                let _ = f.flush();
                self.current_size += needed;
            }
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        let oldest = self
            .dir
            .join(format!("{}.log.{}", self.stem, self.max_files - 1));
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }
        for idx in (1..self.max_files - 1).rev() {
            let src = self.dir.join(format!("{}.log.{idx}", self.stem));
            let dst = self.dir.join(format!("{}.log.{}", self.stem, idx + 1));
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        let active = self.active_path();
        if active.exists() {
            let rotated = self.dir.join(format!("{}.log.1", self.stem));
            let _ = fs::rename(&active, &rotated);
        }
        self.current_size = 0;
        self.file = safe_open_append(&self.dir, &active).ok();
    }
}

/// Append-only audit logger writing `ConnectionAuditEvent` lines to `logs/audit.log`.
#[derive(Clone)]
pub struct AuditLogger {
    dir: PathBuf,
    path: PathBuf,
}

impl AuditLogger {
    pub fn new(logs_dir: impl Into<PathBuf>) -> Self {
        let dir = logs_dir.into();
        let _ = ensure_safe_dir_all(&dir, &dir);
        Self {
            path: dir.join("audit.log"),
            dir,
        }
    }

    pub fn with_default_dir() -> Self {
        Self::new(default_logs_dir())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&self, event: &ConnectionAuditEvent) {
        if let Ok(mut f) = safe_open_append(&self.dir, &self.path) {
            let _ = writeln!(f, "{}", event.to_log_line());
        }
    }

    pub fn record_simple(&self, kind: AuditEventKind, note: impl Into<String>) {
        let ev = ConnectionAuditEvent::new(kind, note);
        self.record(&ev);
    }
}

pub fn unpair_all_peers(store: &DpapiStore, audit: &AuditLogger) -> Result<usize, cambus_net::NetError> {
    let count = store.revoke_all()?;
    audit.record_simple(
        AuditEventKind::RevokedAll,
        format!("revoked {count} paired peer(s) via unpair-all"),
    );
    Ok(count)
}

pub fn install_panic_hook(logs_dir: PathBuf, app_name: &'static str) {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let bt = Backtrace::force_capture();
            let panic_path = logs_dir.join("panic.log");
            if let Ok(mut f) = safe_open_append(&logs_dir, &panic_path) {
                let _ = writeln!(
                    f,
                    "=== PANIC ts={} app={} thread={:?} ===\n{}\nBacktrace:\n{}\n",
                    now_unix_secs(),
                    app_name,
                    std::thread::current().name(),
                    info,
                    bt
                );
            }
            prev(info);
        }));
    });
}

struct HardenedSubscriber {
    writer: Mutex<RotatingLogWriter>,
}

impl tracing::Subscriber for HardenedSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct MsgVisitor(String);
        impl tracing::field::Visit for MsgVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut visitor = MsgVisitor(String::new());
        event.record(&mut visitor);
        let line = format!(
            "ts={} [{} {}] {}",
            now_unix_secs(),
            event.metadata().level(),
            event.metadata().target(),
            visitor.0
        );
        eprintln!("{line}");
        if let Ok(mut guard) = self.writer.lock() {
            guard.write_line(&line);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

pub fn init_hardened_logging(app_name: &'static str, logs_dir: PathBuf) {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        install_panic_hook(logs_dir.clone(), app_name);
        let sub = HardenedSubscriber {
            writer: Mutex::new(RotatingLogWriter::new(logs_dir, app_name, MAX_LOG_FILE_BYTES)),
        };
        let _ = tracing::subscriber::set_global_default(sub);
    });
}

pub fn collect_diagnostics_bundle(base_dir: &Path) -> String {
    let consent = ConsentStore::new(base_dir);
    let logs_dir = base_dir.join("logs");
    let mut out = String::new();
    out.push_str(&format!("Base Dir: {}\n", base_dir.display()));
    out.push_str(&format!(
        "Consent: accepted={} ({})\n",
        consent.is_accepted(),
        consent.path().display()
    ));
    out.push_str(&format!("Logs Dir: {}\n", logs_dir.display()));
    if let Ok(entries) = fs::read_dir(&logs_dir) {
        let mut files: Vec<_> = entries.flatten().collect();
        files.sort_by_key(|e| e.file_name());
        for e in files {
            if let Ok(meta) = e.metadata() {
                out.push_str(&format!(
                    "  - {} ({} bytes)\n",
                    e.file_name().to_string_lossy(),
                    meta.len()
                ));
            }
        }
    } else {
        out.push_str("  - <no log files yet>\n");
    }
    out
}

/// Exponential backoff helper (`0.5s -> 1s -> 2s -> 4s -> 5s`).
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    current: Duration,
    min: Duration,
    max: Duration,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self {
            current: Duration::from_millis(500),
            min: Duration::from_millis(500),
            max: Duration::from_secs(5),
        }
    }
}

impl ReconnectBackoff {
    pub fn next_delay(&mut self) -> Duration {
        let d = self.current;
        self.current = (self.current * 2).min(self.max);
        d
    }

    pub fn reset(&mut self) {
        self.current = self.min;
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
