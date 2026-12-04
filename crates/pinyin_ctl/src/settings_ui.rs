//! Unprivileged native Win32 settings GUI (`pinyin_ctl settings`, `C-05`, `C-06`).
//!
//! Loads `%LOCALAPPDATA%\PinyinIme\config.toml`, allows editing language, script, Shift toggle,
//! user learning, candidate page size (`5..=9`), and all 12 `FuzzyFlags` pairs, persists via
//! atomic `save_config`, and issues `RequestPayload::ReloadConfig` over the per-user Named Pipe.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use pinyin_protocol::{
    load_config, save_config, AppConfig, FuzzyFlags, ImeError, InputLanguage, RequestPayload,
    ScriptMode,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetDlgItem, GetMessageW,
    MessageBoxW, PostQuitMessage, RegisterClassW, SendMessageW, ShowWindow, TranslateMessage,
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_PUSHBUTTON, HMENU, MB_ICONERROR,
    MB_ICONINFORMATION, MB_OK, MSG, SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WNDCLASSW, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_VISIBLE,
};

use crate::ipc_client;

const BST_UNCHECKED: usize = 0;
const BST_CHECKED: usize = 1;

const ID_CHK_SHIFT_TOGGLE: i32 = 101;
const ID_CHK_USER_LEARNING: i32 = 102;
const ID_CHK_TRADITIONAL: i32 = 103;
const ID_CHK_ENGLISH_DEFAULT: i32 = 104;
const ID_BTN_PAGE_MINUS: i32 = 105;
const ID_BTN_PAGE_PLUS: i32 = 106;
const ID_BTN_SAVE: i32 = 107;
const ID_BTN_CANCEL: i32 = 108;

const ID_FUZZY_BASE: i32 = 200;

const FUZZY_ITEMS: [(FuzzyFlags, &str); 12] = [
    (FuzzyFlags::Z_ZH, "z = zh"),
    (FuzzyFlags::C_CH, "c = ch"),
    (FuzzyFlags::S_SH, "s = sh"),
    (FuzzyFlags::N_L, "n = l"),
    (FuzzyFlags::R_L, "r = l"),
    (FuzzyFlags::F_H, "f = h"),
    (FuzzyFlags::K_G, "k = g"),
    (FuzzyFlags::AN_ANG, "an = ang"),
    (FuzzyFlags::EN_ENG, "en = eng"),
    (FuzzyFlags::IN_ING, "in = ing"),
    (FuzzyFlags::IAN_IANG, "ian = iang"),
    (FuzzyFlags::UAN_UANG, "uan = uang"),
];

struct GuiState {
    config_path: PathBuf,
    config: AppConfig,
}

static GUI_STATE: Mutex<Option<GuiState>> = Mutex::new(None);

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    w.push(0);
    w
}

/// Opens the native Win32 settings window for `config_path` and runs its message loop until closed.
pub fn run_settings_gui(config_path: &Path) -> Result<(), ImeError> {
    let cfg = load_config(config_path).unwrap_or_default();
    {
        let mut guard = GUI_STATE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(GuiState {
            config_path: config_path.to_path_buf(),
            config: cfg.clone(),
        });
    }

    let class_name = w!("PinyinImeSettingsWindow");
    let hinstance = unsafe { GetModuleHandleW(None) }.map_err(|err| {
        ImeError::StorageIoFailure(format!("GetModuleHandleW failed for settings UI: {err}"))
    })?;

    let wc = WNDCLASSW {
        lpfnWndProc: Some(settings_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("PinyinInput Settings"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            200,
            160,
            460,
            460,
            None,
            None,
            hinstance,
            None,
        )
    }
    .map_err(|err| {
        ImeError::StorageIoFailure(format!("CreateWindowExW failed for settings UI: {err}"))
    })?;

    populate_controls(hwnd, hinstance.into(), &cfg);

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    {
        let mut guard = GUI_STATE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    Ok(())
}

struct ControlBounds {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn create_checkbox(
    parent: HWND,
    hinst: windows::Win32::Foundation::HINSTANCE,
    id: i32,
    label: &str,
    bounds: ControlBounds,
    checked: bool,
) {
    let wide = to_wide_nul(label);
    if let Ok(ctrl) = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR::from_raw(wide.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            bounds.x,
            bounds.y,
            bounds.w,
            bounds.h,
            parent,
            HMENU(id as isize as *mut _),
            hinst,
            None,
        )
    } {
        let state = if checked { BST_CHECKED } else { BST_UNCHECKED };
        unsafe {
            let _ = SendMessageW(ctrl, BM_SETCHECK, WPARAM(state), LPARAM(0));
        }
    }
}

fn create_button(
    parent: HWND,
    hinst: windows::Win32::Foundation::HINSTANCE,
    id: i32,
    label: &str,
    bounds: ControlBounds,
) {
    let wide = to_wide_nul(label);
    let _ = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR::from_raw(wide.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32),
            bounds.x,
            bounds.y,
            bounds.w,
            bounds.h,
            parent,
            HMENU(id as isize as *mut _),
            hinst,
            None,
        )
    };
}

