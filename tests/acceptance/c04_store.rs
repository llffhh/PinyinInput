//! Acceptance tests for `C-04` (Local User Lexicon Store Interface),
//! `E-01` (`InvalidInput`), `E-03` (`InvalidImportFormat`), `E-05` (`StorageIoFailure`),
//! `E-06` (`StorageSchemaMismatch`), `INV-05` (cross-script learning symmetry),
//! and `INV-06` (User Learning Monotonicity).

use std::fs;
use std::io::Write;
use std::sync::Arc;

use pinyin_engine::PinyinEngine;
use pinyin_protocol::{
    FuzzyFlags, ImeError, ScriptMode, SessionId, BIGRAM_WINDOW_SECS, MAX_IMPORT_FILE_BYTES,
    MAX_IMPORT_MALFORMED_LINES,
};
use pinyin_store::{UserLexiconStore, USER_LEXICON_SCHEMA_VERSION};
use tempfile::TempDir;

use crate::fixtures::{engine_config, pinyin_input, LexiconFixture};

/// `C-04`: Opens a new WAL SQLite store with `schema_version() == 1`, supports custom phrase
/// upsert/lookup/delete, and enforces `<= 30 s` bigram window and session isolation.
#[test]
fn c04_store_crud_bigram_window_and_session_isolation() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("user_lexicon.db");
    let store = UserLexiconStore::open(&db_path).expect("open new UserLexiconStore");
    assert_eq!(
        store.schema_version().expect("schema version"),
        USER_LEXICON_SCHEMA_VERSION
    );

    // Custom phrase upsert, prefix lookup (with whitespace normalization & fuzzy Z_ZH), and deletion.
    store
        .upsert_custom_phrase("  zi   ding yi  ", "自定义", 500)
        .expect("upsert custom phrase");
    let found = store
        .lookup_prefix("zi ding", FuzzyFlags::empty(), 10)
        .expect("lookup custom prefix");
    assert!(
        found
            .iter()
            .any(|e| e.pinyin == "zi ding yi" && e.simplified_text == "自定义" && e.is_custom),
        "expected normalized custom entry, got {found:?}"
    );
    let fuzzy_found = store
        .lookup_prefix("zhi ding", FuzzyFlags::Z_ZH, 10)
        .expect("lookup fuzzy prefix with Z_ZH");
    assert!(
        fuzzy_found.iter().any(|e| e.simplified_text == "自定义"),
        "expected fuzzy Z_ZH prefix match for 自定义, got {fuzzy_found:?}"
    );
    assert!(
        store
            .delete_user_entry("zi ding yi", "自定义")
            .expect("delete existing"),
        "delete of existing entry must return true"
    );
    assert!(
        !store
            .delete_user_entry("zi ding yi", "自定义")
            .expect("delete missing"),
        "delete of absent entry must return false"
    );

    // Adjacent bigram within <= 30 s is recorded; > 30 s is NOT recorded.
    store
        .record_commit("wo", "我", 1000)
        .expect("record first commit");
    store
        .record_commit("ai", "爱", 1000 + BIGRAM_WINDOW_SECS)
        .expect("record second commit at 30s boundary");
    assert_eq!(
        store
            .lookup_bigram_freq("我", "ai", "爱")
            .expect("lookup bigram <= 30s"),
        1
    );

    store
        .record_commit("ni", "你", 1000 + BIGRAM_WINDOW_SECS + BIGRAM_WINDOW_SECS + 1)
        .expect("record commit after 31s");
    assert_eq!(
        store
            .lookup_bigram_freq("爱", "ni", "你")
            .expect("lookup bigram > 30s"),
        0
    );

    // Session-scoped bigram isolation prevents cross-window bleed.
    let s1 = SessionId(1);
    let s2 = SessionId(2);
    store
        .record_commit_for_session(s1, "bei jing", "北京", 2000)
        .expect("s1 first");
    store
        .record_commit_for_session(s2, "shang hai", "上海", 2005)
        .expect("s2 first");
    store
        .record_commit_for_session(s1, "huan ying", "欢迎", 2010)
        .expect("s1 second");

    assert_eq!(
        store
            .lookup_bigram_freq("北京", "huan ying", "欢迎")
            .expect("same-session bigram"),
        1
    );
    assert_eq!(
        store
            .lookup_bigram_freq("上海", "huan ying", "欢迎")
            .expect("cross-session bigram must be 0"),
        0
    );
    assert_eq!(
        store
            .lookup_bigram_freq("北京", "shang hai", "上海")
            .expect("cross-session bigram must be 0"),
        0
    );

    // clear_session_context prevents subsequent commit from linking to previous session phrase.
    store.clear_session_context(s1);
    store
        .record_commit_for_session(s1, "ni", "你", 2015)
        .expect("s1 after clear");
    assert_eq!(
        store
            .lookup_bigram_freq("欢迎", "ni", "你")
            .expect("cleared session bigram must be 0"),
        0
    );
}

