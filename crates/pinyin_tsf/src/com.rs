//! Win32 COM / TSF in-process DLL exports and `ITfTextInputProcessorEx` / `ITfKeyEventSink` bridge
//! (`C-01`, `INV-07`, `TB-1`).
//!
//! Every `extern "system"` DLL export and COM vtable callback wraps Rust execution in
//! `std::panic::catch_unwind` so panics NEVER unwind across Win32 ABI boundaries.
//! Compiles cleanly for both `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc`.

use std::ffi::c_void;
use std::panic::{self, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use pinyin_protocol::{
    AppConfig, ImeError, InputModeState, IpcRequest, IpcResponse, KeyAction, KeyEvent, Modifiers,
    ScreenRect, SessionId,
};
use windows::core::{implement, IUnknown, Interface, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_POINTER, E_UNEXPECTED,
    HINSTANCE, HMODULE, LPARAM, RECT, S_FALSE, S_OK, WPARAM,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::DisableThreadLibraryCalls;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT as WIN_VK_SHIFT,
};
use windows::Win32::UI::TextServices::{
    ITfComposition, ITfCompositionSink, ITfCompositionSink_Impl, ITfContext, ITfContextComposition,
    ITfEditSession, ITfEditSession_Impl, ITfInsertAtSelection, ITfKeyEventSink,
    ITfKeyEventSink_Impl, ITfKeystrokeMgr, ITfRange, ITfTextInputProcessorEx,
    ITfTextInputProcessorEx_Impl, ITfTextInputProcessor_Impl, ITfThreadMgr, TF_ANCHOR_END,
    TF_ES_READWRITE, TF_ES_SYNC, TF_IAS_QUERYONLY,
};

use crate::guids::CLSID_PINYIN_TSF;
use crate::session::{is_shift_vk, IpcTransport, TsfSession};
use crate::transport::{set_dll_module_handle, NamedPipeTransport};

/// Active COM object count (factories + text input processor instances).
static ACTIVE_OBJECT_COUNT: AtomicI32 = AtomicI32::new(0);
/// Active `IClassFactory::LockServer` lock count.
static SERVER_LOCK_COUNT: AtomicI32 = AtomicI32::new(0);
/// Monotonic TSF session identifier allocator.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
/// Process-wide monotonic clock origin for key event timestamps.
static CLOCK_EPOCH: OnceLock<Instant> = OnceLock::new();

fn monotonic_timestamp_ms() -> u64 {
    let origin = CLOCK_EPOCH.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Executes `f` inside `std::panic::catch_unwind`, mapping any Rust panic to `E_UNEXPECTED` (`TB-1`).
pub fn catch_unwind_hr<F>(f: F) -> HRESULT
where
    F: FnOnce() -> HRESULT + panic::UnwindSafe,
{
    match panic::catch_unwind(f) {
        Ok(hr) => hr,
        Err(_) => {
            tracing::error!("panic caught at COM/DLL FFI boundary; returning E_UNEXPECTED");
            E_UNEXPECTED
        }
    }
}

/// Executes a COM `Result<()>` method inside `std::panic::catch_unwind`, mapping panics to `E_UNEXPECTED`.
fn catch_unwind_com<F>(f: F) -> windows_core::Result<()>
where
    F: FnOnce() -> windows_core::Result<()> + panic::UnwindSafe,
{
    match panic::catch_unwind(f) {
        Ok(res) => res,
        Err(_) => {
            tracing::error!("panic caught at COM method boundary; returning E_UNEXPECTED");
            Err(E_UNEXPECTED.into())
        }
    }
}

/// Executes a TSF key callback inside `std::panic::catch_unwind`, failing open (`BOOL(0)`) on panic (`INV-07`).
fn catch_unwind_key<F>(f: F) -> windows_core::Result<BOOL>
where
    F: FnOnce() -> windows_core::Result<BOOL> + panic::UnwindSafe,
{
    match panic::catch_unwind(f) {
        Ok(res) => res,
        Err(_) => {
            tracing::error!("panic caught at TSF key sink boundary; failing open (PassThrough)");
            Ok(BOOL(0))
        }
    }
}

/// Runtime IPC transport wrapper that degrades gracefully if SID/pipe resolution fails.
enum RuntimeTransport {
    NamedPipe(NamedPipeTransport),
    Unavailable,
}

impl RuntimeTransport {
    fn open_for_current_user() -> Self {
        match NamedPipeTransport::for_current_user() {
            Ok(pipe) => Self::NamedPipe(pipe),
            Err(err) => {
                tracing::warn!(
                    error_id = err.error_id(),
                    "failed to initialize NamedPipeTransport; activating fail-open stub"
                );
                Self::Unavailable
            }
        }
    }
}

impl IpcTransport for RuntimeTransport {
    fn send(&self, request: &IpcRequest, timeout_ms: u64) -> Result<IpcResponse, ImeError> {
        match self {
            Self::NamedPipe(pipe) => pipe.send(request, timeout_ms),
            Self::Unavailable => Err(ImeError::IpcUnavailable(
                "NamedPipeTransport unavailable for current token".into(),
            )),
        }
    }

    fn try_spawn_server(&self) -> Result<(), ImeError> {
        match self {
            Self::NamedPipe(pipe) => pipe.try_spawn_server(),
            Self::Unavailable => Err(ImeError::IpcUnavailable(
                "NamedPipeTransport unavailable for server spawn".into(),
            )),
        }
    }
}

/// Decodes Win32 `OnTestKeyDown` / `OnKeyDown` / `OnTestKeyUp` / `OnKeyUp` parameters into a `KeyEvent`.
pub(crate) fn decode_key_event(
    wparam: WPARAM,
    lparam: LPARAM,
    is_key_down: bool,
    modifiers: Modifiers,
    timestamp_ms: u64,
) -> KeyEvent {
    let vk = (wparam.0 & 0xFFFF) as u16;
    let lparam_bits = lparam.0 as usize;
    let scan_code = ((lparam_bits >> 16) & 0xFF) as u16;
    let is_repeat = is_key_down && ((lparam_bits & (1usize << 30)) != 0);
    KeyEvent {
        vk,
        scan_code,
        is_key_down,
        is_repeat,
        modifiers,
        timestamp_ms,
    }
}

fn current_key_modifiers() -> Modifiers {
    // SAFETY: `GetKeyState` is thread-safe for the UI thread and has no preconditions.
    unsafe {
        let is_down = |vk: u16| (GetKeyState(i32::from(vk)) as u16 & 0x8000) != 0;
        Modifiers {
            shift: is_down(WIN_VK_SHIFT.0),
            ctrl: is_down(VK_CONTROL.0),
            alt: is_down(VK_MENU.0),
            win: is_down(VK_LWIN.0) || is_down(VK_RWIN.0),
        }
    }
}

/// Shared mutable state owned by an active `PinyinTextService` instance.
struct ServiceState {
    thread_mgr: Option<ITfThreadMgr>,
    client_id: u32,
    session_id: SessionId,
    session: TsfSession<RuntimeTransport>,
    composition: Option<ITfComposition>,
    pending_action: Option<KeyAction>,
}

// SAFETY: Access to `ServiceState` is strictly synchronized through `Mutex` on the STA UI thread.
unsafe impl Send for ServiceState {}

impl ServiceState {
    fn new() -> Self {
        let cfg = AppConfig::default();
        let initial_mode = InputModeState {
            language: cfg.default_language,
            script: cfg.default_script,
        };
        let session = TsfSession::new(
            RuntimeTransport::open_for_current_user(),
            initial_mode,
            cfg.script_toggle_hotkey,
        );
        let sid = SessionId(NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
        Self {
            thread_mgr: None,
            client_id: 0,
            session_id: sid,
            session,
            composition: None,
            pending_action: None,
        }
    }
}

/// In-process COM `IClassFactory` creating `PinyinTextService` instances.
#[implement(IClassFactory)]
pub struct PinyinClassFactory;

impl PinyinClassFactory {
    fn new_instance() -> Self {
        ACTIVE_OBJECT_COUNT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for PinyinClassFactory {
    fn drop(&mut self) {
        ACTIVE_OBJECT_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IClassFactory_Impl for PinyinClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            if ppvobject.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: Validated non-null output pointer per COM contract.
            unsafe {
                *ppvobject = ptr::null_mut();
            }
            if riid.is_null() {
                return Err(E_INVALIDARG.into());
            }
            if punkouter.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }

            let service: ITfTextInputProcessorEx = PinyinTextService::new_instance().into();
            // SAFETY: `riid` and `ppvobject` were validated non-null above.
            let hr = unsafe { service.query(riid, ppvobject) };
            hr.ok()
        }))
    }

    fn LockServer(&self, flock: BOOL) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            if flock.as_bool() {
                SERVER_LOCK_COUNT.fetch_add(1, Ordering::AcqRel);
            } else {
                let _ = SERVER_LOCK_COUNT.try_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |current| Some(current.saturating_sub(1).max(0)),
                );
            }
            Ok(())
        }))
    }
}

