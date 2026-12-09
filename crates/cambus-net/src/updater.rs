use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use ring::digest::{Context as Sha256Context, SHA256};
use serde::Deserialize;
use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_OPTION_SECURE_PROTOCOLS,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::NetError;

pub const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/EshanSahir/CamBus/releases/latest";

const MAX_RELEASE_JSON_BYTES: usize = 512 * 1024;
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
const MAX_INSTALLER_BYTES: usize = 128 * 1024 * 1024;

const ALLOWED_HTTPS_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseUpdateInfo {
    pub tag_name: String,
    pub version: String,
    pub installer_name: String,
    pub installer_url: String,
    pub checksums_url: String,
    pub release_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemverTriple {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

pub fn parse_semver(raw: &str) -> Option<SemverTriple> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemverTriple {
        major,
        minor,
        patch,
    })
}

pub fn is_newer_version(current: &str, remote: &str) -> bool {
    match (parse_semver(current), parse_semver(remote)) {
        (Some(c), Some(r)) => r > c,
        _ => false,
    }
}

pub fn validate_allowed_https_url(url: &str) -> Result<(String, String), NetError> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| NetError::InvalidState(format!("non-HTTPS update URL rejected: {url}")))?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let host = host_port.split(':').next().unwrap_or("").to_ascii_lowercase();
    if !ALLOWED_HTTPS_HOSTS.contains(&host.as_str()) {
        return Err(NetError::InvalidState(format!(
            "untrusted update host rejected: {host}"
        )));
    }
    Ok((host, path.to_string()))
}

pub fn parse_checksum_for_file(checksums_text: &str, filename: &str) -> Option<String> {
    for line in checksums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        let base_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if base_name.eq_ignore_ascii_case(filename)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = Sha256Context::new(&SHA256);
    ctx.update(bytes);
    let digest = ctx.finish();
    digest
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn verify_sha256_bytes(bytes: &[u8], expected_hex: &str) -> Result<(), NetError> {
    let actual = compute_sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(NetError::InvalidState(format!(
            "update SHA-256 mismatch: expected {}, got {}",
            expected_hex.trim(),
            actual
        )));
    }
    Ok(())
}

pub fn default_updates_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("CamBus").join("updates")
}

pub fn check_for_update(current_version: &str) -> Result<Option<ReleaseUpdateInfo>, NetError> {
    let json_bytes = winhttp_get_bytes(GITHUB_LATEST_RELEASE_URL, MAX_RELEASE_JSON_BYTES)?;
    let release: GithubRelease = serde_json::from_slice(&json_bytes)
        .map_err(|e| NetError::InvalidState(format!("invalid GitHub release JSON: {e}")))?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    if !is_newer_version(current_version, &release.tag_name) {
        return Ok(None);
    }
    let clean_ver = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    let expected_installer = format!("CamBus-{clean_ver}-Setup-x64.exe");
    let expected_checksums = format!("CamBus-{clean_ver}-checksums.txt");

    let installer = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_installer))
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| a.name.ends_with("-Setup-x64.exe"))
        })
        .ok_or_else(|| {
            NetError::InvalidState(format!(
                "release {} missing installer asset",
                release.tag_name
            ))
        })?;

    let checksums = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_checksums))
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| a.name.ends_with("checksums.txt"))
        })
        .ok_or_else(|| {
            NetError::InvalidState(format!(
                "release {} missing checksums asset",
                release.tag_name
            ))
        })?;

    validate_allowed_https_url(&installer.browser_download_url)?;
    validate_allowed_https_url(&checksums.browser_download_url)?;

    Ok(Some(ReleaseUpdateInfo {
        tag_name: release.tag_name,
        version: clean_ver,
        installer_name: installer.name.clone(),
        installer_url: installer.browser_download_url.clone(),
        checksums_url: checksums.browser_download_url.clone(),
        release_url: if release.html_url.is_empty() {
            "https://github.com/EshanSahir/CamBus/releases".to_string()
        } else {
            release.html_url.clone()
        },
    }))
}

