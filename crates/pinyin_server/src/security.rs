//! Win32 token integrity checks, SDDL construction, and RAII handle wrappers (`C-02`, `INV-09`, `INV-10`, `TB-2`).

use std::ffi::c_void;
use std::mem::size_of;

use pinyin_protocol::{pipe_name_for_sid, ImeError};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, RevertToSelf,
    TokenIntegrityLevel, TokenIsAppContainer, TokenUser, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessHandleCount, OpenProcessToken, OpenThreadToken,
};

use crate::CallerIntegrity;

/// Windows Mandatory Integrity RID for Medium Integrity (`S-1-16-8192`).
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
/// Windows Mandatory Integrity RID for High Integrity / Elevated (`S-1-16-12288`).
pub const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;

/// RAII wrapper around a Win32 `HANDLE` that always closes on `Drop` (`INV-10`).
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

// SAFETY: Win32 kernel handles are process-global opaque identifiers safe to send across threads.
unsafe impl Send for OwnedHandle {}
// SAFETY: Shared references only expose the raw handle value for Win32 APIs that synchronize internally.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Wraps a valid Win32 `HANDLE`, rejecting null or `INVALID_HANDLE_VALUE`.
    pub fn new(handle: HANDLE) -> Result<Self, ImeError> {
        if handle.is_invalid() || handle.0.is_null() {
            return Err(ImeError::IpcUnavailable("received invalid Win32 handle".into()));
        }
        Ok(Self(handle))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: `self.0` is a valid owned handle not yet closed.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII wrapper around memory allocated by Win32 `LocalAlloc` / `ConvertStringSecurityDescriptor*` (`INV-10`).
#[derive(Debug)]
pub struct OwnedLocalMem(HLOCAL);

// SAFETY: `HLOCAL` points to process-heap memory owned exclusively by this wrapper.
unsafe impl Send for OwnedLocalMem {}

impl OwnedLocalMem {
    pub fn from_raw(mem: HLOCAL) -> Self {
        Self(mem)
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.0 .0
    }
}

impl Drop for OwnedLocalMem {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: `self.0` was allocated by a Win32 API expecting `LocalFree`.
            unsafe {
                let _ = LocalFree(self.0);
            }
        }
    }
}

/// RAII guard that guarantees `RevertToSelf()` runs after `ImpersonateNamedPipeClient`.
struct ImpersonationGuard;

impl Drop for ImpersonationGuard {
    fn drop(&mut self) {
        // SAFETY: Always reverts the current thread's impersonation token.
        unsafe {
            let _ = RevertToSelf();
        }
    }
}

/// Builds the SDDL string enforcing `OWNER_USER` + `S-1-15-2-1` (`AC`) DACL
/// and Low mandatory label SACL `S:(ML;;NW;;;LW)` (`C-02`, `INV-09`, `TB-2`).
pub fn build_pipe_sddl(user_sid: &str) -> Result<String, ImeError> {
    // Re-use strict canonical SID validation from `pinyin_protocol` (`E-01`).
    let _ = pipe_name_for_sid(user_sid)?;
    Ok(format!(
        "D:(A;;GRGW;;;{user_sid})(A;;GRGW;;;AC)S:(ML;;NW;;;LW)"
    ))
}

/// Converts an SDDL string into an owned Win32 `SECURITY_DESCRIPTOR` buffer.
pub fn build_security_descriptor_from_sddl(sddl: &str) -> Result<OwnedLocalMem, ImeError> {
    let mut wide: Vec<u16> = sddl.encode_utf16().collect();
    wide.push(0);

    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `wide` is NUL-terminated UTF-16; `sd` receives a LocalAlloc-owned security descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR::from_raw(wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|err| {
            ImeError::IpcProtocolViolation(format!("failed to parse pipe SDDL: {err}"))
        })?;
    }
    if sd.0.is_null() {
        return Err(ImeError::IpcProtocolViolation(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW returned null".into(),
        ));
    }
    Ok(OwnedLocalMem::from_raw(HLOCAL(sd.0)))
}