/// In-process TSF Text Input Processor implementing `ITfTextInputProcessorEx`,
/// `ITfTextInputProcessor`, `ITfKeyEventSink`, and `ITfCompositionSink`.
#[implement(ITfTextInputProcessorEx, ITfKeyEventSink, ITfCompositionSink)]
pub struct PinyinTextService {
    state: Arc<Mutex<ServiceState>>,
}

impl PinyinTextService {
    fn new_instance() -> Self {
        ACTIVE_OBJECT_COUNT.fetch_add(1, Ordering::AcqRel);
        Self {
            state: Arc::new(Mutex::new(ServiceState::new())),
        }
    }

    fn activate_internal(
        &self,
        ptim: Option<&ITfThreadMgr>,
        tid: u32,
        self_sink: ITfKeyEventSink,
    ) -> windows_core::Result<()> {
        let Some(thread_mgr) = ptim else {
            return Err(E_INVALIDARG.into());
        };

        let keystroke_mgr: ITfKeystrokeMgr = thread_mgr.cast()?;
        // SAFETY: `tid` is the client ID supplied by TSF; `self_sink` is a valid COM interface.
        unsafe {
            keystroke_mgr.AdviseKeyEventSink(tid, &self_sink, true)?;
        }

        if let Ok(mut guard) = self.state.lock() {
            guard.thread_mgr = Some(thread_mgr.clone());
            guard.client_id = tid;
        }
        Ok(())
    }

