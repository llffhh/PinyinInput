//! TSF input session state machine (`C-01`, `INV-07`, `TB-1`).
//!
//! Handles deterministic lone `Shift` (`<= 500 ms`) CN/EN switching, configurable
//! script toggle hotkeys (default `Ctrl+Shift+F`), active composition tracking,
//! focus/termination cleanup, and fail-open IPC dispatch with `5_000 ms` spawn rate-limiting.

use std::fmt;

use pinyin_protocol::{
    HotkeySpec, ImeError, InputLanguage, InputModeState, IpcRequest, IpcResponse, KeyAction,
    KeyEvent, RequestPayload, ResponsePayload, ScreenRect, ScriptMode, SessionId, IPC_TIMEOUT_MS,
    PROTOCOL_VERSION, SHIFT_TAP_MAX_MS,
};

/// Standard Win32 virtual-key code for generic `Shift`.
pub const VK_SHIFT: u16 = 0x10;
/// Standard Win32 virtual-key code for Left `Shift`.
pub const VK_LSHIFT: u16 = 0xA0;
/// Standard Win32 virtual-key code for Right `Shift`.
pub const VK_RSHIFT: u16 = 0xA1;

/// Minimum interval in milliseconds between on-demand `pinyin_server.exe` spawn attempts (`E-07`).
pub const SPAWN_COOLDOWN_MS: u64 = 5_000;

/// Maximum allowed raw ASCII composition length enforced at the TSF trust boundary (`TB-1`).
pub const MAX_COMPOSITION_LEN: usize = 64;

/// Transport abstraction so TSF state machine and fail-open behavior are
/// deterministically testable without registering a COM DLL in the host OS.
pub trait IpcTransport: Send + Sync {
    fn send(&self, request: &IpcRequest, timeout_ms: u64) -> Result<IpcResponse, ImeError>;
    fn try_spawn_server(&self) -> Result<(), ImeError>;
}

/// Stateful per-context TSF key/composition/mode controller (`C-01`).
pub struct TsfSession<T: IpcTransport> {
    transport: T,
    mode: InputModeState,
    script_hotkey: HotkeySpec,
    pending_shift_press_ms: Option<u64>,
    active_composition_raw: Option<String>,
    last_caret_rect: Option<ScreenRect>,
    last_spawn_attempt_ms: Option<u64>,
    next_request_id: u64,
}

impl<T: IpcTransport> fmt::Debug for TsfSession<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Privacy guard (design.md Section B.7 #6): never emit pre-edit text contents.
        f.debug_struct("TsfSession")
            .field("mode", &self.mode)
            .field("script_hotkey", &self.script_hotkey)
            .field("has_pending_shift", &self.pending_shift_press_ms.is_some())
            .field(
                "active_composition_len",
                &self.active_composition_raw.as_ref().map(String::len),
            )
            .field("has_caret_rect", &self.last_caret_rect.is_some())
            .finish_non_exhaustive()
    }
}

impl<T: IpcTransport> TsfSession<T> {
    /// Creates a new TSF session with the given transport, initial input mode, and script toggle hotkey.
    pub fn new(transport: T, initial_mode: InputModeState, script_hotkey: HotkeySpec) -> Self {
        Self {
            transport,
            mode: initial_mode,
            script_hotkey,
            pending_shift_press_ms: None,
            active_composition_raw: None,
            last_caret_rect: None,
            last_spawn_attempt_ms: None,
            next_request_id: 1,
        }
    }

    /// Returns the current input language and Simplified/Traditional script mode.
    pub fn mode(&self) -> InputModeState {
        self.mode
    }