fn populate_controls(
    hwnd: HWND,
    hinst: windows::Win32::Foundation::HINSTANCE,
    cfg: &AppConfig,
) {
    create_checkbox(
        hwnd,
        hinst,
        ID_CHK_SHIFT_TOGGLE,
        "Enable Shift tap CN/EN toggle (<= 500 ms)",
        ControlBounds {
            x: 20,
            y: 16,
            w: 380,
            h: 24,
        },
        cfg.shift_toggle_enabled,
    );
    create_checkbox(
        hwnd,
        hinst,
        ID_CHK_USER_LEARNING,
        "Enable local user dictionary learning (100% offline)",
        ControlBounds {
            x: 20,
            y: 46,
            w: 380,
            h: 24,
        },
        cfg.user_learning_enabled,
    );
    create_checkbox(
        hwnd,
        hinst,
        ID_CHK_TRADITIONAL,
        "Default to Traditional Chinese (Ctrl+Shift+F toggles)",
        ControlBounds {
            x: 20,
            y: 76,
            w: 380,
            h: 24,
        },
        cfg.default_script == ScriptMode::Traditional,
    );
    create_checkbox(
        hwnd,
        hinst,
        ID_CHK_ENGLISH_DEFAULT,
        "Default to English mode on new sessions",
        ControlBounds {
            x: 20,
            y: 106,
            w: 380,
            h: 24,
        },
        cfg.default_language == InputLanguage::English,
    );

    create_button(
        hwnd,
        hinst,
        ID_BTN_PAGE_MINUS,
        "Page Size -",
        ControlBounds {
            x: 20,
            y: 140,
            w: 110,
            h: 28,
        },
    );
    create_button(
        hwnd,
        hinst,
        ID_BTN_PAGE_PLUS,
        "Page Size +",
        ControlBounds {
            x: 140,
            y: 140,
            w: 110,
            h: 28,
        },
    );

    // 12 Fuzzy Pinyin checkboxes arranged in 2 columns.
    for (idx, (flag, label)) in FUZZY_ITEMS.iter().enumerate() {
        let col = (idx % 2) as i32;
        let row = (idx / 2) as i32;
        create_checkbox(
            hwnd,
            hinst,
            ID_FUZZY_BASE + idx as i32,
            label,
            ControlBounds {
                x: 20 + col * 200,
                y: 184 + row * 28,
                w: 180,
                h: 24,
            },
            cfg.fuzzy.contains(*flag),
        );
    }

    create_button(
        hwnd,
        hinst,
        ID_BTN_SAVE,
        "Save & Reload",
        ControlBounds {
            x: 210,
            y: 370,
            w: 110,
            h: 32,
        },
    );
    create_button(
        hwnd,
        hinst,
        ID_BTN_CANCEL,
        "Close",
        ControlBounds {
            x: 330,
            y: 370,
            w: 90,
            h: 32,
        },
    );
}

fn is_checked(hwnd: HWND, id: i32) -> bool {
    let Ok(ctrl) = (unsafe { GetDlgItem(hwnd, id) }) else {
        return false;
    };
    let res = unsafe { SendMessageW(ctrl, BM_GETCHECK, WPARAM(0), LPARAM(0)) };
    res.0 as usize == BST_CHECKED
}

fn save_from_ui(hwnd: HWND) {
    let mut guard = GUI_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = guard.as_mut() else {
        return;
    };

    state.config.shift_toggle_enabled = is_checked(hwnd, ID_CHK_SHIFT_TOGGLE);
    state.config.user_learning_enabled = is_checked(hwnd, ID_CHK_USER_LEARNING);
    state.config.default_script = if is_checked(hwnd, ID_CHK_TRADITIONAL) {
        ScriptMode::Traditional
    } else {
        ScriptMode::Simplified
    };
    state.config.default_language = if is_checked(hwnd, ID_CHK_ENGLISH_DEFAULT) {
        InputLanguage::English
    } else {
        InputLanguage::Chinese
    };

    let mut fuzzy = FuzzyFlags::empty();
    for (idx, (flag, _)) in FUZZY_ITEMS.iter().enumerate() {
        if is_checked(hwnd, ID_FUZZY_BASE + idx as i32) {
            fuzzy |= *flag;
        }
    }
    state.config.fuzzy = fuzzy;

    match save_config(&state.config_path, &state.config) {
        Ok(()) => {
            // Notify running server to reload live config (best-effort if server is stopped).
            let _ = ipc_client::send_single_rpc(RequestPayload::ReloadConfig);
            let msg = to_wide_nul("Settings saved successfully.");
            let title = to_wide_nul("PinyinInput");
            unsafe {
                MessageBoxW(
                    hwnd,
                    PCWSTR::from_raw(msg.as_ptr()),
                    PCWSTR::from_raw(title.as_ptr()),
                    MB_OK | MB_ICONINFORMATION,
                );
            }
        }
        Err(err) => {
            let msg = to_wide_nul(&format!("Failed to save settings ({}): {err}", err.error_id()));
            let title = to_wide_nul("PinyinInput Error");
            unsafe {
                MessageBoxW(
                    hwnd,
                    PCWSTR::from_raw(msg.as_ptr()),
                    PCWSTR::from_raw(title.as_ptr()),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            match id {
                ID_BTN_PAGE_MINUS => {
                    let mut guard = GUI_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(state) = guard.as_mut() {
                        state.config.page_size = state.config.page_size.saturating_sub(1).max(5);
                    }
                }
                ID_BTN_PAGE_PLUS => {
                    let mut guard = GUI_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(state) = guard.as_mut() {
                        state.config.page_size = (state.config.page_size + 1).min(9);
                    }
                }
                ID_BTN_SAVE => save_from_ui(hwnd),
                ID_BTN_CANCEL => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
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