    fn apply_action_in_context(
        &self,
        pic: Option<&ITfContext>,
        action: KeyAction,
        comp_sink: ITfCompositionSink,
    ) {
        let Some(context) = pic else {
            return;
        };
        let client_id = match self.state.lock() {
            Ok(guard) => guard.client_id,
            Err(_) => return,
        };
        if client_id == 0 {
            return;
        }

        match action {
            KeyAction::ConsumeAndUpdate(_) | KeyAction::CommitAndConsume { .. } => {
                let edit_session: ITfEditSession = CompositionEditSession {
                    state: Arc::clone(&self.state),
                    context: context.clone(),
                    comp_sink,
                    action,
                }
                .into();
                // SAFETY: `RequestEditSession` runs synchronously on the host TSF thread.
                let _ = unsafe {
                    context.RequestEditSession(
                        client_id,
                        &edit_session,
                        TF_ES_SYNC | TF_ES_READWRITE,
                    )
                };
            }
            KeyAction::ToggleMode(_) | KeyAction::PassThrough => {}
        }
    }
}

impl Drop for PinyinTextService {
    fn drop(&mut self) {
        ACTIVE_OBJECT_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ITfTextInputProcessor_Impl for PinyinTextService_Impl {
    fn Activate(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            // SAFETY: `self` is a valid heap-allocated COM `PinyinTextService_Impl`.
            let sink: ITfKeyEventSink = unsafe { self.cast()? };
            self.activate_internal(ptim, tid, sink)
        }))
    }

    fn Deactivate(&self) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            let (thread_mgr, client_id) = match self.state.lock() {
                Ok(mut guard) => {
                    let sid = guard.session_id;
                    let _ = guard.session.on_composition_terminated(sid);
                    guard.composition = None;
                    guard.pending_action = None;
                    let tid = guard.client_id;
                    guard.client_id = 0;
                    (guard.thread_mgr.take(), tid)
                }
                Err(_) => (None, 0),
            };

            if let Some(mgr) = thread_mgr {
                if let Ok(keystroke_mgr) = mgr.cast::<ITfKeystrokeMgr>() {
                    // SAFETY: Unadvising the previously registered key event sink for `client_id`.
                    let _ = unsafe { keystroke_mgr.UnadviseKeyEventSink(client_id) };
                }
            }
            Ok(())
        }))
    }
}

