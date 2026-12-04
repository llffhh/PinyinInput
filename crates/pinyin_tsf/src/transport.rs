//! Production Windows Named Pipe `IpcTransport` client (`C-01`, `C-02`, `INV-07`, `INV-08`, `INV-09`).
//!
//! Uses Win32 overlapped I/O (`FILE_FLAG_OVERLAPPED` + `WaitForSingleObject` + `CancelIoEx`)
//! to enforce strict bounded RPC deadlines (default `50 ms`) without ever blocking the host UI thread.
//! All Win32 handles and allocations are RAII-wrapped.

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use pinyin_protocol::{
    decode_frame, encode_frame, pipe_name_for_sid, validate_frame_len, ImeError, IpcRequest,
    IpcResponse, PROTOCOL_VERSION,
};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, HMODULE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenUser, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
    CREATE_NO_WINDOW, DETACHED_PROCESS,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::session::IpcTransport;

/// Stored `HINSTANCE`/`HMODULE` of the loaded `pinyin_tsf` DLL (set by `DllMain`).
static DLL_MODULE_HANDLE: AtomicIsize = AtomicIsize::new(0);

/// Records the DLL module handle from `DllMain` so `pinyin_server.exe` can be located beside the DLL.
pub(crate) fn set_dll_module_handle(raw: isize) {
    DLL_MODULE_HANDLE.store(raw, Ordering::Relaxed);
}

/// RAII wrapper around a Win32 `HANDLE` ensuring deterministic `CloseHandle` on drop.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_invalid() || handle.0.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: Handle is uniquely owned by `OwnedHandle` and valid.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII wrapper around a Win32 `LocalAlloc` wide string (`ConvertSidToStringSidW`).
struct LocalWideString(PWSTR);

impl Drop for LocalWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer was allocated by `ConvertSidToStringSidW` via `LocalAlloc`.
            unsafe {
                let _ = LocalFree(HLOCAL(self.0 .0.cast::<c_void>()));
            }
        }
    }
}

/// Production Windows Named Pipe IPC client connecting to `\\.\pipe\PinyinIme.<USER_SID>.v1`.
#[derive(Debug, Clone)]
pub struct NamedPipeTransport {
    pipe_name: String,
    server_exe_override: Option<PathBuf>,
}

impl NamedPipeTransport {
    /// Creates a transport targeting the current Windows user's isolated Named Pipe.
    pub fn for_current_user() -> Result<Self, ImeError> {
        let sid = current_user_sid()?;
        let pipe_name = pipe_name_for_sid(&sid)?;
        Ok(Self {
            pipe_name,
            server_exe_override: None,
        })
    }

    /// Creates a transport with an explicit pipe path and optional server executable override.
    ///
    /// Useful for isolated integration and unit testing against a local Named Pipe instance.
    pub fn with_pipe_name(
        pipe_name: impl Into<String>,
        server_exe_override: Option<PathBuf>,
    ) -> Self {
        Self {
            pipe_name: pipe_name.into(),
            server_exe_override,
        }
    }

    /// Returns the target Windows Named Pipe path.
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    fn resolve_server_exe(&self) -> Option<PathBuf> {
        if let Some(path) = &self.server_exe_override {
            return Some(path.clone());
        }

        // 1. Prefer `pinyin_server.exe` located alongside the loaded TSF DLL.
        if let Some(dll_dir) = current_dll_directory() {
            let beside_dll = dll_dir.join("pinyin_server.exe");
            if beside_dll.is_file() {
                return Some(beside_dll);
            }
        }

        // 2. Fallback to `%ProgramFiles%\PinyinIme\pinyin_server.exe`.
        let program_files =
            std::env::var_os("ProgramFiles").or_else(|| std::env::var_os("PROGRAMFILES"))?;
        let installed = Path::new(&program_files)
            .join("PinyinIme")
            .join("pinyin_server.exe");
        if installed.is_file() {
            return Some(installed);
        }

        None
    }
}