    /// Processes a single key event, returning the action the host TSF context should perform.
    ///
    /// Always fails open to `Ok(KeyAction::PassThrough)` on transport or protocol errors (`INV-07`).
    pub fn on_key_event(
        &mut self,
        session_id: SessionId,
        key: KeyEvent,
    ) -> Result<KeyAction, ImeError> {
        // 1. Handle lone Shift press/release for CN/EN toggling.
        if is_shift_vk(key.vk) {
            return Ok(self.handle_shift_key(session_id, key));
        }

        // Any non-Shift key event cancels a pending lone-Shift tap candidate.
        self.pending_shift_press_ms = None;

        // 2. Handle configurable Simplified/Traditional script toggle hotkey (e.g. Ctrl+Shift+F).
        if self.matches_script_hotkey(&key) {
            if key.is_key_down && !key.is_repeat {
                self.mode.script = match self.mode.script {
                    ScriptMode::Simplified => ScriptMode::Traditional,
                    ScriptMode::Traditional => ScriptMode::Simplified,
                };
                // Best-effort sync with server; fail open so local toggle always succeeds.
                self.send_best_effort(
                    RequestPayload::ProcessKey {
                        session_id,
                        key,
                        caret_rect: self.last_caret_rect,
                    },
                    None,
                );
                return Ok(KeyAction::ToggleMode(self.mode));
            }
            return Ok(KeyAction::PassThrough);
        }

        // 3. In English mode, non-hotkey/non-Shift keys pass through without IPC.
        if self.mode.language == InputLanguage::English {
            return Ok(KeyAction::PassThrough);
        }

        // 4. Chinese mode: dispatch to engine over bounded IPC (50 ms), failing open on errors.
        let req_id = self.allocate_request_id();
        let request = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: req_id,
            payload: RequestPayload::ProcessKey {
                session_id,
                key,
                caret_rect: self.last_caret_rect,
            },
        };

        let response = match self.transport.send(&request, IPC_TIMEOUT_MS) {
            Ok(resp) => resp,
            Err(err) => {
                self.handle_ipc_error(&err, Some(key.timestamp_ms));
                return Ok(KeyAction::PassThrough);
            }
        };

        if response.protocol_version != PROTOCOL_VERSION {
            tracing::warn!(
                error_id = "E-10",
                expected = PROTOCOL_VERSION,
                actual = response.protocol_version,
                "IPC response protocol version mismatch; failing open"
            );
            return Ok(KeyAction::PassThrough);
        }

        if response.request_id != req_id {
            tracing::warn!(
                error_id = "E-09",
                expected = req_id,
                actual = response.request_id,
                "IPC response request_id mismatch; failing open"
            );
            return Ok(KeyAction::PassThrough);
        }

