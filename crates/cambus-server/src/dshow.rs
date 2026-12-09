use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ,
};
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};

pub const CAMBUS_DSHOW_CLSID: &str = "{6D4B8C1E-9A2F-4E3D-8B7C-1F5A2E9C4D01}";

#[derive(Debug, Clone)]
pub struct DshowStatus {
    pub x64_dll: Option<PathBuf>,
    pub x86_dll: Option<PathBuf>,
    pub x64_registered_hklm: bool,
    pub x64_registered_hkcu: bool,
    pub x86_registered_hklm: bool,
    pub x86_registered_hkcu: bool,
    pub ks_driver_present: bool,
}

impl DshowStatus {
    pub fn is_x64_registered(&self) -> bool {
        self.x64_registered_hklm || self.x64_registered_hkcu
    }

    pub fn is_x86_registered(&self) -> bool {
        self.x86_registered_hklm || self.x86_registered_hkcu
    }

    pub fn summary_line(&self) -> String {
        format!(
            "x64_dll={} (reg={}), x86_dll={} (reg={}), ks_driver={}",
            self.x64_dll
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "missing".into()),
            self.is_x64_registered(),
            self.x86_dll
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "missing".into()),
            self.is_x86_registered(),
            self.ks_driver_present
        )
    }
}

pub fn detect_dshow_status() -> DshowStatus {
    let x64_dll = find_dshow_dll("cambus_dshow_x64.dll");
    let x86_dll = find_dshow_dll("cambus_dshow_x86.dll");

    let x64_sub = format!("Software\\Classes\\CLSID\\{CAMBUS_DSHOW_CLSID}\\InprocServer32");
    let x86_sub =
        format!("Software\\Classes\\WOW6432Node\\CLSID\\{CAMBUS_DSHOW_CLSID}\\InprocServer32");

    let x64_registered_hklm = reg_key_exists(HKEY_LOCAL_MACHINE, &x64_sub);
    let x64_registered_hkcu = reg_key_exists(HKEY_CURRENT_USER, &x64_sub);
    let x86_registered_hklm = reg_key_exists(HKEY_LOCAL_MACHINE, &x86_sub);
    let x86_registered_hkcu = reg_key_exists(HKEY_CURRENT_USER, &x86_sub);

    let ks_driver_present = Path::new(r"C:\Windows\System32\drivers\cambus_ks.sys").exists();

    DshowStatus {
        x64_dll,
        x86_dll,
        x64_registered_hklm,
        x64_registered_hkcu,
        x86_registered_hklm,
        x86_registered_hkcu,
        ks_driver_present,
    }
}

/// Searches side-by-side next to `cambus-server.exe` FIRST (`exe_dir\cambus_dshow_*.dll`),
/// then falls back to `cwd` and dev `native\cambus_dshow\build\`.
pub fn find_dshow_dll(filename: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    find_dshow_dll_from(
        filename,
        exe_dir.as_deref(),
        cwd.as_deref(),
        Some(&manifest_dir),
    )
}

pub fn find_dshow_dll_from(
    filename: &str,
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        // Installed layout: DLLs live side-by-side next to cambus-server.exe.
        candidates.push(dir.join(filename));
        candidates.push(dir.join("native\\cambus_dshow\\build").join(filename));
        if let Some(p1) = dir.parent().and_then(|p| p.parent()) {
            candidates.push(p1.join("native\\cambus_dshow\\build").join(filename));
        }
    }
    if let Some(c) = cwd {
        candidates.push(c.join(filename));
        candidates.push(c.join("native\\cambus_dshow\\build").join(filename));
    }
    if let Some(m) = manifest_dir {
        if let Some(repo_root) = m.parent().and_then(|p| p.parent()) {
            candidates.push(repo_root.join("native\\cambus_dshow\\build").join(filename));
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

pub fn register_dshow_dlls() -> Result<DshowStatus, String> {
    let status = detect_dshow_status();
    if status.ks_driver_present {
        return Err(
            "cambus_ks.sys kernel driver is present; skipping cambus_dshow registration to prevent duplicate cameras".into(),
        );
    }

    if let Some(ref x64) = status.x64_dll {
        run_regsvr32(&system32_regsvr32(), x64, false)?;
    } else {
        return Err("cambus_dshow_x64.dll not found".into());
    }

    if let Some(ref x86) = status.x86_dll {
        run_regsvr32(&syswow64_regsvr32(), x86, false)?;
    }

    Ok(detect_dshow_status())
}

pub fn unregister_dshow_dlls() -> Result<DshowStatus, String> {
    let status = detect_dshow_status();
    if let Some(ref x64) = status.x64_dll {
        run_regsvr32(&system32_regsvr32(), x64, true)?;
    }
    if let Some(ref x86) = status.x86_dll {
        run_regsvr32(&syswow64_regsvr32(), x86, true)?;
    }
    Ok(detect_dshow_status())
}

fn system32_regsvr32() -> PathBuf {
    let mut buf = [0u16; 512];
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len > 0 && len < buf.len() {
        PathBuf::from(String::from_utf16_lossy(&buf[..len])).join("regsvr32.exe")
    } else {
        PathBuf::from(r"C:\Windows\System32\regsvr32.exe")
    }
}

fn syswow64_regsvr32() -> PathBuf {
    let mut buf = [0u16; 512];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
    if len > 0 && len < buf.len() {
        PathBuf::from(String::from_utf16_lossy(&buf[..len]))
            .join("SysWOW64")
            .join("regsvr32.exe")
    } else {
        PathBuf::from(r"C:\Windows\SysWOW64\regsvr32.exe")
    }
}

fn run_regsvr32(regsvr_exe: &Path, dll: &Path, unregister: bool) -> Result<(), String> {
    if !regsvr_exe.is_file() {
        return Err(format!("system regsvr32.exe not found at {}", regsvr_exe.display()));
    }
    let mut cmd = Command::new(regsvr_exe);
    if unregister {
        cmd.arg("/u");
    }
    cmd.arg("/s").arg(dll);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to launch {} for {}: {e}", regsvr_exe.display(), dll.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} failed for {} with status {:?}",
            regsvr_exe.display(),
            dll.display(),
            out.status.code()
        ));
    }
    Ok(())
}

fn reg_key_exists(root: HKEY, subkey: &str) -> bool {
    let wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey = HKEY::default();
    let res = unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut hkey) };
    if res.is_ok() {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        true
    } else {
        false
    }
}
