//! Shared domain types, closed error taxonomy (`E-01`–`E-12`), bounded local IPC framing (`C-02`),
//! and validated atomic configuration persistence (`C-05`) for PinyinInput.

mod config;
mod error;
mod ipc;
mod types;

pub use config::{load_config, save_config, AppConfig};
pub use error::ImeError;
pub use ipc::{
    decode_frame, encode_frame, pipe_name_for_sid, read_frame, validate_frame_len, write_frame,
    IpcRequest, IpcResponse, RequestPayload, ResponsePayload,
};
pub use types::{
    Arch, Candidate, CandidatePage, CandidateSource, CompositionView, FuzzyFlags, HotkeySpec,
    InputLanguage, InputModeState, KeyAction, KeyEvent, Modifiers, ScreenRect, ScriptMode,
    SessionId, BIGRAM_WINDOW_SECS, CONFIG_SCHEMA_VERSION, IPC_TIMEOUT_MS, MAX_IMPORT_FILE_BYTES,
    MAX_IMPORT_MALFORMED_LINES, MAX_IPC_FRAME_BYTES, PROTOCOL_VERSION, SHIFT_TAP_MAX_MS,
};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{self, Cursor, Read};

    use tempfile::TempDir;

    use super::*;

    struct FailingReader {
        kind: io::ErrorKind,
    }

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.kind, "simulated read error"))
        }
    }

    #[test]
    fn all_error_ids_and_display_strings_are_stable() {
        let cases: [(ImeError, &str); 12] = [
            (ImeError::InvalidInput("a".into()), "E-01"),
            (ImeError::InvalidConfig("a".into()), "E-02"),
            (ImeError::InvalidImportFormat("a".into()), "E-03"),
            (ImeError::LexiconCorrupted("a".into()), "E-04"),
            (ImeError::StorageIoFailure("a".into()), "E-05"),
            (ImeError::StorageSchemaMismatch("a".into()), "E-06"),
            (ImeError::IpcUnavailable("a".into()), "E-07"),
            (ImeError::IpcTimeout("a".into()), "E-08"),
            (ImeError::IpcProtocolViolation("a".into()), "E-09"),
            (ImeError::IpcVersionMismatch("a".into()), "E-10"),
            (ImeError::ElevationRequired("a".into()), "E-11"),
            (ImeError::RegistrationFailure("a".into()), "E-12"),
        ];

        for (err, id) in cases {
            assert_eq!(err.error_id(), id);
            assert!(err.to_string().starts_with(id));
        }
    }

    #[test]
    fn fuzzy_flags_from_raw_checked_accepts_defined_and_rejects_reserved() {
        assert_eq!(
            FuzzyFlags::from_raw_checked(0).unwrap(),
            FuzzyFlags::empty()
        );
        assert_eq!(
            FuzzyFlags::from_raw_checked(FuzzyFlags::DEFINED_MASK).unwrap(),
            FuzzyFlags::all()
        );
        for bit in 12u16..16u16 {
            let err = FuzzyFlags::from_raw_checked(1u16 << bit).unwrap_err();
            assert_eq!(err.error_id(), "E-02");
        }
    }

    #[test]
    fn pipe_name_for_sid_validates_strict_windows_sids() {
        let valid = "S-1-5-21-3623811015-3361044348-30300820-1013";
        assert_eq!(
            pipe_name_for_sid(valid).unwrap(),
            format!(r"\\.\pipe\PinyinIme.{valid}.v1")
        );
        assert_eq!(
            pipe_name_for_sid("S-1-5-18").unwrap(),
            r"\\.\pipe\PinyinIme.S-1-5-18.v1"
        );

        let invalid_sids = [
            "",
            "S-1-5",
            "S-2-5-18",
            "S-1-5-+18",
            "S-1-5-21-1-",
            r"S-1-5-21-1\..\other",
            "S-1-5-21-1)(A;;GA;;;WD",
            "S-1-5-21-4294967296", // > u32::MAX
            "S-1-281474976710656-1", // > 48-bit authority
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16", // 16 subauthorities (> 15)
        ];
        for bad in invalid_sids {
            let err = pipe_name_for_sid(bad).unwrap_err();
            assert_eq!(err.error_id(), "E-01", "expected E-01 for {bad:?}");
        }
    }

    #[test]
    fn frame_length_bounds_and_roundtrip() {
        assert_eq!(validate_frame_len(1).unwrap(), 1);
        assert_eq!(
            validate_frame_len(MAX_IPC_FRAME_BYTES as u32).unwrap(),
            MAX_IPC_FRAME_BYTES
        );
        assert_eq!(validate_frame_len(0).unwrap_err().error_id(), "E-09");
        assert_eq!(
            validate_frame_len((MAX_IPC_FRAME_BYTES as u32) + 1)
                .unwrap_err()
                .error_id(),
            "E-09"
        );

        let req = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 7,
            payload: RequestPayload::ProcessKey {
                session_id: SessionId(99),
                key: KeyEvent {
                    vk: 0x41,
                    scan_code: 30,
                    is_key_down: true,
                    is_repeat: false,
                    modifiers: Modifiers::default(),
                    timestamp_ms: 12345,
                },
                caret_rect: Some(ScreenRect {
                    left: 1,
                    top: 2,
                    right: 3,
                    bottom: 4,
                    dpi: 96,
                }),
            },
        };

        let encoded = encode_frame(&req).unwrap();
        let decoded: IpcRequest = decode_frame(&encoded).unwrap();
        assert_eq!(decoded, req);

        // Trailing garbage byte inside declared length must fail with E-09.
        let mut with_trailing = Vec::new();
        let payload_len = (encoded.len() - 4 + 1) as u32;
        with_trailing.extend_from_slice(&payload_len.to_le_bytes());
        with_trailing.extend_from_slice(&encoded[4..]);
        with_trailing.push(0x00);
        assert_eq!(
            decode_frame::<IpcRequest>(&with_trailing)
                .unwrap_err()
                .error_id(),
            "E-09"
        );

        // Short buffer (< 4 bytes) must fail with E-09.
        assert_eq!(
            decode_frame::<IpcRequest>(&[1, 2, 3])
                .unwrap_err()
                .error_id(),
            "E-09"
        );
    }

    #[test]
    fn read_frame_enforces_pre_allocation_bound_and_error_mapping() {
        // Huge header with zero payload bytes must fail immediately with E-09 (no OOM).
        let mut huge = Cursor::new(u32::MAX.to_le_bytes().to_vec());
        assert_eq!(
            read_frame::<_, IpcRequest>(&mut huge)
                .unwrap_err()
                .error_id(),
            "E-09"
        );

        // Valid header followed by truncated payload -> E-09.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&16u32.to_le_bytes());
        truncated.extend_from_slice(&[1, 2, 3]);
        let mut cursor = Cursor::new(truncated);
        assert_eq!(
            read_frame::<_, IpcRequest>(&mut cursor)
                .unwrap_err()
                .error_id(),
            "E-09"
        );

        // Timeout maps to E-08.
        let mut timeout_reader = FailingReader {
            kind: io::ErrorKind::TimedOut,
        };
        assert_eq!(
            read_frame::<_, IpcRequest>(&mut timeout_reader)
                .unwrap_err()
                .error_id(),
            "E-08"
        );

        // Broken pipe maps to E-07.
        let mut broken_reader = FailingReader {
            kind: io::ErrorKind::BrokenPipe,
        };
        assert_eq!(
            read_frame::<_, IpcRequest>(&mut broken_reader)
                .unwrap_err()
                .error_id(),
            "E-07"
        );
    }

    #[test]
    fn write_and_read_frame_stream_roundtrip() {
        let resp = IpcResponse {
            protocol_version: PROTOCOL_VERSION,
            request_id: 55,
            result: Ok(ResponsePayload::Pong {
                active_sessions: 2,
                open_handles: 48,
                uptime_secs: 120,
            }),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &resp).unwrap();
        let mut cursor = Cursor::new(buf);
        let decoded: IpcResponse = read_frame(&mut cursor).unwrap();
        assert_eq!(decoded, resp);
    }

    #[test]
    fn config_validation_unknown_fuzzy_bits_and_atomic_save() {
        let temp = TempDir::new().unwrap();
        let cfg_path = temp.path().join("nested").join("config.toml");

        // Missing file -> defaults.
        assert_eq!(load_config(&cfg_path).unwrap(), AppConfig::default());

        // Valid save + load round-trip.
        let custom = AppConfig {
            page_size: 9,
            max_composition_len: 32,
            fuzzy: FuzzyFlags::Z_ZH | FuzzyFlags::UAN_UANG,
            ..AppConfig::default()
        };
        save_config(&cfg_path, &custom).unwrap();
        assert_eq!(load_config(&cfg_path).unwrap(), custom);

        // Direct toml::to_string must succeed (no ValueAfterTable).
        let raw = toml::to_string(&custom).unwrap();
        assert!(raw.contains("schema_version = 1"));

        // Invalid UTF-8 config file -> E-02.
        let bad_utf8 = temp.path().join("bad_utf8.toml");
        fs::write(&bad_utf8, [0xFF, 0xFE, 0x00]).unwrap();
        assert_eq!(load_config(&bad_utf8).unwrap_err().error_id(), "E-02");

        // Unknown fuzzy bits in TOML -> E-02.
        let bad_fuzzy = temp.path().join("bad_fuzzy.toml");
        let patched = raw
            .lines()
            .map(|line| {
                if line.starts_with("fuzzy = ") {
                    "fuzzy = \"0x1000\""
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(patched.contains("fuzzy = \"0x1000\""));
        fs::write(&bad_fuzzy, patched).unwrap();
        assert_eq!(load_config(&bad_fuzzy).unwrap_err().error_id(), "E-02");

        // Zero hotkey vk -> E-02.
        let bad_hotkey = AppConfig {
            script_toggle_hotkey: HotkeySpec {
                vk: 0,
                modifiers: Modifiers::default(),
            },
            ..AppConfig::default()
        };
        assert_eq!(bad_hotkey.validate().unwrap_err().error_id(), "E-02");
    }

    #[test]
    fn config_omitting_optional_fields_uses_defaults_while_requiring_schema_version() {
        let temp = TempDir::new().unwrap();

        // Omitting optional page_size and max_composition_len must load with defaults 5 and 64.
        let partial_path = temp.path().join("partial.toml");
        let partial_toml = r#"
schema_version = 1
default_language = "Chinese"
default_script = "Simplified"
shift_toggle_enabled = true
fuzzy = ""
user_learning_enabled = true

[script_toggle_hotkey]
vk = 70

[script_toggle_hotkey.modifiers]
shift = true
ctrl = true
alt = false
win = false
"#;
        fs::write(&partial_path, partial_toml).unwrap();
        let loaded = load_config(&partial_path).unwrap();
        assert_eq!(loaded.page_size, 5);
        assert_eq!(loaded.max_composition_len, 64);
        assert_eq!(loaded, AppConfig::default());

        // Omitting required schema_version must still fail with E-02 InvalidConfig.
        let missing_schema_path = temp.path().join("missing_schema.toml");
        let missing_schema_toml = partial_toml.replace("schema_version = 1\n", "");
        fs::write(&missing_schema_path, missing_schema_toml).unwrap();
        let err = load_config(&missing_schema_path).unwrap_err();
        assert!(matches!(err, ImeError::InvalidConfig(_)));
        assert_eq!(err.error_id(), "E-02");
    }
}
