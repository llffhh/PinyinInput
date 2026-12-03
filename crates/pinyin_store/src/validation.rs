//! Input validation and normalization helpers for `pinyin_store` (Section A.3).

use pinyin_protocol::ImeError;
use unicode_normalization::UnicodeNormalization;

const MAX_PINYIN_SEQ_BYTES: usize = 128;
const MAX_TEXT_SCALARS: usize = 32;

/// Validates and normalizes `pinyin_seq` per `design.md` Section A.3:
/// lowercase ASCII `[a-z ]`, `1..=128` bytes, trimming outer spaces and collapsing
/// consecutive internal spaces into a single space.
pub(crate) fn normalize_pinyin_seq(raw: &str) -> Result<String, ImeError> {
    let trimmed = raw.trim_matches(' ');
    if trimmed.is_empty() {
        return Err(ImeError::InvalidInput(
            "pinyin_seq must not be empty".into(),
        ));
    }

    let mut normalized = String::with_capacity(trimmed.len().min(MAX_PINYIN_SEQ_BYTES));
    let mut prev_space = false;

    for b in trimmed.bytes() {
        match b {
            b'a'..=b'z' => {
                normalized.push(b as char);
                prev_space = false;
            }
            b' ' => {
                if !prev_space {
                    normalized.push(' ');
                    prev_space = true;
                }
            }
            _ => {
                return Err(ImeError::InvalidInput(
                    "pinyin_seq must contain only lowercase ASCII [a-z ]".into(),
                ));
            }
        }
        if normalized.len() > MAX_PINYIN_SEQ_BYTES {
            return Err(ImeError::InvalidInput(format!(
                "pinyin_seq exceeds {MAX_PINYIN_SEQ_BYTES} bytes"
            )));
        }
    }

    if normalized.is_empty() {
        return Err(ImeError::InvalidInput(
            "pinyin_seq must not be empty".into(),
        ));
    }

    Ok(normalized)
}

/// Validates and NFC-normalizes `text` per `design.md` Section A.3:
/// valid UTF-8, `1..=32` Unicode scalar values, no ASCII control characters
/// (`< 0x20` or `0x7F`).
pub(crate) fn normalize_text(raw: &str) -> Result<String, ImeError> {
    if raw.chars().any(is_disallowed_control) {
        return Err(ImeError::InvalidInput(
            "text must not contain ASCII control characters".into(),
        ));
    }

    let normalized: String = raw.nfc().collect();
    let count = normalized.chars().count();
    if count == 0 || count > MAX_TEXT_SCALARS {
        return Err(ImeError::InvalidInput(format!(
            "text must have 1..={MAX_TEXT_SCALARS} Unicode scalar values"
        )));
    }
    if normalized.chars().any(is_disallowed_control) {
        return Err(ImeError::InvalidInput(
            "normalized text contains disallowed ASCII control characters".into(),
        ));
    }

    Ok(normalized)
}

fn is_disallowed_control(ch: char) -> bool {
    let code = ch as u32;
    code < 0x20 || code == 0x7F
}
