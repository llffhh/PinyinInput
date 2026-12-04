//! In-process and Named Pipe RPC session router (`C-02`, `INV-05`, `INV-06`, `INV-10`, `TB-2`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use pinyin_engine::{EngineConfig, PinyinEngine, PinyinInput};
use pinyin_protocol::{
    load_config, AppConfig, CandidatePage, CandidateSource, CompositionView, ImeError,
    InputLanguage, InputModeState, IpcRequest, IpcResponse, KeyAction, KeyEvent, RequestPayload,
    ResponsePayload, ScreenRect, ScriptMode, SessionId, PROTOCOL_VERSION, SHIFT_TAP_MAX_MS,
};
use pinyin_store::UserLexiconStore;
use tracing::{debug, warn};

use crate::security::current_process_handle_count;
use crate::ui::CandidateUiSink;
use crate::CallerIntegrity;

const VK_BACK: u16 = 0x08;
const VK_RETURN: u16 = 0x0D;
const VK_SHIFT: u16 = 0x10;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_PRIOR: u16 = 0x21; // PageUp
const VK_NEXT: u16 = 0x22; // PageDown
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_OEM_PLUS: u16 = 0xBB; // '=' / '+'
const VK_OEM_COMMA: u16 = 0xBC; // ','
const VK_OEM_MINUS: u16 = 0xBD; // '-'
const VK_OEM_PERIOD: u16 = 0xBE; // '.'
const VK_OEM_7: u16 = 0xDE; // '\''

const DEFAULT_MAX_CANDIDATES: u16 = 100;

#[derive(Debug, Clone)]
struct SessionState {
    mode: InputModeState,
    preedit_raw: String,
    cursor_pos: usize,
    page: u16,
    selected_index: u8,
    last_page: Option<CandidatePage>,
    caret_rect: Option<ScreenRect>,
    shift_down_at_ms: Option<u64>,
    shift_cancelled: bool,
}

impl SessionState {
    fn new(cfg: &AppConfig) -> Self {
        Self {
            mode: InputModeState {
                language: cfg.default_language,
                script: cfg.default_script,
            },
            preedit_raw: String::new(),
            cursor_pos: 0,
            page: 0,
            selected_index: 0,
            last_page: None,
            caret_rect: None,
            shift_down_at_ms: None,
            shift_cancelled: false,
        }
    }

    fn clear_composition(&mut self) {
        self.preedit_raw.clear();
        self.cursor_pos = 0;
        self.page = 0;
        self.selected_index = 0;
        self.last_page = None;
    }
}

/// Core stateful request dispatcher for `pinyin_server` (`C-02`).
pub struct ServerHandler {
    engine: Arc<PinyinEngine>,
    user_store: Option<Arc<UserLexiconStore>>,
    config_path: PathBuf,
    config: RwLock<AppConfig>,
    sessions: Mutex<HashMap<SessionId, SessionState>>,
    started_at: Instant,
    shutdown_requested: AtomicBool,
    ui_sink: RwLock<Option<Arc<dyn CandidateUiSink>>>,
}

impl ServerHandler {
    /// Creates a new `ServerHandler`, loading `config_path` (falling back to safe defaults on `E-02` per A.5).
    pub fn new(
        engine: Arc<PinyinEngine>,
        user_store: Option<Arc<UserLexiconStore>>,
        config_path: PathBuf,
    ) -> Result<Self, ImeError> {
        let initial_config = match load_config(&config_path) {
            Ok(cfg) => cfg,
            Err(ImeError::InvalidConfig(msg)) => {
                warn!(
                    error_id = "E-02",
                    detail = %msg,
                    "invalid config.toml at startup; falling back to safe defaults"
                );
                AppConfig::default()
            }
            Err(err) => {
                warn!(
                    error_id = err.error_id(),
                    "failed to read config.toml at startup; falling back to safe defaults"
                );
                AppConfig::default()
            }
        };

        Ok(Self {
            engine,
            user_store,
            config_path,
            config: RwLock::new(initial_config),
            sessions: Mutex::new(HashMap::new()),
            started_at: Instant::now(),
            shutdown_requested: AtomicBool::new(false),
            ui_sink: RwLock::new(None),
        })
    }

