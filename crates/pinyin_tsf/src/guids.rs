//! Canonical COM CLSID and TSF language profile GUIDs for PinyinInput (`C-01`, `C-06`).

use windows_core::GUID;

/// COM Class ID for the PinyinInput TSF Text Input Processor (`{7A4B2C91-5E3D-4F8A-9B12-6D8E4A3C1F05}`).
pub const CLSID_PINYIN_TSF: GUID = GUID::from_u128(0x7A4B_2C91_5E3D_4F8A_9B12_6D8E_4A3C_1F05);

/// TSF Language Profile GUID for `zh-CN` (`{9C3E6A12-8B4F-4D21-A7E5-3F9B2C1D8E40}`).
pub const GUID_PINYIN_PROFILE: GUID = GUID::from_u128(0x9C3E_6A12_8B4F_4D21_A7E5_3F9B_2C1D_8E40);

/// Windows LangID for Simplified Chinese (`zh-CN`, `0x0804`).
pub const LANGID_ZH_CN: u16 = 0x0804;
