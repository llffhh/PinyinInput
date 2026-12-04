//! Per-user ACL-hardened Named Pipe server loop (`C-02`, `INV-09`, `INV-10`, `TB-2`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use pinyin_protocol::{
    decode_frame, encode_frame, pipe_name_for_sid, validate_frame_len, ImeError, IpcRequest,
    IPC_TIMEOUT_MS, MAX_IPC_FRAME_BYTES,
};
use tracing::{debug, info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_PIPE_CONNECTED,
    HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::security::{
    build_pipe_sddl, build_security_descriptor_from_sddl, classify_pipe_client_integrity,
    security_attributes_for, OwnedHandle, OwnedLocalMem,
};
use crate::{CallerIntegrity, ServerHandler};

/// Per-connection bounded I/O timeout for frame payload reads & response writes (`TB-2`, `B.7 #7`).
pub(crate) const CONNECTION_IO_TIMEOUT_MS: u32 = IPC_TIMEOUT_MS as u32;

/// Runs the multi-instance per-user Named Pipe server loop until a `MediumOrHigher` caller
/// sends `RequestPayload::Shutdown`.
pub fn run_pipe_server(user_sid: &str, handler: Arc<ServerHandler>) -> Result<(), ImeError> {
    let pipe_name = pipe_name_for_sid(user_sid)?;
    let sddl = build_pipe_sddl(user_sid)?;
    run_pipe_server_with_name(&pipe_name, &sddl, handler)
}

/// Runs the Named Pipe server loop on an explicit pipe name and SDDL (used by `run_pipe_server`
/// and isolated unit tests).
pub fn run_pipe_server_with_name(
    pipe_name: &str,
    sddl: &str,
    handler: Arc<ServerHandler>,
) -> Result<(), ImeError> {
    run_pipe_server_inner(pipe_name, sddl, handler, None)
}

#[cfg(test)]
pub(crate) fn run_pipe_server_with_integrity_override(
    pipe_name: &str,
    sddl: &str,
    handler: Arc<ServerHandler>,
    integrity_override: CallerIntegrity,
) -> Result<(), ImeError> {
    run_pipe_server_inner(pipe_name, sddl, handler, Some(integrity_override))
}

fn run_pipe_server_inner(
    pipe_name: &str,
    sddl: &str,
    handler: Arc<ServerHandler>,
    integrity_override: Option<CallerIntegrity>,
) -> Result<(), ImeError> {
    let sd = build_security_descriptor_from_sddl(sddl)?;

    let shutdown_event = create_manual_reset_event()?;
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let mut worker_handles: Vec<thread::JoinHandle<()>> = Vec::new();

    info!(pipe = %pipe_name, "starting per-user Named Pipe server");

    while !shutdown_flag.load(Ordering::SeqCst) && !handler.is_shutdown_requested() {
        let pipe = create_pipe_instance(pipe_name, &sd)?;
        let connect_event = create_manual_reset_event()?;

        let connected = wait_for_client_connect(pipe.raw(), connect_event.raw(), shutdown_event.raw())?;
        if !connected {
            break;
        }

        // Reap completed worker threads periodically so thread/handle count stays strictly bounded (`INV-10`).
        reap_finished_workers(&mut worker_handles);

        let worker_handler = Arc::clone(&handler);
        let worker_shutdown_flag = Arc::clone(&shutdown_flag);
        let worker_shutdown_handle = shutdown_event.raw().0 as usize;

        match thread::Builder::new()
            .name("pinyin-pipe-client".into())
            .spawn(move || {
                handle_client_connection(
                    pipe,
                    worker_handler,
                    worker_shutdown_flag,
                    HANDLE(worker_shutdown_handle as *mut c_void),
                    integrity_override,
                );
            }) {
            Ok(jh) => worker_handles.push(jh),
            Err(err) => {
                warn!("failed to spawn pipe client worker thread: {err}");
            }
        }
    }

    // Signal shutdown to all connected clients and wait briefly for clean thread exit.
    shutdown_flag.store(true, Ordering::SeqCst);
    // SAFETY: `shutdown_event` is owned by this function and still open.
    unsafe {
        let _ = SetEvent(shutdown_event.raw());
    }
    for jh in worker_handles {
        let _ = jh.join();
    }

    info!("per-user Named Pipe server stopped cleanly");
    Ok(())
}

fn reap_finished_workers(workers: &mut Vec<thread::JoinHandle<()>>) {
    let mut idx = 0;
    while idx < workers.len() {
        if workers[idx].is_finished() {
            let jh = workers.swap_remove(idx);
            let _ = jh.join();
        } else {
            idx += 1;
        }
    }
}

fn create_manual_reset_event() -> Result<OwnedHandle, ImeError> {
    // SAFETY: Creates an unnamed manual-reset Win32 event initially unsignaled.
    let raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|err| ImeError::IpcUnavailable(format!("CreateEventW failed: {err}")))?;
    OwnedHandle::new(raw)
}

