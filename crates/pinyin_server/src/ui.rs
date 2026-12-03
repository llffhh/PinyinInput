//! Native Win32 + Direct2D / DirectWrite floating candidate bar UI host (`C-01`, `B.2`, `INV-10`).
//!
//! Safely initializes a layered, no-activate topmost popup window when an interactive GUI
//! desktop session is available, and degrades gracefully to a no-op sink in headless/non-interactive
//! sessions without leaking OS handles.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use pinyin_protocol::{CompositionView, ScreenRect};
use tracing::debug;
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1GdiInteropRenderTarget, ID2D1HwndRenderTarget,
    D2D1_DC_INITIALIZE_MODE_COPY, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DrawTextW, EndPaint, InvalidateRect, SetBkMode, SetTextColor, DT_LEFT, DT_TOP,
    DT_WORDBREAK, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST, MSG,
    SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY, WM_PAINT, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const WM_APP_UPDATE_CANDIDATES: u32 = WM_APP + 1;
const WM_APP_HIDE_CANDIDATES: u32 = WM_APP + 2;

const BAR_WIDTH: i32 = 360;
const BAR_HEIGHT: i32 = 68;

/// Sink interface notified by `ServerHandler` when composition candidates change or hide.
pub trait CandidateUiSink: Send + Sync {
    fn update(&self, view: &CompositionView, caret_rect: Option<ScreenRect>);
    fn hide(&self);
}

#[derive(Default)]
struct SharedUiState {
    view: Option<CompositionView>,
    caret: Option<ScreenRect>,
    hwnd_raw: isize,
}

