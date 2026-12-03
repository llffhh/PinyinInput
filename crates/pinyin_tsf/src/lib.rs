//! Thin in-proc COM/TSF DLL (`x86_64` & `i686`), key/composition/mode state machine,
//! and bounded `50 ms` fail-open IPC client (`C-01`, `INV-07`, `TB-1`).

mod com;
mod guids;
mod session;
mod transport;

pub use com::{catch_unwind_hr, DllCanUnloadNow, DllGetClassObject, DllMain, PinyinClassFactory, PinyinTextService};
pub use guids::{CLSID_PINYIN_TSF, GUID_PINYIN_PROFILE, LANGID_ZH_CN};
pub use session::{
    is_shift_vk, IpcTransport, TsfSession, MAX_COMPOSITION_LEN, SPAWN_COOLDOWN_MS, VK_LSHIFT,
    VK_RSHIFT, VK_SHIFT,
};
pub use transport::{current_user_sid, NamedPipeTransport};

#[cfg(test)]
mod tests {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use pinyin_protocol::{
        decode_frame, encode_frame, pipe_name_for_sid, Candidate, CandidatePage, CandidateSource,
        CompositionView, HotkeySpec, ImeError, InputLanguage, InputModeState, IpcRequest,
        IpcResponse, KeyAction, KeyEvent, Modifiers, RequestPayload, ResponsePayload, ScreenRect,
        ScriptMode, SessionId, IPC_TIMEOUT_MS, PROTOCOL_VERSION, SHIFT_TAP_MAX_MS,
    };
    use windows::core::{IUnknown, Interface, GUID, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG,
        E_POINTER, E_UNEXPECTED, LPARAM, S_FALSE, S_OK, WPARAM,
    };
    use windows::Win32::Storage::FileSystem::{
        FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Com::IClassFactory;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::UI::TextServices::{ITfKeyEventSink, ITfTextInputProcessorEx};

    use super::com::decode_key_event;
    use super::*;

    const VK_F: u16 = 0x46;

    /// Serializes COM unloadability tests because `ACTIVE_OBJECT_COUNT` is process-global.
    static COM_TEST_MUTEX: Mutex<()> = Mutex::new(());
    static PIPE_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn default_chinese_mode() -> InputModeState {
        InputModeState {
            language: InputLanguage::Chinese,
            script: ScriptMode::Simplified,
        }
    }

    fn default_script_hotkey() -> HotkeySpec {
        HotkeySpec {
            vk: VK_F,
            modifiers: Modifiers {
                shift: true,
                ctrl: true,
                alt: false,
                win: false,
            },
        }
    }

    fn make_key(
        vk: u16,
        is_key_down: bool,
        is_repeat: bool,
        modifiers: Modifiers,
        timestamp_ms: u64,
    ) -> KeyEvent {
        KeyEvent {
            vk,
            scan_code: 0,
            is_key_down,
            is_repeat,
            modifiers,
            timestamp_ms,
        }
    }

    fn letter_down(ch: char, timestamp_ms: u64) -> KeyEvent {
        make_key(
            ch.to_ascii_uppercase() as u16,
            true,
            false,
            Modifiers::default(),
            timestamp_ms,
        )
    }

    fn sample_view(raw: &str, segmented: &str, text: &str) -> CompositionView {
        CompositionView {
            preedit_raw: raw.to_string(),
            preedit_segmented: segmented.to_string(),
            cursor_pos: raw.len(),
            page: CandidatePage {
                preedit_segmented: segmented.to_string(),
                page: 0,
                has_prev: false,
                has_next: false,
                candidates: vec![Candidate {
                    text: text.to_string(),
                    simplified_key: text.to_string(),
                    consumed_len: raw.len(),
                    source: CandidateSource::SystemWord,
                    score: 10.0,
                }],
            },
            selected_index: 0,
        }
    }

    enum MockReply {
        Payload(ResponsePayload),
        RawResponse(IpcResponse),
        TransportErr(ImeError),
        ServerErr(ImeError),
    }

    struct MockTransport {
        reply: Mutex<MockReply>,
        requests: Mutex<Vec<IpcRequest>>,
        send_count: AtomicU32,
        spawn_count: AtomicU32,
        last_timeout_ms: AtomicU64,
    }

    impl MockTransport {
        fn new(reply: MockReply) -> Arc<Self> {
            Arc::new(Self {
                reply: Mutex::new(reply),
                requests: Mutex::new(Vec::new()),
                send_count: AtomicU32::new(0),
                spawn_count: AtomicU32::new(0),
                last_timeout_ms: AtomicU64::new(0),
            })
        }

        fn set_reply(&self, reply: MockReply) {
            *self.reply.lock().unwrap() = reply;
        }

        fn recorded_requests(&self) -> Vec<IpcRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    struct SharedMock(Arc<MockTransport>);

    impl IpcTransport for SharedMock {
        fn send(&self, request: &IpcRequest, timeout_ms: u64) -> Result<IpcResponse, ImeError> {
            self.0.send_count.fetch_add(1, Ordering::SeqCst);
            self.0.last_timeout_ms.store(timeout_ms, Ordering::SeqCst);
            self.0.requests.lock().unwrap().push(request.clone());
            let guard = self.0.reply.lock().unwrap();
            match &*guard {
                MockReply::Payload(payload) => Ok(IpcResponse {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: Ok(payload.clone()),
                }),
                MockReply::RawResponse(resp) => Ok(resp.clone()),
                MockReply::TransportErr(err) => Err(err.clone()),
                MockReply::ServerErr(err) => Ok(IpcResponse {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: Err(err.clone()),
                }),
            }
        }

        fn try_spawn_server(&self) -> Result<(), ImeError> {
            self.0.spawn_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn shift_tap_boundaries_499_500_501_and_variants() {
        let mock = MockTransport::new(MockReply::Payload(ResponsePayload::Ack));
        let mut session = TsfSession::new(
            SharedMock(mock),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let sid = SessionId(1);
        let shift_mod = Modifiers {
            shift: true,
            ..Modifiers::default()
        };

        // 499 ms -> toggles Chinese -> English.
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_SHIFT, true, false, shift_mod, 1_000))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(session.mode().language, InputLanguage::Chinese);
        assert_eq!(
            session
                .on_key_event(
                    sid,
                    make_key(VK_SHIFT, false, false, Modifiers::default(), 1_499)
                )
                .unwrap(),
            KeyAction::ToggleMode(InputModeState {
                language: InputLanguage::English,
                script: ScriptMode::Simplified,
            })
        );

        // 500 ms exact boundary (VK_LSHIFT) -> toggles English -> Chinese.
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_LSHIFT, true, false, shift_mod, 2_000))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(
            session
                .on_key_event(
                    sid,
                    make_key(
                        VK_LSHIFT,
                        false,
                        false,
                        Modifiers::default(),
                        2_000 + SHIFT_TAP_MAX_MS
                    )
                )
                .unwrap(),
            KeyAction::ToggleMode(InputModeState {
                language: InputLanguage::Chinese,
                script: ScriptMode::Simplified,
            })
        );

        // 501 ms (VK_RSHIFT) -> must NOT toggle.
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_RSHIFT, true, false, shift_mod, 3_000))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(
            session
                .on_key_event(
                    sid,
                    make_key(
                        VK_RSHIFT,
                        false,
                        false,
                        Modifiers::default(),
                        3_000 + SHIFT_TAP_MAX_MS + 1
                    )
                )
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(session.mode().language, InputLanguage::Chinese);
    }

