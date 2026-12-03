//! Acceptance tests for `C-02` (TSF-to-Engine Local IPC Protocol),
//! `E-09` (`IpcProtocolViolation`), `E-10` (`IpcVersionMismatch`),
//! `INV-09` (Zero Admin Background Execution / SID SDDL isolation),
//! and `INV-10` (Bounded OS Handle Stability 10,000-cycle soak test).

use std::io::Cursor;
use std::sync::Arc;

use pinyin_engine::PinyinEngine;
use pinyin_protocol::{
    decode_frame, encode_frame, pipe_name_for_sid, read_frame, save_config, validate_frame_len,
    write_frame, AppConfig, Arch, FuzzyFlags, ImeError, IpcRequest, IpcResponse, KeyAction,
    RequestPayload, ResponsePayload, ScreenRect, SessionId, MAX_IPC_FRAME_BYTES, PROTOCOL_VERSION,
};
use pinyin_server::{build_pipe_sddl, CallerIntegrity, ServerHandler};
use pinyin_store::UserLexiconStore;
use tempfile::TempDir;

use crate::fixtures::{letter_key_down, LexiconFixture};

const SAMPLE_SID: &str = "S-1-5-21-3623811015-3361044348-30300820-1013";

/// `C-02`: `pipe_name_for_sid` constructs `\\.\pipe\PinyinIme.<USER_SID>.v1` and rejects invalid SIDs.
#[test]
fn c02_pipe_name_for_sid_validates_and_formats() {
    let pipe = pipe_name_for_sid(SAMPLE_SID).expect("valid SID must produce pipe name");
    assert_eq!(pipe, format!(r"\\.\pipe\PinyinIme.{SAMPLE_SID}.v1"));

    for bad_sid in ["", "not-a-sid", r"S-1-5-21-1\..\evil", "S-1-5-21-1;drop"] {
        let err = pipe_name_for_sid(bad_sid).expect_err("invalid SID must be rejected");
        assert!(
            matches!(err.error_id(), "E-01" | "E-09"),
            "expected E-01 or E-09 for bad SID {bad_sid:?}, got {}",
            err.error_id()
        );
    }
}

/// `C-02`, `INV-09`: `build_pipe_sddl` enforces `OWNER_USER` + `ALL APPLICATION PACKAGES`
/// (`AC` / `S-1-15-2-1`) DACL and Low mandatory label SACL `S:(ML;;NW;;;LW)`, without granting Everyone (`WD`).
#[test]
fn c02_build_pipe_sddl_enforces_dacl_sacl_and_rejects_bad_sid_inv09() {
    let sddl = build_pipe_sddl(SAMPLE_SID).expect("build SDDL for valid SID");
    assert!(
        sddl.contains(SAMPLE_SID),
        "SDDL must grant access to OWNER_USER SID: {sddl}"
    );
    assert!(
        sddl.contains("AC") || sddl.contains("S-1-15-2-1"),
        "SDDL must grant access to ALL APPLICATION PACKAGES (AC / S-1-15-2-1): {sddl}"
    );
    assert!(
        sddl.contains("S:(ML;;NW;;;LW)"),
        "SDDL must include Low mandatory label SACL S:(ML;;NW;;;LW): {sddl}"
    );
    assert!(
        !sddl.contains(";;;WD)") && !sddl.contains("S-1-1-0"),
        "SDDL must never grant access to Everyone (WD): {sddl}"
    );

    // Reject SDDL injection attempt.
    let err = build_pipe_sddl("S-1-5-21-123)(A;;GA;;;WD")
        .expect_err("SDDL injection payload must be rejected");
    assert!(matches!(err.error_id(), "E-01" | "E-09"));
}

/// `C-02`, `E-09`: `validate_frame_len` enforces `1..=65536` bytes and rejects `0` or `> 65536`
/// with `E-09 IpcProtocolViolation`.
#[test]
fn c02_e09_validate_frame_len_bounds() {
    assert_eq!(validate_frame_len(1).expect("min bound 1"), 1);
    assert_eq!(
        validate_frame_len(MAX_IPC_FRAME_BYTES as u32).expect("max bound 65536"),
        MAX_IPC_FRAME_BYTES
    );

    for bad_len in [0u32, (MAX_IPC_FRAME_BYTES as u32) + 1, u32::MAX] {
        let err = validate_frame_len(bad_len).expect_err("out-of-bounds frame len must fail");
        assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
        assert_eq!(err.error_id(), "E-09");
    }
}

