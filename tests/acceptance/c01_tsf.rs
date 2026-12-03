//! Acceptance tests for `C-01` (TSF Input Session & Key Handling Interface),
//! `E-07`–`E-10` fail-open handling, and `INV-07` (Fail-Open Host Safety).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pinyin_protocol::{
    Candidate, CandidatePage, CandidateSource, CompositionView, HotkeySpec, ImeError,
    InputLanguage, InputModeState, IpcRequest, IpcResponse, KeyAction, Modifiers,
    ResponsePayload, ScreenRect, ScriptMode, SessionId, IPC_TIMEOUT_MS, PROTOCOL_VERSION,
    SHIFT_TAP_MAX_MS,
};
use pinyin_tsf::{IpcTransport, TsfSession};

use crate::fixtures::{key_event, letter_key_down, VK_F, VK_LSHIFT, VK_RSHIFT, VK_SHIFT};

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

fn sample_composition(raw: &str, segmented: &str, text: &str) -> CompositionView {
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

struct ScriptedTransport {
    next_response: Mutex<Result<ResponsePayload, ImeError>>,
    send_count: AtomicU32,
    spawn_count: AtomicU32,
    last_timeout_ms: AtomicU64,
}

impl ScriptedTransport {
    fn returning(result: Result<ResponsePayload, ImeError>) -> Arc<Self> {
        Arc::new(Self {
            next_response: Mutex::new(result),
            send_count: AtomicU32::new(0),
            spawn_count: AtomicU32::new(0),
            last_timeout_ms: AtomicU64::new(0),
        })
    }

    fn set_response(&self, result: Result<ResponsePayload, ImeError>) {
        *self.next_response.lock().expect("lock next_response") = result;
    }
}

struct ArcTransport(Arc<ScriptedTransport>);

impl IpcTransport for ArcTransport {
    fn send(&self, request: &IpcRequest, timeout_ms: u64) -> Result<IpcResponse, ImeError> {
        self.0.send_count.fetch_add(1, Ordering::SeqCst);
        self.0.last_timeout_ms.store(timeout_ms, Ordering::SeqCst);
        let resp = self
            .0
            .next_response
            .lock()
            .expect("lock next_response")
            .clone();
        match resp {
            Ok(payload) => Ok(IpcResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Ok(payload),
            }),
            Err(err) => Err(err),
        }
    }

    fn try_spawn_server(&self) -> Result<(), ImeError> {
        self.0.spawn_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// `C-01`: Lone `Shift` tap (`<= 500 ms`) with no active composition toggles
/// `InputLanguage` between `Chinese` and `English` and returns `KeyAction::ToggleMode`.
#[test]
fn c01_lone_shift_tap_within_500ms_toggles_cn_en() {
    let transport = ScriptedTransport::returning(Ok(ResponsePayload::Ack));
    let mut session = TsfSession::new(
        ArcTransport(transport),
        default_chinese_mode(),
        default_script_hotkey(),
    );
    let sid = SessionId(1);
    let shift_mod = Modifiers {
        shift: true,
        ..Modifiers::default()
    };

    // Press Shift at t=1000 — must NOT toggle before release.
    let _ = session
        .on_key_event(sid, key_event(VK_SHIFT, true, shift_mod, 1000))
        .expect("shift down");
    assert_eq!(session.mode().language, InputLanguage::Chinese);

    // Release Shift at exactly SHIFT_TAP_MAX_MS (500 ms) boundary -> toggles to English.
    let action = session
        .on_key_event(
            sid,
            key_event(VK_SHIFT, false, Modifiers::default(), 1000 + SHIFT_TAP_MAX_MS),
        )
        .expect("shift up");
    assert_eq!(
        action,
        KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::English,
            script: ScriptMode::Simplified,
        })
    );
    assert_eq!(session.mode().language, InputLanguage::English);

    // In English mode, regular letter key passes through unmodified.
    let en_action = session
        .on_key_event(sid, letter_key_down('a', 2000))
        .expect("english letter key");
    assert_eq!(en_action, KeyAction::PassThrough);

    // Tap VK_LSHIFT (100 ms) -> toggles back to Chinese.
    let _ = session
        .on_key_event(sid, key_event(VK_LSHIFT, true, shift_mod, 3000))
        .expect("lshift down");
    let back = session
        .on_key_event(sid, key_event(VK_LSHIFT, false, Modifiers::default(), 3100))
        .expect("lshift up");
    assert_eq!(
        back,
        KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::Chinese,
            script: ScriptMode::Simplified,
        })
    );
    assert_eq!(session.mode().language, InputLanguage::Chinese);
}