/// `C-04`, `E-01`: User lexicon inputs reject empty/oversized/non-ASCII `pinyin_seq` and
/// empty/oversized/control-character `text` with `E-01 InvalidInput`.
#[test]
fn c04_e01_store_input_validation() {
    let temp = TempDir::new().expect("temp dir");
    let store =
        UserLexiconStore::open(&temp.path().join("validate.db")).expect("open validation store");

    let long_pinyin = "a ".repeat(65); // 130 bytes > 128
    let long_text = "中".repeat(33); // 33 scalar values > 32

    let bad_pairs = [
        ("", "中国"),
        ("   ", "中国"),
        ("zhong1", "中国"),
        ("zhong_guo", "中国"),
        (long_pinyin.as_str(), "中国"),
        ("zhong guo", ""),
        ("zhong guo", long_text.as_str()),
        ("zhong guo", "中\n国"),
        ("zhong guo", "中\t国"),
        ("zhong guo", "中\x00国"),
        ("zhong guo", "中\x7f国"),
    ];

    for (py, text) in bad_pairs {
        let err = store
            .upsert_custom_phrase(py, text, 10)
            .expect_err("invalid store input must fail");
        assert!(
            matches!(err, ImeError::InvalidInput(_)),
            "expected E-01 for ({py:?}, {text:?}), got {err:?}"
        );
        assert_eq!(err.error_id(), "E-01");
    }
}