/// `C-02`, `E-09`: `encode_frame`/`decode_frame` and `write_frame`/`read_frame` round-trip
/// 4-byte LE length-prefixed postcard frames and reject zero, oversized, and corrupt frames.
#[test]
fn c02_e09_frame_roundtrip_and_protocol_violation_rejection() {
    let req = IpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 42,
        payload: RequestPayload::Handshake {
            client_pid: 1234,
            client_arch: Arch::X64,
            protocol_version: PROTOCOL_VERSION,
        },
    };

    let bytes = encode_frame(&req).expect("encode IpcRequest");
    assert!(bytes.len() > 4);
    let prefix = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    assert_eq!(prefix, bytes.len() - 4);
    let decoded: IpcRequest = decode_frame(&bytes).expect("decode IpcRequest");
    assert_eq!(decoded, req);

    // Stream write_frame / read_frame round-trip.
    let mut buf = Vec::new();
    write_frame(&mut buf, &req).expect("write_frame");
    let mut cursor = Cursor::new(buf);
    let stream_decoded: IpcRequest = read_frame(&mut cursor).expect("read_frame");
    assert_eq!(stream_decoded, req);

    // Zero-length frame header -> E-09.
    let mut zero_hdr = Cursor::new(0u32.to_le_bytes().to_vec());
    let err = read_frame::<_, IpcRequest>(&mut zero_hdr).expect_err("zero frame len");
    assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
    assert_eq!(err.error_id(), "E-09");

    // Pre-allocation OOM attack: header claims u32::MAX with only 4 bytes in stream -> immediate E-09.
    let mut oom_hdr = Cursor::new(u32::MAX.to_le_bytes().to_vec());
    let err = read_frame::<_, IpcRequest>(&mut oom_hdr).expect_err("oversized header");
    assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
    assert_eq!(err.error_id(), "E-09");

    // Corrupt payload bytes -> E-09.
    let mut corrupt = Vec::new();
    corrupt.extend_from_slice(&8u32.to_le_bytes());
    corrupt.extend_from_slice(&[0xFF; 8]);
    let err = decode_frame::<IpcRequest>(&corrupt).expect_err("corrupt postcard payload");
    assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
    assert_eq!(err.error_id(), "E-09");

    // Encoding a response larger than MAX_IPC_FRAME_BYTES -> E-09.
    let oversized_resp = IpcResponse {
        protocol_version: PROTOCOL_VERSION,
        request_id: 99,
        result: Ok(ResponsePayload::KeyResult(KeyAction::CommitAndConsume {
            text: "a".repeat(MAX_IPC_FRAME_BYTES + 1024),
            next_composition: None,
        })),
    };
    let err = encode_frame(&oversized_resp).expect_err("oversized encode must fail");
    assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
    assert_eq!(err.error_id(), "E-09");
}