impl ITfTextInputProcessorEx_Impl for PinyinTextService_Impl {
    fn ActivateEx(
        &self,
        ptim: Option<&ITfThreadMgr>,
        tid: u32,
        _dwflags: u32,
    ) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            // SAFETY: `self` is a valid heap-allocated COM `PinyinTextService_Impl`.
            let sink: ITfKeyEventSink = unsafe { self.cast()? };
            self.activate_internal(ptim, tid, sink)
        }))
    }
}

impl ITfKeyEventSink_Impl for PinyinTextService_Impl {
    fn OnSetFocus(&self, fforeground: BOOL) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            if let Ok(mut guard) = self.state.lock() {
                let sid = guard.session_id;
                guard.pending_action = None;
                let _ = guard.session.on_focus_change(sid, fforeground.as_bool(), None);
            }
            Ok(())
        }))
    }

    fn OnTestKeyDown(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows_core::Result<BOOL> {
        catch_unwind_key(AssertUnwindSafe(|| {
            let key = decode_key_event(
                wparam,
                lparam,
                true,
                current_key_modifiers(),
                monotonic_timestamp_ms(),
            );
            let Ok(mut guard) = self.state.lock() else {
                return Ok(BOOL(0));
            };
            let sid = guard.session_id;
            let action = guard
                .session
                .on_key_event(sid, key)
                .unwrap_or(KeyAction::PassThrough);
            if matches!(action, KeyAction::PassThrough) {
                guard.pending_action = None;
                Ok(BOOL(0))
            } else {
                guard.pending_action = Some(action);
                Ok(BOOL(1))
            }
        }))
    }

    fn OnTestKeyUp(
        &self,
        _pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows_core::Result<BOOL> {
        catch_unwind_key(AssertUnwindSafe(|| {
            let key = decode_key_event(
                wparam,
                lparam,
                false,
                current_key_modifiers(),
                monotonic_timestamp_ms(),
            );
            let Ok(mut guard) = self.state.lock() else {
                return Ok(BOOL(0));
            };

            // Only intercept key-up when closing a lone Shift tap or active composition.
            if !is_shift_vk(key.vk) && !guard.session.has_active_composition() {
                return Ok(BOOL(0));
            }

            let sid = guard.session_id;
            let action = guard
                .session
                .on_key_event(sid, key)
                .unwrap_or(KeyAction::PassThrough);
            match action {
                KeyAction::CommitAndConsume { .. } | KeyAction::ConsumeAndUpdate(_) => {
                    guard.pending_action = Some(action);
                    Ok(BOOL(1))
                }
                KeyAction::ToggleMode(_) | KeyAction::PassThrough => {
                    guard.pending_action = None;
                    Ok(BOOL(0))
                }
            }
        }))
    }

    fn OnKeyDown(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows_core::Result<BOOL> {
        catch_unwind_key(AssertUnwindSafe(|| {
            let action = {
                let Ok(mut guard) = self.state.lock() else {
                    return Ok(BOOL(0));
                };
                if let Some(cached) = guard.pending_action.take() {
                    cached
                } else {
                    let key = decode_key_event(
                        wparam,
                        lparam,
                        true,
                        current_key_modifiers(),
                        monotonic_timestamp_ms(),
                    );
                    let sid = guard.session_id;
                    guard
                        .session
                        .on_key_event(sid, key)
                        .unwrap_or(KeyAction::PassThrough)
                }
            };

            let consumed = !matches!(action, KeyAction::PassThrough);
            if consumed {
                // SAFETY: `self` is a valid heap-allocated COM `PinyinTextService_Impl`.
                if let Ok(comp_sink) = unsafe { self.cast::<ITfCompositionSink>() } {
                    self.apply_action_in_context(pic, action, comp_sink);
                }
            }
            Ok(BOOL::from(consumed))
        }))
    }

    fn OnKeyUp(
        &self,
        pic: Option<&ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows_core::Result<BOOL> {
        catch_unwind_key(AssertUnwindSafe(|| {
            let action = {
                let Ok(mut guard) = self.state.lock() else {
                    return Ok(BOOL(0));
                };
                if let Some(cached) = guard.pending_action.take() {
                    cached
                } else {
                    let key = decode_key_event(
                        wparam,
                        lparam,
                        false,
                        current_key_modifiers(),
                        monotonic_timestamp_ms(),
                    );
                    if !is_shift_vk(key.vk) {
                        return Ok(BOOL(0));
                    }
                    let sid = guard.session_id;
                    guard
                        .session
                        .on_key_event(sid, key)
                        .unwrap_or(KeyAction::PassThrough)
                }
            };

            let consumed = matches!(
                action,
                KeyAction::CommitAndConsume { .. } | KeyAction::ConsumeAndUpdate(_)
            );
            if consumed {
                // SAFETY: `self` is a valid heap-allocated COM `PinyinTextService_Impl`.
                if let Ok(comp_sink) = unsafe { self.cast::<ITfCompositionSink>() } {
                    self.apply_action_in_context(pic, action, comp_sink);
                }
            }
            Ok(BOOL::from(consumed))
        }))
    }

    fn OnPreservedKey(
        &self,
        _pic: Option<&ITfContext>,
        _rguid: *const GUID,
    ) -> windows_core::Result<BOOL> {
        catch_unwind_key(AssertUnwindSafe(|| Ok(BOOL(0))))
    }
}

impl ITfCompositionSink_Impl for PinyinTextService_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _pcomposition: Option<&ITfComposition>,
    ) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            if let Ok(mut guard) = self.state.lock() {
                guard.composition = None;
                guard.pending_action = None;
                let sid = guard.session_id;
                let _ = guard.session.on_composition_terminated(sid);
            }
            Ok(())
        }))
    }
}

