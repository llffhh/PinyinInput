use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::ImeError;
use crate::types::{
    FuzzyFlags, HotkeySpec, InputLanguage, Modifiers, ScriptMode, CONFIG_SCHEMA_VERSION,
};

const VK_F: u16 = 0x46;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

const fn default_page_size() -> u8 {
    5
}

const fn default_max_composition_len() -> u8 {
    64
}

/// Persistent user configuration stored in `%LOCALAPPDATA%\PinyinIme\config.toml` (`C-05`).
///
/// NOTE: `script_toggle_hotkey` is declared after scalar fields so `toml::to_string`
/// always emits scalar values before TOML tables without triggering `ValueAfterTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub schema_version: u32,
    pub default_language: InputLanguage,
    pub default_script: ScriptMode,
    pub shift_toggle_enabled: bool,
    #[serde(default = "default_page_size")]
    pub page_size: u8,
    pub fuzzy: FuzzyFlags,
    pub user_learning_enabled: bool,
    #[serde(default = "default_max_composition_len")]
    pub max_composition_len: u8,
    pub script_toggle_hotkey: HotkeySpec,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            default_language: InputLanguage::Chinese,
            default_script: ScriptMode::Simplified,
            shift_toggle_enabled: true,
            script_toggle_hotkey: HotkeySpec {
                vk: VK_F,
                modifiers: Modifiers {
                    shift: true,
                    ctrl: true,
                    alt: false,
                    win: false,
                },
            },
            page_size: 5,
            fuzzy: FuzzyFlags::empty(),
            user_learning_enabled: true,
            max_composition_len: 64,
        }
    }
}

impl AppConfig {
    /// Validates all schema and range invariants per `design.md` Section A.3 (`E-02`).
    pub fn validate(&self) -> Result<(), ImeError> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(ImeError::InvalidConfig(format!(
                "unsupported config schema_version {} (expected {CONFIG_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if !(5..=9).contains(&self.page_size) {
            return Err(ImeError::InvalidConfig(format!(
                "page_size {} out of allowed range 5..=9",
                self.page_size
            )));
        }
        if !(16..=64).contains(&self.max_composition_len) {
            return Err(ImeError::InvalidConfig(format!(
                "max_composition_len {} out of allowed range 16..=64",
                self.max_composition_len
            )));
        }
        let _ = FuzzyFlags::from_raw_checked(self.fuzzy.bits())?;
        if self.script_toggle_hotkey.vk == 0 {
            return Err(ImeError::InvalidConfig(
                "script_toggle_hotkey.vk must be non-zero".into(),
            ));
        }
        Ok(())
    }
}

/// Returns `Ok(AppConfig::default())` if `path` does not exist; returns `E-02 InvalidConfig`
/// on syntax error, invalid UTF-8, unsupported `schema_version`, unknown fuzzy bits,
/// or out-of-range fields.
pub fn load_config(path: &Path) -> Result<AppConfig, ImeError> {
    let raw_bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(AppConfig::default()),
        Err(err) => {
            return Err(ImeError::StorageIoFailure(format!(
                "failed to read config file: {err}"
            )));
        }
    };

    let text = String::from_utf8(raw_bytes)
        .map_err(|err| ImeError::InvalidConfig(format!("config file is not valid UTF-8: {err}")))?;

    let config: AppConfig = toml::from_str(&text)
        .map_err(|err| ImeError::InvalidConfig(format!("invalid TOML config syntax: {err}")))?;
    config.validate()?;
    Ok(config)
}

/// Validates `config`, then writes atomically via sibling temp-file + `sync_all()` + rename (`C-05`).
pub fn save_config(path: &Path, config: &AppConfig) -> Result<(), ImeError> {
    config.validate()?;

    let serialized = toml::to_string_pretty(config)
        .map_err(|err| ImeError::InvalidConfig(format!("failed to serialize config: {err}")))?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    fs::create_dir_all(parent).map_err(|err| {
        ImeError::StorageIoFailure(format!("failed to create config directory: {err}"))
    })?;

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let pid = std::process::id();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{base_name}.tmp.{pid}.{seq}"));

    let write_result = (|| -> Result<(), ImeError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|err| {
                ImeError::StorageIoFailure(format!("failed to create temp config file: {err}"))
            })?;

        file.write_all(serialized.as_bytes()).map_err(|err| {
            ImeError::StorageIoFailure(format!("failed to write temp config file: {err}"))
        })?;

        file.sync_all().map_err(|err| {
            ImeError::StorageIoFailure(format!("failed to fsync temp config file: {err}"))
        })?;

        drop(file);

        fs::rename(&tmp_path, path).map_err(|err| {
            ImeError::StorageIoFailure(format!("failed to atomically replace config file: {err}"))
        })?;

        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }

    write_result
}