/// `C-04`, `E-03`: UTF-8 TSV import/export supports BOM, CRLF, Google Pinyin 2.7 format,
/// idempotent upsert merge, and rejects missing, non-UTF-8, `> 50 MiB`, and `> 10,000`
/// malformed-line files atomically with `E-03 InvalidImportFormat`.
#[test]
fn c04_e03_import_export_and_atomic_rejection() {
    let temp = TempDir::new().expect("temp dir");
    let store = UserLexiconStore::open(&temp.path().join("io.db")).expect("open io store");

    // 1. Valid import with UTF-8 BOM, CRLF, 2-col and 3-col lines, plus 2 malformed lines.
    let valid_tsv = temp.path().join("valid.tsv");
    let content = "\u{FEFF}ce shi\t测试\t42\r\nzi ding\t自定\r\nmalformed_no_tab\r\nbad1\t非法\r\n";
    fs::write(&valid_tsv, content.as_bytes()).expect("write valid.tsv");

    let stats = store
        .import_user_lexicon(&valid_tsv)
        .expect("import valid TSV");
    assert_eq!(stats.imported_rows, 2);
    assert_eq!(stats.skipped_malformed, 2);

    // Idempotent re-import merges cleanly without duplicating rows.
    let stats2 = store
        .import_user_lexicon(&valid_tsv)
        .expect("re-import valid TSV");
    assert_eq!(stats2.imported_rows, 2);

    // Export and verify exported_rows >= 2 and file exists.
    let exported = temp.path().join("exported.tsv");
    let exp_stats = store
        .export_user_lexicon(&exported)
        .expect("export user lexicon");
    assert_eq!(exp_stats.exported_rows, 2);
    let exp_text = fs::read_to_string(&exported).expect("read exported.tsv");
    assert!(exp_text.contains("测试"));
    assert!(exp_text.contains("自定"));

    // 2. Missing file -> E-03.
    let err = store
        .import_user_lexicon(&temp.path().join("does_not_exist.tsv"))
        .expect_err("missing import file");
    assert!(matches!(err, ImeError::InvalidImportFormat(_)));
    assert_eq!(err.error_id(), "E-03");

    // 3. Non-UTF-8 bytes -> E-03.
    let non_utf8 = temp.path().join("non_utf8.tsv");
    fs::write(&non_utf8, [0xFF, 0xFE, 0x80, 0x81]).expect("write non_utf8");
    let err = store
        .import_user_lexicon(&non_utf8)
        .expect_err("non-utf8 import file");
    assert!(matches!(err, ImeError::InvalidImportFormat(_)));
    assert_eq!(err.error_id(), "E-03");

    // 4. > 50 MiB file -> E-03.
    let oversized = temp.path().join("oversized.tsv");
    {
        let f = fs::File::create(&oversized).expect("create oversized file");
        f.set_len(MAX_IMPORT_FILE_BYTES + 1)
            .expect("extend file past 50 MiB");
    }
    let err = store
        .import_user_lexicon(&oversized)
        .expect_err("oversized > 50 MiB file");
    assert!(matches!(err, ImeError::InvalidImportFormat(_)));
    assert_eq!(err.error_id(), "E-03");

    // 5. > 10,000 malformed lines preceded by valid rows -> atomic abort with E-03 & zero partial rows!
    let too_many_bad = temp.path().join("too_many_bad.tsv");
    {
        let mut f = fs::File::create(&too_many_bad).expect("create malformed file");
        writeln!(f, "yuan zi\t原子回滚\t99").expect("write valid prefix row");
        for _ in 0..=MAX_IMPORT_MALFORMED_LINES {
            writeln!(f, "broken_line_without_tab").expect("write malformed line");
        }
    }
    let err = store
        .import_user_lexicon(&too_many_bad)
        .expect_err("> 10,000 malformed lines must abort");
    assert!(matches!(err, ImeError::InvalidImportFormat(_)));
    assert_eq!(err.error_id(), "E-03");

    let rolled_back = store
        .lookup_prefix("yuan zi", FuzzyFlags::empty(), 10)
        .expect("lookup rolled-back row");
    assert!(
        rolled_back.is_empty(),
        "atomic rollback failed: partial row was committed: {rolled_back:?}"
    );
}

/// `C-04`, `E-05`: Opening an invalid/directory path or corrupt non-SQLite file returns
/// `E-05 StorageIoFailure`, and `PinyinEngine` still degrades cleanly without a user store.
#[test]
fn c04_e05_storage_io_failure_and_engine_degradation() {
    let temp = TempDir::new().expect("temp dir");

    // Opening a directory as a SQLite file -> E-05.
    let err = UserLexiconStore::open(temp.path()).expect_err("directory path must fail");
    assert!(matches!(err, ImeError::StorageIoFailure(_)));
    assert_eq!(err.error_id(), "E-05");

    // Opening non-SQLite garbage file -> E-05.
    let garbage = temp.path().join("corrupt.db");
    fs::write(&garbage, b"NOT_A_VALID_SQLITE_DATABASE_HEADER").expect("write garbage db");
    let err = UserLexiconStore::open(&garbage).expect_err("non-sqlite file must fail");
    assert!(matches!(err, ImeError::StorageIoFailure(_)));
    assert_eq!(err.error_id(), "E-05");

    // Engine with user_store = None degrades cleanly to BaseLexicon.
    let fixture = LexiconFixture::build();
    let engine = fixture.engine();
    let page = engine
        .convert(
            &pinyin_input("zhongguo", 0, 5),
            &engine_config(ScriptMode::Simplified, FuzzyFlags::empty()),
        )
        .expect("base-only engine must continue converting");
    assert_eq!(page.candidates[0].text, "中国");
}