    /// Attaches an optional floating candidate bar UI sink (used by `pinyin_server.exe`).
    pub fn set_ui_sink(&self, sink: Arc<dyn CandidateUiSink>) {
        let mut guard = self.ui_sink.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(sink);
    }

    /// Returns `true` once an authorized `RequestPayload::Shutdown` has been processed.
    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::SeqCst)
    }

    /// Dispatches a single `IpcRequest` with caller integrity enforcement (`C-02`, `TB-2`).
    pub fn handle_request(&self, req: IpcRequest, caller: CallerIntegrity) -> IpcResponse {
        let request_id = req.request_id;
        let result = self.dispatch(req, caller);
        IpcResponse {
            protocol_version: PROTOCOL_VERSION,
            request_id,
            result,
        }
    }

    /// Returns the number of currently active interactive sessions.
    pub fn active_session_count(&self) -> u32 {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        u32::try_from(guard.len()).unwrap_or(u32::MAX)
    }

    /// Returns a snapshot of the active `AppConfig` (useful for tests & diagnostics).
    pub fn current_config(&self) -> AppConfig {
        self.config.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn dispatch(
        &self,
        req: IpcRequest,
        caller: CallerIntegrity,
    ) -> Result<ResponsePayload, ImeError> {
        if req.protocol_version != PROTOCOL_VERSION {
            return Err(ImeError::IpcVersionMismatch(format!(
                "unsupported envelope protocol_version {}, expected {PROTOCOL_VERSION}",
                req.protocol_version
            )));
        }

        match req.payload {
            RequestPayload::Handshake {
                client_pid,
                client_arch: _,
                protocol_version,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(ImeError::IpcVersionMismatch(format!(
                        "unsupported handshake protocol_version {protocol_version}, expected {PROTOCOL_VERSION}"
                    )));
                }
                let cfg = self.current_config();
                debug!(client_pid, "IPC handshake accepted");
                Ok(ResponsePayload::HandshakeAck {
                    server_pid: std::process::id(),
                    mode: InputModeState {
                        language: cfg.default_language,
                        script: cfg.default_script,
                    },
                })
            }
            RequestPayload::ProcessKey {
                session_id,
                key,
                caret_rect,
            } => {
                let action = self.handle_process_key(session_id, key, caret_rect)?;
                Ok(ResponsePayload::KeyResult(action))
            }
            RequestPayload::SelectCandidate { session_id, index } => {
                let action = self.handle_select_candidate(session_id, index)?;
                Ok(ResponsePayload::KeyResult(action))
            }
            RequestPayload::UpdateCaret {
                session_id,
                caret_rect,
            } => {
                let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(session) = sessions.get_mut(&session_id) {
                    session.caret_rect = Some(caret_rect);
                    if let Some(page) = &session.last_page {
                        let view = CompositionView {
                            preedit_raw: session.preedit_raw.clone(),
                            preedit_segmented: page.preedit_segmented.clone(),
                            cursor_pos: session.cursor_pos,
                            page: page.clone(),
                            selected_index: session.selected_index,
                        };
                        self.notify_ui_update(&view, Some(caret_rect));
                    }
                }
                Ok(ResponsePayload::Ack)
            }
            RequestPayload::EndSession { session_id } => {
                {
                    let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    sessions.remove(&session_id);
                }
                if let Some(store) = &self.user_store {
                    store.clear_session_context(session_id);
                }
                self.notify_ui_hide();
                Ok(ResponsePayload::Ack)
            }
            RequestPayload::ReloadConfig => {
                if caller == CallerIntegrity::AppContainerOrLow {
                    warn!(
                        error_id = "E-09",
                        "rejected ReloadConfig from Low/AppContainer caller"
                    );
                    return Err(ImeError::IpcProtocolViolation(
                        "ReloadConfig requires Medium or higher caller integrity".into(),
                    ));
                }
                let reloaded = load_config(&self.config_path)?;
                {
                    let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
                    *guard = reloaded;
                }
                debug!("configuration reloaded from disk");
                Ok(ResponsePayload::Ack)
            }
            RequestPayload::Ping => Ok(ResponsePayload::Pong {
                active_sessions: self.active_session_count(),
                open_handles: current_process_handle_count(),
                uptime_secs: self.started_at.elapsed().as_secs(),
            }),
            RequestPayload::Shutdown => {
                if caller == CallerIntegrity::AppContainerOrLow {
                    warn!(
                        error_id = "E-09",
                        "rejected Shutdown from Low/AppContainer caller"
                    );
                    return Err(ImeError::IpcProtocolViolation(
                        "Shutdown requires Medium or higher caller integrity".into(),
                    ));
                }
                self.shutdown_requested.store(true, Ordering::SeqCst);
                self.notify_ui_hide();
                debug!("graceful shutdown requested by authorized caller");
                Ok(ResponsePayload::Ack)
            }
        }
    }

    fn handle_process_key(
        &self,
        session_id: SessionId,
        key: KeyEvent,
        caret_rect: Option<ScreenRect>,
    ) -> Result<KeyAction, ImeError> {
        let cfg = self.current_config();
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions
            .entry(session_id)
            .or_insert_with(|| SessionState::new(&cfg));

        if let Some(rect) = caret_rect {
            session.caret_rect = Some(rect);
        }

        // 1. Lone Shift tap tracking (VK_SHIFT / VK_LSHIFT / VK_RSHIFT).
        if is_shift_vk(key.vk) {
            if key.is_key_down {
                if !key.is_repeat {
                    if key.modifiers.ctrl || key.modifiers.alt || key.modifiers.win {
                        session.shift_cancelled = true;
                        session.shift_down_at_ms = None;
                    } else if session.shift_down_at_ms.is_none() {
                        session.shift_down_at_ms = Some(key.timestamp_ms);
                        session.shift_cancelled = false;
                    }
                }
                return Ok(KeyAction::PassThrough);
            } else {
                let maybe_down = session.shift_down_at_ms.take();
                let was_cancelled = session.shift_cancelled;
                session.shift_cancelled = false;

                if cfg.shift_toggle_enabled && !was_cancelled {
                    if let Some(down_ms) = maybe_down {
                        if key.timestamp_ms >= down_ms
                            && (key.timestamp_ms - down_ms) <= SHIFT_TAP_MAX_MS
                        {
                            session.mode.language = match session.mode.language {
                                InputLanguage::Chinese => InputLanguage::English,
                                InputLanguage::English => InputLanguage::Chinese,
                            };
                            if session.mode.language == InputLanguage::English
                                && !session.preedit_raw.is_empty()
                            {
                                let committed = std::mem::take(&mut session.preedit_raw);
                                session.clear_composition();
                                self.notify_ui_hide();
                                return Ok(KeyAction::CommitAndConsume {
                                    text: committed,
                                    next_composition: None,
                                });
                            }
                            self.notify_ui_hide();
                            return Ok(KeyAction::ToggleMode(session.mode));
                        }
                    }
                }
                return Ok(KeyAction::PassThrough);
            }
        }

        // Any other key cancels a pending lone Shift tap.
        if session.shift_down_at_ms.is_some() {
            session.shift_cancelled = true;
        }

        // 2. Configurable Simplified/Traditional hotkey (default Ctrl+Shift+F).
        if key.is_key_down
            && !key.is_repeat
            && key.vk == cfg.script_toggle_hotkey.vk
            && key.modifiers == cfg.script_toggle_hotkey.modifiers
        {
            session.mode.script = match session.mode.script {
                ScriptMode::Simplified => ScriptMode::Traditional,
                ScriptMode::Traditional => ScriptMode::Simplified,
            };
            if !session.preedit_raw.is_empty() {
                if let Ok(view) = self.recompute_view(session, &cfg) {
                    self.notify_ui_update(&view, session.caret_rect);
                }
            }
            return Ok(KeyAction::ToggleMode(session.mode));
        }

        // 3. In English mode or on key-up, pass through unmodified.
        if session.mode.language == InputLanguage::English || !key.is_key_down {
            return Ok(KeyAction::PassThrough);
        }

        // 4. Modifier chords (Ctrl/Alt/Win) are passed through when not composing.
        if key.modifiers.ctrl || key.modifiers.alt || key.modifiers.win {
            return Ok(KeyAction::PassThrough);
        }

        // 5. ASCII letter a..=z (VK 0x41..=0x5A).
        if (0x41..=0x5A).contains(&key.vk) {
            if key.modifiers.shift && session.preedit_raw.is_empty() {
                return Ok(KeyAction::PassThrough);
            }
            let ch = (key.vk as u8).to_ascii_lowercase() as char;
            if session.preedit_raw.len() < cfg.max_composition_len as usize {
                let pos = session.cursor_pos.min(session.preedit_raw.len());
                session.preedit_raw.insert(pos, ch);
                session.cursor_pos = pos + 1;
                session.page = 0;
                session.selected_index = 0;
            }
            let view = self.recompute_view(session, &cfg)?;
            self.notify_ui_update(&view, session.caret_rect);
            return Ok(KeyAction::ConsumeAndUpdate(view));
        }

        // 6. Apostrophe syllable separator (only when composing).
        if key.vk == VK_OEM_7 && !key.modifiers.shift && !session.preedit_raw.is_empty() {
            if session.preedit_raw.len() < cfg.max_composition_len as usize {
                let pos = session.cursor_pos.min(session.preedit_raw.len());
                session.preedit_raw.insert(pos, '\'');
                session.cursor_pos = pos + 1;
                session.page = 0;
                session.selected_index = 0;
            }
            let view = self.recompute_view(session, &cfg)?;
            self.notify_ui_update(&view, session.caret_rect);
            return Ok(KeyAction::ConsumeAndUpdate(view));
        }

        // 7. Composition-only editing, navigation, pagination, and selection keys.
        if session.preedit_raw.is_empty() {
            return Ok(KeyAction::PassThrough);
        }

        match key.vk {
            VK_BACK => {
                if session.cursor_pos > 0 && session.cursor_pos <= session.preedit_raw.len() {
                    session.preedit_raw.remove(session.cursor_pos - 1);
                    session.cursor_pos -= 1;
                } else if !session.preedit_raw.is_empty() {
                    session.preedit_raw.pop();
                    session.cursor_pos = session.preedit_raw.len();
                }
                if session.preedit_raw.is_empty()
                    || session.preedit_raw.bytes().all(|b| b == b'\'')
                {
                    session.clear_composition();
                    self.notify_ui_hide();
                    Ok(KeyAction::CommitAndConsume {
                        text: String::new(),
                        next_composition: None,
                    })
                } else {
                    session.page = 0;
                    session.selected_index = 0;
                    let view = self.recompute_view(session, &cfg)?;
                    self.notify_ui_update(&view, session.caret_rect);
                    Ok(KeyAction::ConsumeAndUpdate(view))
                }
            }
            VK_ESCAPE => {
                session.clear_composition();
                self.notify_ui_hide();
                Ok(KeyAction::CommitAndConsume {
                    text: String::new(),
                    next_composition: None,
                })
            }
            VK_RETURN => {
                let raw = std::mem::take(&mut session.preedit_raw);
                session.clear_composition();
                self.notify_ui_hide();
                Ok(KeyAction::CommitAndConsume {
                    text: raw,
                    next_composition: None,
                })
            }
            VK_SPACE => {
                let idx = session.selected_index;
                self.commit_candidate_locked(session_id, session, idx, &cfg)
            }
            vk if (0x31..=0x39).contains(&vk) && !key.modifiers.shift => {
                let idx = (vk - 0x31) as u8;
                let count = session
                    .last_page
                    .as_ref()
                    .map(|p| p.candidates.len())
                    .unwrap_or(0);
                if usize::from(idx) < count {
                    self.commit_candidate_locked(session_id, session, idx, &cfg)
                } else {
                    let view = self.recompute_view(session, &cfg)?;
                    Ok(KeyAction::ConsumeAndUpdate(view))
                }
            }
            VK_OEM_PLUS | VK_NEXT | VK_OEM_PERIOD => {
                let has_next = session.last_page.as_ref().is_some_and(|p| p.has_next);
                if has_next && session.page < 999 {
                    session.page += 1;
                    session.selected_index = 0;
                }
                let view = self.recompute_view(session, &cfg)?;
                self.notify_ui_update(&view, session.caret_rect);
                Ok(KeyAction::ConsumeAndUpdate(view))
            }
            VK_OEM_MINUS | VK_PRIOR | VK_OEM_COMMA => {
                if session.page > 0 {
                    session.page -= 1;
                    session.selected_index = 0;
                }
                let view = self.recompute_view(session, &cfg)?;
                self.notify_ui_update(&view, session.caret_rect);
                Ok(KeyAction::ConsumeAndUpdate(view))
            }
            VK_DOWN | VK_RIGHT => {
                let count = session
                    .last_page
                    .as_ref()
                    .map(|p| p.candidates.len())
                    .unwrap_or(0);
                if count > 0 && usize::from(session.selected_index) + 1 < count {
                    session.selected_index += 1;
                }
                let view = self.recompute_view(session, &cfg)?;
                self.notify_ui_update(&view, session.caret_rect);
                Ok(KeyAction::ConsumeAndUpdate(view))
            }
            VK_UP | VK_LEFT => {
                if session.selected_index > 0 {
                    session.selected_index -= 1;
                }
                let view = self.recompute_view(session, &cfg)?;
                self.notify_ui_update(&view, session.caret_rect);
                Ok(KeyAction::ConsumeAndUpdate(view))
            }
            _ => Ok(KeyAction::PassThrough),
        }
    }

    fn handle_select_candidate(
        &self,
        session_id: SessionId,
        index: u8,
    ) -> Result<KeyAction, ImeError> {
        let cfg = self.current_config();
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = sessions.get_mut(&session_id) else {
            return Err(ImeError::InvalidInput(
                "SelectCandidate called for inactive session".into(),
            ));
        };
        self.commit_candidate_locked(session_id, session, index, &cfg)
    }

    fn commit_candidate_locked(
        &self,
        session_id: SessionId,
        session: &mut SessionState,
        index: u8,
        cfg: &AppConfig,
    ) -> Result<KeyAction, ImeError> {
        let Some(page) = session.last_page.as_ref() else {
            return Err(ImeError::InvalidInput(
                "no active candidate page for selection".into(),
            ));
        };
        let Some(cand) = page.candidates.get(usize::from(index)).cloned() else {
            return Err(ImeError::InvalidInput(format!(
                "candidate index {index} out of bounds (page has {} candidates)",
                page.candidates.len()
            )));
        };

        // Record local user learning keyed strictly by canonical `simplified_key` (`INV-05`, `INV-06`).
        if cfg.user_learning_enabled && cand.source != CandidateSource::RawAscii {
            if let Some(store) = &self.user_store {
                let pinyin_seq = extract_consumed_pinyin_seq(
                    &page.preedit_segmented,
                    &session.preedit_raw,
                    cand.consumed_len,
                );
                if !pinyin_seq.is_empty() && pinyin_seq.len() <= 128 {
                    let now_epoch_s = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if let Err(err) = store.record_commit_for_session(
                        session_id,
                        &pinyin_seq,
                        &cand.simplified_key,
                        now_epoch_s,
                    ) {
                        // Degrade gracefully on E-05 / E-01 without ever dropping user input or logging text.
                        warn!(
                            error_id = err.error_id(),
                            "failed to persist local user learning; continuing"
                        );
                    }
                }
            }
        }

        let consumed = cand.consumed_len.min(session.preedit_raw.len());
        let remaining = session.preedit_raw[consumed..].trim_start_matches('\'');

        if remaining.is_empty() {
            session.clear_composition();
            self.notify_ui_hide();
            Ok(KeyAction::CommitAndConsume {
                text: cand.text,
                next_composition: None,
            })
        } else {
            session.preedit_raw = remaining.to_string();
            session.cursor_pos = session.preedit_raw.len();
            session.page = 0;
            session.selected_index = 0;
            let next_view = self.recompute_view(session, cfg)?;
            self.notify_ui_update(&next_view, session.caret_rect);
            Ok(KeyAction::CommitAndConsume {
                text: cand.text,
                next_composition: Some(next_view),
            })
        }
    }

    fn recompute_view(
        &self,
        session: &mut SessionState,
        cfg: &AppConfig,
    ) -> Result<CompositionView, ImeError> {
        let input = PinyinInput {
            raw_ascii: session.preedit_raw.clone(),
            cursor_pos: session.cursor_pos.min(session.preedit_raw.len()),
            page: session.page,
            page_size: cfg.page_size,
        };
        let engine_cfg = EngineConfig {
            script: session.mode.script,
            fuzzy: cfg.fuzzy,
            max_candidates: DEFAULT_MAX_CANDIDATES,
        };
        let page = self.engine.convert(&input, &engine_cfg)?;
        let clamped_selected = if page.candidates.is_empty() {
            0
        } else {
            usize::from(session.selected_index).min(page.candidates.len() - 1) as u8
        };
        session.selected_index = clamped_selected;
        let view = CompositionView {
            preedit_raw: session.preedit_raw.clone(),
            preedit_segmented: page.preedit_segmented.clone(),
            cursor_pos: session.cursor_pos,
            page: page.clone(),
            selected_index: clamped_selected,
        };
        session.last_page = Some(page);
        Ok(view)
    }

    fn notify_ui_update(&self, view: &CompositionView, caret_rect: Option<ScreenRect>) {
        if let Some(sink) = self
            .ui_sink
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sink.update(view, caret_rect);
        }
    }

    fn notify_ui_hide(&self) {
        if let Some(sink) = self
            .ui_sink
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sink.hide();
        }
    }
}