fn create_pipe_instance(pipe_name: &str, sd: &OwnedLocalMem) -> Result<OwnedHandle, ImeError> {
    let mut wide_name: Vec<u16> = pipe_name.encode_utf16().collect();
    wide_name.push(0);
    let sa = security_attributes_for(sd);

    // SAFETY: `wide_name` is NUL-terminated UTF-16; `sa` points to a valid `SECURITY_DESCRIPTOR` in `sd`.
    let raw = unsafe {
        CreateNamedPipeW(
            PCWSTR::from_raw(wide_name.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            MAX_IPC_FRAME_BYTES as u32,
            MAX_IPC_FRAME_BYTES as u32,
            CONNECTION_IO_TIMEOUT_MS,
            Some(&sa),
        )
    };
    OwnedHandle::new(raw)
}

fn wait_for_client_connect(
    pipe: HANDLE,
    connect_event: HANDLE,
    shutdown_event: HANDLE,
) -> Result<bool, ImeError> {
    let mut ov = OVERLAPPED {
        hEvent: connect_event,
        ..Default::default()
    };

    // SAFETY: `pipe` was opened with `FILE_FLAG_OVERLAPPED` and `ov` stays pinned for this call.
    let res = unsafe { ConnectNamedPipe(pipe, Some(&mut ov)) };
    if res.is_ok() {
        return Ok(true);
    }

    let err = unsafe { GetLastError() };
    if err == ERROR_PIPE_CONNECTED {
        return Ok(true);
    }
    if err != ERROR_IO_PENDING {
        return Err(ImeError::IpcUnavailable(format!(
            "ConnectNamedPipe failed with Win32 error {}",
            err.0
        )));
    }

    let handles = [connect_event, shutdown_event];
    // SAFETY: Both event handles are valid until this function returns.
    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
    if wait == WAIT_OBJECT_0 {
        let mut transferred = 0u32;
        let ok = unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false) };
        return Ok(ok.is_ok());
    }

    // Shutdown event signaled: cancel pending ConnectNamedPipe BEFORE dropping `ov`!
    unsafe {
        let _ = CancelIoEx(pipe, Some(&ov));
        let mut transferred = 0u32;
        let _ = GetOverlappedResult(pipe, &ov, &mut transferred, true);
    }
    Ok(false)
}

