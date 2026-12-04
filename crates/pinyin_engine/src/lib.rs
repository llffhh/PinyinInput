//! Immutable mmap `BaseLexicon` loader, offline lexicon compiler (`C-07`),
//! syllable-lattice Pinyin converter, and phrase-aware OpenCC S2T converter (`C-03`).

mod converter;
mod lexicon;
mod syllables;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use pinyin_protocol::{CandidatePage, FuzzyFlags, ImeError, ScriptMode};

pub use lexicon::{build_base_lexicon, BaseLexicon};

pub const LEXICON_MAGIC: [u8; 4] = *b"PIME";
pub const LEXICON_FORMAT_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinyinInput {
    pub raw_ascii: String,
    pub cursor_pos: usize,
    pub page: u16,
    pub page_size: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    pub script: ScriptMode,
    pub fuzzy: FuzzyFlags,
    pub max_candidates: u16,
}

#[derive(Debug, Clone)]
pub struct LexiconBuildConfig {
    pub pinyin_tsv: PathBuf,
    pub opencc_dir: PathBuf,
    pub out_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexiconBuildStats {
    pub entry_count: u64,
    pub opencc_phrase_count: u64,
    pub opencc_char_count: u64,
    pub sha256: [u8; 32],
    pub total_bytes: u64,
}

pub struct PinyinEngine {
    base: Arc<BaseLexicon>,
    user_store: Option<Arc<pinyin_store::UserLexiconStore>>,
}

impl fmt::Debug for PinyinEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinyinEngine")
            .field("base", &self.base)
            .field("has_user_store", &self.user_store.is_some())
            .finish()
    }
}

impl PinyinEngine {
    pub fn new(
        base: Arc<BaseLexicon>,
        user_store: Option<Arc<pinyin_store::UserLexiconStore>>,
    ) -> Self {
        Self { base, user_store }
    }

    pub fn convert(
        &self,
        input: &PinyinInput,
        config: &EngineConfig,
    ) -> Result<CandidatePage, ImeError> {
        converter::run_convert(&self.base, self.user_store.as_deref(), input, config)
    }

    pub fn convert_script(&self, text: &str, target: ScriptMode) -> String {
        match target {
            ScriptMode::Simplified => text.to_string(),
            ScriptMode::Traditional => self.base.convert_s2t(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Instant;

    use pinyin_protocol::CandidateSource;
    use pinyin_store::UserLexiconStore;
    use tempfile::TempDir;

    use super::*;

    const MINI_TSV: &str = "\
中国\tzhong guo\t100000
忠果\tzhong guo\t100
宗国\tzong guo\t100000
我\two\t90000
爱\tai\t85000
头发\ttou fa\t70000
发展\tfa zhan\t75000
北京\tbei jing\t95000
欢迎\thuan ying\t75000
计算机\tji suan ji\t70000
";

    const MINI_PHRASES: &str = "\
头发\t頭髮
中国\t中國
计算机\t計算機
";

    const MINI_CHARS: &str = "\
中\t中
国\t國
发\t發 髮
头\t頭
展\t展
";

    fn build_mini_engine() -> (TempDir, Arc<BaseLexicon>, PinyinEngine) {
        let dir = TempDir::new().unwrap();
        let tsv = dir.path().join("pinyin.tsv");
        let opencc = dir.path().join("opencc");
        fs::create_dir_all(&opencc).unwrap();
        fs::write(&tsv, MINI_TSV).unwrap();
        fs::write(opencc.join("STPhrases.txt"), MINI_PHRASES).unwrap();
        fs::write(opencc.join("STCharacters.txt"), MINI_CHARS).unwrap();
        let out = dir.path().join("base_lexicon.bin");
        build_base_lexicon(&LexiconBuildConfig {
            pinyin_tsv: tsv,
            opencc_dir: opencc,
            out_path: out.clone(),
        })
        .unwrap();
        let base = Arc::new(BaseLexicon::open(&out).unwrap());
        let engine = PinyinEngine::new(Arc::clone(&base), None);
        (dir, base, engine)
    }

    #[test]
    fn debug_impls_and_basic_conversion() {
        let (_dir, base, engine) = build_mini_engine();
        assert!(format!("{base:?}").contains("BaseLexicon"));
        assert!(format!("{engine:?}").contains("PinyinEngine"));

        let cfg = EngineConfig {
            script: ScriptMode::Simplified,
            fuzzy: FuzzyFlags::empty(),
            max_candidates: 50,
        };
        let page = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "woaizhongguo".into(),
                    cursor_pos: 12,
                    page: 0,
                    page_size: 5,
                },
                &cfg,
            )
            .unwrap();
        assert_eq!(page.preedit_segmented, "wo'ai'zhong'guo");
        assert!(page.candidates.iter().any(|c| c.text == "我爱中国"));
    }

    #[test]
    fn user_custom_phrase_and_bigram_boost_work_in_engine() {
        let (dir, base, _) = build_mini_engine();
        let store = Arc::new(UserLexiconStore::open(&dir.path().join("user.db")).unwrap());
        store
            .upsert_custom_phrase("zi ding yi", "自定义", 500)
            .unwrap();

        let engine = PinyinEngine::new(base, Some(Arc::clone(&store)));
        let cfg = EngineConfig {
            script: ScriptMode::Simplified,
            fuzzy: FuzzyFlags::empty(),
            max_candidates: 50,
        };

        let custom = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "zidingyi".into(),
                    cursor_pos: 8,
                    page: 0,
                    page_size: 5,
                },
                &cfg,
            )
            .unwrap();
        assert_eq!(custom.candidates[0].text, "自定义");
        assert_eq!(custom.candidates[0].source, CandidateSource::UserPhrase);

