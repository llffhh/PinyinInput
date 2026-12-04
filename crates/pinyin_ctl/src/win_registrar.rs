//! Production Win32 `PrivilegeChecker` and `SystemRegistrar` (`C-06`, `E-11`, `E-12`, `INV-09`, `INV-11`, `TB-4`).

use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::Path;

use pinyin_engine::BaseLexicon;
use pinyin_protocol::{ImeError, RequestPayload};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_32KEY,
    KEY_WOW64_64KEY, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, CLSID_TF_InputProcessorProfiles, ITfCategoryMgr,
    ITfInputProcessorProfileMgr, GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT, GUID_TFCAT_TIP_KEYBOARD,
};

use crate::installer::{PrivilegeChecker, SystemRegistrar};
use crate::ipc_client;

/// COM CLSID of `pinyin_tsf` (aligned with `crates/pinyin_tsf`).
pub const CLSID_PINYIN_TSF: GUID = GUID::from_u128(0x7A4B_2C91_5E3D_4F8A_9B12_6D8E_4A3C_1F05);
/// Formatted COM CLSID string for registry keys.
pub const CLSID_PINYIN_TSF_STR: &str = "{7A4B2C91-5E3D-4F8A-9B12-6D8E4A3C1F05}";

/// TSF Language Profile GUID of `pinyin_tsf` (aligned with `crates/pinyin_tsf`).
pub const GUID_PINYIN_PROFILE: GUID = GUID::from_u128(0x9C3E_6A12_8B4F_4D21_A7E5_3F9B_2C1D_8E40);
/// Formatted TSF profile GUID string for registry probes.
pub const GUID_PINYIN_PROFILE_STR: &str = "{9C3E6A12-8B4F-4D21-A7E5-3F9B2C1D8E40}";

/// Language ID for Chinese (Simplified, PRC) `zh-CN`.
pub const LANGID_ZH_CN: u16 = 0x0804;

/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value name (`INV-09`, `TB-4`).
pub const AUTOSTART_VALUE_NAME: &str = "PinyinImeServer";
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const DISPLAY_NAME: &str = "PinyinInput";

/// Required installed artifacts copied to `%ProgramFiles%\PinyinIme\`.
pub const INSTALLED_FILES: &[&str] = &[
    "pinyin_tsf_x64.dll",
    "pinyin_tsf_x86.dll",
    "pinyin_server.exe",
    "pinyin_ctl.exe",
    "base_lexicon.bin",
];

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

struct ComStaGuard {
    initialized: bool,
}

