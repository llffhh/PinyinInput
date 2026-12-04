//! Per-user Medium-Integrity IPC server, session router, and candidate bar UI host (`C-02`, `INV-09`, `INV-10`, `TB-2`).

mod handler;
pub mod logging;
pub mod pipe;
pub mod security;
pub mod ui;

pub use handler::ServerHandler;
pub use security::build_pipe_sddl;

/// Security integrity tier of a connecting Named Pipe client (`C-02`, `TB-2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerIntegrity {
    AppContainerOrLow,
    MediumOrHigher,
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use pinyin_engine::{build_base_lexicon, BaseLexicon, LexiconBuildConfig, PinyinEngine};
    use pinyin_protocol::{
        pipe_name_for_sid, read_frame, save_config, write_frame, AppConfig, Arch, CompositionView,
        FuzzyFlags, ImeError, InputLanguage, InputModeState, IpcRequest, IpcResponse, KeyAction,
        KeyEvent, Modifiers, RequestPayload, ResponsePayload, ScreenRect, ScriptMode, SessionId,
        IPC_TIMEOUT_MS, PROTOCOL_VERSION,
    };
    use pinyin_store::UserLexiconStore;
    use tempfile::TempDir;

    use crate::handler::extract_consumed_pinyin_seq;
    use crate::logging::BoundedRotatingFile;
    use crate::pipe::{
        run_pipe_server_with_integrity_override, run_pipe_server_with_name,
        CONNECTION_IO_TIMEOUT_MS,
    };
    use crate::security::{
        build_pipe_sddl, build_security_descriptor_from_sddl, current_process_caller_integrity,
        current_process_handle_count, current_process_integrity_rid, current_user_sid, OwnedHandle,
    };
    use crate::ui::CandidateUiSink;
    use crate::{CallerIntegrity, ServerHandler};

    const TEST_SID: &str = "S-1-5-21-3623811015-3361044348-30300820-1013";
    const VK_BACK: u16 = 0x08;
    const VK_RETURN: u16 = 0x0D;
    const VK_SHIFT: u16 = 0x10;
    const VK_ESCAPE: u16 = 0x1B;
    const VK_SPACE: u16 = 0x20;
    const VK_DOWN: u16 = 0x28;
    const VK_UP: u16 = 0x26;
    const VK_F: u16 = 0x46;
    const VK_OEM_PLUS: u16 = 0xBB;
    const VK_OEM_MINUS: u16 = 0xBD;
    const VK_OEM_7: u16 = 0xDE;

    const MINI_PINYIN_TSV: &str = "\
中国\tzhong guo\t100000
忠果\tzhong guo\t100
中锅\tzhong guo\t50
重过\tzhong guo\t40
种果\tzhong guo\t30
终过\tzhong guo\t20
宗国\tzong guo\t100000
头发\ttou fa\t70000
我\two\t90000
爱\tai\t85000
";

    const MINI_OPENCC_PHRASES: &str = "头发\t頭髮\n中国\t中國\n";
    const MINI_OPENCC_CHARS: &str = "中\t中\n国\t國\n发\t發 髮\n头\t頭\n";

    struct TestHarness {
        _temp: TempDir,
        cfg_path: std::path::PathBuf,
        store: Arc<UserLexiconStore>,
        handler: Arc<ServerHandler>,
    }

    impl TestHarness {
        fn new() -> Self {
            let temp = TempDir::new().expect("temp dir");
            let pinyin_tsv = temp.path().join("pinyin.tsv");
            let opencc_dir = temp.path().join("opencc");
            fs::create_dir_all(&opencc_dir).expect("opencc dir");
            fs::write(&pinyin_tsv, MINI_PINYIN_TSV).expect("write tsv");
            fs::write(opencc_dir.join("STPhrases.txt"), MINI_OPENCC_PHRASES).expect("phrases");
            fs::write(opencc_dir.join("STCharacters.txt"), MINI_OPENCC_CHARS).expect("chars");

            let lex_path = temp.path().join("base_lexicon.bin");
            build_base_lexicon(&LexiconBuildConfig {
                pinyin_tsv,
                opencc_dir,
                out_path: lex_path.clone(),
            })
            .expect("build base lexicon");

            let base = Arc::new(BaseLexicon::open(&lex_path).expect("open base lexicon"));
            let store = Arc::new(
                UserLexiconStore::open(&temp.path().join("user_lexicon.db")).expect("open store"),
            );
            let engine = Arc::new(PinyinEngine::new(base, Some(Arc::clone(&store))));
            let cfg_path = temp.path().join("config.toml");
            let handler = Arc::new(
                ServerHandler::new(engine, Some(Arc::clone(&store)), cfg_path.clone())
                    .expect("create ServerHandler"),
            );

            Self {
                _temp: temp,
                cfg_path,
                store,
                handler,
            }
        }

        fn send(&self, payload: RequestPayload, caller: CallerIntegrity) -> IpcResponse {
            self.handler.handle_request(
                IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: 1,
                    payload,
                },
                caller,
            )
        }

        fn key_down(vk: u16, modifiers: Modifiers, ts: u64) -> KeyEvent {
            KeyEvent {
                vk,
                scan_code: 0,
                is_key_down: true,
                is_repeat: false,
                modifiers,
                timestamp_ms: ts,
            }
        }

        fn type_word(&self, sid: SessionId, word: &str, base_ts: u64) -> CompositionView {
            let mut last = None;
            for (i, ch) in word.chars().enumerate() {
                let resp = self
                    .send(
                        RequestPayload::ProcessKey {
                            session_id: sid,
                            key: Self::key_down(
                                ch.to_ascii_uppercase() as u16,
                                Modifiers::default(),
                                base_ts + i as u64 * 10,
                            ),
                            caret_rect: None,
                        },
                        CallerIntegrity::MediumOrHigher,
                    )
                    .result
                    .expect("process letter");
                match resp {
                    ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(v)) => last = Some(v),
                    other => panic!("expected ConsumeAndUpdate, got {other:?}"),
                }
            }
            last.expect("non-empty word")
        }
    }

    struct CountingUiSink {
        updates: AtomicUsize,
        hides: AtomicUsize,
    }

    impl CountingUiSink {
        fn new() -> Self {
            Self {
                updates: AtomicUsize::new(0),
                hides: AtomicUsize::new(0),
            }
        }
    }

    impl CandidateUiSink for CountingUiSink {
        fn update(&self, _view: &CompositionView, _caret: Option<ScreenRect>) {
            self.updates.fetch_add(1, Ordering::SeqCst);
        }

        fn hide(&self) {
            self.hides.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn build_pipe_sddl_formats_and_validates_strictly() {
        let sddl = build_pipe_sddl(TEST_SID).expect("valid SDDL");
        assert_eq!(
            sddl,
            format!("D:(A;;GRGW;;;{TEST_SID})(A;;GRGW;;;AC)S:(ML;;NW;;;LW)")
        );

        // Win32 parser must accept our generated SDDL cleanly.
        let sd = build_security_descriptor_from_sddl(&sddl).expect("parse SDDL via Win32");
        assert!(!sd.as_ptr().is_null());

        for bad in ["", "S-2-5-18", "S-1-5-21-1)(A;;GA;;;WD", r"S-1-5-21-1\evil"] {
            let err = build_pipe_sddl(bad).expect_err("bad SID must fail");
            assert_eq!(err.error_id(), "E-01");
        }
    }

    #[test]
    fn win32_security_queries_and_raii_handle_work() {
        let sid = current_user_sid().expect("current_user_sid");
        assert!(pipe_name_for_sid(&sid).is_ok());

        let rid = current_process_integrity_rid().expect("integrity RID");
        assert!(rid >= 0x1000);

        let handles = current_process_handle_count();
        assert!(handles > 0);

        let invalid = OwnedHandle::new(windows::Win32::Foundation::INVALID_HANDLE_VALUE);
        assert!(invalid.is_err());
    }

    #[test]
    fn extract_consumed_pinyin_seq_normalizes_segments() {
        assert_eq!(
            extract_consumed_pinyin_seq("zhong'guo", "zhongguo", 8),
            "zhong guo"
        );
        assert_eq!(
            extract_consumed_pinyin_seq("zhong guo", "zhongguo", 8),
            "zhong guo"
        );
        assert_eq!(
            extract_consumed_pinyin_seq("wo'ai'zhong'guo", "woaizhongguo", 4),
            "wo ai"
        );
        assert_eq!(
            extract_consumed_pinyin_seq("zhong'guo", "zhong'guo", 9),
            "zhong guo"
        );
        assert_eq!(extract_consumed_pinyin_seq("z'g", "zg", 2), "z g");
        assert_eq!(extract_consumed_pinyin_seq("", "zhong'guo", 9), "zhong guo");
        assert_eq!(extract_consumed_pinyin_seq("zg", "zg", 0), "");
    }

    #[test]
    fn handler_enforces_versions_and_integrity_boundaries() {
        let h = TestHarness::new();

        // Envelope version mismatch -> E-10.
        let r1 = h.handler.handle_request(
            IpcRequest {
                protocol_version: PROTOCOL_VERSION + 1,
                request_id: 7,
                payload: RequestPayload::Ping,
            },
            CallerIntegrity::MediumOrHigher,
        );
        assert_eq!(r1.request_id, 7);
        assert_eq!(r1.result.unwrap_err().error_id(), "E-10");

        // Handshake payload version mismatch -> E-10.
        let r2 = h.send(
            RequestPayload::Handshake {
                client_pid: 1,
                client_arch: Arch::X64,
                protocol_version: PROTOCOL_VERSION + 5,
            },
            CallerIntegrity::AppContainerOrLow,
        );
        assert_eq!(r2.result.unwrap_err().error_id(), "E-10");

        // AppContainerOrLow denied Shutdown and ReloadConfig -> E-09.
        assert_eq!(
            h.send(RequestPayload::Shutdown, CallerIntegrity::AppContainerOrLow)
                .result
                .unwrap_err()
                .error_id(),
            "E-09"
        );
        assert!(!h.handler.is_shutdown_requested());
        assert_eq!(
            h.send(
                RequestPayload::ReloadConfig,
                CallerIntegrity::AppContainerOrLow
            )
            .result
            .unwrap_err()
            .error_id(),
            "E-09"
        );

        // MediumOrHigher allowed ReloadConfig and Shutdown.
        let cfg = AppConfig {
            fuzzy: FuzzyFlags::Z_ZH,
            ..AppConfig::default()
        };
        save_config(&h.cfg_path, &cfg).expect("save config");
        assert_eq!(
            h.send(RequestPayload::ReloadConfig, CallerIntegrity::MediumOrHigher)
                .result
                .unwrap(),
            ResponsePayload::Ack
        );
        assert_eq!(h.handler.current_config().fuzzy, FuzzyFlags::Z_ZH);

        // Corrupt config on ReloadConfig returns E-02 and preserves prior valid config.
        fs::write(&h.cfg_path, "not valid toml = = =").expect("corrupt config");
        assert_eq!(
            h.send(RequestPayload::ReloadConfig, CallerIntegrity::MediumOrHigher)
                .result
                .unwrap_err()
                .error_id(),
            "E-02"
        );
        assert_eq!(h.handler.current_config().fuzzy, FuzzyFlags::Z_ZH);

        // Authorized Shutdown sets shutdown flag.
        assert_eq!(
            h.send(RequestPayload::Shutdown, CallerIntegrity::MediumOrHigher)
                .result
                .unwrap(),
            ResponsePayload::Ack
        );
        assert!(h.handler.is_shutdown_requested());
    }

    #[test]
    fn handler_editing_navigation_pagination_and_selection_flow() {
        let h = TestHarness::new();
        let ui = Arc::new(CountingUiSink::new());
        h.handler.set_ui_sink(Arc::clone(&ui) as _);

        let sid = SessionId(11);
        let view = h.type_word(sid, "zhongguo", 100);
        assert_eq!(view.preedit_raw, "zhongguo");
        assert_eq!(view.page.candidates[0].text, "中国");
        assert!(view.page.has_next);
        assert!(ui.updates.load(Ordering::SeqCst) >= 8);

        // Arrow down/up moves highlight index.
        let down = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_DOWN, Modifiers::default(), 200),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        match down {
            ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(v)) => {
                assert_eq!(v.selected_index, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let up = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_UP, Modifiers::default(), 210),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        match up {
            ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(v)) => {
                assert_eq!(v.selected_index, 0);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Page forward and backward.
        let next_page = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_OEM_PLUS, Modifiers::default(), 220),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        match next_page {
            ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(v)) => {
                assert_eq!(v.page.page, 1);
                assert!(v.page.has_prev);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let prev_page = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_OEM_MINUS, Modifiers::default(), 230),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        match prev_page {
            ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(v)) => {
                assert_eq!(v.page.page, 0);
                assert!(!v.page.has_prev);
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Space commits highlighted candidate 0 ("中国").
        let commit = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_SPACE, Modifiers::default(), 240),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            commit,
            ResponsePayload::KeyResult(KeyAction::CommitAndConsume {
                text: "中国".into(),
                next_composition: None,
            })
        );

        // Digit '2' commits candidate index 1 ("忠果") and records learning in store.
        let _ = h.type_word(sid, "zhongguo", 300);
        let digit2 = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(u16::from(b'2'), Modifiers::default(), 400),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            digit2,
            ResponsePayload::KeyResult(KeyAction::CommitAndConsume {
                text: "忠果".into(),
                next_composition: None,
            })
        );
        let learned = h
            .store
            .lookup_prefix("zhong guo", FuzzyFlags::empty(), 10)
            .expect("lookup learned");
        assert!(learned.iter().any(|e| e.simplified_key_matches("忠果")));

        // Apostrophe, Backspace, Enter, Escape.
        let _ = h.type_word(sid, "zg", 500);
        let _ = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_OEM_7, Modifiers::default(), 520),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        let after_bs = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_BACK, Modifiers::default(), 530),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        match after_bs {
            ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(v)) => {
                assert_eq!(v.preedit_raw, "zg");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let enter_commit = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_RETURN, Modifiers::default(), 540),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            enter_commit,
            ResponsePayload::KeyResult(KeyAction::CommitAndConsume {
                text: "zg".into(),
                next_composition: None,
            })
        );

        let _ = h.type_word(sid, "wo", 600);
        let esc = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(VK_ESCAPE, Modifiers::default(), 650),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            esc,
            ResponsePayload::KeyResult(KeyAction::CommitAndConsume {
                text: String::new(),
                next_composition: None,
            })
        );

        // Out-of-bounds SelectCandidate returns E-01.
        let oob = h.send(
            RequestPayload::SelectCandidate {
                session_id: sid,
                index: 9,
            },
            CallerIntegrity::MediumOrHigher,
        );
        assert_eq!(oob.result.unwrap_err().error_id(), "E-01");

        // EndSession cleans up session state and hides UI.
        assert_eq!(
            h.send(
                RequestPayload::EndSession { session_id: sid },
                CallerIntegrity::MediumOrHigher
            )
            .result
            .unwrap(),
            ResponsePayload::Ack
        );
        assert_eq!(h.handler.active_session_count(), 0);
        assert!(ui.hides.load(Ordering::SeqCst) > 0);
    }

    trait EntryExt {
        fn simplified_key_matches(&self, text: &str) -> bool;
    }

    impl EntryExt for pinyin_store::UserLexiconEntry {
        fn simplified_key_matches(&self, text: &str) -> bool {
            self.simplified_text == text
        }
    }

    #[test]
    fn handler_shift_tap_and_ctrl_shift_f_toggles() {
        let h = TestHarness::new();
        let sid = SessionId(22);
        let shift_mod = Modifiers {
            shift: true,
            ..Modifiers::default()
        };

        // Long Shift hold (> 500 ms) must NOT toggle.
        let _ = h.send(
            RequestPayload::ProcessKey {
                session_id: sid,
                key: KeyEvent {
                    vk: VK_SHIFT,
                    scan_code: 0,
                    is_key_down: true,
                    is_repeat: false,
                    modifiers: shift_mod,
                    timestamp_ms: 1000,
                },
                caret_rect: None,
            },
            CallerIntegrity::MediumOrHigher,
        );
        let long_rel = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: KeyEvent {
                        vk: VK_SHIFT,
                        scan_code: 0,
                        is_key_down: false,
                        is_repeat: false,
                        modifiers: Modifiers::default(),
                        timestamp_ms: 1501,
                    },
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(long_rel, ResponsePayload::KeyResult(KeyAction::PassThrough));

        // Lone Shift tap (<= 500 ms) toggles to English.
        let _ = h.send(
            RequestPayload::ProcessKey {
                session_id: sid,
                key: KeyEvent {
                    vk: VK_SHIFT,
                    scan_code: 0,
                    is_key_down: true,
                    is_repeat: false,
                    modifiers: shift_mod,
                    timestamp_ms: 2000,
                },
                caret_rect: None,
            },
            CallerIntegrity::MediumOrHigher,
        );
        let en = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: KeyEvent {
                        vk: VK_SHIFT,
                        scan_code: 0,
                        is_key_down: false,
                        is_repeat: false,
                        modifiers: Modifiers::default(),
                        timestamp_ms: 2200,
                    },
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            en,
            ResponsePayload::KeyResult(KeyAction::ToggleMode(InputModeState {
                language: InputLanguage::English,
                script: ScriptMode::Simplified,
            }))
        );

        // English letter passes through.
        let passthrough = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(u16::from(b'Z'), Modifiers::default(), 2300),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            passthrough,
            ResponsePayload::KeyResult(KeyAction::PassThrough)
        );

        // Shift tap back to Chinese.
        let _ = h.send(
            RequestPayload::ProcessKey {
                session_id: sid,
                key: KeyEvent {
                    vk: VK_SHIFT,
                    scan_code: 0,
                    is_key_down: true,
                    is_repeat: false,
                    modifiers: shift_mod,
                    timestamp_ms: 3000,
                },
                caret_rect: None,
            },
            CallerIntegrity::MediumOrHigher,
        );
        let cn = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: KeyEvent {
                        vk: VK_SHIFT,
                        scan_code: 0,
                        is_key_down: false,
                        is_repeat: false,
                        modifiers: Modifiers::default(),
                        timestamp_ms: 3100,
                    },
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            cn,
            ResponsePayload::KeyResult(KeyAction::ToggleMode(InputModeState {
                language: InputLanguage::Chinese,
                script: ScriptMode::Simplified,
            }))
        );

        // Ctrl+Shift+F switches to Traditional; "toufa" -> "頭髮".
        let trad = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: TestHarness::key_down(
                        VK_F,
                        Modifiers {
                            shift: true,
                            ctrl: true,
                            alt: false,
                            win: false,
                        },
                        4000,
                    ),
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            trad,
            ResponsePayload::KeyResult(KeyAction::ToggleMode(InputModeState {
                language: InputLanguage::Chinese,
                script: ScriptMode::Traditional,
            }))
        );
        let tf = h.type_word(sid, "toufa", 4100);
        assert!(tf.page.candidates.iter().any(|c| c.text == "頭髮"));

        // Shift tap while composing commits raw ASCII verbatim and switches to English.
        let _ = h.send(
            RequestPayload::ProcessKey {
                session_id: sid,
                key: KeyEvent {
                    vk: VK_SHIFT,
                    scan_code: 0,
                    is_key_down: true,
                    is_repeat: false,
                    modifiers: shift_mod,
                    timestamp_ms: 5000,
                },
                caret_rect: None,
            },
            CallerIntegrity::MediumOrHigher,
        );
        let shift_commit = h
            .send(
                RequestPayload::ProcessKey {
                    session_id: sid,
                    key: KeyEvent {
                        vk: VK_SHIFT,
                        scan_code: 0,
                        is_key_down: false,
                        is_repeat: false,
                        modifiers: Modifiers::default(),
                        timestamp_ms: 5100,
                    },
                    caret_rect: None,
                },
                CallerIntegrity::MediumOrHigher,
            )
            .result
            .unwrap();
        assert_eq!(
            shift_commit,
            ResponsePayload::KeyResult(KeyAction::CommitAndConsume {
                text: "toufa".into(),
                next_composition: None,
            })
        );
    }

    #[test]
    fn bounded_rotating_file_rotates_and_caps_file_count() {
        let temp = TempDir::new().expect("temp dir");
        let mut writer =
            BoundedRotatingFile::open(temp.path(), "server.log", 1024, 3).expect("open log");
        let chunk = vec![b'X'; 600];
        for _ in 0..8 {
            writer.write_all(&chunk).expect("write chunk");
        }
        writer.flush().expect("flush");

        assert!(temp.path().join("server.log").exists());
        assert!(temp.path().join("server.log.1").exists());
        assert!(temp.path().join("server.log.2").exists());
        assert!(!temp.path().join("server.log.3").exists());
    }

    #[test]
    fn live_named_pipe_roundtrip_and_graceful_shutdown() {
        let h = TestHarness::new();
        let user_sid = current_user_sid().expect("current_user_sid");
        let sddl = build_pipe_sddl(&user_sid).expect("build_pipe_sddl");
        let pipe_name = format!(
            r"\\.\pipe\PinyinIme.UnitTest.{}.v1",
            std::process::id()
        );

        let srv_pipe = pipe_name.clone();
        let srv_sddl = sddl.clone();
        let srv_handler = Arc::clone(&h.handler);
        let server_thread = thread::spawn(move || {
            run_pipe_server_with_name(&srv_pipe, &srv_sddl, srv_handler).expect("pipe server ok");
        });

        // Connect client with short retry window until CreateNamedPipeW is listening.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut client = loop {
            match OpenOptions::new().read(true).write(true).open(&pipe_name) {
                Ok(f) => break f,
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out connecting to test pipe {pipe_name}: {err}"
                    );
                    thread::sleep(Duration::from_millis(15));
                }
            }
        };

        // Handshake -> Ping -> Shutdown over real Win32 Named Pipe.
        write_frame(
            &mut client,
            &IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 1,
                payload: RequestPayload::Handshake {
                    client_pid: std::process::id(),
                    client_arch: Arch::X64,
                    protocol_version: PROTOCOL_VERSION,
                },
            },
        )
        .expect("write handshake");
        let hs: IpcResponse = read_frame(&mut client).expect("read handshake");
        assert!(matches!(
            hs.result,
            Ok(ResponsePayload::HandshakeAck { server_pid, .. }) if server_pid == std::process::id()
        ));

        write_frame(
            &mut client,
            &IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 2,
                payload: RequestPayload::Ping,
            },
        )
        .expect("write ping");
        let pong: IpcResponse = read_frame(&mut client).expect("read ping");
        assert!(matches!(
            pong.result,
            Ok(ResponsePayload::Pong { open_handles, .. }) if open_handles > 0
        ));

        write_frame(
            &mut client,
            &IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 3,
                payload: RequestPayload::Shutdown,
            },
        )
        .expect("write shutdown");
        let shutdown_resp: IpcResponse = read_frame(&mut client).expect("read shutdown resp");

        match current_process_caller_integrity().expect("caller integrity") {
            CallerIntegrity::MediumOrHigher => {
                assert_eq!(shutdown_resp.result, Ok(ResponsePayload::Ack));
            }
            CallerIntegrity::AppContainerOrLow => {
                // Inside an AppContainer/Low sandbox, live ImpersonateNamedPipeClient enforces TB-2 E-09!
                let err = shutdown_resp
                    .result
                    .expect_err("AppContainer/Low pipe client must be rejected on Shutdown");
                assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
                assert_eq!(err.error_id(), "E-09");
                // Trigger authorized shutdown in-process and wake accept loop cleanly.
                let _ = h.send(RequestPayload::Shutdown, CallerIntegrity::MediumOrHigher);
                let _ = OpenOptions::new().read(true).write(true).open(&pipe_name);
            }
        }

        drop(client);
        server_thread.join().expect("server thread exits cleanly");
    }

    #[test]
    fn pipe_disconnects_immediately_on_e09_protocol_violation() {
        assert_eq!(CONNECTION_IO_TIMEOUT_MS, IPC_TIMEOUT_MS as u32);

        let h = TestHarness::new();
        let user_sid = current_user_sid().expect("current_user_sid");
        let sddl = build_pipe_sddl(&user_sid).expect("build_pipe_sddl");
        let pipe_name = format!(
            r"\\.\pipe\PinyinIme.UnitTestE09.{}.v1",
            std::process::id()
        );

        let srv_pipe = pipe_name.clone();
        let srv_sddl = sddl.clone();
        let srv_handler = Arc::clone(&h.handler);
        let server_thread = thread::spawn(move || {
            run_pipe_server_with_integrity_override(
                &srv_pipe,
                &srv_sddl,
                srv_handler,
                CallerIntegrity::AppContainerOrLow,
            )
            .expect("pipe server ok");
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut client = loop {
            match OpenOptions::new().read(true).write(true).open(&pipe_name) {
                Ok(f) => break f,
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out connecting to E-09 test pipe {pipe_name}: {err}"
                    );
                    thread::sleep(Duration::from_millis(15));
                }
            }
        };

        // Unauthorized ReloadConfig from AppContainerOrLow must return E-09 and immediately disconnect.
        write_frame(
            &mut client,
            &IpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 1,
                payload: RequestPayload::ReloadConfig,
            },
        )
        .expect("write unauthorized ReloadConfig");
        let resp: IpcResponse = read_frame(&mut client).expect("read E-09 response");
        let err = resp.result.expect_err("ReloadConfig must fail with E-09");
        assert!(matches!(err, ImeError::IpcProtocolViolation(_)));
        assert_eq!(err.error_id(), "E-09");

        // Follow-up request on the same pipe handle must fail because server dropped the connection.
        let followup_ping = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 2,
            payload: RequestPayload::Ping,
        };
        let followup_res: Result<IpcResponse, ImeError> =
            write_frame(&mut client, &followup_ping).and_then(|()| read_frame(&mut client));
        assert!(
            followup_res.is_err(),
            "expected disconnected pipe after E-09 violation, got {followup_res:?}"
        );

        drop(client);
        let _ = h.send(RequestPayload::Shutdown, CallerIntegrity::MediumOrHigher);
        let _ = OpenOptions::new().read(true).write(true).open(&pipe_name);
        server_thread.join().expect("server thread exits cleanly");
    }
}