/// Builds `SECURITY_ATTRIBUTES` referencing an `OwnedLocalMem` security descriptor.
pub fn security_attributes_for(sd: &OwnedLocalMem) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.as_ptr(),
        bInheritHandle: false.into(),
    }
}

/// Returns the current process owner's canonical Windows SID string (`S-1-5-...`).
pub fn current_user_sid() -> Result<String, ImeError> {
    let token = open_current_process_token()?;
    let buf = query_token_info(token.raw(), TokenUser)?;
    if buf.len() < size_of::<TOKEN_USER>() {
        return Err(ImeError::IpcUnavailable(
            "TokenUser buffer smaller than TOKEN_USER".into(),
        ));
    }

    // SAFETY: `buf` is aligned via `Vec<u64>`? No, `Vec<u8>`, so read_unaligned is safe.
    let token_user: TOKEN_USER = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
    let mut sid_pwstr = PWSTR::null();
    // SAFETY: `token_user.User.Sid` points into `buf` which stays alive for this call.
    unsafe {
        ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr).map_err(|err| {
            ImeError::IpcUnavailable(format!("ConvertSidToStringSidW failed: {err}"))
        })?;
    }
    let _sid_mem = OwnedLocalMem::from_raw(HLOCAL(sid_pwstr.0 as *mut c_void));

    // SAFETY: `sid_pwstr` is a valid NUL-terminated UTF-16 string returned by Win32.
    let sid_str = unsafe { sid_pwstr.to_string() }.map_err(|err| {
        ImeError::InvalidInput(format!("failed to decode user SID UTF-16 string: {err}"))
    })?;
    let _ = pipe_name_for_sid(&sid_str)?;
    Ok(sid_str)
}

/// Queries the current process token's Mandatory Integrity RID (`0x1000` Low, `0x2000` Medium, `0x3000` High).
pub fn current_process_integrity_rid() -> Result<u32, ImeError> {
    let token = open_current_process_token()?;
    token_integrity_rid(token.raw())
}

/// Classifies the current process token as `AppContainerOrLow` or `MediumOrHigher`.
pub fn current_process_caller_integrity() -> Result<CallerIntegrity, ImeError> {
    let token = open_current_process_token()?;
    if is_token_app_container(token.raw())? {
        return Ok(CallerIntegrity::AppContainerOrLow);
    }
    let rid = token_integrity_rid(token.raw())?;
    if rid < SECURITY_MANDATORY_MEDIUM_RID {
        Ok(CallerIntegrity::AppContainerOrLow)
    } else {
        Ok(CallerIntegrity::MediumOrHigher)
    }
}

/// Enforces `INV-09`: refuses to run `pinyin_server.exe` if the process is elevated (`>= High Integrity`).
pub fn ensure_medium_integrity() -> Result<(), ImeError> {
    let rid = current_process_integrity_rid()?;
    if rid >= SECURITY_MANDATORY_HIGH_RID {
        return Err(ImeError::ElevationRequired(format!(
            "INV-09 violation: pinyin_server.exe refuses to run elevated (integrity RID 0x{rid:04X} >= 0x{SECURITY_MANDATORY_HIGH_RID:04X})"
        )));
    }
    Ok(())
}

/// Returns the live OS handle count of the current process (`INV-10`).
pub fn current_process_handle_count() -> u32 {
    let mut count = 0u32;
    // SAFETY: `GetCurrentProcess()` returns the valid pseudo-handle for this process.
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    if ok.is_ok() {
        count
    } else {
        0
    }
}