        match response.result {
            Ok(ResponsePayload::KeyResult(action)) => {
                if !self.validate_and_apply_action(&action) {
                    tracing::warn!(
                        error_id = "E-09",
                        max_len = MAX_COMPOSITION_LEN,
                        "IPC KeyAction exceeded max_composition_len; failing open"
                    );
                    return Ok(KeyAction::PassThrough);
                }
                Ok(action)
            }
            Ok(_) => {
                tracing::warn!(
                    error_id = "E-09",
                    "unexpected IPC payload variant for ProcessKey; failing open"
                );
                Ok(KeyAction::PassThrough)
            }
            Err(err) => {
                self.handle_ipc_error(&err, Some(key.timestamp_ms));
                Ok(KeyAction::PassThrough)
            }
        }
    }

    /// Handles host window/context focus changes without committing unsolicited text.
    ///
    /// Clears any local pending composition/Shift state and notifies the server best-effort.
    pub fn on_focus_change(
        &mut self,
        session_id: SessionId,
        focused: bool,
        caret_rect: Option<ScreenRect>,
    ) -> Result<(), ImeError> {
        self.pending_shift_press_ms = None;
        self.active_composition_raw = None;
        self.last_caret_rect = caret_rect;

        if focused {
            if let Some(rect) = caret_rect {
                self.send_best_effort(
                    RequestPayload::UpdateCaret {
                        session_id,
                        caret_rect: rect,
                    },
                    None,
                );
            }
        } else {
            self.send_best_effort(RequestPayload::EndSession { session_id }, None);
        }

        Ok(())
    }

    /// Clears active composition state when TSF terminates a composition externally,
    /// without committing unsolicited text.
    pub fn on_composition_terminated(&mut self, session_id: SessionId) -> Result<(), ImeError> {
        self.pending_shift_press_ms = None;
        self.active_composition_raw = None;
        self.send_best_effort(RequestPayload::EndSession { session_id }, None);
        Ok(())
    }

    /// Returns whether the session currently tracks an active pre-edit composition.
    pub(crate) fn has_active_composition(&self) -> bool {
        self.active_composition_raw.is_some()
    }

    /// Updates the caret screen rectangle without clearing active composition state.
    pub(crate) fn update_caret(&mut self, session_id: SessionId, caret_rect: ScreenRect) {
        self.last_caret_rect = Some(caret_rect);
        self.send_best_effort(
            RequestPayload::UpdateCaret {
                session_id,
                caret_rect,
            },
            None,
        );
    }

    fn handle_shift_key(&mut self, session_id: SessionId, key: KeyEvent) -> KeyAction {
        let other_mods = key.modifiers.ctrl || key.modifiers.alt || key.modifiers.win;

        if key.is_key_down {
            if other_mods {
                self.pending_shift_press_ms = None;
            } else if !key.is_repeat && self.pending_shift_press_ms.is_none() {
                self.pending_shift_press_ms = Some(key.timestamp_ms);
            }
            return KeyAction::PassThrough;
        }

        // Shift key-up: check whether this closes a clean lone tap within <= SHIFT_TAP_MAX_MS.
        let Some(press_ms) = self.pending_shift_press_ms.take() else {
            return KeyAction::PassThrough;
        };

        if other_mods || key.timestamp_ms.saturating_sub(press_ms) > SHIFT_TAP_MAX_MS {
            return KeyAction::PassThrough;
        }

        match self.mode.language {
            InputLanguage::Chinese => {
                self.mode.language = InputLanguage::English;
                if let Some(raw_ascii) = self
                    .active_composition_raw
                    .take()
                    .filter(|raw| !raw.is_empty())
                {
                    self.send_best_effort(RequestPayload::EndSession { session_id }, None);
                    KeyAction::CommitAndConsume {
                        text: raw_ascii,
                        next_composition: None,
                    }
                } else {
                    KeyAction::ToggleMode(self.mode)
                }
            }
            InputLanguage::English => {
                self.mode.language = InputLanguage::Chinese;
                KeyAction::ToggleMode(self.mode)
            }
        }
    }

    fn matches_script_hotkey(&self, key: &KeyEvent) -> bool {
        self.script_hotkey.vk != 0
            && key.vk == self.script_hotkey.vk
            && key.modifiers == self.script_hotkey.modifiers
    }

    fn validate_and_apply_action(&mut self, action: &KeyAction) -> bool {
        match action {
            KeyAction::ConsumeAndUpdate(view) => {
                if view.preedit_raw.len() > MAX_COMPOSITION_LEN {
                    return false;
                }
                self.active_composition_raw =
                    (!view.preedit_raw.is_empty()).then(|| view.preedit_raw.clone());
            }
            KeyAction::CommitAndConsume {
                next_composition, ..
            } => {
                if let Some(view) = next_composition {
                    if view.preedit_raw.len() > MAX_COMPOSITION_LEN {
                        return false;
                    }
                    self.active_composition_raw =
                        (!view.preedit_raw.is_empty()).then(|| view.preedit_raw.clone());
                } else {
                    self.active_composition_raw = None;
                }
            }
            KeyAction::ToggleMode(new_mode) => {
                self.mode = *new_mode;
            }
            KeyAction::PassThrough => {}
        }
        true
    }

    fn send_best_effort(&mut self, payload: RequestPayload, spawn_timestamp_ms: Option<u64>) {
        let req_id = self.allocate_request_id();
        let request = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: req_id,
            payload,
        };
        if let Err(err) = self.transport.send(&request, IPC_TIMEOUT_MS) {
            self.handle_ipc_error(&err, spawn_timestamp_ms);
        }
    }

    fn handle_ipc_error(&mut self, err: &ImeError, spawn_timestamp_ms: Option<u64>) {
        tracing::warn!(
            error_id = err.error_id(),
            "TSF IPC call failed; failing open to PassThrough"
        );
        if matches!(err, ImeError::IpcUnavailable(_)) {
            if let Some(ts_ms) = spawn_timestamp_ms {
                self.maybe_spawn_server(ts_ms);
            }
        }
    }

    fn maybe_spawn_server(&mut self, timestamp_ms: u64) {
        let can_spawn = match self.last_spawn_attempt_ms {
            None => true,
            Some(last_ms) => timestamp_ms.saturating_sub(last_ms) >= SPAWN_COOLDOWN_MS,
        };
        if can_spawn {
            self.last_spawn_attempt_ms = Some(timestamp_ms);
            if let Err(spawn_err) = self.transport.try_spawn_server() {
                tracing::warn!(
                    error_id = spawn_err.error_id(),
                    "on-demand pinyin_server spawn attempt failed"
                );
            }
        }
    }

    fn allocate_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }
}

/// Returns `true` for generic, left, or right Shift virtual-key codes.
pub const fn is_shift_vk(vk: u16) -> bool {
    matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT)
}