/// `C-01`: Holding `Shift` longer than `500 ms` or pressing an intervening non-modifier key
/// MUST NOT toggle `InputLanguage`.
#[test]
fn c01_shift_held_over_500ms_or_with_intervening_key_does_not_toggle() {
    let transport = ScriptedTransport::returning(Ok(ResponsePayload::KeyResult(
        KeyAction::PassThrough,
    )));
    let mut session = TsfSession::new(
        ArcTransport(transport),
        default_chinese_mode(),
        default_script_hotkey(),
    );
    let sid = SessionId(2);
    let shift_mod = Modifiers {
        shift: true,
        ..Modifiers::default()
    };

    // Case 1: Shift held 501 ms (> SHIFT_TAP_MAX_MS).
    let _ = session
        .on_key_event(sid, key_event(VK_RSHIFT, true, shift_mod, 1000))
        .expect("rshift down");
    let _ = session
        .on_key_event(
            sid,
            key_event(
                VK_RSHIFT,
                false,
                Modifiers::default(),
                1000 + SHIFT_TAP_MAX_MS + 1,
            ),
        )
        .expect("rshift up");
    assert_eq!(
        session.mode().language,
        InputLanguage::Chinese,
        "Shift held > 500 ms must not toggle language"
    );

    // Case 2: Shift + 'A' within 100 ms (intervening non-modifier key).
    let _ = session
        .on_key_event(sid, key_event(VK_SHIFT, true, shift_mod, 2000))
        .expect("shift down");
    let _ = session
        .on_key_event(sid, key_event(0x41, true, shift_mod, 2030))
        .expect("A down");
    let _ = session
        .on_key_event(sid, key_event(0x41, false, shift_mod, 2060))
        .expect("A up");
    let _ = session
        .on_key_event(sid, key_event(VK_SHIFT, false, Modifiers::default(), 2090))
        .expect("shift up");
    assert_eq!(
        session.mode().language,
        InputLanguage::Chinese,
        "Shift+key combo must not toggle language"
    );
}

/// `C-01`: Tapping lone `Shift` while a composition is active commits the raw ASCII
/// pre-edit verbatim (`CommitAndConsume { text, next_composition: None }`) and switches to `English`.
#[test]
fn c01_shift_tap_during_active_composition_commits_raw_ascii_and_switches_to_english() {
    let view = sample_composition("zg", "z g", "中国");
    let transport = ScriptedTransport::returning(Ok(ResponsePayload::KeyResult(
        KeyAction::ConsumeAndUpdate(view),
    )));
    let mut session = TsfSession::new(
        ArcTransport(Arc::clone(&transport)),
        default_chinese_mode(),
        default_script_hotkey(),
    );
    let sid = SessionId(3);

    // Build active composition with preedit_raw = "zg".
    let act = session
        .on_key_event(sid, letter_key_down('z', 100))
        .expect("type z");
    assert!(matches!(act, KeyAction::ConsumeAndUpdate(_)));
    assert!(transport.send_count.load(Ordering::SeqCst) >= 1);
    assert!(
        transport.last_timeout_ms.load(Ordering::SeqCst) <= IPC_TIMEOUT_MS,
        "TSF transport timeout must be <= 50 ms"
    );

    // Lone Shift tap switches to English and commits raw ASCII "zg".
    transport.set_response(Ok(ResponsePayload::Ack));
    let shift_mod = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let _ = session
        .on_key_event(sid, key_event(VK_SHIFT, true, shift_mod, 200))
        .expect("shift down");
    let commit = session
        .on_key_event(sid, key_event(VK_SHIFT, false, Modifiers::default(), 320))
        .expect("shift up");

    assert_eq!(
        commit,
        KeyAction::CommitAndConsume {
            text: "zg".to_string(),
            next_composition: None,
        }
    );
    assert_eq!(session.mode().language, InputLanguage::English);
}

/// `C-01`: Configurable script toggle hotkey (`Ctrl+Shift+F`) toggles `ScriptMode`
/// between `Simplified` and `Traditional`.
#[test]
fn c01_script_hotkey_toggles_simplified_and_traditional() {
    let transport = ScriptedTransport::returning(Ok(ResponsePayload::Ack));
    let mut session = TsfSession::new(
        ArcTransport(transport),
        default_chinese_mode(),
        default_script_hotkey(),
    );
    let sid = SessionId(4);
    let ctrl_shift = Modifiers {
        shift: true,
        ctrl: true,
        alt: false,
        win: false,
    };

    let act1 = session
        .on_key_event(sid, key_event(VK_F, true, ctrl_shift, 1000))
        .expect("ctrl+shift+f to traditional");
    assert_eq!(
        act1,
        KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::Chinese,
            script: ScriptMode::Traditional,
        })
    );
    assert_eq!(session.mode().script, ScriptMode::Traditional);

    let act2 = session
        .on_key_event(sid, key_event(VK_F, true, ctrl_shift, 2000))
        .expect("ctrl+shift+f back to simplified");
    assert_eq!(
        act2,
        KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::Chinese,
            script: ScriptMode::Simplified,
        })
    );
    assert_eq!(session.mode().script, ScriptMode::Simplified);
}

