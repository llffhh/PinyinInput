//! Deterministic offline fixtures and key-event builders for acceptance tests.
//!
//! Uses standard `rime-pinyin-simp` TSV format (`<phrase>\t<space-separated pinyin>\t<freq>`)
//! and `OpenCC 1.1.9` `STPhrases.txt` / `STCharacters.txt` (`<simplified>\t<traditional>[ <alt>...]`)
//! to compile an immutable `base_lexicon.bin` inside a `tempfile::TempDir` via
//! `pinyin_engine::build_base_lexicon` (`C-07`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pinyin_engine::{
    build_base_lexicon, BaseLexicon, EngineConfig, LexiconBuildConfig, LexiconBuildStats,
    PinyinEngine, PinyinInput,
};
use pinyin_protocol::{FuzzyFlags, KeyEvent, Modifiers, ScriptMode};
use tempfile::TempDir;

/// Standard Win32 virtual-key constants used across `C-01` and `C-02` acceptance tests.
pub const VK_SHIFT: u16 = 0x10;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_F: u16 = 0x46;

/// Synthetic `rime-pinyin-simp` TSV corpus covering:
/// - full sentences & multi-syllable phrases (`C-03`)
/// - shorthand / jianpin (`INV-03`, e.g. `"zg"` -> `"中国"`, `"jsj"` -> `"计算机"`)
/// - all 12 `FuzzyFlags` pairs plus equal-frequency exact-vs-fuzzy tie-break (`INV-04`)
/// - phrase-aware OpenCC S2T disambiguation (`INV-05`: `头发` vs `发展`, `以后` vs `皇后`)
/// - >= 6 competing entries for `"zhong guo"` to exercise pagination & learning (`INV-06`, `INV-12`)
pub const SYNTHETIC_PINYIN_TSV: &str = "\
中国\tzhong guo\t100000
忠果\tzhong guo\t100
中锅\tzhong guo\t50
重过\tzhong guo\t40
种果\tzhong guo\t30
终过\tzhong guo\t20
宗国\tzong guo\t100000
祖国\tzu guo\t60000
我\two\t90000
爱\tai\t85000
你\tni\t95000
好\thao\t90000
你好\tni hao\t92000
欢迎\thuan ying\t75000
北京\tbei jing\t95000
上海\tshang hai\t90000
四川\tsi chuan\t70000
长城\tchang cheng\t75000
草原\tcao yuan\t60000
南京\tnan jing\t80000
蓝天\tlan tian\t65000
人民\tren min\t85000
老师\tlao shi\t80000
飞机\tfei ji\t75000
湖南\thu nan\t70000
科学\tke xue\t80000
高兴\tgao xing\t75000
房间\tfang jian\t70000
安全\tan quan\t75000
朋友\tpeng you\t85000
门口\tmen kou\t65000
新闻\txin wen\t75000
项目\txiang mu\t80000
现代\txian dai\t75000
广州\tguang zhou\t85000
管理\tguan li\t80000
计算机\tji suan ji\t70000
学习\txue xi\t80000
头发\ttou fa\t70000
发展\tfa zhan\t75000
以后\tyi hou\t80000
皇后\thuang hou\t50000
干杯\tgan bei\t60000
干燥\tgan zao\t60000
天安门\ttian an men\t65000
";

/// Synthetic OpenCC 1.1.9 `STPhrases.txt` covering phrase-level S2T overrides.
pub const SYNTHETIC_OPENCC_PHRASES: &str = "\
头发\t頭髮
中国\t中國
计算机\t計算機
以后\t以後
皇后\t皇后
干燥\t乾燥
干杯\t乾杯
";

/// Synthetic OpenCC 1.1.9 `STCharacters.txt` covering character-level S2T fallback.
pub const SYNTHETIC_OPENCC_CHARS: &str = "\
中\t中
国\t國
发\t發 髮
头\t頭
展\t展
后\t後 后
皇\t皇
以\t以
干\t乾 幹
计\t計
算\t算
机\t機
欢\t歡
迎\t迎
学\t學
习\t習
爱\t愛
们\t們
蓝\t藍
飞\t飛
长\t長
广\t廣
门\t門
闻\t聞
项\t項
现\t現
关\t關
";