    #[test]
    fn shift_auto_repeat_and_intervening_keys_do_not_toggle() {
        let mock = MockTransport::new(MockReply::Payload(ResponsePayload::KeyResult(
            KeyAction::PassThrough,
        )));
        let mut session = TsfSession::new(
            SharedMock(mock),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let sid = SessionId(2);
        let shift_mod = Modifiers {
            shift: true,
            ..Modifiers::default()
        };

        // Hold Shift across OS auto-repeat events beyond 500 ms: original press timestamp must stick.
        session
            .on_key_event(sid, make_key(VK_SHIFT, true, false, shift_mod, 1_000))
            .unwrap();
        session
            .on_key_event(sid, make_key(VK_SHIFT, true, true, shift_mod, 1_450))
            .unwrap();
        let release = session
            .on_key_event(
                sid,
                make_key(VK_SHIFT, false, false, Modifiers::default(), 1_600),
            )
            .unwrap();
        assert_eq!(release, KeyAction::PassThrough);
        assert_eq!(session.mode().language, InputLanguage::Chinese);

        // Intervening letter 'A' cancels Shift tap.
        session
            .on_key_event(sid, make_key(VK_SHIFT, true, false, shift_mod, 2_000))
            .unwrap();
        session
            .on_key_event(sid, make_key(0x41, true, false, shift_mod, 2_050))
            .unwrap();
        session
            .on_key_event(sid, make_key(0x41, false, false, shift_mod, 2_080))
            .unwrap();
        assert_eq!(
            session
                .on_key_event(
                    sid,
                    make_key(VK_SHIFT, false, false, Modifiers::default(), 2_120)
                )
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(session.mode().language, InputLanguage::Chinese);

        // Shift pressed while Ctrl is held must not toggle.
        let ctrl_shift = Modifiers {
            shift: true,
            ctrl: true,
            ..Modifiers::default()
        };
        session
            .on_key_event(sid, make_key(VK_SHIFT, true, false, ctrl_shift, 3_000))
            .unwrap();
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_SHIFT, false, false, ctrl_shift, 3_100))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(session.mode().language, InputLanguage::Chinese);
    }

