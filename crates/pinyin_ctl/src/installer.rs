//! Core install/uninstall orchestration with strict elevation guard (`E-11`),
//! reverse-order rollback on failure (`E-12`), and idempotency (`INV-11`).

use std::path::{Path, PathBuf};

use pinyin_protocol::ImeError;

/// Options for `pinyin_ctl install` (`C-06`).
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub install_dir: PathBuf,
    pub source_dir: PathBuf,
}

/// Options for `pinyin_ctl uninstall` (`C-06`).
#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub install_dir: PathBuf,
    pub user_data_dir: PathBuf,
    pub purge_user_data: bool,
}

/// Checks whether the current process has an elevated Administrator token (`E-11`, `INV-09`).
pub trait PrivilegeChecker {
    fn is_elevated(&self) -> bool;
}

/// System registration boundary for files, COM CLSIDs, TSF profiles, and logon autostart (`C-06`).
pub trait SystemRegistrar {
    fn copy_binaries(&mut self, source_dir: &Path, install_dir: &Path) -> Result<(), ImeError>;
    fn register_com_x64(&mut self, dll_path: &Path) -> Result<(), ImeError>;
    fn register_com_x86(&mut self, dll_path: &Path) -> Result<(), ImeError>;
    fn register_tsf_profile(&mut self) -> Result<(), ImeError>;
    fn register_autostart(&mut self, server_exe: &Path) -> Result<(), ImeError>;

    fn stop_server(&mut self) -> Result<(), ImeError>;
    fn unregister_autostart(&mut self) -> Result<(), ImeError>;
    fn unregister_tsf_profile(&mut self) -> Result<(), ImeError>;
    fn unregister_com_x86(&mut self) -> Result<(), ImeError>;
    fn unregister_com_x64(&mut self) -> Result<(), ImeError>;
    fn remove_binaries(&mut self, install_dir: &Path) -> Result<(), ImeError>;
    fn purge_user_data(&mut self, user_data_dir: &Path) -> Result<(), ImeError>;
}

/// Executes the elevated installation sequence (`C-06`, `E-11`, `E-12`, `INV-11`).
///
/// If any step fails, all previously completed steps are rolled back in strict reverse order
/// before returning the originating error.
pub fn run_install(
    opts: &InstallOptions,
    privileges: &dyn PrivilegeChecker,
    registrar: &mut dyn SystemRegistrar,
) -> Result<(), ImeError> {
    if !privileges.is_elevated() {
        return Err(ImeError::ElevationRequired(
            "Administrator privileges (UAC elevation) are required to run `pinyin_ctl install`. Re-run from an elevated terminal.".into(),
        ));
    }

    let x64_dll = opts.install_dir.join("pinyin_tsf_x64.dll");
    let x86_dll = opts.install_dir.join("pinyin_tsf_x86.dll");
    let server_exe = opts.install_dir.join("pinyin_server.exe");

    let mut completed_steps: u8 = 0;

    let step_result = (|| -> Result<(), ImeError> {
        registrar.copy_binaries(&opts.source_dir, &opts.install_dir)?;
        completed_steps = 1;

        registrar.register_com_x64(&x64_dll)?;
        completed_steps = 2;

        registrar.register_com_x86(&x86_dll)?;
        completed_steps = 3;

        registrar.register_tsf_profile()?;
        completed_steps = 4;

        registrar.register_autostart(&server_exe)?;
        completed_steps = 5;

        Ok(())
    })();

    if let Err(err) = step_result {
        // Strict reverse-order rollback of all completed steps (`E-12`).
        if completed_steps >= 5 {
            let _ = registrar.unregister_autostart();
        }
        if completed_steps >= 4 {
            let _ = registrar.unregister_tsf_profile();
        }
        if completed_steps >= 3 {
            let _ = registrar.unregister_com_x86();
        }
        if completed_steps >= 2 {
            let _ = registrar.unregister_com_x64();
        }
        if completed_steps >= 1 {
            let _ = registrar.remove_binaries(&opts.install_dir);
        }
        return Err(err);
    }

    Ok(())
}

/// Executes the elevated uninstallation sequence (`C-06`, `E-11`, `INV-11`).
///
/// Preserves `%LOCALAPPDATA%\PinyinIme\` unless `opts.purge_user_data` is explicitly `true`.
pub fn run_uninstall(
    opts: &UninstallOptions,
    privileges: &dyn PrivilegeChecker,
    registrar: &mut dyn SystemRegistrar,
) -> Result<(), ImeError> {
    if !privileges.is_elevated() {
        return Err(ImeError::ElevationRequired(
            "Administrator privileges (UAC elevation) are required to run `pinyin_ctl uninstall`. Re-run from an elevated terminal.".into(),
        ));
    }

    registrar.stop_server()?;
    registrar.unregister_autostart()?;
    registrar.unregister_tsf_profile()?;
    registrar.unregister_com_x86()?;
    registrar.unregister_com_x64()?;
    registrar.remove_binaries(&opts.install_dir)?;

    if opts.purge_user_data {
        registrar.purge_user_data(&opts.user_data_dir)?;
    }

    Ok(())
}