/// Headless-safe native Win32/Direct2D candidate bar host with deterministic shutdown cleanup (`INV-10`).
pub struct CandidateUiHost {
    shared: Arc<Mutex<SharedUiState>>,
    alive: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl CandidateUiHost {
    /// Starts the floating candidate bar UI thread. Never fails server startup if desktop GUI is unavailable.
    pub fn start() -> Arc<Self> {
        let shared = Arc::new(Mutex::new(SharedUiState::default()));
        let alive = Arc::new(AtomicBool::new(false));
        let ready = Arc::new((Mutex::new(false), std::sync::Condvar::new()));

        let thread_shared = Arc::clone(&shared);
        let thread_alive = Arc::clone(&alive);
        let thread_ready = Arc::clone(&ready);

        let handle = thread::Builder::new()
            .name("pinyin-candidate-ui".into())
            .spawn(move || {
                run_ui_thread(thread_shared, thread_alive, thread_ready);
            })
            .ok();

        if handle.is_some() {
            let (lock, cvar) = &*ready;
            let started = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = cvar.wait_timeout_while(
                started,
                std::time::Duration::from_millis(250),
                |s| !*s,
            );
        }

        Arc::new(Self {
            shared,
            alive,
            thread: Mutex::new(handle),
        })
    }

    /// Gracefully closes the candidate bar window and joins the UI thread.
    pub fn shutdown(&self) {
        let hwnd_raw = {
            let state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            state.hwnd_raw
        };
        if self.alive.load(Ordering::SeqCst) && hwnd_raw != 0 {
            // SAFETY: `hwnd_raw` is a valid top-level window created on our UI thread.
            unsafe {
                let _ = PostMessageW(HWND(hwnd_raw as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CandidateUiHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl CandidateUiSink for CandidateUiHost {
    fn update(&self, view: &CompositionView, caret_rect: Option<ScreenRect>) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        let hwnd_raw = {
            let mut state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            state.view = Some(view.clone());
            if caret_rect.is_some() {
                state.caret = caret_rect;
            }
            state.hwnd_raw
        };
        if hwnd_raw != 0 {
            // SAFETY: Posting WM_APP message to our own UI window is thread-safe.
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_UPDATE_CANDIDATES,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    fn hide(&self) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        let hwnd_raw = {
            let mut state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            state.view = None;
            state.hwnd_raw
        };
        if hwnd_raw != 0 {
            // SAFETY: Posting WM_APP message to our own UI window is thread-safe.
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_APP_HIDE_CANDIDATES,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

struct ComAptGuard {
    initialized: bool,
}

impl ComAptGuard {
    fn init() -> Self {
        // SAFETY: Initializes COM STA on the dedicated UI thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComAptGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Matches successful `CoInitializeEx` on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct D2dResources {
    _d2d_factory: ID2D1Factory,
    render_target: ID2D1HwndRenderTarget,
    gdi_interop: Option<ID2D1GdiInteropRenderTarget>,
    _dwrite_factory: IDWriteFactory,
    _text_format: IDWriteTextFormat,
}

impl D2dResources {
    fn create(hwnd: HWND) -> Option<Self> {
        // SAFETY: Standard Direct2D + DirectWrite COM factory initialization on UI thread.
        unsafe {
            let d2d_factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                usage: D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE,
                ..Default::default()
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U {
                    width: BAR_WIDTH as u32,
                    height: BAR_HEIGHT as u32,
                },
                ..Default::default()
            };
            let render_target = d2d_factory
                .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                .ok()?;
            let gdi_interop = render_target.cast::<ID2D1GdiInteropRenderTarget>().ok();

            let dwrite_factory: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
            let text_format = dwrite_factory
                .CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    15.0,
                    w!("zh-CN"),
                )
                .ok()?;

            Some(Self {
                _d2d_factory: d2d_factory,
                render_target,
                gdi_interop,
                _dwrite_factory: dwrite_factory,
                _text_format: text_format,
            })
        }
    }

    fn paint(&self, view: &CompositionView) {
        let mut line = String::new();
        line.push_str(&view.preedit_segmented);
        line.push('\n');
        for (idx, cand) in view.page.candidates.iter().enumerate() {
            if idx > 0 {
                line.push_str("  ");
            }
            if idx as u8 == view.selected_index {
                line.push('[');
                line.push_str(&(idx + 1).to_string());
                line.push('.');
                line.push_str(&cand.text);
                line.push(']');
            } else {
                line.push_str(&(idx + 1).to_string());
                line.push('.');
                line.push_str(&cand.text);
            }
        }
        let mut wide: Vec<u16> = line.encode_utf16().collect();

        // SAFETY: `self.render_target` and `self.gdi_interop` are valid COM interfaces on UI thread.
        unsafe {
            self.render_target.BeginDraw();
            self.render_target.Clear(Some(&D2D1_COLOR_F {
                r: 0.98,
                g: 0.98,
                b: 0.99,
                a: 1.0,
            }));
            if let Some(ref interop) = self.gdi_interop {
                if let Ok(hdc) = interop.GetDC(D2D1_DC_INITIALIZE_MODE_COPY) {
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let _ = SetTextColor(hdc, COLORREF(0x0024_1E1E));
                    let mut rc = RECT {
                        left: 8,
                        top: 6,
                        right: BAR_WIDTH - 8,
                        bottom: BAR_HEIGHT - 6,
                    };
                    let _ = DrawTextW(hdc, &mut wide, &mut rc, DT_LEFT | DT_TOP | DT_WORDBREAK);
                    let _ = interop.ReleaseDC(None);
                }
            }
            let _ = self.render_target.EndDraw(None, None);
        }
    }
}

fn signal_ready(ready: &Arc<(Mutex<bool>, std::sync::Condvar)>) {
    let (lock, cvar) = &**ready;
    let mut started = lock.lock().unwrap_or_else(|e| e.into_inner());
    *started = true;
    cvar.notify_all();
}

fn run_ui_thread(
    shared: Arc<Mutex<SharedUiState>>,
    alive: Arc<AtomicBool>,
    ready: Arc<(Mutex<bool>, std::sync::Condvar)>,
) {
    let _com = ComAptGuard::init();

    let class_name = w!("PinyinImeCandidateBarWindow");
    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h,
        Err(_) => {
            signal_ready(&ready);
            return;
        }
    };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(candidate_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: Standard Win32 class registration (idempotent if already registered).
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class_name,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            BAR_WIDTH,
            BAR_HEIGHT,
            None,
            None,
            hinstance,
            None,
        )
    } {
        Ok(h) if !h.0.is_null() => h,
        _ => {
            debug!("headless or non-interactive session; candidate bar UI disabled");
            signal_ready(&ready);
            return;
        }
    };

    let d2d = D2dResources::create(hwnd);
    {
        let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
        state.hwnd_raw = hwnd.0 as isize;
    }
    alive.store(true, Ordering::SeqCst);
    signal_ready(&ready);

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message loop for our UI thread (`GetMessageW` returns -1 on error, 0 on WM_QUIT).
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            match msg.message {
                WM_APP_UPDATE_CANDIDATES => {
                    let (view, caret) = {
                        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
                        (st.view.clone(), st.caret)
                    };
                    if let Some(ref v) = view {
                        let (x, y) = caret.map(|r| (r.left, r.bottom + 4)).unwrap_or((120, 120));
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            x,
                            y,
                            BAR_WIDTH,
                            BAR_HEIGHT,
                            SWP_NOACTIVATE,
                        );
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        if let Some(ref renderer) = d2d {
                            renderer.paint(v);
                        }
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                WM_APP_HIDE_CANDIDATES => {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    alive.store(false, Ordering::SeqCst);
    {
        let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
        state.hwnd_raw = 0;
    }
    // `d2d` drops here before `DestroyWindow` / `CoUninitialize`.
    drop(d2d);
    let _ = unsafe { DestroyWindow(hwnd) };
}

unsafe extern "system" fn candidate_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