impl ComStaGuard {
    fn init() -> Result<Self, ImeError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self { initialized: true })
        } else if hr.0 == 0x8001_0106u32 as i32 {
            // RPC_E_CHANGED_MODE: COM already initialized on this thread in MTA.
            Ok(Self { initialized: false })
        } else {
            Err(ImeError::RegistrationFailure(format!(
                "CoInitializeEx failed: HRESULT 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Formats a filesystem path wrapped in double quotes for registry / Run entries (`TB-4`),
/// rejecting paths containing embedded quotes or NUL characters.
pub fn format_quoted_path(path: &Path) -> Result<String, ImeError> {
    let text = path.to_str().ok_or_else(|| {
        ImeError::RegistrationFailure("binary path is not valid UTF-8".into())
    })?;
    if text.is_empty() || text.contains('"') || text.contains('\0') {
        return Err(ImeError::RegistrationFailure(
            "binary path is empty or contains forbidden quote/NUL characters".into(),
        ));
    }
    Ok(format!("\"{text}\""))
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

fn set_reg_sz(hkey: HKEY, name: Option<&str>, value: &str) -> Result<(), ImeError> {
    let name_wide = name.map(to_wide_nul);
    let name_pcwstr = name_wide
        .as_ref()
        .map(|w| PCWSTR::from_raw(w.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let val_wide = to_wide_nul(value);
    let byte_slice = unsafe {
        std::slice::from_raw_parts(val_wide.as_ptr() as *const u8, val_wide.len() * 2)
    };

    let status = unsafe { RegSetValueExW(hkey, name_pcwstr, 0, REG_SZ, Some(byte_slice)) };
    if status != ERROR_SUCCESS {
        return Err(ImeError::RegistrationFailure(format!(
            "RegSetValueExW failed with Win32 error {}",
            status.0
        )));
    }
    Ok(())
}

/// Production Win32 elevation checker inspecting `TokenElevation` (`E-11`, `INV-09`).
#[derive(Debug, Default)]
pub struct WinPrivilegeChecker;

impl PrivilegeChecker for WinPrivilegeChecker {
    fn is_elevated(&self) -> bool {
        let mut raw_token = HANDLE::default();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
        if ok.is_err() || raw_token.is_invalid() {
            return false;
        }
        let token = OwnedHandle(raw_token);

        let mut elevation = TOKEN_ELEVATION::default();
        let mut needed = 0u32;
        let query = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut needed,
            )
        };
        query.is_ok() && elevation.TokenIsElevated != 0
    }
}

/// Production Win32 installer/uninstaller registrar (`C-06`, `E-12`, `INV-09`, `INV-11`, `TB-4`).
#[derive(Debug, Default)]
pub struct WinSystemRegistrar;

impl WinSystemRegistrar {
    fn register_com_in_view(&self, dll_path: &Path, view_flag: REG_SAM_FLAGS) -> Result<(), ImeError> {
        let quoted = format_quoted_path(dll_path)?;
        let clsid_subkey = format!(r"SOFTWARE\Classes\CLSID\{CLSID_PINYIN_TSF_STR}");
        let inproc_subkey = format!(r"{clsid_subkey}\InprocServer32");

        let clsid_key = create_hklm_key(&clsid_subkey, KEY_WRITE | view_flag)?;
        set_reg_sz(clsid_key.0, None, DISPLAY_NAME)?;

        let inproc_key = create_hklm_key(&inproc_subkey, KEY_WRITE | view_flag)?;
        set_reg_sz(inproc_key.0, None, &quoted)?;
        set_reg_sz(inproc_key.0, Some("ThreadingModel"), "Apartment")?;
        Ok(())
    }

    fn unregister_com_in_view(&self, view_flag: REG_SAM_FLAGS) -> Result<(), ImeError> {
        let classes_subkey = to_wide_nul(r"SOFTWARE\Classes\CLSID");
        let target = to_wide_nul(CLSID_PINYIN_TSF_STR);

        let mut raw_key = HKEY::default();
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR::from_raw(classes_subkey.as_ptr()),
                0,
                KEY_WRITE | view_flag,
                &mut raw_key,
            )
        };
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if open != ERROR_SUCCESS {
            return Err(ImeError::RegistrationFailure(format!(
                "RegOpenKeyExW(CLSID) failed with Win32 error {}",
                open.0
            )));
        }
        let key = OwnedRegKey(raw_key);

        let del = unsafe { RegDeleteTreeW(key.0, PCWSTR::from_raw(target.as_ptr())) };
        if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(ImeError::RegistrationFailure(format!(
                "RegDeleteTreeW(CLSID) failed with Win32 error {}",
                del.0
            )))
        }
    }
}

impl SystemRegistrar for WinSystemRegistrar {
    fn copy_binaries(&mut self, source_dir: &Path, install_dir: &Path) -> Result<(), ImeError> {
        // Verify source artifacts and base_lexicon.bin integrity before mutating Program Files (`TB-3`, `TB-4`).
        for file in INSTALLED_FILES {
            let src = source_dir.join(file);
            if !src.is_file() {
                return Err(ImeError::RegistrationFailure(format!(
                    "missing required source artifact: {}",
                    src.display()
                )));
            }
        }
        let src_lexicon = source_dir.join("base_lexicon.bin");
        BaseLexicon::verify_file(&src_lexicon)?;

        fs::create_dir_all(install_dir).map_err(|err| {
            ImeError::RegistrationFailure(format!(
                "failed to create install directory {}: {err}",
                install_dir.display()
            ))
        })?;

        for file in INSTALLED_FILES {
            let src = source_dir.join(file);
            let dst = install_dir.join(file);
            let staged = install_dir.join(format!("{file}.new"));
            fs::copy(&src, &staged).map_err(|err| {
                ImeError::RegistrationFailure(format!(
                    "failed to stage artifact {} -> {}: {err}",
                    src.display(),
                    staged.display()
                ))
            })?;
            if let Err(err) = fs::rename(&staged, &dst) {
                // Fallback direct copy if replacing an existing file on Windows.
                let _ = fs::remove_file(&staged);
                fs::copy(&src, &dst).map_err(|copy_err| {
                    ImeError::RegistrationFailure(format!(
                        "failed to install artifact {} (rename: {err}, copy: {copy_err})",
                        dst.display()
                    ))
                })?;
            }
        }
        Ok(())
    }

    fn register_com_x64(&mut self, dll_path: &Path) -> Result<(), ImeError> {
        self.register_com_in_view(dll_path, KEY_WOW64_64KEY)
    }

    fn register_com_x86(&mut self, dll_path: &Path) -> Result<(), ImeError> {
        self.register_com_in_view(dll_path, KEY_WOW64_32KEY)
    }

    fn register_tsf_profile(&mut self) -> Result<(), ImeError> {
        let _com = ComStaGuard::init()?;

        let desc_wide: Vec<u16> = DISPLAY_NAME.encode_utf16().collect();
        // SAFETY: COM initialized on this thread; registering standard TSF keyboard profile for zh-CN.
        unsafe {
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
                    .map_err(|err| {
                        ImeError::RegistrationFailure(format!(
                            "CoCreateInstance(ITfInputProcessorProfileMgr) failed: {err}"
                        ))
                    })?;

            profiles
                .RegisterProfile(
                    &CLSID_PINYIN_TSF,
                    LANGID_ZH_CN,
                    &GUID_PINYIN_PROFILE,
                    &desc_wide,
                    &[],
                    0,
                    windows::Win32::UI::Input::KeyboardAndMouse::HKL::default(),
                    0,
                    true,
                    0,
                )
                .map_err(|err| {
                    ImeError::RegistrationFailure(format!(
                        "ITfInputProcessorProfileMgr::RegisterProfile failed: {err}"
                    ))
                })?;

            let cat_mgr: ITfCategoryMgr =
                CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER).map_err(
                    |err| {
                        ImeError::RegistrationFailure(format!(
                            "CoCreateInstance(ITfCategoryMgr) failed: {err}"
                        ))
                    },
                )?;

            for cat in [
                GUID_TFCAT_TIP_KEYBOARD,
                GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
                GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
            ] {
                cat_mgr
                    .RegisterCategory(&CLSID_PINYIN_TSF, &cat, &CLSID_PINYIN_TSF)
                    .map_err(|err| {
                        ImeError::RegistrationFailure(format!(
                            "ITfCategoryMgr::RegisterCategory failed: {err}"
                        ))
                    })?;
            }
        }
        Ok(())
    }

    fn register_autostart(&mut self, server_exe: &Path) -> Result<(), ImeError> {
        let quoted = format_quoted_path(server_exe)?;
        let run_wide = to_wide_nul(RUN_SUBKEY);
        let mut raw_key = HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(run_wide.as_ptr()),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut raw_key,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(ImeError::RegistrationFailure(format!(
                "RegCreateKeyExW(HKCU Run) failed with Win32 error {}",
                status.0
            )));
        }
        let key = OwnedRegKey(raw_key);
        set_reg_sz(key.0, Some(AUTOSTART_VALUE_NAME), &quoted)
    }

    fn stop_server(&mut self) -> Result<(), ImeError> {
        match ipc_client::send_single_rpc(RequestPayload::Shutdown) {
            Ok(_) => Ok(()),
            // Idempotent when server is not running (`INV-11`).
            Err(ImeError::IpcUnavailable(_)) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn unregister_autostart(&mut self) -> Result<(), ImeError> {
        let run_wide = to_wide_nul(RUN_SUBKEY);
        let val_wide = to_wide_nul(AUTOSTART_VALUE_NAME);
        let mut raw_key = HKEY::default();
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(run_wide.as_ptr()),
                0,
                KEY_SET_VALUE,
                &mut raw_key,
            )
        };
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if open != ERROR_SUCCESS {
            return Err(ImeError::RegistrationFailure(format!(
                "RegOpenKeyExW(HKCU Run) failed with Win32 error {}",
                open.0
            )));
        }
        let key = OwnedRegKey(raw_key);
        let del = unsafe { RegDeleteValueW(key.0, PCWSTR::from_raw(val_wide.as_ptr())) };
        if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(ImeError::RegistrationFailure(format!(
                "RegDeleteValueW(HKCU Run) failed with Win32 error {}",
                del.0
            )))
        }
    }

    fn unregister_tsf_profile(&mut self) -> Result<(), ImeError> {
        let _com = ComStaGuard::init()?;

        unsafe {
            if let Ok(cat_mgr) =
                CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)
            {
                for cat in [
                    GUID_TFCAT_TIP_KEYBOARD,
                    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
                    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
                ] {
                    // Best-effort idempotent unregistration (`INV-11`).
                    let _ = cat_mgr.UnregisterCategory(&CLSID_PINYIN_TSF, &cat, &CLSID_PINYIN_TSF);
                }
            }

            if let Ok(profiles) = CoCreateInstance::<_, ITfInputProcessorProfileMgr>(
                &CLSID_TF_InputProcessorProfiles,
                None,
                CLSCTX_INPROC_SERVER,
            ) {
                // Idempotent if already unregistered (`INV-11`).
                let _ = profiles.UnregisterProfile(
                    &CLSID_PINYIN_TSF,
                    LANGID_ZH_CN,
                    &GUID_PINYIN_PROFILE,
                    0,
                );
            }
        }
        Ok(())
    }

    fn unregister_com_x86(&mut self) -> Result<(), ImeError> {
        self.unregister_com_in_view(KEY_WOW64_32KEY)
    }

    fn unregister_com_x64(&mut self) -> Result<(), ImeError> {
        self.unregister_com_in_view(KEY_WOW64_64KEY)
    }

    fn remove_binaries(&mut self, install_dir: &Path) -> Result<(), ImeError> {
        if !install_dir.exists() {
            return Ok(());
        }

        let mut scheduled_reboot_cleanup = false;
        for file in INSTALLED_FILES {
            let target = install_dir.join(file);
            if !target.exists() {
                continue;
            }
            if fs::remove_file(&target).is_err() {
                // Locked DLL fallback (`C-06`, `A.6`): schedule cleanup on next reboot.
                schedule_delete_on_reboot(&target)?;
                scheduled_reboot_cleanup = true;
            }
        }

        if fs::remove_dir(install_dir).is_err() && scheduled_reboot_cleanup {
            let _ = schedule_delete_on_reboot(install_dir);
        }
        Ok(())
    }

    fn purge_user_data(&mut self, user_data_dir: &Path) -> Result<(), ImeError> {
        if !user_data_dir.exists() {
            return Ok(());
        }
        fs::remove_dir_all(user_data_dir).map_err(|err| {
            ImeError::StorageIoFailure(format!(
                "failed to purge user data directory {}: {err}",
                user_data_dir.display()
            ))
        })
    }
}

