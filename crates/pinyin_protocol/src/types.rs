use serde::{Deserialize, Serialize};

use crate::error::ImeError;

pub const PROTOCOL_VERSION: u16 = 1;
pub const CONFIG_SCHEMA_VERSION: u32 = 1;
pub const MAX_IPC_FRAME_BYTES: usize = 65_536;
pub const IPC_TIMEOUT_MS: u64 = 50;
pub const SHIFT_TAP_MAX_MS: u64 = 500;
pub const BIGRAM_WINDOW_SECS: i64 = 30;
pub const MAX_IMPORT_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_IMPORT_MALFORMED_LINES: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arch {
    X64,
    X86,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputLanguage {
    Chinese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScriptMode {
    Simplified,
    Traditional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputModeState {
    pub language: InputLanguage,
    pub script: ScriptMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub win: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEvent {
    pub vk: u16,
    pub scan_code: u16,
    pub is_key_down: bool,
    pub is_repeat: bool,
    pub modifiers: Modifiers,
    /// Monotonic event timestamp in milliseconds (enables deterministic `<= 500 ms` Shift tap detection).
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub dpi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub vk: u16,
    pub modifiers: Modifiers,
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
    pub struct FuzzyFlags: u16 {
        const Z_ZH     = 1 << 0;
        const C_CH     = 1 << 1;
        const S_SH     = 1 << 2;
        const N_L      = 1 << 3;
        const R_L      = 1 << 4;
        const F_H      = 1 << 5;
        const K_G      = 1 << 6;
        const AN_ANG   = 1 << 7;
        const EN_ENG   = 1 << 8;
        const IN_ING   = 1 << 9;
        const IAN_IANG = 1 << 10;
        const UAN_UANG = 1 << 11;
    }
}

impl FuzzyFlags {
    pub const DEFINED_MASK: u16 = 0x0FFF;

    /// Rejects unknown reserved bits (`> 0x0FFF`) with `E-02 InvalidConfig`.
    pub fn from_raw_checked(bits: u16) -> Result<Self, ImeError> {
        if (bits & !Self::DEFINED_MASK) != 0 {
            return Err(ImeError::InvalidConfig(format!(
                "unknown reserved FuzzyFlags bits: 0x{bits:04X} (allowed mask 0x{:04X})",
                Self::DEFINED_MASK
            )));
        }
        Self::from_bits(bits).ok_or_else(|| {
            ImeError::InvalidConfig(format!("invalid FuzzyFlags bits: 0x{bits:04X}"))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateSource {
    UserPhrase,
    UserLearned,
    SystemSentence,
    SystemWord,
    RawAscii,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub text: String,
    pub simplified_key: String,
    pub consumed_len: usize,
    pub source: CandidateSource,
    pub score: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidatePage {
    pub preedit_segmented: String,
    pub page: u16,
    pub has_prev: bool,
    pub has_next: bool,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompositionView {
    pub preedit_raw: String,
    pub preedit_segmented: String,
    pub cursor_pos: usize,
    pub page: CandidatePage,
    pub selected_index: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum KeyAction {
    PassThrough,
    ConsumeAndUpdate(CompositionView),
    CommitAndConsume {
        text: String,
        next_composition: Option<CompositionView>,
    },
    ToggleMode(InputModeState),
}