/// Synchronous `ITfEditSession` applying pre-edit updates and commits to the host `ITfContext`.
#[implement(ITfEditSession)]
struct CompositionEditSession {
    state: Arc<Mutex<ServiceState>>,
    context: ITfContext,
    comp_sink: ITfCompositionSink,
    action: KeyAction,
}

impl ITfEditSession_Impl for CompositionEditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> windows_core::Result<()> {
        catch_unwind_com(AssertUnwindSafe(|| {
            let Ok(mut guard) = self.state.lock() else {
                return Ok(());
            };

            match &self.action {
                KeyAction::ConsumeAndUpdate(view) => {
                    let comp = ensure_composition(&self.context, ec, &self.comp_sink, &mut guard)?;
                    // SAFETY: `ec` is a valid synchronous read/write edit cookie from TSF.
                    let range = unsafe { comp.GetRange()? };
                    let utf16: Vec<u16> = view.preedit_segmented.encode_utf16().collect();
                    // SAFETY: Setting pre-edit text on the active composition range within `ec`.
                    unsafe {
                        range.SetText(ec, 0, &utf16)?;
                    }
                    update_caret_from_range(&self.context, ec, &range, &mut guard);
                }
                KeyAction::CommitAndConsume {
                    text,
                    next_composition,
                } => {
                    let comp = ensure_composition(&self.context, ec, &self.comp_sink, &mut guard)?;
                    // SAFETY: `ec` is a valid synchronous read/write edit cookie from TSF.
                    let range = unsafe { comp.GetRange()? };
                    let commit_utf16: Vec<u16> = text.encode_utf16().collect();
                    // SAFETY: Replacing composition range with committed UTF-16 text and ending it.
                    unsafe {
                        range.SetText(ec, 0, &commit_utf16)?;
                        range.Collapse(ec, TF_ANCHOR_END)?;
                        let _ = comp.EndComposition(ec);
                    }
                    guard.composition = None;

                    if let Some(next_view) = next_composition {
                        let next_comp =
                            ensure_composition(&self.context, ec, &self.comp_sink, &mut guard)?;
                        // SAFETY: Valid edit cookie `ec`.
                        let next_range = unsafe { next_comp.GetRange()? };
                        let next_utf16: Vec<u16> =
                            next_view.preedit_segmented.encode_utf16().collect();
                        // SAFETY: Setting remaining composition pre-edit text within `ec`.
                        unsafe {
                            next_range.SetText(ec, 0, &next_utf16)?;
                        }
                        update_caret_from_range(&self.context, ec, &next_range, &mut guard);
                    }
                }
                KeyAction::ToggleMode(_) | KeyAction::PassThrough => {}
            }

            Ok(())
        }))
    }
}