/// `C-02`, `E-09`, `E-10`: `ServerHandler` handles handshake, key dispatch, session lifecycle,
/// config reload, version mismatch (`E-10`), and rejects `Shutdown`/`ReloadConfig` from
/// `CallerIntegrity::AppContainerOrLow` with `E-09`.
#[test]
fn c02_e09_e10_server_handler_dispatch_and_integrity_gates() {
    let fixture = LexiconFixture::build();
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("user_lexicon.db");
    let cfg_path = temp.path().join("config.toml");
    let store = Arc::new(UserLexiconStore::open(&db_path).expect("open store"));
    let engine = Arc::new(PinyinEngine::new(
        fixture.open_base(),
        Some(Arc::clone(&store)),
    ));
    let handler =
        ServerHandler::new(engine, Some(store), cfg_path.clone()).expect("create ServerHandler");

    // 1. Version mismatch on envelope -> E-10.
    let bad_ver = handler.handle_request(
        IpcRequest {
            protocol_version: PROTOCOL_VERSION + 1,
            request_id: 1,
            payload: RequestPayload::Ping,
        },
        CallerIntegrity::MediumOrHigher,
    );
    assert_eq!(bad_ver.request_id, 1);
    let err = bad_ver.result.expect_err("mismatched protocol version");
    assert!(matches!(err, ImeError::IpcVersionMismatch(_)));
    assert_eq!(err.error_id(), "E-10");

    // 2. Version mismatch inside Handshake payload -> E-10.
    let bad_hs = handler.handle_request(
        IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 2,
            payload: RequestPayload::Handshake {
                client_pid: 42,
                client_arch: Arch::X86,
                protocol_version: PROTOCOL_VERSION + 2,
            },
        },
        CallerIntegrity::AppContainerOrLow,
    );
    let err = bad_hs.result.expect_err("mismatched handshake version");
    assert!(matches!(err, ImeError::IpcVersionMismatch(_)));
    assert_eq!(err.error_id(), "E-10");

    // 3. Valid Handshake succeeds even for AppContainer clients.
    let hs = handler.handle_request(
        IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 3,
            payload: RequestPayload::Handshake {
                client_pid: 42,
                client_arch: Arch::X64,
                protocol_version: PROTOCOL_VERSION,
            },
        },
        CallerIntegrity::AppContainerOrLow,
    );
    assert!(matches!(
        hs.result,
        Ok(ResponsePayload::HandshakeAck { server_pid, .. }) if server_pid > 0
    ));

    // 4. ProcessKey ("z", "g"), UpdateCaret, SelectCandidate, EndSession.
    let sid = SessionId(77);
    let _ = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 4,
                payload: RequestPayload::ProcessKey {
                    session_id: sid,
                    key: letter_key_down('z', 100),
                    caret_rect: None,
                },
            },
            CallerIntegrity::AppContainerOrLow,
        )
        .result
        .expect("process 'z'");
    let resp_g = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 5,
                payload: RequestPayload::ProcessKey {
                    session_id: sid,
                    key: letter_key_down('g', 120),
                    caret_rect: Some(ScreenRect {
                        left: 10,
                        top: 20,
                        right: 12,
                        bottom: 40,
                        dpi: 96,
                    }),
                },
            },
            CallerIntegrity::AppContainerOrLow,
        )
        .result
        .expect("process 'g'");
    match resp_g {
        ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(view)) => {
            assert_eq!(view.preedit_raw, "zg");
            assert!(
                view.page.candidates.iter().any(|c| c.text == "中国"),
                "expected 中国 for jianpin zg, got {:?}",
                view.page.candidates
            );
        }
        other => panic!("expected ConsumeAndUpdate, got {other:?}"),
    }
    assert!(handler.active_session_count() >= 1);

    let caret_ack = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 6,
                payload: RequestPayload::UpdateCaret {
                    session_id: sid,
                    caret_rect: ScreenRect {
                        left: 50,
                        top: 60,
                        right: 52,
                        bottom: 80,
                        dpi: 96,
                    },
                },
            },
            CallerIntegrity::AppContainerOrLow,
        )
        .result
        .expect("update caret");
    assert_eq!(caret_ack, ResponsePayload::Ack);

    let sel = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 7,
                payload: RequestPayload::SelectCandidate {
                    session_id: sid,
                    index: 0,
                },
            },
            CallerIntegrity::AppContainerOrLow,
        )
        .result
        .expect("select candidate 0");
    assert!(matches!(
        sel,
        ResponsePayload::KeyResult(KeyAction::CommitAndConsume { .. })
    ));

    let end = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 8,
                payload: RequestPayload::EndSession { session_id: sid },
            },
            CallerIntegrity::AppContainerOrLow,
        )
        .result
        .expect("end session");
    assert_eq!(end, ResponsePayload::Ack);
    assert_eq!(handler.active_session_count(), 0);

    // 5. Security boundary (TB-2 / E-09): AppContainerOrLow MUST be rejected on Shutdown & ReloadConfig.
    for (req_id, payload) in [
        (9u64, RequestPayload::Shutdown),
        (10u64, RequestPayload::ReloadConfig),
    ] {
        let denied = handler.handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: req_id,
                payload,
            },
            CallerIntegrity::AppContainerOrLow,
        );
        let err = denied
            .result
            .expect_err("AppContainer caller must be rejected");
        assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
        assert_eq!(err.error_id(), "E-09");
    }

    // 6. MediumOrHigher caller succeeds on ReloadConfig and Shutdown.
    let cfg = AppConfig {
        fuzzy: FuzzyFlags::Z_ZH,
        ..AppConfig::default()
    };
    save_config(&cfg_path, &cfg).expect("save config with Z_ZH");

    let reload = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 11,
                payload: RequestPayload::ReloadConfig,
            },
            CallerIntegrity::MediumOrHigher,
        )
        .result
        .expect("MediumOrHigher ReloadConfig");
    assert_eq!(reload, ResponsePayload::Ack);

    let shutdown = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 12,
                payload: RequestPayload::Shutdown,
            },
            CallerIntegrity::MediumOrHigher,
        )
        .result
        .expect("MediumOrHigher Shutdown");
    assert_eq!(shutdown, ResponsePayload::Ack);
}

