//! Acceptance tests for `C-03` (Pinyin Conversion Engine Interface),
//! `E-01` (`InvalidInput`), `E-05` read-only base degradation,
//! and invariants `INV-01`, `INV-02`, `INV-03`, `INV-04`, `INV-05`, `INV-12`.

use std::collections::HashSet;

use pinyin_engine::{EngineConfig, PinyinInput};
use pinyin_protocol::{CandidateSource, FuzzyFlags, ImeError, ScriptMode};
use proptest::prelude::*;

use crate::fixtures::{engine_config, pinyin_input, LexiconFixture};

/// All 12 independent `FuzzyFlags` pairs:
/// `(flag, fuzzy_query, expected_canonical_text)`
const ALL_12_FUZZY_CASES: [(FuzzyFlags, &str, &str); 12] = [
    (FuzzyFlags::Z_ZH, "zongguo", "中国"),
    (FuzzyFlags::C_CH, "cangceng", "长城"),
    (FuzzyFlags::S_SH, "sanghai", "上海"),
    (FuzzyFlags::N_L, "lanjing", "南京"),
    (FuzzyFlags::R_L, "lenmin", "人民"),
    (FuzzyFlags::F_H, "heiji", "飞机"),
    (FuzzyFlags::K_G, "gexue", "科学"),
    (FuzzyFlags::AN_ANG, "fanjian", "房间"),
    (FuzzyFlags::EN_ENG, "penyou", "朋友"),
    (FuzzyFlags::IN_ING, "beijin", "北京"),
    (FuzzyFlags::IAN_IANG, "xianmu", "项目"),
    (FuzzyFlags::UAN_UANG, "guanzhou", "广州"),
];

/// `C-03`: Full-sentence and phrase Pinyin conversion returns expected top candidates,
/// and supports input normalization (uppercase + consecutive apostrophe collapsing).
#[test]
fn c03_convert_sentence_phrase_and_normalization() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();
    let cfg = engine_config(ScriptMode::Simplified, FuzzyFlags::empty());

    let page = engine
        .convert(&pinyin_input("zhongguo", 0, 5), &cfg)
        .expect("convert zhongguo");
    assert!(!page.candidates.is_empty());
    assert_eq!(page.candidates[0].text, "中国");
    assert_eq!(page.candidates[0].simplified_key, "中国");
    assert_eq!(page.candidates[0].consumed_len, "zhongguo".len());

    // Multi-word sentence conversion.
    let sent = engine
        .convert(&pinyin_input("woaizhongguo", 0, 5), &cfg)
        .expect("convert sentence woaizhongguo");
    assert!(
        sent.candidates.iter().any(|c| c.text == "我爱中国"),
        "expected sentence 我爱中国, got {:?}",
        sent.candidates
    );

    // Uppercase and consecutive apostrophes normalize cleanly.
    let norm = engine
        .convert(&pinyin_input("Zhong''Guo", 0, 5), &cfg)
        .expect("normalized Zhong''Guo");
    assert_eq!(norm.candidates[0].text, "中国");
}

/// `C-03`, `INV-03`: Shorthand / jianpin queries (`"zg"`, `"bj"`, `"jsj"`) include
/// matching multi-syllable phrases in both `Simplified` and `Traditional` modes.
#[test]
fn c03_convert_jianpin_zg_returns_zhongguo_inv03() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();

    let simp = engine_config(ScriptMode::Simplified, FuzzyFlags::empty());
    let trad = engine_config(ScriptMode::Traditional, FuzzyFlags::empty());

    let zg_simp = engine
        .convert(&pinyin_input("zg", 0, 9), &simp)
        .expect("jianpin zg simplified");
    assert!(
        zg_simp.candidates.iter().any(|c| c.text == "中国"),
        "expected 中国 in jianpin zg candidates: {:?}",
        zg_simp.candidates
    );

    let zg_trad = engine
        .convert(&pinyin_input("zg", 0, 9), &trad)
        .expect("jianpin zg traditional");
    assert!(
        zg_trad.candidates.iter().any(|c| c.text == "中國"),
        "expected 中國 in Traditional jianpin zg candidates: {:?}",
        zg_trad.candidates
    );

    let jsj_simp = engine
        .convert(&pinyin_input("jsj", 0, 9), &simp)
        .expect("jianpin jsj");
    assert!(
        jsj_simp.candidates.iter().any(|c| c.text == "计算机"),
        "expected 计算机 for jsj: {:?}",
        jsj_simp.candidates
    );
}

