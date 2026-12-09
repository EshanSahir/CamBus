use std::ffi::c_void;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE, HLOCAL,
};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    EqualSid, GetLengthSid, GetTokenInformation, IsValidSid, IsWellKnownSid, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::ShmError;

pub struct OwnedSecurityDescriptor {
    raw: PSECURITY_DESCRIPTOR,
}

impl OwnedSecurityDescriptor {
    pub fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.raw.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        if !self.raw.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.raw.0));
            }
            self.raw.0 = std::ptr::null_mut();
        }
    }
}

struct LocalAllocGuard(*mut c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.0));
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn current_process_user_sid() -> Result<Vec<u8>, ShmError> {
    let mut raw_token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.map_err(|_| {
        let code = unsafe { GetLastError().0 };
        ShmError::Win32 {
            op: "OpenProcessToken",
            code,
        }
    })?;
    let token = OwnedHandle(raw_token);

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
    let err = unsafe { GetLastError() };
    if err != ERROR_INSUFFICIENT_BUFFER || needed == 0 {
        return Err(ShmError::Win32 {
            op: "GetTokenInformation(size)",
            code: err.0,
        });
    }

    let mut buf = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
    }
    .map_err(|_| {
        let code = unsafe { GetLastError().0 };
        ShmError::Win32 {
            op: "GetTokenInformation",
            code,
        }
    })?;

    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let sid = token_user.User.Sid;
    if !unsafe { IsValidSid(sid).as_bool() } {
        return Err(ShmError::UntrustedMappingOwner);
    }
    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    let mut out = vec![0u8; sid_len];
    unsafe {
        std::ptr::copy_nonoverlapping(sid.0 as *const u8, out.as_mut_ptr(), sid_len);
    }
    Ok(out)
}

pub fn current_user_sid_string() -> Result<String, ShmError> {
    let mut sid_bytes = current_process_user_sid()?;
    let mut wide_ptr = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(PSID(sid_bytes.as_mut_ptr() as *mut c_void), &mut wide_ptr)
    }
    .map_err(|_| {
        let code = unsafe { GetLastError().0 };
        ShmError::Win32 {
            op: "ConvertSidToStringSidW",
            code,
        }
    })?;
    let _guard = LocalAllocGuard(wide_ptr.0 as *mut c_void);
    let s = unsafe { wide_ptr.to_string() }.map_err(|_| ShmError::UntrustedMappingOwner)?;
    Ok(s)
}

/// Builds a restrictive Win32 `SECURITY_DESCRIPTOR`:
/// `D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;<current-user>)S:(ML;;NW;;;LW)`
/// restricting access strictly to SYSTEM, Administrators, and current user,
/// while blocking Low-integrity write-up.
pub fn build_restrictive_shm_sd() -> Result<OwnedSecurityDescriptor, ShmError> {
    let user_sid = current_user_sid_string()?;
    let sddl_with_sacl =
        format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})S:(ML;;NW;;;LW)");
    if let Ok(sd) = convert_sddl(&sddl_with_sacl) {
        return Ok(sd);
    }
    let sddl_dacl_only = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{user_sid})");
    convert_sddl(&sddl_dacl_only)
}

fn convert_sddl(sddl: &str) -> Result<OwnedSecurityDescriptor, ShmError> {
    let wide = to_wide_null(sddl);
    let mut raw_sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            SDDL_REVISION_1,
            &mut raw_sd,
            None,
        )
    }
    .map_err(|_| {
        let code = unsafe { GetLastError().0 };
        ShmError::Win32 {
            op: "ConvertStringSecurityDescriptorToSecurityDescriptorW",
            code,
        }
    })?;
    Ok(OwnedSecurityDescriptor { raw: raw_sd })
}

/// Checks whether `owner_sid` is the current process user, Builtin Administrators, or LocalSystem.
pub fn is_sid_trusted(owner_sid: PSID) -> Result<bool, ShmError> {
    if owner_sid.0.is_null() || !unsafe { IsValidSid(owner_sid).as_bool() } {
        return Ok(false);
    }

    let mut cur_sid = current_process_user_sid()?;
    if unsafe { EqualSid(owner_sid, PSID(cur_sid.as_mut_ptr() as *mut c_void)) }.is_ok() {
        return Ok(true);
    }
    if unsafe { IsWellKnownSid(owner_sid, WinBuiltinAdministratorsSid).as_bool() } {
        return Ok(true);
    }
    if unsafe { IsWellKnownSid(owner_sid, WinLocalSystemSid).as_bool() } {
        return Ok(true);
    }
    Ok(false)
}

/// Verifies the kernel object's owner SID via `GetSecurityInfo`, returning
/// `Err(ShmError::UntrustedMappingOwner)` if owned by an untrusted/squatting principal.
pub fn verify_handle_owner_trusted(handle: HANDLE) -> Result<(), ShmError> {
    let mut owner_sid = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner_sid),
            None,
            None,
            None,
            Some(&mut sd),
        )
    };
    let _guard = LocalAllocGuard(sd.0);
    if status.0 != 0 {
        return Err(ShmError::Win32 {
            op: "GetSecurityInfo",
            code: status.0,
        });
    }
    if !is_sid_trusted(owner_sid)? {
        return Err(ShmError::UntrustedMappingOwner);
    }
    Ok(())
}

/// Inspects owner + DACL SDDL string for a kernel handle (diagnostic/test helper).
pub fn inspect_handle_sddl(handle: HANDLE) -> Result<String, ShmError> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            info,
            None,
            None,
            None,
            None,
            Some(&mut sd),
        )
    };
    let _guard = LocalAllocGuard(sd.0);
    if status.0 != 0 {
        return Err(ShmError::Win32 {
            op: "GetSecurityInfo(inspect)",
            code: status.0,
        });
    }
    let mut sddl_ptr = PWSTR::null();
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            info,
            &mut sddl_ptr,
            None,
        )
    }
    .map_err(|_| {
        let code = unsafe { GetLastError().0 };
        ShmError::Win32 {
            op: "ConvertSecurityDescriptorToStringSecurityDescriptorW",
            code,
        }
    })?;
    let _sddl_guard = LocalAllocGuard(sddl_ptr.0 as *mut c_void);
    let s = unsafe { sddl_ptr.to_string() }.map_err(|_| ShmError::UntrustedMappingOwner)?;
    Ok(s)
}