pub fn download_and_verify_update(
    info: &ReleaseUpdateInfo,
    updates_dir: &Path,
) -> Result<PathBuf, NetError> {
    ensure_safe_dir(updates_dir)?;
    let checksum_bytes = winhttp_get_bytes(&info.checksums_url, MAX_CHECKSUMS_BYTES)?;
    let checksum_text = String::from_utf8(checksum_bytes)
        .map_err(|_| NetError::InvalidState("checksums file is not valid UTF-8".into()))?;
    let expected_hash = parse_checksum_for_file(&checksum_text, &info.installer_name).ok_or_else(
        || {
            NetError::InvalidState(format!(
                "checksums.txt does not contain SHA-256 for {}",
                info.installer_name
            ))
        },
    )?;

    let installer_bytes = winhttp_get_bytes(&info.installer_url, MAX_INSTALLER_BYTES)?;
    verify_sha256_bytes(&installer_bytes, &expected_hash)?;

    let safe_name = Path::new(&info.installer_name)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| NetError::InvalidState("invalid installer filename".into()))?;
    let dest_path = updates_dir.join(safe_name);
    reject_symlink(&dest_path)?;

    let tmp_path = updates_dir.join(format!("{safe_name}.tmp"));
    reject_symlink(&tmp_path)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(&installer_bytes)?;
        f.sync_all()?;
    }
    if dest_path.exists() {
        let _ = fs::remove_file(&dest_path);
    }
    fs::rename(&tmp_path, &dest_path)?;
    Ok(dest_path)
}

pub fn launch_silent_installer(installer_path: &Path) -> Result<(), NetError> {
    let path_w: Vec<u16> = installer_path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let params_w: Vec<u16> = "/SILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let hinst = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        return Err(NetError::InvalidState(format!(
            "ShellExecuteW failed to launch installer (code {})",
            hinst.0 as isize
        )));
    }
    Ok(())
}

fn ensure_safe_dir(dir: &Path) -> Result<(), NetError> {
    if dir.exists() {
        reject_symlink(dir)?;
    } else {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> Result<(), NetError> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(NetError::InvalidState(format!(
                "refusing symlink path: {}",
                path.display()
            )));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(NetError::InvalidState(format!(
                    "refusing reparse-point path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn winhttp_get_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, NetError> {
    let (host, path) = validate_allowed_https_url(url)?;
    let ua_w: Vec<u16> = format!("CamBus-Updater/{}", env!("CARGO_PKG_VERSION"))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let host_w: Vec<u16> = host.encode_utf16().chain(std::iter::once(0)).collect();
    let path_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let session = WinHttpOpen(
            PCWSTR(ua_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err(NetError::Io(std::io::Error::last_os_error()));
        }

        // Enforce TLS 1.2 / 1.3 (0x0800 | 0x2000 = 0x2800).
        let protocols: u32 = 0x0800 | 0x2000;
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&protocols.to_ne_bytes()),
        );

        let conn = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), 443, 0);
        if conn.is_null() {
            let err = std::io::Error::last_os_error();
            let _ = WinHttpCloseHandle(session);
            return Err(NetError::Io(err));
        }

        let accept_types = [w!("*/*"), PCWSTR::null()];
        let req = WinHttpOpenRequest(
            conn,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            accept_types.as_ptr(),
            WINHTTP_FLAG_SECURE,
        );
        if req.is_null() {
            let err = std::io::Error::last_os_error();
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(session);
            return Err(NetError::Io(err));
        }

        // Disallow HTTPS -> HTTP downgrade redirects.
        let redir_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        let _ = WinHttpSetOption(
            Some(req),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&redir_policy.to_ne_bytes()),
        );
        let _ = WINHTTP_OPTION_DISABLE_FEATURE;

        if WinHttpSendRequest(
            req,
            None,
            None,
            0,
            0,
            0,
        )
        .is_err()
            || WinHttpReceiveResponse(req, std::ptr::null_mut()).is_err()
        {
            let err = std::io::Error::last_os_error();
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(session);
            return Err(NetError::Io(err));
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut std::ffi::c_void),
            &mut status_len,
            std::ptr::null_mut(),
        );
        if status_code != 200 {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(session);
            return Err(NetError::InvalidState(format!(
                "HTTP status {status_code} fetching {url}"
            )));
        }

        let mut out = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req, &mut avail).is_err() {
                let err = std::io::Error::last_os_error();
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(conn);
                let _ = WinHttpCloseHandle(session);
                return Err(NetError::Io(err));
            }
            if avail == 0 {
                break;
            }
            let chunk_len = avail as usize;
            if out.len().saturating_add(chunk_len) > max_bytes {
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(conn);
                let _ = WinHttpCloseHandle(session);
                return Err(NetError::FrameTooLarge {
                    len: out.len().saturating_add(chunk_len),
                    max: max_bytes,
                });
            }
            let mut buf = vec![0u8; chunk_len];
            let mut read: u32 = 0;
            if WinHttpReadData(req, buf.as_mut_ptr() as *mut _, avail, &mut read).is_err() {
                let err = std::io::Error::last_os_error();
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(conn);
                let _ = WinHttpCloseHandle(session);
                return Err(NetError::Io(err));
            }
            out.extend_from_slice(&buf[..read as usize]);
        }

        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(conn);
        let _ = WinHttpCloseHandle(session);
        Ok(out)
    }
}