impl IpcTransport for NamedPipeTransport {
    fn send(&self, request: &IpcRequest, timeout_ms: u64) -> Result<IpcResponse, ImeError> {
        let frame = encode_frame(request)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));

        let pipe = connect_pipe_overlapped(&self.pipe_name, deadline)?;
        let event = create_manual_reset_event()?;

        write_all_with_deadline(pipe.raw(), event.raw(), &frame, deadline)?;

        let mut header = [0u8; 4];
        read_exact_with_deadline(pipe.raw(), event.raw(), &mut header, deadline, true)?;
        let declared_len = u32::from_le_bytes(header);
        // TB-2 / E-09: validate bounded length strictly BEFORE allocating payload memory.
        let payload_len = validate_frame_len(declared_len)?;

        let mut full_frame = vec![0u8; 4 + payload_len];
        full_frame[..4].copy_from_slice(&header);
        read_exact_with_deadline(pipe.raw(), event.raw(), &mut full_frame[4..], deadline, false)?;

        let response: IpcResponse = decode_frame(&full_frame)?;
        if response.protocol_version != PROTOCOL_VERSION {
            return Err(ImeError::IpcVersionMismatch(format!(
                "server protocol version {} != client {}",
                response.protocol_version, PROTOCOL_VERSION
            )));
        }
        if response.request_id != request.request_id {
            return Err(ImeError::IpcProtocolViolation(format!(
                "response request_id {} != expected {}",
                response.request_id, request.request_id
            )));
        }

        Ok(response)
    }

    fn try_spawn_server(&self) -> Result<(), ImeError> {
        // INV-09: never spawn an elevated copy of `pinyin_server.exe` from an Admin host process.
        if is_current_process_elevated().unwrap_or(false) {
            return Err(ImeError::IpcUnavailable(
                "skipping on-demand server spawn from elevated host process (INV-09)".into(),
            ));
        }

        let Some(server_exe) = self.resolve_server_exe() else {
            return Err(ImeError::IpcUnavailable(
                "pinyin_server.exe not found beside DLL or in %ProgramFiles%\\PinyinIme".into(),
            ));
        };

        Command::new(&server_exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags((CREATE_NO_WINDOW | DETACHED_PROCESS).0)
            .spawn()
            .map_err(|err| {
                ImeError::IpcUnavailable(format!("failed to spawn pinyin_server.exe: {err}"))
            })?;

        Ok(())
    }
}

/// Resolves the canonical Windows SID string (`S-1-...`) of the current process token user.
pub fn current_user_sid() -> Result<String, ImeError> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle valid for `OpenProcessToken`.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).map_err(|err| {
            ImeError::IpcUnavailable(format!("OpenProcessToken(TOKEN_QUERY) failed: {err}"))
        })?;
    }
    let token = OwnedHandle::new(raw_token)
        .ok_or_else(|| ImeError::IpcUnavailable("OpenProcessToken returned null handle".into()))?;

    let mut needed_len = 0u32;
    // SAFETY: Querying required buffer size with null buffer is documented Win32 behavior.
    let _ = unsafe { GetTokenInformation(token.raw(), TokenUser, None, 0, &mut needed_len) };
    if needed_len == 0 {
        return Err(ImeError::IpcUnavailable(
            "GetTokenInformation(TokenUser) returned zero length".into(),
        ));
    }

    let mut buffer = vec![0u8; needed_len as usize];
    if buffer.len() < std::mem::size_of::<TOKEN_USER>() {
        return Err(ImeError::IpcUnavailable(
            "GetTokenInformation(TokenUser) returned buffer smaller than TOKEN_USER".into(),
        ));
    }

    // SAFETY: `buffer` is allocated with `needed_len` (>= size_of::<TOKEN_USER>()) bytes for `TOKEN_USER`.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            needed_len,
            &mut needed_len,
        )
        .map_err(|err| {
            ImeError::IpcUnavailable(format!("GetTokenInformation(TokenUser) failed: {err}"))
        })?;
    }

    if (needed_len as usize) < std::mem::size_of::<TOKEN_USER>() {
        return Err(ImeError::IpcUnavailable(
            "GetTokenInformation(TokenUser) wrote fewer bytes than TOKEN_USER".into(),
        ));
    }

    // SAFETY: `buffer` has at least `size_of::<TOKEN_USER>()` initialized bytes written by
    // `GetTokenInformation`; `read_unaligned` avoids constructing an unaligned reference into `Vec<u8>`.
    let token_user = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_pwstr = PWSTR::null();
    // SAFETY: `token_user.User.Sid` points into `buffer`, which remains alive across this call.
    unsafe {
        ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr).map_err(|err| {
            ImeError::IpcUnavailable(format!("ConvertSidToStringSidW failed: {err}"))
        })?;
    }
    let _guard = LocalWideString(sid_pwstr);

    // SAFETY: `ConvertSidToStringSidW` guarantees a NUL-terminated UTF-16 string.
    let sid_string = unsafe { sid_pwstr.to_string() }.map_err(|err| {
        ImeError::IpcUnavailable(format!("failed to decode user SID string: {err}"))
    })?;
    Ok(sid_string)
}

