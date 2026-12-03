//! Acceptance tests for `C-06` (Installer, TSF Registration & Management CLI library boundary),
//! `E-11` (`ElevationRequired`), `E-12` (`RegistrationFailure` rollback),
//! `INV-09` (Zero Admin Background Execution), and `INV-11` (Idempotent Registration & Unregistration).

use std::path::{Path, PathBuf};

use pinyin_ctl::{
    run_install, run_uninstall, InstallOptions, PrivilegeChecker, StatusReport, SystemRegistrar,
    UninstallOptions,
};
use pinyin_protocol::ImeError;

struct MockPrivileges {
    elevated: bool,
}

impl PrivilegeChecker for MockPrivileges {
    fn is_elevated(&self) -> bool {
        self.elevated
    }
}

#[derive(Default)]
struct MockRegistrar {
    calls: Vec<String>,
    binaries_installed: bool,
    x64_registered: bool,
    x86_registered: bool,
    tsf_registered: bool,
    autostart_registered: bool,
    user_data_purged: bool,
    last_x64_dll: Option<PathBuf>,
    last_x86_dll: Option<PathBuf>,
    last_autostart_exe: Option<PathBuf>,
    fail_on_step: Option<&'static str>,
}

impl SystemRegistrar for MockRegistrar {
    fn copy_binaries(&mut self, _source_dir: &Path, _install_dir: &Path) -> Result<(), ImeError> {
        self.calls.push("copy_binaries".into());
        if self.fail_on_step == Some("copy_binaries") {
            return Err(ImeError::RegistrationFailure("copy failed".into()));
        }
        self.binaries_installed = true;
        Ok(())
    }

    fn register_com_x64(&mut self, dll_path: &Path) -> Result<(), ImeError> {
        self.calls.push("register_com_x64".into());
        if self.fail_on_step == Some("register_com_x64") {
            return Err(ImeError::RegistrationFailure("x64 COM HR 0x80070005".into()));
        }
        self.x64_registered = true;
        self.last_x64_dll = Some(dll_path.to_path_buf());
        Ok(())
    }

    fn register_com_x86(&mut self, dll_path: &Path) -> Result<(), ImeError> {
        self.calls.push("register_com_x86".into());
        if self.fail_on_step == Some("register_com_x86") {
            return Err(ImeError::RegistrationFailure("x86 COM HR 0x80070005".into()));
        }
        self.x86_registered = true;
        self.last_x86_dll = Some(dll_path.to_path_buf());
        Ok(())
    }

    fn register_tsf_profile(&mut self) -> Result<(), ImeError> {
        self.calls.push("register_tsf_profile".into());
        if self.fail_on_step == Some("register_tsf_profile") {
            return Err(ImeError::RegistrationFailure("TSF HR 0x80004005".into()));
        }
        self.tsf_registered = true;
        Ok(())
    }

    fn register_autostart(&mut self, server_exe: &Path) -> Result<(), ImeError> {
        self.calls.push("register_autostart".into());
        if self.fail_on_step == Some("register_autostart") {
            return Err(ImeError::RegistrationFailure("autostart failed".into()));
        }
        self.autostart_registered = true;
        self.last_autostart_exe = Some(server_exe.to_path_buf());
        Ok(())
    }

    fn stop_server(&mut self) -> Result<(), ImeError> {
        self.calls.push("stop_server".into());
        Ok(())
    }

    fn unregister_autostart(&mut self) -> Result<(), ImeError> {
        self.calls.push("unregister_autostart".into());
        self.autostart_registered = false;
        Ok(())
    }

    fn unregister_tsf_profile(&mut self) -> Result<(), ImeError> {
        self.calls.push("unregister_tsf_profile".into());
        self.tsf_registered = false;
        Ok(())
    }

    fn unregister_com_x86(&mut self) -> Result<(), ImeError> {
        self.calls.push("unregister_com_x86".into());
        self.x86_registered = false;
        Ok(())
    }

    fn unregister_com_x64(&mut self) -> Result<(), ImeError> {
        self.calls.push("unregister_com_x64".into());
        self.x64_registered = false;
        Ok(())
    }

    fn remove_binaries(&mut self, _install_dir: &Path) -> Result<(), ImeError> {
        self.calls.push("remove_binaries".into());
        self.binaries_installed = false;
        Ok(())
    }

    fn purge_user_data(&mut self, _user_data_dir: &Path) -> Result<(), ImeError> {
        self.calls.push("purge_user_data".into());
        self.user_data_purged = true;
        Ok(())
    }
}

fn sample_install_opts() -> InstallOptions {
    InstallOptions {
        install_dir: PathBuf::from(r"C:\Program Files\PinyinIme"),
        source_dir: PathBuf::from(r"C:\Staging\PinyinIme"),
    }
}

fn sample_uninstall_opts(purge_user_data: bool) -> UninstallOptions {
    UninstallOptions {
        install_dir: PathBuf::from(r"C:\Program Files\PinyinIme"),
        user_data_dir: PathBuf::from(r"C:\Users\Test\AppData\Local\PinyinIme"),
        purge_user_data,
    }
}