fn ensure_composition(
    context: &ITfContext,
    ec: u32,
    comp_sink: &ITfCompositionSink,
    guard: &mut ServiceState,
) -> windows_core::Result<ITfComposition> {
    if let Some(existing) = &guard.composition {
        return Ok(existing.clone());
    }

    let insert_at_sel: ITfInsertAtSelection = context.cast()?;
    // SAFETY: Querying insertion range without modifying document text yet.
    let range = unsafe { insert_at_sel.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[])? };
    let ctx_comp: ITfContextComposition = context.cast()?;
    // SAFETY: Starting a TSF composition over the queried selection range.
    let comp = unsafe { ctx_comp.StartComposition(ec, &range, comp_sink)? };
    guard.composition = Some(comp.clone());
    Ok(comp)
}

fn update_caret_from_range(
    context: &ITfContext,
    ec: u32,
    range: &ITfRange,
    guard: &mut ServiceState,
) {
    // SAFETY: Reading active view bounding box for candidate window positioning; errors fail open.
    let rect_opt = unsafe {
        context.GetActiveView().ok().and_then(|view| {
            let mut rc = RECT::default();
            let mut clipped = BOOL(0);
            view.GetTextExt(ec, range, &mut rc, &mut clipped)
                .ok()
                .map(|()| ScreenRect {
                    left: rc.left,
                    top: rc.top,
                    right: rc.right,
                    bottom: rc.bottom,
                    dpi: 96,
                })
        })
    };

    if let Some(rect) = rect_opt {
        let sid = guard.session_id;
        guard.session.update_caret(sid, rect);
    }
}

/// Returns the current DLL unloadability status (`S_OK` when zero objects and zero server locks).
pub(crate) fn can_unload_now() -> HRESULT {
    if ACTIVE_OBJECT_COUNT.load(Ordering::Acquire) == 0
        && SERVER_LOCK_COUNT.load(Ordering::Acquire) == 0
    {
        S_OK
    } else {
        S_FALSE
    }
}

/// Win32 DLL entry point. Wrapped in `catch_unwind` (`TB-1`).
///
/// # Safety
/// Called by the Windows loader according to the `DllMain` ABI contract.
#[no_mangle]
pub unsafe extern "system" fn DllMain(
    hinst_dll: HINSTANCE,
    fdw_reason: u32,
    _lpv_reserved: *mut c_void,
) -> BOOL {
    let ok = panic::catch_unwind(AssertUnwindSafe(|| {
        if fdw_reason == DLL_PROCESS_ATTACH {
            set_dll_module_handle(hinst_dll.0 as isize);
            // SAFETY: Valid `HMODULE` passed to `DllMain` during `DLL_PROCESS_ATTACH`.
            let _ = unsafe { DisableThreadLibraryCalls(HMODULE(hinst_dll.0)) };
        }
        true
    }))
    .unwrap_or(false);
    BOOL::from(ok)
}

/// COM in-proc class factory export (`CLSID_PINYIN_TSF`). Wrapped in `catch_unwind` (`TB-1`).
///
/// # Safety
/// `rclsid`, `riid`, and `ppv` must follow the Win32 COM `DllGetClassObject` pointer contract.
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind_hr(AssertUnwindSafe(|| {
        if ppv.is_null() {
            return E_POINTER;
        }
        // SAFETY: Validated non-null output pointer.
        unsafe {
            *ppv = ptr::null_mut();
        }
        if rclsid.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: Validated non-null `rclsid` pointer.
        let clsid = unsafe { *rclsid };
        if clsid != CLSID_PINYIN_TSF {
            return CLASS_E_CLASSNOTAVAILABLE;
        }

        let factory: IClassFactory = PinyinClassFactory::new_instance().into();
        // SAFETY: Validated non-null `riid` and `ppv`.
        unsafe { factory.query(riid, ppv) }
    }))
}

/// COM DLL unloadability export. Wrapped in `catch_unwind` (`TB-1`).
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    catch_unwind_hr(AssertUnwindSafe(can_unload_now))
}
