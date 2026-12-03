use std::io::{self, ErrorKind, Read, Write};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::error::ImeError;
use crate::types::{
    Arch, InputModeState, KeyAction, KeyEvent, ScreenRect, SessionId, MAX_IPC_FRAME_BYTES,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub protocol_version: u16,
    pub request_id: u64,
    pub payload: RequestPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RequestPayload {
    Handshake {
        client_pid: u32,
        client_arch: Arch,
        protocol_version: u16,
    },
    ProcessKey {
        session_id: SessionId,
        key: KeyEvent,
        caret_rect: Option<ScreenRect>,
    },
    SelectCandidate {
        session_id: SessionId,
        index: u8,
    },
    UpdateCaret {
        session_id: SessionId,
        caret_rect: ScreenRect,
    },
    EndSession {
        session_id: SessionId,
    },
    ReloadConfig,
    Ping,
    /// Graceful server stop (used by `pinyin_ctl uninstall`; requires Medium+ integrity caller).
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub protocol_version: u16,
    pub request_id: u64,
    pub result: Result<ResponsePayload, ImeError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResponsePayload {
    HandshakeAck {
        server_pid: u32,
        mode: InputModeState,
    },
    KeyResult(KeyAction),
    Ack,
    Pong {
        active_sessions: u32,
        open_handles: u32,
        uptime_secs: u64,
    },
}

/// Validates a canonical Windows SID string (`S-1-<authority>(-<subauthority>){1,15}`).
fn is_valid_windows_sid(user_sid: &str) -> bool {
    const MAX_SID_AUTHORITY: u64 = 0x0000_FFFF_FFFF_FFFF;
    const MAX_SUBAUTHORITIES: usize = 15;

    if user_sid.is_empty() || !user_sid.is_ascii() {
        return false;
    }

    let mut parts = user_sid.split('-');
    if parts.next() != Some("S") {
        return false;
    }

    // Windows SID revision is always 1.
    if parts.next() != Some("1") {
        return false;
    }

    // 48-bit identifier authority (decimal digits only).
    let Some(authority_str) = parts.next() else {
        return false;
    };
    if authority_str.is_empty() || !authority_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(authority) = authority_str.parse::<u64>() else {
        return false;
    };
    if authority > MAX_SID_AUTHORITY {
        return false;
    }

    // Between 1 and 15 32-bit sub-authorities (decimal digits only).
    let mut sub_count = 0usize;
    for sub in parts {
        if sub.is_empty() || !sub.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if sub.parse::<u32>().is_err() {
            return false;
        }
        sub_count += 1;
        if sub_count > MAX_SUBAUTHORITIES {
            return false;
        }
    }

    sub_count >= 1
}

/// Constructs the per-user Named Pipe path `\\.\pipe\PinyinIme.<USER_SID>.v1`.
/// Rejects malformed or injection-containing SID strings with `E-01 InvalidInput`.
pub fn pipe_name_for_sid(user_sid: &str) -> Result<String, ImeError> {
    if !is_valid_windows_sid(user_sid) {
        return Err(ImeError::InvalidInput(
            "invalid Windows SID string for Named Pipe path".into(),
        ));
    }
    Ok(format!(r"\\.\pipe\PinyinIme.{user_sid}.v1"))
}

/// Validates a 4-byte frame length header against `1..=MAX_IPC_FRAME_BYTES` (`E-09`)
/// prior to allocating a receive buffer.
pub fn validate_frame_len(len: u32) -> Result<usize, ImeError> {
    let len_usize = usize::try_from(len).map_err(|_| {
        ImeError::IpcProtocolViolation(format!("IPC frame length {len} exceeds platform usize"))
    })?;
    if len_usize == 0 || len_usize > MAX_IPC_FRAME_BYTES {
        return Err(ImeError::IpcProtocolViolation(format!(
            "IPC frame length {len} outside permitted bounds 1..={MAX_IPC_FRAME_BYTES}"
        )));
    }
    Ok(len_usize)
}

/// Serializes `msg` into a 4-byte little-endian length-prefixed `postcard` frame.
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, ImeError> {
    let payload = postcard::to_stdvec(msg).map_err(|err| {
        ImeError::IpcProtocolViolation(format!("failed to serialize IPC message: {err}"))
    })?;
    let len_u32 = u32::try_from(payload.len()).map_err(|_| {
        ImeError::IpcProtocolViolation("serialized IPC message exceeds u32 length".into())
    })?;
    validate_frame_len(len_u32)?;

    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_u32.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Validates and decodes a complete 4-byte little-endian length-prefixed `postcard` frame.
pub fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<T, ImeError> {
    if buf.len() < 4 {
        return Err(ImeError::IpcProtocolViolation(
            "IPC frame shorter than 4-byte length prefix".into(),
        ));
    }
    let declared_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let payload_len = validate_frame_len(declared_len)?;
    let payload = &buf[4..];
    if payload.len() != payload_len {
        return Err(ImeError::IpcProtocolViolation(format!(
            "IPC frame length mismatch: header={payload_len}, actual={}",
            payload.len()
        )));
    }
    decode_payload(payload)
}

fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ImeError> {
    let (msg, remaining) = postcard::take_from_bytes::<T>(payload).map_err(|err| {
        ImeError::IpcProtocolViolation(format!("failed to deserialize IPC payload: {err}"))
    })?;
    if !remaining.is_empty() {
        return Err(ImeError::IpcProtocolViolation(format!(
            "IPC frame contains {} trailing bytes after payload",
            remaining.len()
        )));
    }
    Ok(msg)
}

fn map_write_io_error(err: io::Error) -> ImeError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            ImeError::IpcTimeout(format!("IPC frame write timed out: {err}"))
        }
        _ => ImeError::IpcUnavailable(format!("IPC frame write failed: {err}")),
    }
}

fn map_header_read_io_error(err: io::Error) -> ImeError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            ImeError::IpcTimeout(format!("IPC header read timed out: {err}"))
        }
        _ => ImeError::IpcUnavailable(format!("IPC header read failed: {err}")),
    }
}

fn map_payload_read_io_error(err: io::Error) -> ImeError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            ImeError::IpcTimeout(format!("IPC payload read timed out: {err}"))
        }
        ErrorKind::UnexpectedEof => {
            ImeError::IpcProtocolViolation(format!("truncated IPC frame payload: {err}"))
        }
        _ => ImeError::IpcUnavailable(format!("IPC payload read failed: {err}")),
    }
}

/// Encodes and writes a bounded IPC frame to `writer`, then flushes.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), ImeError> {
    let frame = encode_frame(msg)?;
    writer.write_all(&frame).map_err(map_write_io_error)?;
    writer.flush().map_err(map_write_io_error)?;
    Ok(())
}

/// Reads a bounded IPC frame from `reader`, validating the 4-byte length prefix
/// against `1..=MAX_IPC_FRAME_BYTES` BEFORE allocating the payload buffer (`E-09`).
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, ImeError> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .map_err(map_header_read_io_error)?;
    let declared_len = u32::from_le_bytes(header);
    let payload_len = validate_frame_len(declared_len)?;

    let mut payload = vec![0u8; payload_len];
    reader
        .read_exact(&mut payload)
        .map_err(map_payload_read_io_error)?;
    decode_payload(&payload)
}