fn is_current_process_elevated() -> Result<bool, ImeError> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle valid for `OpenProcessToken`.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).map_err(|err| {
            ImeError::IpcUnavailable(format!("OpenProcessToken failed: {err}"))
        })?;
    }
    let token = OwnedHandle::new(raw_token)
        .ok_or_else(|| ImeError::IpcUnavailable("OpenProcessToken returned null handle".into()))?;

    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    let struct_size = u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).unwrap_or(4);
    // SAFETY: `elevation` has exact size `struct_size` for `TokenElevation`.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            struct_size,
            &mut ret_len,
        )
        .map_err(|err| {
            ImeError::IpcUnavailable(format!("GetTokenInformation(TokenElevation) failed: {err}"))
        })?;
    }

    Ok(elevation.TokenIsElevated != 0)
}

fn current_dll_directory() -> Option<PathBuf> {
    let raw = DLL_MODULE_HANDLE.load(Ordering::Relaxed);
    if raw == 0 {
        return None;
    }
    let hmod = HMODULE(raw as *mut c_void);
    let mut buf = vec![0u16; 1024];
    // SAFETY: `hmod` is the module handle received in `DllMain`, `buf` is valid UTF-16 storage.
    let len = unsafe { GetModuleFileNameW(hmod, &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = PathBuf::from(OsString::from_wide(&buf[..len]));
    path.parent().map(Path::to_path_buf)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsString::from(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn remaining_timeout_ms(deadline: Instant) -> Result<u32, ImeError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(ImeError::IpcTimeout("IPC deadline exceeded".into()));
    }
    let rem = deadline.saturating_duration_since(now).as_millis();
    Ok(u32::try_from(rem.max(1)).unwrap_or(u32::MAX - 1))
}

fn connect_pipe_overlapped(pipe_name: &str, deadline: Instant) -> Result<OwnedHandle, ImeError> {
    let wide = to_wide_null(pipe_name);
    let mut waited_busy = false;

    loop {
        // SAFETY: `wide` is NUL-terminated UTF-16; all flags are valid `CreateFileW` arguments.
        let result = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };

        match result {
            Ok(handle) if handle != INVALID_HANDLE_VALUE => {
                return OwnedHandle::new(handle).ok_or_else(|| {
                    ImeError::IpcUnavailable("CreateFileW returned invalid pipe handle".into())
                });
            }
            Ok(_) => {
                return Err(ImeError::IpcUnavailable(
                    "CreateFileW returned INVALID_HANDLE_VALUE".into(),
                ));
            }
            Err(_) => {
                // SAFETY: Calling `GetLastError` immediately after failed Win32 API call.
                let last_err = unsafe { GetLastError() };
                if last_err == ERROR_PIPE_BUSY && !waited_busy {
                    waited_busy = true;
                    let wait_ms = remaining_timeout_ms(deadline)?;
                    // SAFETY: `wide` is NUL-terminated UTF-16 pipe path.
                    let waited = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), wait_ms) };
                    if waited.as_bool() {
                        continue;
                    }
                    // SAFETY: Immediate `GetLastError` after `WaitNamedPipeW`.
                    let wait_err = unsafe { GetLastError() };
                    if wait_err == ERROR_SEM_TIMEOUT {
                        return Err(ImeError::IpcTimeout(
                            "timed out waiting for busy Named Pipe".into(),
                        ));
                    }
                    return Err(ImeError::IpcUnavailable(format!(
                        "WaitNamedPipeW failed with Win32 error {}",
                        wait_err.0
                    )));
                }
                if last_err == ERROR_FILE_NOT_FOUND {
                    return Err(ImeError::IpcUnavailable(
                        "PinyinIme Named Pipe not found (server not running)".into(),
                    ));
                }
                return Err(ImeError::IpcUnavailable(format!(
                    "failed to open Named Pipe (Win32 error {})",
                    last_err.0
                )));
            }
        }
    }
}

fn create_manual_reset_event() -> Result<OwnedHandle, ImeError> {
    // SAFETY: Unnamed manual-reset event with default security attributes.
    let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|err| ImeError::IpcUnavailable(format!("CreateEventW failed: {err}")))?;
    OwnedHandle::new(handle)
        .ok_or_else(|| ImeError::IpcUnavailable("CreateEventW returned invalid handle".into()))
}