        // Bigram boost increases multi-word sentence score for 北京 + 欢迎.
        let before = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "beijinghuanying".into(),
                    cursor_pos: 15,
                    page: 0,
                    page_size: 5,
                },
                &cfg,
            )
            .unwrap();
        let before_score = before
            .candidates
            .iter()
            .find(|c| c.text == "北京欢迎")
            .unwrap()
            .score;

        store.record_commit("bei jing", "北京", 1000).unwrap();
        store.record_commit("huan ying", "欢迎", 1005).unwrap();

        let after = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "beijinghuanying".into(),
                    cursor_pos: 15,
                    page: 0,
                    page_size: 5,
                },
                &cfg,
            )
            .unwrap();
        let after_score = after
            .candidates
            .iter()
            .find(|c| c.text == "北京欢迎")
            .unwrap()
            .score;
        assert!(after_score > before_score);
    }

    #[test]
    fn worst_case_64_char_all_fuzzy_runs_fast() {
        let (_dir, _base, engine) = build_mini_engine();
        let long_input = "zhongguo".repeat(8); // 64 bytes
        assert_eq!(long_input.len(), 64);

        let cfg = EngineConfig {
            script: ScriptMode::Simplified,
            fuzzy: FuzzyFlags::all(),
            max_candidates: 50,
        };
        let input = PinyinInput {
            raw_ascii: long_input,
            cursor_pos: 64,
            page: 0,
            page_size: 5,
        };

        let start = Instant::now();
        let page = engine.convert(&input, &cfg).unwrap();
        let elapsed = start.elapsed();
        assert!(!page.candidates.is_empty());
        assert!(
            elapsed.as_millis() < 200,
            "64-char all-fuzzy conversion took too long: {elapsed:?}"
        );
    }

    #[test]
    fn verify_and_open_reject_tampered_and_corrupted_lexicons() {
        let (dir, _base, _engine) = build_mini_engine();
        let path = dir.path().join("base_lexicon.bin");
        let original = fs::read(&path).unwrap();
        let digest = BaseLexicon::verify_file(&path).unwrap();

        // Deterministic rebuild produces identical digest and bytes.
        let out2 = dir.path().join("base_lexicon_2.bin");
        let stats2 = build_base_lexicon(&LexiconBuildConfig {
            pinyin_tsv: dir.path().join("pinyin.tsv"),
            opencc_dir: dir.path().join("opencc"),
            out_path: out2.clone(),
        })
        .unwrap();
        assert_eq!(stats2.sha256, digest);
        assert_eq!(fs::read(&out2).unwrap(), original);

        // Tampered payload byte -> E-04.
        let mut tampered = original.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x80;
        let tampered_path = dir.path().join("tampered.bin");
        fs::write(&tampered_path, tampered).unwrap();
        assert_eq!(
            BaseLexicon::open(&tampered_path).unwrap_err().error_id(),
            "E-04"
        );

        // Wrong version -> E-04.
        let mut bad_ver = original;
        bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
        let bad_ver_path = dir.path().join("bad_ver.bin");
        fs::write(&bad_ver_path, bad_ver).unwrap();
        assert_eq!(
            BaseLexicon::verify_file(&bad_ver_path)
                .unwrap_err()
                .error_id(),
            "E-04"
        );
    }

    #[test]
    fn convert_script_jianpin_fuzzy_tie_break_and_raw_ascii_fallback() {
        let (_dir, _base, engine) = build_mini_engine();

        // Phrase-aware OpenCC S2T.
        assert_eq!(engine.convert_script("头发", ScriptMode::Traditional), "頭髮");
        assert_eq!(engine.convert_script("发展", ScriptMode::Traditional), "發展");
        assert_eq!(engine.convert_script("中国", ScriptMode::Simplified), "中国");

        // Jianpin shorthand in Traditional mode.
        let jp = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "zg".into(),
                    cursor_pos: 2,
                    page: 0,
                    page_size: 5,
                },
                &EngineConfig {
                    script: ScriptMode::Traditional,
                    fuzzy: FuzzyFlags::empty(),
                    max_candidates: 50,
                },
            )
            .unwrap();
        assert!(jp.candidates.iter().any(|c| c.text == "中國"));

        // Exact vs equal-freq fuzzy tie-break under Z_ZH.
        let tie = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "zongguo".into(),
                    cursor_pos: 7,
                    page: 0,
                    page_size: 5,
                },
                &EngineConfig {
                    script: ScriptMode::Simplified,
                    fuzzy: FuzzyFlags::Z_ZH,
                    max_candidates: 50,
                },
            )
            .unwrap();
        let exact_idx = tie.candidates.iter().position(|c| c.text == "宗国").unwrap();
        let fuzzy_idx = tie.candidates.iter().position(|c| c.text == "中国").unwrap();
        assert!(exact_idx < fuzzy_idx);
        assert!(tie.candidates[exact_idx].score > tie.candidates[fuzzy_idx].score);

        // RawAscii fallback when no match exists.
        let raw = engine
            .convert(
                &PinyinInput {
                    raw_ascii: "qqq".into(),
                    cursor_pos: 3,
                    page: 0,
                    page_size: 5,
                },
                &EngineConfig {
                    script: ScriptMode::Simplified,
                    fuzzy: FuzzyFlags::empty(),
                    max_candidates: 50,
                },
            )
            .unwrap();
        assert_eq!(raw.candidates.len(), 1);
        assert_eq!(raw.candidates[0].source, CandidateSource::RawAscii);
        assert_eq!(raw.candidates[0].text, "qqq");
    }
}