/// `C-01`: `on_focus_change` and `on_composition_terminated` clear active composition
/// without committing unsolicited text.
#[test]
fn c01_focus_change_and_composition_terminated_clear_without_unsolicited_commit() {
    let view = sample_composition("ni", "ni", "你");
    let transport = ScriptedTransport::returning(Ok(ResponsePayload::KeyResult(
        KeyAction::ConsumeAndUpdate(view),
    )));
    let mut session = TsfSession::new(
        ArcTransport(Arc::clone(&transport)),
        default_chinese_mode(),
        default_script_hotkey(),
    );
    let sid = SessionId(5);

    let rect = ScreenRect {
        left: 100,
        top: 200,
        right: 102,
        bottom: 224,
        dpi: 144,
    };
    session
        .on_focus_change(sid, true, Some(rect))
        .expect("focus gained");

    let _ = session
        .on_key_event(sid, letter_key_down('n', 500))
        .expect("start composition");

    transport.set_response(Ok(ResponsePayload::Ack));
    session
        .on_composition_terminated(sid)
        .expect("terminate composition");

    // Because composition was cleared without committing, a subsequent lone Shift tap
    // must return ToggleMode rather than CommitAndConsume("ni").
    let shift_mod = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let _ = session
        .on_key_event(sid, key_event(VK_SHIFT, true, shift_mod, 600))
        .expect("shift down");
    let action = session
        .on_key_event(sid, key_event(VK_SHIFT, false, Modifiers::default(), 700))
        .expect("shift up");
    assert_eq!(
        action,
        KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::English,
            script: ScriptMode::Simplified,
        })
    );
}

/// `C-01`, `E-07`, `INV-07`: `IpcUnavailable` (`E-07`) fails open with `KeyAction::PassThrough`
/// and rate-limits `try_spawn_server()` to at most 1 attempt per `5_000 ms`.
#[test]
fn c01_e07_ipc_unavailable_fails_open_and_rate_limits_spawn_inv07() {
    let err = ImeError::IpcUnavailable("pipe not found".into());
    assert_eq!(err.error_id(), "E-07");

    let transport = ScriptedTransport::returning(Err(err));
    let mut session = TsfSession::new(
        ArcTransport(Arc::clone(&transport)),
        default_chinese_mode(),
        default_script_hotkey(),
    );
    let sid = SessionId(6);

    // Send 10 rapid keystrokes within 1,000 ms (well inside the 5,000 ms spawn cooldown).
    for i in 0..10u64 {
        let action = session
            .on_key_event(sid, letter_key_down('a', 100 + i * 50))
            .expect("E-07 must fail open to Ok(PassThrough)");
        assert_eq!(action, KeyAction::PassThrough);
    }

    assert_eq!(
        transport.spawn_count.load(Ordering::SeqCst),
        1,
        "try_spawn_server must be called once and rate-limited within 5,000 ms"
    );
}

/// `C-01`, `E-08`, `E-09`, `E-10`, `INV-07`: Transport errors `IpcTimeout` (`E-08`),
/// `IpcProtocolViolation` (`E-09`), and `IpcVersionMismatch` (`E-10`) MUST fail open
/// to `Ok(KeyAction::PassThrough)` at the TSF session boundary.
#[test]
fn c01_e08_e09_e10_transport_errors_fail_open_inv07() {
    let cases = [
        (ImeError::IpcTimeout("deadline 50ms exceeded".into()), "E-08"),
        (
            ImeError::IpcProtocolViolation("corrupt frame".into()),
            "E-09",
        ),
        (
            ImeError::IpcVersionMismatch("server v2 != client v1".into()),
            "E-10",
        ),
    ];

    for (idx, (err, expected_id)) in cases.into_iter().enumerate() {
        assert_eq!(err.error_id(), expected_id);
        let transport = ScriptedTransport::returning(Err(err));
        let mut session = TsfSession::new(
            ArcTransport(transport),
            default_chinese_mode(),
            default_script_hotkey(),
        );
        let action = session
            .on_key_event(SessionId(100 + idx as u64), letter_key_down('z', 1000))
            .expect("IPC error must fail open to Ok(PassThrough)");
        assert_eq!(action, KeyAction::PassThrough);
    }
}