/// `C-03`, `INV-04`: All 12 `FuzzyFlags` pairs map symmetrically when enabled, disappear when
/// disabled, and apply a tie-breaking penalty (`epsilon`) so exact matches strictly outrank
/// equal-frequency fuzzy matches.
#[test]
fn c03_fuzzy_all_12_pairs_and_exact_tie_break_penalty_inv04() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();

    for (flag, fuzzy_query, expected_text) in ALL_12_FUZZY_CASES {
        let with_fuzzy = engine
            .convert(
                &pinyin_input(fuzzy_query, 0, 9),
                &engine_config(ScriptMode::Simplified, flag),
            )
            .expect("convert with fuzzy enabled");
        assert!(
            with_fuzzy
                .candidates
                .iter()
                .any(|c| c.text == expected_text),
            "flag {flag:?} on {fuzzy_query:?} must include {expected_text}, got {:?}",
            with_fuzzy.candidates
        );

        let without_fuzzy = engine
            .convert(
                &pinyin_input(fuzzy_query, 0, 9),
                &engine_config(ScriptMode::Simplified, FuzzyFlags::empty()),
            )
            .expect("convert with fuzzy disabled");
        assert!(
            !without_fuzzy
                .candidates
                .iter()
                .any(|c| c.text == expected_text),
            "with fuzzy disabled, {fuzzy_query:?} must NOT include fuzzy-only {expected_text}"
        );
    }

    // Equal-frequency exact ("宗国" @ 100000) vs fuzzy ("中国" @ 100000) under Z_ZH:
    // exact match MUST strictly outrank fuzzy match.
    let tie = engine
        .convert(
            &pinyin_input("zongguo", 0, 9),
            &engine_config(ScriptMode::Simplified, FuzzyFlags::Z_ZH),
        )
        .expect("zongguo with Z_ZH");
    let exact_pos = tie
        .candidates
        .iter()
        .position(|c| c.text == "宗国")
        .expect("exact 宗国 must be present");
    let fuzzy_pos = tie
        .candidates
        .iter()
        .position(|c| c.text == "中国")
        .expect("fuzzy 中国 must be present");
    assert!(
        exact_pos < fuzzy_pos,
        "exact match 宗国 (idx {exact_pos}) must rank strictly ahead of equal-freq fuzzy 中国 (idx {fuzzy_pos})"
    );
    assert!(
        tie.candidates[exact_pos].score > tie.candidates[fuzzy_pos].score,
        "exact match score must strictly exceed equal-freq fuzzy score"
    );
}

/// `C-03`, `INV-05`: `convert_script` performs longest-match phrase conversion (`STPhrases`)
/// ahead of character fallback (`STCharacters`).
#[test]
fn c03_convert_script_phrase_aware_opencc_s2t_inv05() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();

    assert_eq!(engine.convert_script("头发", ScriptMode::Traditional), "頭髮");
    assert_eq!(engine.convert_script("发展", ScriptMode::Traditional), "發展");
    assert_eq!(engine.convert_script("以后", ScriptMode::Traditional), "以後");
    assert_eq!(engine.convert_script("皇后", ScriptMode::Traditional), "皇后");
    assert_eq!(engine.convert_script("中国", ScriptMode::Traditional), "中國");
    assert_eq!(engine.convert_script("干杯", ScriptMode::Traditional), "乾杯");
    assert_eq!(engine.convert_script("干燥", ScriptMode::Traditional), "乾燥");
    assert_eq!(engine.convert_script("中国", ScriptMode::Simplified), "中国");
}