fn create_hklm_key(subkey: &str, sam: REG_SAM_FLAGS) -> Result<OwnedRegKey, ImeError> {
    let wide = to_wide_nul(subkey);
    let mut raw_key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR::from_raw(wide.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            sam,
            None,
            &mut raw_key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(ImeError::RegistrationFailure(format!(
            "RegCreateKeyExW(HKLM\\{subkey}) failed with Win32 error {}",
            status.0
        )));
    }
    Ok(OwnedRegKey(raw_key))
}

fn schedule_delete_on_reboot(path: &Path) -> Result<(), ImeError> {
    let text = path.to_str().ok_or_else(|| {
        ImeError::RegistrationFailure("cannot schedule non-UTF-8 path for reboot deletion".into())
    })?;
    let wide = to_wide_nul(text);
    // SAFETY: Passing `None` as new filename with `MOVEFILE_DELAY_UNTIL_REBOOT` deletes `path` on reboot.
    unsafe {
        MoveFileExW(
            PCWSTR::from_raw(wide.as_ptr()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
        .map_err(|err| {
            ImeError::RegistrationFailure(format!(
                "MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT) failed for {}: {err}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

/// Probes whether a registry key exists under `HKLM` in the specified WOW64 view (unprivileged read).
fn hklm_key_exists(subkey: &str, view_flag: REG_SAM_FLAGS) -> bool {
    let wide = to_wide_nul(subkey);
    let mut raw_key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR::from_raw(wide.as_ptr()),
            0,
            KEY_READ | view_flag,
            &mut raw_key,
        )
    };
    if status == ERROR_SUCCESS {
        let _key = OwnedRegKey(raw_key);
        true
    } else {
        false
    }
}

/// Checks if the 64-bit COM InprocServer32 key for `pinyin_tsf` is registered.
pub fn is_com_x64_registered() -> bool {
    let subkey = format!(r"SOFTWARE\Classes\CLSID\{CLSID_PINYIN_TSF_STR}\InprocServer32");
    hklm_key_exists(&subkey, KEY_WOW64_64KEY)
}

/// Checks if the 32-bit (WOW6432Node) COM InprocServer32 key for `pinyin_tsf` is registered.
pub fn is_com_x86_registered() -> bool {
    let subkey = format!(r"SOFTWARE\Classes\CLSID\{CLSID_PINYIN_TSF_STR}\InprocServer32");
    hklm_key_exists(&subkey, KEY_WOW64_32KEY)
}

/// Checks if the TSF language profile for `zh-CN` (`0x0804`) is registered.
pub fn is_tsf_profile_registered() -> bool {
    let subkey = format!(
        r"SOFTWARE\Microsoft\CTF\TIP\{CLSID_PINYIN_TSF_STR}\LanguageProfile\0x00000804\{GUID_PINYIN_PROFILE_STR}"
    );
    hklm_key_exists(&subkey, KEY_WOW64_64KEY)
}