fn handle_client_connection(
    pipe: OwnedHandle,
    handler: Arc<ServerHandler>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_event: HANDLE,
    integrity_override: Option<CallerIntegrity>,
) {
    let Ok(io_event) = create_manual_reset_event() else {
        return;
    };

    let mut cached_integrity: Option<CallerIntegrity> = integrity_override;

    while !shutdown_flag.load(Ordering::SeqCst) && !handler.is_shutdown_requested() {
        // 1. Read 4-byte length prefix (waiting indefinitely for next request OR shutdown signal).
        let mut hdr = [0u8; 4];
        match read_exact_overlapped(pipe.raw(), io_event.raw(), Some(shutdown_event), &mut hdr, None)
        {
            Ok(true) => {}
            Ok(false) => break, // Clean EOF or shutdown wakeup
            Err(err) => {
                debug!(error_id = err.error_id(), "client pipe header read ended");
                break;
            }
        }

        // 2. Pre-allocation frame bound check (`TB-2`, `E-09`).
        let declared_len = u32::from_le_bytes(hdr);
        let payload_len = match validate_frame_len(declared_len) {
            Ok(n) => n,
            Err(err) => {
                warn!(
                    error_id = err.error_id(),
                    declared_len,
                    "dropping pipe client after frame length violation"
                );
                break;
            }
        };

        // 3. Read exact payload bytes within bounded I/O timeout.
        let mut frame = Vec::with_capacity(4 + payload_len);
        frame.extend_from_slice(&hdr);
        frame.resize(4 + payload_len, 0u8);

        match read_exact_overlapped(
            pipe.raw(),
            io_event.raw(),
            Some(shutdown_event),
            &mut frame[4..],
            Some(CONNECTION_IO_TIMEOUT_MS),
        ) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                warn!(
                    error_id = err.error_id(),
                    "dropping pipe client after payload read error"
                );
                break;
            }
        }

        // 4. Inspect client integrity after reading data from pipe (`ImpersonateNamedPipeClient`).
        let caller = match cached_integrity {
            Some(c) => c,
            None => match classify_pipe_client_integrity(pipe.raw()) {
                Ok(c) => {
                    cached_integrity = Some(c);
                    c
                }
                Err(err) => {
                    warn!(
                        error_id = err.error_id(),
                        "dropping pipe client after integrity inspection failure"
                    );
                    break;
                }
            },
        };

        // 5. Decode and dispatch `IpcRequest`.
        let req: IpcRequest = match decode_frame(&frame) {
            Ok(r) => r,
            Err(err) => {
                warn!(
                    error_id = err.error_id(),
                    "dropping pipe client after malformed postcard frame"
                );
                break;
            }
        };

        let resp = handler.handle_request(req, caller);
        let resp_bytes = match encode_frame(&resp) {
            Ok(b) => b,
            Err(err) => {
                warn!(
                    error_id = err.error_id(),
                    "failed to encode IPC response frame"
                );
                break;
            }
        };

        if let Err(err) = write_all_overlapped(
            pipe.raw(),
            io_event.raw(),
            &resp_bytes,
            CONNECTION_IO_TIMEOUT_MS,
        ) {
            debug!(error_id = err.error_id(), "failed to write IPC response");
            break;
        }

        // SAFETY: Ensures client receives response before potential disconnect/shutdown.
        unsafe {
            let _ = FlushFileBuffers(pipe.raw());
        }

        if matches!(resp.result, Err(ImeError::IpcProtocolViolation(_))) {
            warn!(
                error_id = "E-09",
                "dropping pipe connection immediately after protocol/integrity violation"
            );
            break;
        }

        if handler.is_shutdown_requested() {
            shutdown_flag.store(true, Ordering::SeqCst);
            // SAFETY: `shutdown_event` outlives all client worker threads (joined before drop).
            unsafe {
                let _ = SetEvent(shutdown_event);
            }
            break;
        }
    }

    if handler.is_shutdown_requested() {
        shutdown_flag.store(true, Ordering::SeqCst);
        // SAFETY: `shutdown_event` outlives all client worker threads (joined before drop).
        unsafe {
            let _ = SetEvent(shutdown_event);
        }
    }

    // SAFETY: Detach server pipe instance before `OwnedHandle` closes it.
    unsafe {
        let _ = DisconnectNamedPipe(pipe.raw());
    }
}