/// `C-03`: Valid normalized ASCII with zero lexicon matches returns a single
/// `CandidateSource::RawAscii` fallback candidate with `score == 0.0`.
#[test]
fn c03_convert_no_match_returns_raw_ascii_fallback() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();
    let cfg = engine_config(ScriptMode::Simplified, FuzzyFlags::empty());

    let page = engine
        .convert(&pinyin_input("qqq", 0, 5), &cfg)
        .expect("no-match valid ascii must return RawAscii fallback");
    assert_eq!(page.candidates.len(), 1);
    let cand = &page.candidates[0];
    assert_eq!(cand.text, "qqq");
    assert_eq!(cand.simplified_key, "qqq");
    assert_eq!(cand.consumed_len, 3);
    assert_eq!(cand.source, CandidateSource::RawAscii);
    assert!(cand.score.abs() < f32::EPSILON);
}

/// `C-03`, `E-01`: Section A.3 input validation rejects invalid `raw_ascii`, out-of-bounds
/// `cursor_pos`, `page_size`, and `page` with `E-01 InvalidInput`.
#[test]
fn c03_e01_input_validation_rejects_invalid_inputs() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();
    let cfg = engine_config(ScriptMode::Simplified, FuzzyFlags::empty());

    let bad_inputs = [
        // Empty raw_ascii
        PinyinInput {
            raw_ascii: String::new(),
            cursor_pos: 0,
            page: 0,
            page_size: 5,
        },
        // Length 65 (> 64)
        PinyinInput {
            raw_ascii: "a".repeat(65),
            cursor_pos: 65,
            page: 0,
            page_size: 5,
        },
        // Digit not allowed
        PinyinInput {
            raw_ascii: "zhong1".to_string(),
            cursor_pos: 6,
            page: 0,
            page_size: 5,
        },
        // Space not allowed
        PinyinInput {
            raw_ascii: "zhong guo".to_string(),
            cursor_pos: 9,
            page: 0,
            page_size: 5,
        },
        // Non-ASCII not allowed
        PinyinInput {
            raw_ascii: "中国".to_string(),
            cursor_pos: 0,
            page: 0,
            page_size: 5,
        },
        // Standalone apostrophe rejected
        PinyinInput {
            raw_ascii: "'".to_string(),
            cursor_pos: 1,
            page: 0,
            page_size: 5,
        },
        // cursor_pos > raw_ascii.len() (clamping NOT permitted)
        PinyinInput {
            raw_ascii: "zg".to_string(),
            cursor_pos: 3,
            page: 0,
            page_size: 5,
        },
        // page_size < 5
        PinyinInput {
            raw_ascii: "zg".to_string(),
            cursor_pos: 2,
            page: 0,
            page_size: 4,
        },
        // page_size > 9
        PinyinInput {
            raw_ascii: "zg".to_string(),
            cursor_pos: 2,
            page: 0,
            page_size: 10,
        },
        // page > 999
        PinyinInput {
            raw_ascii: "zg".to_string(),
            cursor_pos: 2,
            page: 1000,
            page_size: 5,
        },
    ];

    for bad in &bad_inputs {
        let err = engine
            .convert(bad, &cfg)
            .expect_err("invalid PinyinInput must return E-01");
        assert!(
            matches!(err, ImeError::InvalidInput(_)),
            "expected E-01 InvalidInput for {bad:?}, got {err:?}"
        );
        assert_eq!(err.error_id(), "E-01");
    }
}

/// `C-03`, `INV-02`, `INV-12`: Multi-page pagination has zero duplicate `text` across pages,
/// maintains non-increasing score ordering, and obeys `has_prev == (page > 0)` and `len <= page_size`.
#[test]
fn c03_pagination_zero_duplicates_across_pages_inv02_inv12() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();
    let cfg = engine_config(ScriptMode::Simplified, FuzzyFlags::empty());

    let page0 = engine
        .convert(&pinyin_input("zhongguo", 0, 5), &cfg)
        .expect("page 0");
    assert_eq!(page0.page, 0);
    assert!(!page0.has_prev);
    assert!(page0.has_next, "6+ zhongguo entries must produce a page 1");
    assert_eq!(page0.candidates.len(), 5);

    let page1 = engine
        .convert(&pinyin_input("zhongguo", 1, 5), &cfg)
        .expect("page 1");
    assert_eq!(page1.page, 1);
    assert!(page1.has_prev);
    assert!(!page1.candidates.is_empty());
    assert!(page1.candidates.len() <= 5);

    let mut seen = HashSet::new();
    let mut prev_score = f32::INFINITY;
    for cand in page0.candidates.iter().chain(page1.candidates.iter()) {
        assert!(
            seen.insert(cand.text.clone()),
            "duplicate candidate across pages: {}",
            cand.text
        );
        assert!(
            cand.score <= prev_score,
            "scores must be non-increasing across pages"
        );
        prev_score = cand.score;
    }
}

