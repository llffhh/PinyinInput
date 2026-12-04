//! Unprivileged local Named Pipe client for `pinyin_ctl` (`status`, `uninstall`, `settings`).

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::mem::size_of;

use pinyin_protocol::{
    pipe_name_for_sid, read_frame, write_frame, Arch, ImeError, IpcRequest, IpcResponse,
    RequestPayload, ResponsePayload, PROTOCOL_VERSION,
};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ,
};

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Result<Self, ImeError> {
        if handle.is_invalid() || handle.0.is_null() {
            return Err(ImeError::IpcUnavailable("invalid Win32 handle".into()));
        }
        Ok(Self(handle))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: Valid owned handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedLocalMem(HLOCAL);

impl Drop for OwnedLocalMem {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: Valid LocalAlloc memory.
            unsafe {
                let _ = LocalFree(self.0);
            }
        }
    }
}

/// Result of probing a running `pinyin_server.exe` over the per-user Named Pipe.
#[derive(Debug, Clone, Default)]
pub struct ServerProbe {
    pub running: bool,
    pub server_pid: Option<u32>,
    pub open_handles: Option<u32>,
    pub private_memory_bytes: Option<u64>,
}

/// Returns the current process owner's canonical Windows SID string (`S-1-5-...`).
pub fn current_user_sid() -> Result<String, ImeError> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` is valid for current process.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).map_err(|err| {
            ImeError::IpcUnavailable(format!("OpenProcessToken failed: {err}"))
        })?;
    }
    let token = OwnedHandle::new(raw_token)?;

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token.raw(), TokenUser, None, 0, &mut needed) };
    if needed == 0 {
        return Err(ImeError::IpcUnavailable(
            "GetTokenInformation(TokenUser) returned zero size".into(),
        ));
    }

    let mut buf = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
        .map_err(|err| ImeError::IpcUnavailable(format!("GetTokenInformation failed: {err}")))?;
    }

    if buf.len() < size_of::<TOKEN_USER>() {
        return Err(ImeError::IpcUnavailable(
            "TokenUser buffer smaller than TOKEN_USER".into(),
        ));
    }

    let token_user: TOKEN_USER = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
    let mut sid_pwstr = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr).map_err(|err| {
            ImeError::IpcUnavailable(format!("ConvertSidToStringSidW failed: {err}"))
        })?;
    }
    let _mem = OwnedLocalMem(HLOCAL(sid_pwstr.0 as *mut c_void));

    let sid = unsafe { sid_pwstr.to_string() }.map_err(|err| {
        ImeError::InvalidInput(format!("failed to decode user SID string: {err}"))
    })?;
    let _ = pipe_name_for_sid(&sid)?;
    Ok(sid)
}

fn open_user_pipe(wait_ms: u32) -> Result<std::fs::File, ImeError> {
    let sid = current_user_sid()?;
    let pipe_name = pipe_name_for_sid(&sid)?;
    let mut wide: Vec<u16> = pipe_name.encode_utf16().collect();
    wide.push(0);

    // Non-blocking / bounded probe so `status` and `uninstall` never stall when server is stopped.
    let _ = unsafe { WaitNamedPipeW(PCWSTR::from_raw(wide.as_ptr()), wait_ms) };

    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe_name)
        .map_err(|err| ImeError::IpcUnavailable(format!("unable to connect to {pipe_name}: {err}")))
}

/// Sends a single RPC request to the current user's `pinyin_server.exe` over the Named Pipe.
pub fn send_single_rpc(payload: RequestPayload) -> Result<ResponsePayload, ImeError> {
    let mut pipe = open_user_pipe(200)?;
    let req = IpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 1,
        payload,
    };
    write_frame(&mut pipe, &req)?;
    let resp: IpcResponse = read_frame(&mut pipe)?;
    resp.result
}

/// Probes liveness, PID, handle count, and private working memory of the running `pinyin_server.exe`.
pub fn probe_server_health() -> ServerProbe {
    let Ok(mut pipe) = open_user_pipe(150) else {
        return ServerProbe::default();
    };

    let hs_req = IpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 1,
        payload: RequestPayload::Handshake {
            client_pid: std::process::id(),
            client_arch: if cfg!(target_arch = "x86") {
                Arch::X86
            } else {
                Arch::X64
            },
            protocol_version: PROTOCOL_VERSION,
        },
    };
    if write_frame(&mut pipe, &hs_req).is_err() {
        return ServerProbe::default();
    }
    let server_pid = match read_frame::<_, IpcResponse>(&mut pipe) {
        Ok(IpcResponse {
            result: Ok(ResponsePayload::HandshakeAck { server_pid, .. }),
            ..
        }) => Some(server_pid),
        _ => return ServerProbe::default(),
    };

    let ping_req = IpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 2,
        payload: RequestPayload::Ping,
    };
    if write_frame(&mut pipe, &ping_req).is_err() {
        return ServerProbe {
            running: true,
            server_pid,
            open_handles: None,
            private_memory_bytes: server_pid.and_then(query_private_memory_bytes),
        };
    }

    let open_handles = match read_frame::<_, IpcResponse>(&mut pipe) {
        Ok(IpcResponse {
            result: Ok(ResponsePayload::Pong { open_handles, .. }),
            ..
        }) => Some(open_handles),
        _ => None,
    };

    let private_memory_bytes = server_pid.and_then(query_private_memory_bytes);

    ServerProbe {
        running: true,
        server_pid,
        open_handles,
        private_memory_bytes,
    }
}

/// Queries private committed memory (`PrivateUsage`) for `pid` via Win32 `K32GetProcessMemoryInfo`.
pub fn query_private_memory_bytes(pid: u32) -> Option<u64> {
    // SAFETY: Opening process with query-only access for memory counters.
    let raw_proc = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
            false,
            pid,
        )
        .or_else(|_| OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid))
        .ok()?
    };
    let proc_handle = OwnedHandle::new(raw_proc).ok()?;

    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };

    // SAFETY: `PROCESS_MEMORY_COUNTERS_EX` is layout-compatible with `PROCESS_MEMORY_COUNTERS`
    // when `cb` is set to `size_of::<PROCESS_MEMORY_COUNTERS_EX>()`.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            proc_handle.raw(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
    };
    if ok.as_bool() {
        Some(counters.PrivateUsage as u64)
    } else {
        None
    }
}