/// `C-04`, `E-06`: Opening a SQLite database with `PRAGMA user_version > 1` fails with
/// `E-06 StorageSchemaMismatch` and leaves the database file byte-for-byte untouched.
#[test]
fn c04_e06_future_schema_version_rejected_without_modification() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("future_schema.db");

    // Create a valid v1 SQLite database and close cleanly so WAL checkpoints into main file.
    {
        let store = UserLexiconStore::open(&db_path).expect("create v1 db");
        assert_eq!(
            store.schema_version().expect("v1"),
            USER_LEXICON_SCHEMA_VERSION
        );
    }

    // Patch SQLite header bytes 60..64 (PRAGMA user_version, big-endian u32) from 1 to 99.
    let mut bytes = fs::read(&db_path).expect("read sqlite file bytes");
    assert!(bytes.len() >= 100 && &bytes[..16] == b"SQLite format 3\0");
    assert_eq!(&bytes[60..64], &1u32.to_be_bytes());
    bytes[60..64].copy_from_slice(&99u32.to_be_bytes());
    fs::write(&db_path, &bytes).expect("write patched future-schema db");

    let before = fs::read(&db_path).expect("snapshot before open");
    let err = UserLexiconStore::open(&db_path).expect_err("future user_version must fail");
    assert!(matches!(err, ImeError::StorageSchemaMismatch(_)));
    assert_eq!(err.error_id(), "E-06");

    let after = fs::read(&db_path).expect("snapshot after open");
    assert_eq!(
        before, after,
        "E-06 must preserve future-version database untouched"
    );
}

/// `INV-05`, `INV-06`: Repeated `record_commit` strictly increases a phrase's score in
/// subsequent `convert()` calls, and learning persists symmetrically across `简/繁` toggles.
#[test]
fn inv05_inv06_user_learning_monotonicity_and_cross_script_symmetry() {
    let fixture = LexiconFixture::build();
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("learning.db");
    let store = Arc::new(UserLexiconStore::open(&db_path).expect("open learning store"));
    let engine = PinyinEngine::new(fixture.open_base(), Some(Arc::clone(&store)));

    let simp = engine_config(ScriptMode::Simplified, FuzzyFlags::empty());
    let trad = engine_config(ScriptMode::Traditional, FuzzyFlags::empty());

    let pre_page = engine
        .convert(&pinyin_input("zhongguo", 0, 9), &simp)
        .expect("pre-learning convert");
    let pre_score = pre_page
        .candidates
        .iter()
        .find(|c| c.simplified_key == "忠果")
        .expect("忠果 present before learning")
        .score;

    // Commit canonical simplified_key "忠果" 10 times.
    for k in 0..10i64 {
        store
            .record_commit("zhong guo", "忠果", 10_000 + k * 60)
            .expect("record commit");
    }

    let post_page = engine
        .convert(&pinyin_input("zhongguo", 0, 9), &simp)
        .expect("post-learning convert");
    let post_score = post_page
        .candidates
        .iter()
        .find(|c| c.simplified_key == "忠果")
        .expect("忠果 present after learning")
        .score;

    assert!(
        post_score > pre_score,
        "INV-06 violated: post-commit score ({post_score}) must strictly exceed pre-commit score ({pre_score})"
    );

    // Cross-script learning symmetry (INV-05): commit "头发" using simplified_key and
    // verify boosted score appears in Traditional mode as "頭髮".
    let pre_trad = engine
        .convert(&pinyin_input("toufa", 0, 9), &trad)
        .expect("pre-learning traditional convert");
    let pre_tf_score = pre_trad
        .candidates
        .iter()
        .find(|c| c.text == "頭髮" && c.simplified_key == "头发")
        .expect("頭髮 present")
        .score;

    for k in 0..5i64 {
        store
            .record_commit("tou fa", "头发", 20_000 + k * 60)
            .expect("record simplified key");
    }

    let post_trad = engine
        .convert(&pinyin_input("toufa", 0, 9), &trad)
        .expect("post-learning traditional convert");
    let post_tf_score = post_trad
        .candidates
        .iter()
        .find(|c| c.text == "頭髮" && c.simplified_key == "头发")
        .expect("頭髮 present after learning")
        .score;

    assert!(
        post_tf_score > pre_tf_score,
        "INV-05/INV-06: learning on simplified_key must boost Traditional display candidate"
    );
}