/// Reads exactly `buf.len()` bytes using overlapped I/O.
/// Returns `Ok(true)` on complete read, `Ok(false)` on clean EOF or shutdown, or `Err(ImeError)`.
fn read_exact_overlapped(
    pipe: HANDLE,
    io_event: HANDLE,
    shutdown_event: Option<HANDLE>,
    buf: &mut [u8],
    timeout_ms: Option<u32>,
) -> Result<bool, ImeError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut ov = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let slice = &mut buf[offset..];
        let mut bytes_read = 0u32;

        // SAFETY: `slice` and `ov` stay valid until overlapped I/O finishes or is cancelled.
        let res = unsafe { ReadFile(pipe, Some(slice), Some(&mut bytes_read), Some(&mut ov)) };
        match res {
            Ok(()) => {
                if bytes_read == 0 {
                    return Ok(false);
                }
                offset += bytes_read as usize;
            }
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE {
                    return Ok(false);
                }
                if err == ERROR_MORE_DATA {
                    offset += bytes_read as usize;
                    continue;
                }
                if err != ERROR_IO_PENDING {
                    return Err(ImeError::IpcUnavailable(format!(
                        "ReadFile failed with Win32 error {}",
                        err.0
                    )));
                }

                let wait_timeout = timeout_ms.unwrap_or(INFINITE);
                let wait_res = if let Some(sh) = shutdown_event {
                    let handles = [io_event, sh];
                    unsafe { WaitForMultipleObjects(&handles, false, wait_timeout) }
                } else {
                    unsafe { WaitForSingleObject(io_event, wait_timeout) }
                };

                if wait_res == WAIT_OBJECT_0 {
                    let mut transferred = 0u32;
                    let ok = unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false) };
                    match ok {
                        Ok(()) => {
                            if transferred == 0 {
                                return Ok(false);
                            }
                            offset += transferred as usize;
                        }
                        Err(_) => {
                            let ov_err = unsafe { GetLastError() };
                            if ov_err == ERROR_BROKEN_PIPE {
                                return Ok(false);
                            }
                            if ov_err == ERROR_MORE_DATA {
                                offset += transferred as usize;
                                continue;
                            }
                            return Err(ImeError::IpcUnavailable(format!(
                                "GetOverlappedResult(read) failed with Win32 error {}",
                                ov_err.0
                            )));
                        }
                    }
                } else if wait_res == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                    // Shutdown signaled.
                    cancel_overlapped(pipe, &ov);
                    return Ok(false);
                } else if wait_res == WAIT_TIMEOUT {
                    cancel_overlapped(pipe, &ov);
                    return Err(ImeError::IpcTimeout("Named Pipe read timed out".into()));
                } else {
                    cancel_overlapped(pipe, &ov);
                    return Err(ImeError::IpcUnavailable(
                        "WaitForMultipleObjects failed during pipe read".into(),
                    ));
                }
            }
        }
    }
    Ok(true)
}

fn write_all_overlapped(
    pipe: HANDLE,
    io_event: HANDLE,
    buf: &[u8],
    timeout_ms: u32,
) -> Result<(), ImeError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut ov = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let slice = &buf[offset..];
        let mut bytes_written = 0u32;

        // SAFETY: `slice` and `ov` stay valid until overlapped I/O finishes or is cancelled.
        let res = unsafe { WriteFile(pipe, Some(slice), Some(&mut bytes_written), Some(&mut ov)) };
        match res {
            Ok(()) => {
                offset += bytes_written as usize;
            }
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(ImeError::IpcUnavailable(format!(
                        "WriteFile failed with Win32 error {}",
                        err.0
                    )));
                }
                let wait = unsafe { WaitForSingleObject(io_event, timeout_ms) };
                if wait == WAIT_OBJECT_0 {
                    let mut transferred = 0u32;
                    unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false) }.map_err(
                        |e| ImeError::IpcUnavailable(format!("GetOverlappedResult(write) failed: {e}")),
                    )?;
                    offset += transferred as usize;
                } else if wait == WAIT_TIMEOUT {
                    cancel_overlapped(pipe, &ov);
                    return Err(ImeError::IpcTimeout("Named Pipe write timed out".into()));
                } else {
                    cancel_overlapped(pipe, &ov);
                    return Err(ImeError::IpcUnavailable(
                        "WaitForSingleObject failed during pipe write".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn cancel_overlapped(pipe: HANDLE, ov: &OVERLAPPED) {
    // SAFETY: Must wait for cancelled I/O completion before dropping stack `OVERLAPPED` and buffer.
    unsafe {
        let _ = CancelIoEx(pipe, Some(ov));
        let mut transferred = 0u32;
        let _ = GetOverlappedResult(pipe, ov, &mut transferred, true);
    }
}