fn is_shift_vk(vk: u16) -> bool {
    matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT)
}

/// Extracts a normalized space-separated lowercase ASCII syllable sequence (`[a-z ]`)
/// matching the consumed prefix of `preedit_raw`, suitable for `UserLexiconStore::record_commit_for_session`.
pub(crate) fn extract_consumed_pinyin_seq(
    preedit_segmented: &str,
    preedit_raw: &str,
    consumed_len: usize,
) -> String {
    let clamped = consumed_len.min(preedit_raw.len());
    let target_letters = preedit_raw[..clamped]
        .bytes()
        .filter(|b| b.is_ascii_alphabetic())
        .count();
    if target_letters == 0 {
        return String::new();
    }

    let mut out = String::with_capacity(target_letters + 8);
    let mut seen_letters = 0usize;

    for ch in preedit_segmented.chars() {
        if ch.is_ascii_alphabetic() {
            out.push(ch.to_ascii_lowercase());
            seen_letters += 1;
            if seen_letters >= target_letters {
                break;
            }
        } else if (ch == '\'' || ch.is_ascii_whitespace())
            && seen_letters > 0
            && !out.ends_with(' ')
        {
            out.push(' ');
        }
    }

    let trimmed = out.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }

    // Fallback: extract lowercase ASCII letters directly from consumed raw slice.
    let mut fallback = String::with_capacity(target_letters);
    for b in preedit_raw[..clamped].bytes() {
        if b.is_ascii_alphabetic() {
            fallback.push((b as char).to_ascii_lowercase());
        } else if b == b'\'' && !fallback.is_empty() && !fallback.ends_with(' ') {
            fallback.push(' ');
        }
    }
    fallback.trim().to_string()
}