/// Inspects a connected Named Pipe client's token integrity after at least one byte has been read (`TB-2`).
pub fn classify_pipe_client_integrity(pipe: HANDLE) -> Result<CallerIntegrity, ImeError> {
    // SAFETY: `pipe` is a valid connected Named Pipe handle from which data has already been read.
    unsafe {
        ImpersonateNamedPipeClient(pipe).map_err(|err| {
            ImeError::IpcProtocolViolation(format!("ImpersonateNamedPipeClient failed: {err}"))
        })?;
    }
    let _revert_guard = ImpersonationGuard;

    let mut raw_token = HANDLE::default();
    // SAFETY: We are currently impersonating the pipe client on this thread.
    unsafe {
        OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut raw_token).map_err(|err| {
            ImeError::IpcProtocolViolation(format!("OpenThreadToken failed: {err}"))
        })?;
    }
    let token = OwnedHandle::new(raw_token)?;

    // Check AppContainer flag first.
    if is_token_app_container(token.raw())? {
        return Ok(CallerIntegrity::AppContainerOrLow);
    }

    let rid = token_integrity_rid(token.raw())?;
    if rid < SECURITY_MANDATORY_MEDIUM_RID {
        Ok(CallerIntegrity::AppContainerOrLow)
    } else {
        Ok(CallerIntegrity::MediumOrHigher)
    }
}

fn open_current_process_token() -> Result<OwnedHandle, ImeError> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` is always valid for the current process.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).map_err(|err| {
            ImeError::IpcUnavailable(format!("OpenProcessToken failed: {err}"))
        })?;
    }
    OwnedHandle::new(raw_token)
}

fn query_token_info(
    token: HANDLE,
    class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> Result<Vec<u8>, ImeError> {
    let mut needed = 0u32;
    // First probe returns required buffer size.
    let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut needed) };
    if needed == 0 {
        return Err(ImeError::IpcProtocolViolation(
            "GetTokenInformation returned 0-byte size".into(),
        ));
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has at least `needed` bytes available for `GetTokenInformation`.
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
        .map_err(|err| {
            ImeError::IpcProtocolViolation(format!("GetTokenInformation failed: {err}"))
        })?;
    }
    Ok(buf)
}

fn is_token_app_container(token: HANDLE) -> Result<bool, ImeError> {
    let mut is_app_container = 0u32;
    let mut needed = 0u32;
    // SAFETY: `is_app_container` is a 4-byte `u32` buffer matching `TokenIsAppContainer`.
    unsafe {
        GetTokenInformation(
            token,
            TokenIsAppContainer,
            Some((&mut is_app_container as *mut u32).cast::<c_void>()),
            size_of::<u32>() as u32,
            &mut needed,
        )
        .map_err(|err| {
            ImeError::IpcProtocolViolation(format!(
                "GetTokenInformation(TokenIsAppContainer) failed: {err}"
            ))
        })?;
    }
    Ok(is_app_container != 0)
}

fn token_integrity_rid(token: HANDLE) -> Result<u32, ImeError> {
    let buf = query_token_info(token, TokenIntegrityLevel)?;
    if buf.len() < size_of::<TOKEN_MANDATORY_LABEL>() {
        return Err(ImeError::IpcProtocolViolation(
            "TokenIntegrityLevel buffer smaller than TOKEN_MANDATORY_LABEL".into(),
        ));
    }
    // SAFETY: `TOKEN_MANDATORY_LABEL` starts with `SID_AND_ATTRIBUTES`.
    let label: TOKEN_MANDATORY_LABEL =
        unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
    let sid_attr: SID_AND_ATTRIBUTES = label.Label;
    if sid_attr.Sid.0.is_null() {
        return Err(ImeError::IpcProtocolViolation(
            "TokenIntegrityLevel SID is null".into(),
        ));
    }

    // SAFETY: `sid_attr.Sid` points into `buf` which remains alive for the duration of this call.
    let sub_count_ptr = unsafe { GetSidSubAuthorityCount(sid_attr.Sid) };
    if sub_count_ptr.is_null() {
        return Err(ImeError::IpcProtocolViolation(
            "GetSidSubAuthorityCount returned null".into(),
        ));
    }
    let sub_count = unsafe { *sub_count_ptr };
    if sub_count == 0 {
        return Err(ImeError::IpcProtocolViolation(
            "integrity SID has zero subauthorities".into(),
        ));
    }
    let rid_ptr = unsafe { GetSidSubAuthority(sid_attr.Sid, u32::from(sub_count - 1)) };
    if rid_ptr.is_null() {
        return Err(ImeError::IpcProtocolViolation(
            "GetSidSubAuthority returned null".into(),
        ));
    }
    Ok(unsafe { *rid_ptr })
}