    #[test]
    fn shift_tap_during_active_composition_commits_raw_ascii_and_ends_session() {
        let mock = MockTransport::new(MockReply::Payload(ResponsePayload::KeyResult(
            KeyAction::ConsumeAndUpdate(sample_view("nihao", "ni hao", "你好")),
        )));
        let mut session = TsfSession::new(
            SharedMock(Arc::clone(&mock)),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let sid = SessionId(3);

        let update = session.on_key_event(sid, letter_down('n', 100)).unwrap();
        assert!(matches!(update, KeyAction::ConsumeAndUpdate(_)));
        assert_eq!(mock.last_timeout_ms.load(Ordering::SeqCst), IPC_TIMEOUT_MS);

        mock.set_reply(MockReply::Payload(ResponsePayload::Ack));
        let shift_mod = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        session
            .on_key_event(sid, make_key(VK_SHIFT, true, false, shift_mod, 200))
            .unwrap();
        let action = session
            .on_key_event(
                sid,
                make_key(VK_SHIFT, false, false, Modifiers::default(), 300),
            )
            .unwrap();

        assert_eq!(
            action,
            KeyAction::CommitAndConsume {
                text: "nihao".to_string(),
                next_composition: None,
            }
        );
        assert_eq!(session.mode().language, InputLanguage::English);
        assert!(!session.has_active_composition());

        let reqs = mock.recorded_requests();
        assert!(reqs
            .iter()
            .any(|r| matches!(r.payload, RequestPayload::EndSession { session_id } if session_id == sid)));
    }

    #[test]
    fn script_hotkey_toggles_and_ignores_repeats_and_english_skips_ipc() {
        let mock = MockTransport::new(MockReply::Payload(ResponsePayload::Ack));
        let mut session = TsfSession::new(
            SharedMock(Arc::clone(&mock)),
            InputModeState {
                language: InputLanguage::English,
                script: ScriptMode::Simplified,
            },
            default_script_hotkey(),
        );
        let sid = SessionId(4);

        // Regular key in English mode must PassThrough with zero IPC calls.
        assert_eq!(
            session.on_key_event(sid, letter_down('a', 100)).unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(mock.send_count.load(Ordering::SeqCst), 0);

        let ctrl_shift = Modifiers {
            shift: true,
            ctrl: true,
            ..Modifiers::default()
        };
        // Non-repeat key-down triggers Simplified -> Traditional.
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_F, true, false, ctrl_shift, 200))
                .unwrap(),
            KeyAction::ToggleMode(InputModeState {
                language: InputLanguage::English,
                script: ScriptMode::Traditional,
            })
        );
        // Auto-repeat of Ctrl+Shift+F must NOT toggle back.
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_F, true, true, ctrl_shift, 250))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(session.mode().script, ScriptMode::Traditional);

        // Key-up of Ctrl+Shift+F must NOT toggle back.
        assert_eq!(
            session
                .on_key_event(sid, make_key(VK_F, false, false, ctrl_shift, 280))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(session.mode().script, ScriptMode::Traditional);
    }

    #[test]
    fn e07_spawn_rate_limit_exact_5000ms_window_and_e08_e09_e10_fail_open() {
        let mock = MockTransport::new(MockReply::TransportErr(ImeError::IpcUnavailable(
            "pipe missing".into(),
        )));
        let mut session = TsfSession::new(
            SharedMock(Arc::clone(&mock)),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let sid = SessionId(5);

        // Even at timestamp 0, the first E-07 triggers exactly 1 spawn attempt.
        assert_eq!(
            session.on_key_event(sid, letter_down('z', 0)).unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(mock.spawn_count.load(Ordering::SeqCst), 1);

        // At 4999 ms (< 5000 ms), still rate-limited.
        assert_eq!(
            session
                .on_key_event(sid, letter_down('g', SPAWN_COOLDOWN_MS - 1))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(mock.spawn_count.load(Ordering::SeqCst), 1);

        // At 5000 ms (exact cooldown elapsed), second spawn attempt is allowed.
        assert_eq!(
            session
                .on_key_event(sid, letter_down('h', SPAWN_COOLDOWN_MS))
                .unwrap(),
            KeyAction::PassThrough
        );
        assert_eq!(mock.spawn_count.load(Ordering::SeqCst), 2);

        // E-08, E-09, E-10 as transport errors AND server-side Result::Err must fail open without spawning.
        for err in [
            ImeError::IpcTimeout("50ms exceeded".into()),
            ImeError::IpcProtocolViolation("bad frame".into()),
            ImeError::IpcVersionMismatch("v99".into()),
        ] {
            mock.set_reply(MockReply::TransportErr(err.clone()));
            assert_eq!(
                session.on_key_event(sid, letter_down('a', 20_000)).unwrap(),
                KeyAction::PassThrough
            );
            mock.set_reply(MockReply::ServerErr(err));
            assert_eq!(
                session.on_key_event(sid, letter_down('b', 30_000)).unwrap(),
                KeyAction::PassThrough
            );
        }
        assert_eq!(mock.spawn_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn malformed_response_envelope_and_oversized_preedit_fail_open() {
        let mock = MockTransport::new(MockReply::RawResponse(IpcResponse {
            protocol_version: PROTOCOL_VERSION + 1,
            request_id: 1,
            result: Ok(ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(
                sample_view("ni", "ni", "你"),
            ))),
        }));
        let mut session = TsfSession::new(
            SharedMock(Arc::clone(&mock)),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let sid = SessionId(6);

        // Version mismatch in response envelope -> fail open.
        assert_eq!(
            session.on_key_event(sid, letter_down('n', 100)).unwrap(),
            KeyAction::PassThrough
        );
        assert!(!session.has_active_composition());

        // Request ID mismatch -> fail open.
        mock.set_reply(MockReply::RawResponse(IpcResponse {
            protocol_version: PROTOCOL_VERSION,
            request_id: 999_999,
            result: Ok(ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(
                sample_view("ni", "ni", "你"),
            ))),
        }));
        assert_eq!(
            session.on_key_event(sid, letter_down('n', 200)).unwrap(),
            KeyAction::PassThrough
        );

        // Oversized preedit (> 64 bytes, TB-1) -> fail open.
        let oversized = "a".repeat(MAX_COMPOSITION_LEN + 1);
        mock.set_reply(MockReply::Payload(ResponsePayload::KeyResult(
            KeyAction::ConsumeAndUpdate(sample_view(&oversized, &oversized, "啊")),
        )));
        assert_eq!(
            session.on_key_event(sid, letter_down('a', 300)).unwrap(),
            KeyAction::PassThrough
        );
        assert!(!session.has_active_composition());
    }

    #[test]
    fn focus_change_and_termination_clear_state_and_debug_redacts_preedit() {
        let mock = MockTransport::new(MockReply::Payload(ResponsePayload::KeyResult(
            KeyAction::ConsumeAndUpdate(sample_view("secretpinyin", "secret pinyin", "秘密")),
        )));
        let mut session = TsfSession::new(
            SharedMock(Arc::clone(&mock)),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let sid = SessionId(7);

        let _ = session.on_key_event(sid, letter_down('s', 100)).unwrap();
        let debug_str = format!("{session:?}");
        assert!(
            !debug_str.contains("secretpinyin"),
            "Debug output must never leak pre-edit text: {debug_str}"
        );
        assert!(debug_str.contains("active_composition_len: Some(12)"));

        // Focus loss fails open even when transport is unavailable and clears state.
        mock.set_reply(MockReply::TransportErr(ImeError::IpcUnavailable(
            "gone".into(),
        )));
        session.on_focus_change(sid, false, None).unwrap();
        assert!(!session.has_active_composition());

        // Focus gained with caret updates server via UpdateCaret and succeeds even on IPC failure.
        let rect = ScreenRect {
            left: 10,
            top: 20,
            right: 12,
            bottom: 40,
            dpi: 96,
        };
        session.on_focus_change(sid, true, Some(rect)).unwrap();
        let reqs = mock.recorded_requests();
        assert!(reqs.iter().any(|r| matches!(
            r.payload,
            RequestPayload::UpdateCaret {
                session_id,
                caret_rect
            } if session_id == sid && caret_rect == rect
        )));

        // Composition termination clears state without committing unsolicited text.
        session.on_composition_terminated(sid).unwrap();
        assert!(!session.has_active_composition());
    }

    fn unique_test_pipe_name(tag: &str) -> String {
        let seq = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\PinyinImeTest.{}.{}.{}",
            std::process::id(),
            tag,
            seq
        )
    }

    fn create_test_pipe_server(pipe_name: &str) -> windows::Win32::Foundation::HANDLE {
        let wide: Vec<u16> = OsString::from(pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Valid NUL-terminated pipe path and Win32 Named Pipe flags.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65_536,
                65_536,
                50,
                None,
            )
        };
        assert!(!handle.is_invalid(), "CreateNamedPipeW failed");
        handle
    }

    fn read_exact_pipe(handle: windows::Win32::Foundation::HANDLE, buf: &mut [u8]) {
        let mut off = 0;
        while off < buf.len() {
            let mut n = 0u32;
            // SAFETY: Valid blocking pipe handle and mutable slice.
            unsafe {
                ReadFile(handle, Some(&mut buf[off..]), Some(&mut n), None)
                    .expect("server ReadFile");
            }
            assert!(n > 0, "unexpected EOF on server ReadFile");
            off += n as usize;
        }
    }

    fn write_all_pipe(handle: windows::Win32::Foundation::HANDLE, buf: &[u8]) {
        let mut off = 0;
        while off < buf.len() {
            let mut n = 0u32;
            // SAFETY: Valid blocking pipe handle and byte slice.
            unsafe {
                WriteFile(handle, Some(&buf[off..]), Some(&mut n), None)
                    .expect("server WriteFile");
            }
            off += n as usize;
        }
        // SAFETY: Valid pipe handle.
        let _ = unsafe { FlushFileBuffers(handle) };
    }

    #[test]
    fn current_user_sid_and_missing_pipe_return_valid_sid_and_e07() {
        let sid = current_user_sid().expect("resolve current user SID");
        let pipe = pipe_name_for_sid(&sid).expect("build pipe name from SID");
        assert!(pipe.starts_with(r"\\.\pipe\PinyinIme.S-1-"));

        let transport = NamedPipeTransport::for_current_user().expect("NamedPipeTransport");
        assert_eq!(transport.pipe_name(), pipe);

        let missing = NamedPipeTransport::with_pipe_name(unique_test_pipe_name("missing"), None);
        let req = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 1,
            payload: RequestPayload::Ping,
        };
        let err = missing.send(&req, IPC_TIMEOUT_MS).unwrap_err();
        assert_eq!(err.error_id(), "E-07");
    }

    #[test]
    fn named_pipe_transport_real_roundtrip_timeout_oversized_and_version_mismatch() {
        // 1. Happy-path RPC round-trip.
        let pipe_ok = unique_test_pipe_name("ok");
        let h_ok = create_test_pipe_server(&pipe_ok);
        let h_ok_raw = h_ok.0 as isize;
        let server_ok = thread::spawn(move || {
            let h = windows::Win32::Foundation::HANDLE(h_ok_raw as *mut c_void);
            // SAFETY: Valid pipe handle owned by this test server thread.
            unsafe {
                let _ = ConnectNamedPipe(h, None);
            }
            let mut hdr = [0u8; 4];
            read_exact_pipe(h, &mut hdr);
            let len = u32::from_le_bytes(hdr) as usize;
            let mut frame = vec![0u8; 4 + len];
            frame[..4].copy_from_slice(&hdr);
            read_exact_pipe(h, &mut frame[4..]);
            let req: IpcRequest = decode_frame(&frame).expect("decode server req");

            let resp = IpcResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: req.request_id,
                result: Ok(ResponsePayload::Ack),
            };
            let out = encode_frame(&resp).expect("encode resp");
            write_all_pipe(h, &out);
            // SAFETY: Clean up server pipe handle.
            unsafe {
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
            }
        });

        let client_ok = NamedPipeTransport::with_pipe_name(&pipe_ok, None);
        let resp = client_ok
            .send(
                &IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: 42,
                    payload: RequestPayload::Ping,
                },
                500,
            )
            .expect("roundtrip over real Named Pipe");
        assert_eq!(resp.request_id, 42);
        assert_eq!(resp.result, Ok(ResponsePayload::Ack));
        server_ok.join().unwrap();

        // 2. Stalled server -> genuine bounded timeout E-08.
        let pipe_slow = unique_test_pipe_name("slow");
        let h_slow = create_test_pipe_server(&pipe_slow);
        let h_slow_raw = h_slow.0 as isize;
        let server_slow = thread::spawn(move || {
            let h = windows::Win32::Foundation::HANDLE(h_slow_raw as *mut c_void);
            // SAFETY: Valid server pipe handle.
            unsafe {
                let _ = ConnectNamedPipe(h, None);
            }
            // Deliberately sleep longer than the 50 ms client deadline without replying.
            thread::sleep(Duration::from_millis(250));
            // SAFETY: Clean up server pipe handle.
            unsafe {
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
            }
        });

        let client_slow = NamedPipeTransport::with_pipe_name(&pipe_slow, None);
        let started = Instant::now();
        let err = client_slow
            .send(
                &IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: 7,
                    payload: RequestPayload::Ping,
                },
                IPC_TIMEOUT_MS,
            )
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(err.error_id(), "E-08");
        assert!(
            elapsed < Duration::from_millis(220),
            "client should cancel within bounded deadline, took {elapsed:?}"
        );
        server_slow.join().unwrap();

        // 3. Oversized length header -> rejected BEFORE allocation with E-09.
        let pipe_oom = unique_test_pipe_name("oom");
        let h_oom = create_test_pipe_server(&pipe_oom);
        let h_oom_raw = h_oom.0 as isize;
        let server_oom = thread::spawn(move || {
            let h = windows::Win32::Foundation::HANDLE(h_oom_raw as *mut c_void);
            // SAFETY: Valid server pipe handle.
            unsafe {
                let _ = ConnectNamedPipe(h, None);
            }
            let mut hdr = [0u8; 4];
            read_exact_pipe(h, &mut hdr);
            let len = u32::from_le_bytes(hdr) as usize;
            let mut discard = vec![0u8; len];
            read_exact_pipe(h, &mut discard);
            write_all_pipe(h, &u32::MAX.to_le_bytes());
            // SAFETY: Clean up server pipe handle.
            unsafe {
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
            }
        });

        let client_oom = NamedPipeTransport::with_pipe_name(&pipe_oom, None);
        let err = client_oom
            .send(
                &IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: 8,
                    payload: RequestPayload::Ping,
                },
                500,
            )
            .unwrap_err();
        assert_eq!(err.error_id(), "E-09");
        server_oom.join().unwrap();

        // 4. Protocol version mismatch in response -> E-10.
        let pipe_ver = unique_test_pipe_name("ver");
        let h_ver = create_test_pipe_server(&pipe_ver);
        let h_ver_raw = h_ver.0 as isize;
        let server_ver = thread::spawn(move || {
            let h = windows::Win32::Foundation::HANDLE(h_ver_raw as *mut c_void);
            // SAFETY: Valid server pipe handle.
            unsafe {
                let _ = ConnectNamedPipe(h, None);
            }
            let mut hdr = [0u8; 4];
            read_exact_pipe(h, &mut hdr);
            let len = u32::from_le_bytes(hdr) as usize;
            let mut discard = vec![0u8; len];
            read_exact_pipe(h, &mut discard);
            let bad = IpcResponse {
                protocol_version: PROTOCOL_VERSION + 5,
                request_id: 9,
                result: Ok(ResponsePayload::Ack),
            };
            let out = encode_frame(&bad).expect("encode bad version resp");
            write_all_pipe(h, &out);
            // SAFETY: Clean up server pipe handle.
            unsafe {
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
            }
        });

        let client_ver = NamedPipeTransport::with_pipe_name(&pipe_ver, None);
        let err = client_ver
            .send(
                &IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: 9,
                    payload: RequestPayload::Ping,
                },
                500,
            )
            .unwrap_err();
        assert_eq!(err.error_id(), "E-10");
        server_ver.join().unwrap();
    }

    #[test]
    fn com_dll_exports_lifecycle_and_catch_unwind_safety() {
        let _guard = COM_TEST_MUTEX.lock().unwrap();

        // Initially zero COM objects and zero locks -> S_OK.
        assert_eq!(DllCanUnloadNow(), S_OK);

        // Null pointer validation (TB-1).
        let iid_factory = IClassFactory::IID;
        assert_eq!(
            unsafe { DllGetClassObject(&CLSID_PINYIN_TSF, &iid_factory, ptr::null_mut()) },
            E_POINTER
        );
        let mut raw_ptr: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe { DllGetClassObject(ptr::null(), &iid_factory, &mut raw_ptr) },
            E_INVALIDARG
        );
        assert_eq!(
            unsafe { DllGetClassObject(&CLSID_PINYIN_TSF, ptr::null(), &mut raw_ptr) },
            E_INVALIDARG
        );

        // Unknown CLSID -> CLASS_E_CLASSNOTAVAILABLE.
        let unknown_clsid = GUID::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
        assert_eq!(
            unsafe { DllGetClassObject(&unknown_clsid, &iid_factory, &mut raw_ptr) },
            CLASS_E_CLASSNOTAVAILABLE
        );
        assert!(raw_ptr.is_null());

        // Valid CLSID -> creates IClassFactory; DllCanUnloadNow returns S_FALSE while alive.
        let hr = unsafe { DllGetClassObject(&CLSID_PINYIN_TSF, &iid_factory, &mut raw_ptr) };
        assert_eq!(hr, S_OK);
        assert!(!raw_ptr.is_null());
        assert_eq!(DllCanUnloadNow(), S_FALSE);

        // SAFETY: `DllGetClassObject` returned an owning `IClassFactory` pointer.
        let factory = unsafe { IClassFactory::from_raw(raw_ptr) };

        // LockServer(true) keeps DLL pinned even after releasing other objects.
        unsafe { factory.LockServer(BOOL(1)) }.expect("LockServer(true)");

        // Aggregation rejected with CLASS_E_NOAGGREGATION.
        let outer: IUnknown = factory.cast().expect("cast factory to IUnknown");
        let agg_err = unsafe { factory.CreateInstance::<_, ITfTextInputProcessorEx>(&outer) }
            .expect_err("aggregation must fail");
        assert_eq!(agg_err.code(), CLASS_E_NOAGGREGATION);

        // CreateInstance returns a valid ITfTextInputProcessorEx implementing ITfKeyEventSink.
        let tip: ITfTextInputProcessorEx =
            unsafe { factory.CreateInstance(None) }.expect("CreateInstance");
        let sink: ITfKeyEventSink = tip.cast().expect("cast to ITfKeyEventSink");
        // Calling OnSetFocus works safely through catch_unwind.
        unsafe { sink.OnSetFocus(BOOL(0)) }.expect("OnSetFocus(false)");

        drop(sink);
        drop(tip);
        drop(outer);

        // Still locked by LockServer(true).
        assert_eq!(DllCanUnloadNow(), S_FALSE);
        unsafe { factory.LockServer(BOOL(0)) }.expect("LockServer(false)");
        drop(factory);

        // All COM references & locks released -> S_OK.
        assert_eq!(DllCanUnloadNow(), S_OK);

        // Verify catch_unwind_hr traps panics cleanly without unwinding across ABI.
        let panic_hr = catch_unwind_hr(|| -> windows::core::HRESULT {
            panic!("simulated panic at FFI boundary");
        });
        assert_eq!(panic_hr, E_UNEXPECTED);
    }

    #[test]
    fn decode_key_event_extracts_vk_scancode_and_repeat() {
        let mods = Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
            win: false,
        };
        let lparam_first = LPARAM(0x001E_0001isize); // scan code 0x1E, repeat bit 30 = 0
        let ev1 = decode_key_event(WPARAM(0x41), lparam_first, true, mods, 555);
        assert_eq!(ev1.vk, 0x41);
        assert_eq!(ev1.scan_code, 0x1E);
        assert!(ev1.is_key_down);
        assert!(!ev1.is_repeat);
        assert_eq!(ev1.modifiers, mods);
        assert_eq!(ev1.timestamp_ms, 555);

        let lparam_repeat = LPARAM((0x001E_0001usize | (1usize << 30)) as isize);
        let ev2 = decode_key_event(WPARAM(0x41), lparam_repeat, true, mods, 600);
        assert!(ev2.is_repeat);

        // Key-up never sets is_repeat even though bit 30 is 1 on WM_KEYUP.
        let ev3 = decode_key_event(WPARAM(0x41), lparam_repeat, false, mods, 650);
        assert!(!ev3.is_repeat);
    }
}