const PROP_SYLLABLES: &[&str] = &[
    "zhong", "guo", "zong", "bei", "jing", "wo", "ai", "ni", "hao", "tou", "fa", "yi", "hou",
    "zg", "bj", "jsj", "qqq", "shanghai", "nanjing", "guangzhou",
];

fn valid_pinyin_strategy() -> impl Strategy<Value = String> {
    let syllables = prop::sample::select(PROP_SYLLABLES);
    prop::collection::vec(syllables, 1..=3).prop_map(|parts| parts.join(""))
}

/// `INV-01` (Conversion Determinism), `INV-02` (Candidate Ordering Monotonicity),
/// `INV-05` (Script Consistency), and `INV-12` (Candidate Page Bounds) property test.
#[test]
fn inv01_inv02_inv05_inv12_proptest_engine_invariants() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();

    proptest!(ProptestConfig::with_cases(128), |(
        raw in valid_pinyin_strategy(),
        page in 0u16..=3u16,
        page_size in 5u8..=9u8,
        fuzzy_bits in 0u16..=FuzzyFlags::DEFINED_MASK,
        traditional in any::<bool>(),
    )| {
        let script = if traditional {
            ScriptMode::Traditional
        } else {
            ScriptMode::Simplified
        };
        let cfg = EngineConfig {
            script,
            fuzzy: FuzzyFlags::from_raw_checked(fuzzy_bits).expect("valid 12-bit mask"),
            max_candidates: 50,
        };
        let input = PinyinInput {
            cursor_pos: raw.len(),
            raw_ascii: raw,
            page,
            page_size,
        };

        // INV-01: Byte-for-byte determinism across repeated calls.
        let p1 = engine.convert(&input, &cfg).expect("first convert");
        let p2 = engine.convert(&input, &cfg).expect("second convert");
        prop_assert_eq!(&p1, &p2);

        // INV-12: Candidate page bounds.
        prop_assert!(p1.candidates.len() <= page_size as usize);
        prop_assert_eq!(p1.has_prev, page > 0);
        prop_assert_eq!(p1.page, page);

        // INV-02: Non-increasing score order, deterministic tie-breaking, zero duplicates.
        let mut seen = HashSet::new();
        for pair in p1.candidates.windows(2) {
            prop_assert!(!pair[0].score.is_nan() && !pair[1].score.is_nan());
            prop_assert!(pair[0].score >= pair[1].score);
            if pair[0].score.to_bits() == pair[1].score.to_bits() {
                prop_assert!(pair[0].text <= pair[1].text);
            }
        }
        for cand in &p1.candidates {
            prop_assert!(seen.insert(cand.text.clone()));
            // INV-05: Traditional output matches convert_script(simplified_key, Traditional).
            if traditional {
                let expected = engine.convert_script(&cand.simplified_key, ScriptMode::Traditional);
                prop_assert_eq!(&cand.text, &expected);
            }
        }
    });
}

/// `INV-04` (Fuzzy Symmetry) property test across all 12 fuzzy pairs.
#[test]
fn inv04_proptest_fuzzy_symmetry() {
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();

    proptest!(ProptestConfig::with_cases(64), |(pair_idx in 0usize..12usize)| {
        let (flag, query, expected) = ALL_12_FUZZY_CASES[pair_idx];

        let with_flag = engine
            .convert(&pinyin_input(query, 0, 9), &engine_config(ScriptMode::Simplified, flag))
            .expect("convert with flag");
        prop_assert!(with_flag.candidates.iter().any(|c| c.text == expected));

        let without_flag = engine
            .convert(
                &pinyin_input(query, 0, 9),
                &engine_config(ScriptMode::Simplified, FuzzyFlags::empty()),
            )
            .expect("convert without flag");
        prop_assert!(!without_flag.candidates.iter().any(|c| c.text == expected));
    });
}
