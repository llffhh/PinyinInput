//! Acceptance tests for `C-05` (Settings & Configuration Interface) and `E-02` (`InvalidConfig`).

use std::fs;

use pinyin_protocol::{
    load_config, save_config, AppConfig, FuzzyFlags, HotkeySpec, ImeError, InputLanguage,
    Modifiers, ScriptMode, CONFIG_SCHEMA_VERSION,
};
use tempfile::TempDir;

use crate::fixtures::VK_F;

/// `C-05`: `AppConfig::default()` matches every default value in `design.md` Section A.2,
/// and `load_config` returns `Ok(AppConfig::default())` when the file does not exist.
#[test]
fn c05_default_config_and_missing_file_returns_defaults() {
    let def = AppConfig::default();
    assert_eq!(def.schema_version, CONFIG_SCHEMA_VERSION);
    assert_eq!(def.default_language, InputLanguage::Chinese);
    assert_eq!(def.default_script, ScriptMode::Simplified);
    assert!(def.shift_toggle_enabled);
    assert_eq!(
        def.script_toggle_hotkey,
        HotkeySpec {
            vk: VK_F,
            modifiers: Modifiers {
                shift: true,
                ctrl: true,
                alt: false,
                win: false,
            },
        }
    );
    assert_eq!(def.page_size, 5);
    assert_eq!(def.fuzzy, FuzzyFlags::empty());
    assert!(def.user_learning_enabled);
    assert_eq!(def.max_composition_len, 64);
    def.validate().expect("default config must be valid");

    let temp = TempDir::new().expect("temp dir");
    let missing = temp.path().join("nonexistent_config.toml");
    let loaded = load_config(&missing).expect("missing config.toml must return defaults");
    assert_eq!(loaded, def);
}

/// `C-05`, `E-02`: `FuzzyFlags::from_raw_checked` accepts `0x0000..=0x0FFF` and rejects
/// unknown reserved bits (`> 0x0FFF`) with `E-02 InvalidConfig`.
#[test]
fn c05_e02_fuzzy_flags_from_raw_checked() {
    assert_eq!(
        FuzzyFlags::from_raw_checked(0x0000).expect("empty flags"),
        FuzzyFlags::empty()
    );
    assert_eq!(
        FuzzyFlags::from_raw_checked(FuzzyFlags::DEFINED_MASK).expect("all 12 bits"),
        FuzzyFlags::all()
    );

    for bad_bits in [0x1000u16, 0x2000, 0x8000, 0xFFFF] {
        let err = FuzzyFlags::from_raw_checked(bad_bits)
            .expect_err("reserved fuzzy bits must be rejected");
        assert!(matches!(err, ImeError::InvalidConfig(_)));
        assert_eq!(err.error_id(), "E-02");
    }
}

/// `C-05`, `E-02`: `AppConfig::validate()` rejects unsupported `schema_version`,
/// out-of-range `page_size` (outside `5..=9`), and out-of-range `max_composition_len`
/// (outside `16..=64`) with `E-02 InvalidConfig`.
#[test]
fn c05_e02_app_config_validate_bounds() {
    // Valid boundary values.
    let min_ok = AppConfig {
        page_size: 5,
        max_composition_len: 16,
        ..AppConfig::default()
    };
    min_ok.validate().expect("min bounds valid");

    let max_ok = AppConfig {
        page_size: 9,
        max_composition_len: 64,
        fuzzy: FuzzyFlags::all(),
        ..AppConfig::default()
    };
    max_ok.validate().expect("max bounds valid");

    // Invalid schema_version.
    for bad_ver in [0u32, 2, 99] {
        let c = AppConfig {
            schema_version: bad_ver,
            ..AppConfig::default()
        };
        let err = c.validate().expect_err("bad schema_version");
        assert!(matches!(err, ImeError::InvalidConfig(_)));
        assert_eq!(err.error_id(), "E-02");
    }

    // Invalid page_size.
    for bad_ps in [0u8, 4, 10, 255] {
        let c = AppConfig {
            page_size: bad_ps,
            ..AppConfig::default()
        };
        let err = c.validate().expect_err("bad page_size");
        assert!(matches!(err, ImeError::InvalidConfig(_)));
        assert_eq!(err.error_id(), "E-02");
    }

    // Invalid max_composition_len.
    for bad_len in [0u8, 15, 65, 255] {
        let c = AppConfig {
            max_composition_len: bad_len,
            ..AppConfig::default()
        };
        let err = c.validate().expect_err("bad max_composition_len");
        assert!(matches!(err, ImeError::InvalidConfig(_)));
        assert_eq!(err.error_id(), "E-02");
    }
}

/// `C-05`, `E-02`: `save_config` validates and persists atomically; invalid saves fail with `E-02`
/// without corrupting an existing `config.toml`; `load_config` rejects malformed TOML and invalid
/// values with `E-02`.
#[test]
fn c05_e02_save_load_atomic_roundtrip_and_invalid_toml_rejection() {
    let temp = TempDir::new().expect("temp dir");
    let cfg_path = temp.path().join("config.toml");

    let custom = AppConfig {
        schema_version: CONFIG_SCHEMA_VERSION,
        default_language: InputLanguage::English,
        default_script: ScriptMode::Traditional,
        shift_toggle_enabled: false,
        script_toggle_hotkey: HotkeySpec {
            vk: 0x54, // 'T'
            modifiers: Modifiers {
                shift: true,
                ctrl: true,
                alt: false,
                win: false,
            },
        },
        page_size: 7,
        fuzzy: FuzzyFlags::Z_ZH | FuzzyFlags::N_L | FuzzyFlags::AN_ANG,
        user_learning_enabled: false,
        max_composition_len: 32,
    };

    save_config(&cfg_path, &custom).expect("save valid custom config");
    let loaded = load_config(&cfg_path).expect("load saved custom config");
    assert_eq!(loaded, custom);

    // Attempting to save an invalid config must fail with E-02 and leave prior file intact.
    let mut invalid = custom.clone();
    invalid.page_size = 12;
    let err = save_config(&cfg_path, &invalid).expect_err("save invalid config must fail");
    assert!(matches!(err, ImeError::InvalidConfig(_)));
    assert_eq!(err.error_id(), "E-02");
    assert_eq!(
        load_config(&cfg_path).expect("prior valid config preserved"),
        custom
    );

    // Malformed TOML syntax -> E-02.
    let bad_syntax = temp.path().join("bad_syntax.toml");
    fs::write(&bad_syntax, "schema_version = [unterminated").expect("write bad toml");
    let err = load_config(&bad_syntax).expect_err("bad TOML syntax must fail");
    assert!(matches!(err, ImeError::InvalidConfig(_)));
    assert_eq!(err.error_id(), "E-02");

    // Out-of-range page_size on disk -> E-02.
    let bad_val = temp.path().join("bad_value.toml");
    let raw_toml = toml::to_string(&invalid).expect("serialize invalid AppConfig to TOML");
    fs::write(&bad_val, raw_toml).expect("write invalid-value TOML");
    let err = load_config(&bad_val).expect_err("invalid page_size in TOML must fail");
    assert!(matches!(err, ImeError::InvalidConfig(_)));
    assert_eq!(err.error_id(), "E-02");
}
