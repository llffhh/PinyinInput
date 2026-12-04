//! Installer, TSF registration, management CLI, and native settings UI (`C-06`).

pub mod installer;
pub mod ipc_client;
pub mod settings_ui;
pub mod status;
pub mod win_registrar;

pub use installer::{
    run_install, run_uninstall, InstallOptions, PrivilegeChecker, SystemRegistrar, UninstallOptions,
};
pub use status::{collect_status, format_human_status, StatusReport};
pub use win_registrar::{
    format_quoted_path, WinPrivilegeChecker, WinSystemRegistrar, CLSID_PINYIN_TSF,
    CLSID_PINYIN_TSF_STR, GUID_PINYIN_PROFILE, GUID_PINYIN_PROFILE_STR,
};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use pinyin_engine::{build_base_lexicon, LexiconBuildConfig};
    use pinyin_protocol::ImeError;
    use pinyin_store::UserLexiconStore;
    use tempfile::TempDir;

    use crate::ipc_client::{current_user_sid, query_private_memory_bytes};
    use crate::win_registrar::INSTALLED_FILES;
    use crate::{
        collect_status, format_human_status, format_quoted_path, run_install, run_uninstall,
        InstallOptions, PrivilegeChecker, StatusReport, SystemRegistrar, UninstallOptions,
        WinPrivilegeChecker, WinSystemRegistrar, CLSID_PINYIN_TSF, CLSID_PINYIN_TSF_STR,
        GUID_PINYIN_PROFILE, GUID_PINYIN_PROFILE_STR,
    };

    struct StubPrivileges(bool);
    impl PrivilegeChecker for StubPrivileges {
        fn is_elevated(&self) -> bool {
            self.0
        }
    }

    #[derive(Default)]
    struct RecordingRegistrar {
        log: Vec<&'static str>,
        fail_on: Option<&'static str>,
    }

    impl RecordingRegistrar {
        fn step(&mut self, name: &'static str) -> Result<(), ImeError> {
            self.log.push(name);
            if self.fail_on == Some(name) {
                Err(ImeError::RegistrationFailure(format!("injected {name}")))
            } else {
                Ok(())
            }
        }
    }

    impl SystemRegistrar for RecordingRegistrar {
        fn copy_binaries(&mut self, _: &Path, _: &Path) -> Result<(), ImeError> {
            self.step("copy_binaries")
        }
        fn register_com_x64(&mut self, _: &Path) -> Result<(), ImeError> {
            self.step("register_com_x64")
        }
        fn register_com_x86(&mut self, _: &Path) -> Result<(), ImeError> {
            self.step("register_com_x86")
        }
        fn register_tsf_profile(&mut self) -> Result<(), ImeError> {
            self.step("register_tsf_profile")
        }
        fn register_autostart(&mut self, _: &Path) -> Result<(), ImeError> {
            self.step("register_autostart")
        }
        fn stop_server(&mut self) -> Result<(), ImeError> {
            self.step("stop_server")
        }
        fn unregister_autostart(&mut self) -> Result<(), ImeError> {
            self.step("unregister_autostart")
        }
        fn unregister_tsf_profile(&mut self) -> Result<(), ImeError> {
            self.step("unregister_tsf_profile")
        }
        fn unregister_com_x86(&mut self) -> Result<(), ImeError> {
            self.step("unregister_com_x86")
        }
        fn unregister_com_x64(&mut self) -> Result<(), ImeError> {
            self.step("unregister_com_x64")
        }
        fn remove_binaries(&mut self, _: &Path) -> Result<(), ImeError> {
            self.step("remove_binaries")
        }
        fn purge_user_data(&mut self, _: &Path) -> Result<(), ImeError> {
            self.step("purge_user_data")
        }
    }

    fn install_opts() -> InstallOptions {
        InstallOptions {
            install_dir: PathBuf::from(r"C:\Program Files\PinyinIme"),
            source_dir: PathBuf::from(r"C:\Stage"),
        }
    }

    fn uninstall_opts(purge: bool) -> UninstallOptions {
        UninstallOptions {
            install_dir: PathBuf::from(r"C:\Program Files\PinyinIme"),
            user_data_dir: PathBuf::from(r"C:\Users\Me\AppData\Local\PinyinIme"),
            purge_user_data: purge,
        }
    }

    #[test]
    fn install_and_uninstall_require_elevation_with_zero_side_effects() {
        let mut reg = RecordingRegistrar::default();
        let err1 = run_install(&install_opts(), &StubPrivileges(false), &mut reg).unwrap_err();
        assert_eq!(err1.error_id(), "E-11");
        assert!(reg.log.is_empty());

        let err2 =
            run_uninstall(&uninstall_opts(true), &StubPrivileges(false), &mut reg).unwrap_err();
        assert_eq!(err2.error_id(), "E-11");
        assert!(reg.log.is_empty());
    }

    #[test]
    fn install_rolls_back_in_strict_reverse_order_on_every_step_failure() {
        let cases: [(&'static str, &[&'static str]); 5] = [
            ("copy_binaries", &["copy_binaries"]),
            (
                "register_com_x64",
                &["copy_binaries", "register_com_x64", "remove_binaries"],
            ),
            (
                "register_com_x86",
                &[
                    "copy_binaries",
                    "register_com_x64",
                    "register_com_x86",
                    "unregister_com_x64",
                    "remove_binaries",
                ],
            ),
            (
                "register_tsf_profile",
                &[
                    "copy_binaries",
                    "register_com_x64",
                    "register_com_x86",
                    "register_tsf_profile",
                    "unregister_com_x86",
                    "unregister_com_x64",
                    "remove_binaries",
                ],
            ),
            (
                "register_autostart",
                &[
                    "copy_binaries",
                    "register_com_x64",
                    "register_com_x86",
                    "register_tsf_profile",
                    "register_autostart",
                    "unregister_tsf_profile",
                    "unregister_com_x86",
                    "unregister_com_x64",
                    "remove_binaries",
                ],
            ),
        ];

        for (fail_step, expected_log) in cases {
            let mut reg = RecordingRegistrar {
                log: Vec::new(),
                fail_on: Some(fail_step),
            };
            let err = run_install(&install_opts(), &StubPrivileges(true), &mut reg).unwrap_err();
            assert_eq!(err.error_id(), "E-12");
            assert_eq!(
                reg.log.as_slice(),
                expected_log,
                "rollback order mismatch when failing on {fail_step}"
            );
        }
    }

    #[test]
    fn install_and_uninstall_execute_exact_order_and_respect_purge_flag() {
        let mut reg = RecordingRegistrar::default();
        run_install(&install_opts(), &StubPrivileges(true), &mut reg).expect("install");
        assert_eq!(
            reg.log,
            vec![
                "copy_binaries",
                "register_com_x64",
                "register_com_x86",
                "register_tsf_profile",
                "register_autostart",
            ]
        );

        reg.log.clear();
        run_uninstall(&uninstall_opts(false), &StubPrivileges(true), &mut reg)
            .expect("uninstall no purge");
        assert_eq!(
            reg.log,
            vec![
                "stop_server",
                "unregister_autostart",
                "unregister_tsf_profile",
                "unregister_com_x86",
                "unregister_com_x64",
                "remove_binaries",
            ]
        );

        reg.log.clear();
        run_uninstall(&uninstall_opts(true), &StubPrivileges(true), &mut reg)
            .expect("uninstall with purge");
        assert_eq!(
            reg.log,
            vec![
                "stop_server",
                "unregister_autostart",
                "unregister_tsf_profile",
                "unregister_com_x86",
                "unregister_com_x64",
                "remove_binaries",
                "purge_user_data",
            ]
        );
    }

    #[test]
    fn guids_and_quoted_paths_match_contract_and_tb4() {
        assert_eq!(
            CLSID_PINYIN_TSF.to_u128(),
            0x7A4B_2C91_5E3D_4F8A_9B12_6D8E_4A3C_1F05
        );
        assert_eq!(
            CLSID_PINYIN_TSF_STR,
            "{7A4B2C91-5E3D-4F8A-9B12-6D8E4A3C1F05}"
        );
        assert_eq!(
            GUID_PINYIN_PROFILE.to_u128(),
            0x9C3E_6A12_8B4F_4D21_A7E5_3F9B_2C1D_8E40
        );
        assert_eq!(
            GUID_PINYIN_PROFILE_STR,
            "{9C3E6A12-8B4F-4D21-A7E5-3F9B2C1D8E40}"
        );

        let quoted =
            format_quoted_path(Path::new(r"C:\Program Files\PinyinIme\pinyin_server.exe"))
                .expect("quote path with spaces");
        assert_eq!(quoted, r#""C:\Program Files\PinyinIme\pinyin_server.exe""#);

        assert_eq!(
            format_quoted_path(Path::new("")).unwrap_err().error_id(),
            "E-12"
        );
        assert_eq!(
            format_quoted_path(Path::new(r#"C:\bad"path\app.exe"#))
                .unwrap_err()
                .error_id(),
            "E-12"
        );
    }

    #[test]
    fn win_registrar_copy_remove_purge_and_status_probe_work() {
        let temp = TempDir::new().expect("temp dir");
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        let user_dir = temp.path().join("user");
        let opencc = temp.path().join("opencc");
        fs::create_dir_all(&src).expect("src");
        fs::create_dir_all(&opencc).expect("opencc");

        let tsv = temp.path().join("p.tsv");
        fs::write(&tsv, "中国\tzhong guo\t10000\n").expect("tsv");
        fs::write(opencc.join("STPhrases.txt"), "中国\t中國\n").expect("phrases");
        fs::write(opencc.join("STCharacters.txt"), "国\t國\n").expect("chars");

        build_base_lexicon(&LexiconBuildConfig {
            pinyin_tsv: tsv,
            opencc_dir: opencc,
            out_path: src.join("base_lexicon.bin"),
        })
        .expect("build base lexicon");

        for f in INSTALLED_FILES {
            if *f != "base_lexicon.bin" {
                fs::write(src.join(f), b"stub-binary").expect("write stub");
            }
        }

        let mut reg = WinSystemRegistrar;
        reg.copy_binaries(&src, &dst).expect("copy_binaries");
        for f in INSTALLED_FILES {
            assert!(dst.join(f).is_file(), "missing copied {f}");
        }
        // Idempotent second copy succeeds.
        reg.copy_binaries(&src, &dst).expect("second copy_binaries");

        // Status detects valid base_lexicon.bin and absent user DB -> None.
        let report_no_db = collect_status(&dst, &user_dir);
        assert!(report_no_db.lexicon_sha256_valid);
        assert_eq!(report_no_db.sqlite_schema_version, None);

        // Initialize user DB -> status reports schema version 1.
        fs::create_dir_all(&user_dir).expect("user dir");
        let _store = UserLexiconStore::open(&user_dir.join("user_lexicon.db")).expect("open db");
        let report_with_db = collect_status(&dst, &user_dir);
        assert_eq!(report_with_db.sqlite_schema_version, Some(1));

        let human = format_human_status(&report_with_db);
        assert!(human.contains("Base lexicon SHA-256:    valid"));
        assert!(human.contains("User DB schema version:  1"));

        // Corrupt base_lexicon.bin -> copy_binaries fails with E-04.
        fs::write(src.join("base_lexicon.bin"), b"CORRUPTED").expect("corrupt lexicon");
        assert_eq!(
            reg.copy_binaries(&src, &dst).unwrap_err().error_id(),
            "E-04"
        );

        // Remove binaries & purge user data are idempotent.
        reg.remove_binaries(&dst).expect("remove_binaries");
        reg.remove_binaries(&dst).expect("second remove_binaries");
        drop(_store);
        reg.purge_user_data(&user_dir).expect("purge_user_data");
        reg.purge_user_data(&user_dir)
            .expect("second purge_user_data");
    }

    #[test]
    fn status_report_json_and_win32_probes_succeed() {
        let _elevated = WinPrivilegeChecker.is_elevated();
        let sid = current_user_sid().expect("current_user_sid");
        assert!(sid.starts_with("S-1-"));
        let mem = query_private_memory_bytes(std::process::id());
        assert!(mem.is_some_and(|b| b > 0));

        let r = StatusReport {
            x64_registered: false,
            x86_registered: false,
            tsf_profile_registered: false,
            server_running: false,
            server_pid: None,
            open_handles: None,
            private_memory_bytes: mem,
            lexicon_sha256_valid: true,
            sqlite_schema_version: Some(1),
        };
        let s = serde_json::to_string(&r).expect("serialize");
        let d: StatusReport = serde_json::from_str(&s).expect("deserialize");
        assert_eq!(d, r);
    }
}