fn wait_overlapped(
    pipe: HANDLE,
    event: HANDLE,
    overlapped: &OVERLAPPED,
    deadline: Instant,
) -> Result<usize, ImeError> {
    let wait_ms = remaining_timeout_ms(deadline)?;
    // SAFETY: `event` is a valid event handle created by `CreateEventW`.
    let wait_status = unsafe { WaitForSingleObject(event, wait_ms) };
    if wait_status != WAIT_OBJECT_0 {
        // Cancel pending I/O and synchronously drain cancellation so stack `OVERLAPPED`
        // and I/O buffers are guaranteed unused by the kernel before returning.
        // SAFETY: `pipe` and `overlapped` remain valid until `GetOverlappedResult(..., true)` returns.
        unsafe {
            let _ = CancelIoEx(pipe, Some(overlapped));
            let mut cancelled = 0u32;
            let _ = GetOverlappedResult(pipe, overlapped, &mut cancelled, true);
        }
        return Err(ImeError::IpcTimeout(
            "Named Pipe overlapped I/O exceeded deadline".into(),
        ));
    }

    let mut transferred = 0u32;
    // SAFETY: Event signaled completion of `overlapped` on `pipe`.
    unsafe {
        GetOverlappedResult(pipe, overlapped, &mut transferred, false).map_err(|err| {
            ImeError::IpcUnavailable(format!("GetOverlappedResult failed: {err}"))
        })?;
    }
    Ok(transferred as usize)
}

fn write_all_with_deadline(
    pipe: HANDLE,
    event: HANDLE,
    buf: &[u8],
    deadline: Instant,
) -> Result<(), ImeError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let _ = remaining_timeout_ms(deadline)?;
        // SAFETY: `event` is a valid manual-reset event handle.
        unsafe {
            ResetEvent(event)
                .map_err(|err| ImeError::IpcUnavailable(format!("ResetEvent failed: {err}")))?;
        }

        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };

        // SAFETY: `pipe` is an overlapped pipe handle; `buf[offset..]` and `overlapped` stay
        // pinned on the stack until I/O finishes or `CancelIoEx` + `GetOverlappedResult` completes.
        let write_res = unsafe { WriteFile(pipe, Some(&buf[offset..]), None, Some(&mut overlapped)) };
        let written = match write_res {
            Ok(()) => {
                let mut transferred = 0u32;
                // SAFETY: Synchronous completion of overlapped write.
                unsafe {
                    GetOverlappedResult(pipe, &overlapped, &mut transferred, false).map_err(
                        |err| ImeError::IpcUnavailable(format!("GetOverlappedResult failed: {err}")),
                    )?;
                }
                transferred as usize
            }
            Err(_) => {
                // SAFETY: Immediate `GetLastError` after failed `WriteFile`.
                let last_err = unsafe { GetLastError() };
                if last_err == ERROR_IO_PENDING {
                    wait_overlapped(pipe, event, &overlapped, deadline)?
                } else {
                    return Err(ImeError::IpcUnavailable(format!(
                        "WriteFile on Named Pipe failed (Win32 error {})",
                        last_err.0
                    )));
                }
            }
        };

        if written == 0 {
            return Err(ImeError::IpcUnavailable(
                "WriteFile on Named Pipe transferred 0 bytes".into(),
            ));
        }
        offset += written;
    }
    Ok(())
}

fn read_exact_with_deadline(
    pipe: HANDLE,
    event: HANDLE,
    buf: &mut [u8],
    deadline: Instant,
    is_header: bool,
) -> Result<(), ImeError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let _ = remaining_timeout_ms(deadline)?;
        // SAFETY: `event` is a valid manual-reset event handle.
        unsafe {
            ResetEvent(event)
                .map_err(|err| ImeError::IpcUnavailable(format!("ResetEvent failed: {err}")))?;
        }

        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };

        // SAFETY: `pipe` is an overlapped pipe handle; `buf[offset..]` and `overlapped` remain
        // valid until I/O completes or cancellation drains in `wait_overlapped`.
        let read_res = unsafe { ReadFile(pipe, Some(&mut buf[offset..]), None, Some(&mut overlapped)) };
        let read_bytes = match read_res {
            Ok(()) => {
                let mut transferred = 0u32;
                // SAFETY: Synchronous completion of overlapped read.
                unsafe {
                    GetOverlappedResult(pipe, &overlapped, &mut transferred, false).map_err(
                        |err| ImeError::IpcUnavailable(format!("GetOverlappedResult failed: {err}")),
                    )?;
                }
                transferred as usize
            }
            Err(_) => {
                // SAFETY: Immediate `GetLastError` after failed `ReadFile`.
                let last_err = unsafe { GetLastError() };
                if last_err == ERROR_IO_PENDING {
                    wait_overlapped(pipe, event, &overlapped, deadline)?
                } else {
                    return Err(ImeError::IpcUnavailable(format!(
                        "ReadFile on Named Pipe failed (Win32 error {})",
                        last_err.0
                    )));
                }
            }
        };

        if read_bytes == 0 {
            return if is_header && offset == 0 {
                Err(ImeError::IpcUnavailable(
                    "Named Pipe closed before response header".into(),
                ))
            } else {
                Err(ImeError::IpcProtocolViolation(
                    "truncated Named Pipe response frame".into(),
                ))
            };
        }
        offset += read_bytes;
    }
    Ok(())
}