/// Compiled offline fixture directory holding source files and built `base_lexicon.bin`.
pub struct LexiconFixture {
    pub _temp_dir: TempDir,
    pub pinyin_tsv: PathBuf,
    pub opencc_dir: PathBuf,
    pub lexicon_path: PathBuf,
    pub stats: LexiconBuildStats,
}

impl LexiconFixture {
    /// Writes synthetic source dictionaries into a temporary directory and builds `base_lexicon.bin`.
    pub fn build() -> Self {
        let temp_dir = TempDir::new().expect("create temp dir for lexicon fixture");
        let (pinyin_tsv, opencc_dir) = write_raw_dict_sources(temp_dir.path());
        let lexicon_path = temp_dir.path().join("base_lexicon.bin");
        let cfg = LexiconBuildConfig {
            pinyin_tsv: pinyin_tsv.clone(),
            opencc_dir: opencc_dir.clone(),
            out_path: lexicon_path.clone(),
        };
        let stats = build_base_lexicon(&cfg).expect("build synthetic base_lexicon.bin");
        Self {
            _temp_dir: temp_dir,
            pinyin_tsv,
            opencc_dir,
            lexicon_path,
            stats,
        }
    }

    /// Opens the compiled `base_lexicon.bin` as a verified read-only `Arc<BaseLexicon>`.
    pub fn open_base(&self) -> Arc<BaseLexicon> {
        Arc::new(BaseLexicon::open(&self.lexicon_path).expect("open compiled base_lexicon.bin"))
    }

    /// Creates a `PinyinEngine` backed solely by the synthetic `BaseLexicon`.
    pub fn engine(&self) -> PinyinEngine {
        PinyinEngine::new(self.open_base(), None)
    }
}

/// Writes `pinyin.tsv` and `opencc/{STPhrases.txt, STCharacters.txt}` inside `root`.
pub fn write_raw_dict_sources(root: &Path) -> (PathBuf, PathBuf) {
    let pinyin_tsv = root.join("pinyin.tsv");
    let opencc_dir = root.join("opencc");
    fs::create_dir_all(&opencc_dir).expect("create opencc fixture dir");
    fs::write(&pinyin_tsv, SYNTHETIC_PINYIN_TSV).expect("write synthetic pinyin.tsv");
    fs::write(opencc_dir.join("STPhrases.txt"), SYNTHETIC_OPENCC_PHRASES)
        .expect("write synthetic STPhrases.txt");
    fs::write(opencc_dir.join("STCharacters.txt"), SYNTHETIC_OPENCC_CHARS)
        .expect("write synthetic STCharacters.txt");
    (pinyin_tsv, opencc_dir)
}

/// Builds a default `PinyinInput` with cursor at the end of `raw_ascii`.
pub fn pinyin_input(raw_ascii: &str, page: u16, page_size: u8) -> PinyinInput {
    PinyinInput {
        raw_ascii: raw_ascii.to_string(),
        cursor_pos: raw_ascii.len(),
        page,
        page_size,
    }
}

/// Builds an `EngineConfig` with the specified script and fuzzy flags.
pub fn engine_config(script: ScriptMode, fuzzy: FuzzyFlags) -> EngineConfig {
    EngineConfig {
        script,
        fuzzy,
        max_candidates: 50,
    }
}

/// Constructs a `KeyEvent` with explicit key-down state, modifiers, and timestamp.
pub fn key_event(vk: u16, is_key_down: bool, modifiers: Modifiers, timestamp_ms: u64) -> KeyEvent {
    KeyEvent {
        vk,
        scan_code: 0,
        is_key_down,
        is_repeat: false,
        modifiers,
        timestamp_ms,
    }
}

/// Constructs a plain key-down event for an ASCII letter (`'a'..='z'` or `'A'..='Z'`).
pub fn letter_key_down(ch: char, timestamp_ms: u64) -> KeyEvent {
    let upper = ch.to_ascii_uppercase() as u16;
    key_event(upper, true, Modifiers::default(), timestamp_ms)
}