/// `INV-10`: Under a sustained soak test of `10,000` sequential
/// `ProcessKey` / `SelectCandidate` (`record_commit`) / `EndSession` cycles,
/// `open_handles` delta between cycle `500` and cycle `10,000` MUST be `<= 16`,
/// and `active_sessions` MUST return to `0`.
#[test]
fn inv10_soak_10000_cycles_bounded_os_handles() {
    let fixture = LexiconFixture::build();
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("soak_user_lexicon.db");
    let cfg_path = temp.path().join("config.toml");
    let store = Arc::new(UserLexiconStore::open(&db_path).expect("open soak store"));
    let engine = Arc::new(PinyinEngine::new(
        fixture.open_base(),
        Some(Arc::clone(&store)),
    ));
    let handler = ServerHandler::new(engine, Some(store), cfg_path).expect("create soak handler");

    let mut handles_at_500 = 0u32;
    let mut req_id = 1u64;

    for cycle in 1..=10_000u64 {
        let sid = SessionId(cycle);
        let ts = cycle * 100;

        let _ = handler
            .handle_request(
                IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id,
                    payload: RequestPayload::ProcessKey {
                        session_id: sid,
                        key: letter_key_down('z', ts),
                        caret_rect: None,
                    },
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .expect("soak key z");
        req_id += 1;

        let _ = handler
            .handle_request(
                IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id,
                    payload: RequestPayload::ProcessKey {
                        session_id: sid,
                        key: letter_key_down('g', ts + 10),
                        caret_rect: None,
                    },
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .expect("soak key g");
        req_id += 1;

        let _ = handler
            .handle_request(
                IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id,
                    payload: RequestPayload::SelectCandidate {
                        session_id: sid,
                        index: 0,
                    },
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .expect("soak select");
        req_id += 1;

        let _ = handler
            .handle_request(
                IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id,
                    payload: RequestPayload::EndSession { session_id: sid },
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .expect("soak end session");
        req_id += 1;

        if cycle == 500 {
            let pong = handler
                .handle_request(
                    IpcRequest {
                        protocol_version: PROTOCOL_VERSION,
                        request_id: req_id,
                        payload: RequestPayload::Ping,
                    },
                    CallerIntegrity::MediumOrHigher,
                )
                .result
                .expect("ping at 500");
            req_id += 1;
            match pong {
                ResponsePayload::Pong { open_handles, .. } => {
                    handles_at_500 = open_handles;
                }
                other => panic!("expected Pong, got {other:?}"),
            }
        }
    }

    let pong_end = handler
        .handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: req_id,
                payload: RequestPayload::Ping,
            },
            CallerIntegrity::MediumOrHigher,
        )
        .result
        .expect("ping at 10000");

    match pong_end {
        ResponsePayload::Pong {
            active_sessions,
            open_handles,
            ..
        } => {
            assert_eq!(active_sessions, 0, "all soak sessions must be released");
            let delta = open_handles.saturating_sub(handles_at_500);
            assert!(
                delta <= 16,
                "INV-10 handle leak detected: cycle 500={handles_at_500}, cycle 10000={open_handles}, delta={delta} > 16"
            );
        }
        other => panic!("expected Pong, got {other:?}"),
    }
}