/// `C-06`, `E-11`, `INV-09`: `run_install` and `run_uninstall` reject unprivileged callers
/// with `E-11 ElevationRequired` and make zero partial mutations to `SystemRegistrar`.
#[test]
fn c06_e11_unprivileged_install_and_uninstall_rejected_with_zero_changes_inv09() {
    let unprivileged = MockPrivileges { elevated: false };
    let mut reg = MockRegistrar::default();

    let err_inst = run_install(&sample_install_opts(), &unprivileged, &mut reg)
        .expect_err("unprivileged install must fail");
    assert!(matches!(err_inst, ImeError::ElevationRequired(_)));
    assert_eq!(err_inst.error_id(), "E-11");
    assert!(
        reg.calls.is_empty(),
        "unprivileged install must make zero registrar calls"
    );

    let err_uninst = run_uninstall(&sample_uninstall_opts(false), &unprivileged, &mut reg)
        .expect_err("unprivileged uninstall must fail");
    assert!(matches!(err_uninst, ImeError::ElevationRequired(_)));
    assert_eq!(err_uninst.error_id(), "E-11");
    assert!(
        reg.calls.is_empty(),
        "unprivileged uninstall must make zero registrar calls"
    );
}

/// `C-06`, `E-12`: When TSF profile or COM registration fails partway through `run_install`,
/// `run_install` returns `E-12 RegistrationFailure` and rolls back all prior registrations.
#[test]
fn c06_e12_partial_install_failure_rolls_back_all_prior_steps() {
    let elevated = MockPrivileges { elevated: true };

    // Fail at register_tsf_profile -> x86, x64 COM registrations and binaries must roll back.
    let mut reg = MockRegistrar {
        fail_on_step: Some("register_tsf_profile"),
        ..MockRegistrar::default()
    };
    let err = run_install(&sample_install_opts(), &elevated, &mut reg)
        .expect_err("TSF profile failure must fail install");
    assert!(matches!(err, ImeError::RegistrationFailure(_)));
    assert_eq!(err.error_id(), "E-12");
    assert!(!reg.x64_registered, "x64 COM must be rolled back");
    assert!(!reg.x86_registered, "x86 COM must be rolled back");
    assert!(!reg.tsf_registered, "TSF profile must not remain registered");
    assert!(!reg.autostart_registered, "autostart must not be registered");
    assert!(!reg.binaries_installed, "binaries must be rolled back");

    // Fail at register_com_x86 -> x64 COM registration must roll back.
    let mut reg2 = MockRegistrar {
        fail_on_step: Some("register_com_x86"),
        ..MockRegistrar::default()
    };
    let err2 = run_install(&sample_install_opts(), &elevated, &mut reg2)
        .expect_err("x86 COM failure must fail install");
    assert!(matches!(err2, ImeError::RegistrationFailure(_)));
    assert_eq!(err2.error_id(), "E-12");
    assert!(!reg2.x64_registered, "x64 COM must be rolled back");
    assert!(!reg2.binaries_installed, "binaries must be rolled back");
}

/// `C-06`, `INV-11`: Running `run_install` twice is idempotent and registers the exact expected
/// binary paths; running `run_uninstall` twice is idempotent and preserves user data unless
/// `purge_user_data` is true.
#[test]
fn c06_inv11_idempotent_install_and_uninstall_and_purge_flag() {
    let elevated = MockPrivileges { elevated: true };
    let opts = sample_install_opts();
    let mut reg = MockRegistrar::default();

    // First install.
    run_install(&opts, &elevated, &mut reg).expect("first install");
    assert!(reg.binaries_installed);
    assert!(reg.x64_registered);
    assert!(reg.x86_registered);
    assert!(reg.tsf_registered);
    assert!(reg.autostart_registered);
    assert_eq!(
        reg.last_x64_dll.as_deref(),
        Some(opts.install_dir.join("pinyin_tsf_x64.dll").as_path())
    );
    assert_eq!(
        reg.last_x86_dll.as_deref(),
        Some(opts.install_dir.join("pinyin_tsf_x86.dll").as_path())
    );
    assert_eq!(
        reg.last_autostart_exe.as_deref(),
        Some(opts.install_dir.join("pinyin_server.exe").as_path())
    );

    // Second consecutive install (INV-11 idempotency).
    run_install(&opts, &elevated, &mut reg).expect("second consecutive install");
    assert!(reg.binaries_installed);
    assert!(reg.x64_registered);
    assert!(reg.x86_registered);
    assert!(reg.tsf_registered);
    assert!(reg.autostart_registered);

    // Uninstall without purge_user_data -> preserves user data.
    run_uninstall(&sample_uninstall_opts(false), &elevated, &mut reg)
        .expect("first uninstall without purge");
    assert!(!reg.binaries_installed);
    assert!(!reg.x64_registered);
    assert!(!reg.x86_registered);
    assert!(!reg.tsf_registered);
    assert!(!reg.autostart_registered);
    assert!(!reg.user_data_purged);

    // Second consecutive uninstall when already uninstalled -> succeeds cleanly (INV-11).
    run_uninstall(&sample_uninstall_opts(false), &elevated, &mut reg)
        .expect("second uninstall when already uninstalled");
    assert!(!reg.user_data_purged);

    // Uninstall with purge_user_data = true -> invokes purge_user_data.
    run_uninstall(&sample_uninstall_opts(true), &elevated, &mut reg)
        .expect("uninstall with purge");
    assert!(reg.user_data_purged);
}

/// `C-06`: `StatusReport` serializes and deserializes cleanly as JSON with all 9 contract fields.
#[test]
fn c06_status_report_json_roundtrip() {
    let report = StatusReport {
        x64_registered: true,
        x86_registered: true,
        tsf_profile_registered: true,
        server_running: true,
        server_pid: Some(4242),
        open_handles: Some(64),
        private_memory_bytes: Some(12_345_678),
        lexicon_sha256_valid: true,
        sqlite_schema_version: Some(1),
    };
    let json = serde_json::to_string(&report).expect("serialize StatusReport");
    let decoded: StatusReport = serde_json::from_str(&json).expect("deserialize StatusReport");
    assert_eq!(decoded, report);
}
