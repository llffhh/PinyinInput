//! Acceptance tests for `C-07` (Offline Lexicon Compiler) and `E-04` (`LexiconCorrupted`).

use std::fs;

use pinyin_engine::{
    build_base_lexicon, BaseLexicon, LexiconBuildConfig, LEXICON_FORMAT_VERSION, LEXICON_MAGIC,
};
use pinyin_protocol::ImeError;
use tempfile::TempDir;

use crate::fixtures::LexiconFixture;

/// `C-07`: `build_base_lexicon` produces a deterministic binary starting with magic `"PIME"`,
/// `format_version == 1`, verified by `BaseLexicon::verify_file` and `BaseLexicon::open`.
#[test]
fn c07_build_base_lexicon_header_sha256_and_determinism() {
    let fixture = LexiconFixture::build();
    assert!(fixture.stats.entry_count > 0);
    assert!(fixture.stats.opencc_phrase_count > 0);
    assert!(fixture.stats.opencc_char_count > 0);
    assert!(fixture.stats.total_bytes > 38);

    // Check binary header: 4-byte magic "PIME" + u16 format_version == 1.
    let bytes1 = fs::read(&fixture.lexicon_path).expect("read compiled base_lexicon.bin");
    assert_eq!(bytes1.len() as u64, fixture.stats.total_bytes);
    assert_eq!(&bytes1[0..4], &LEXICON_MAGIC);
    let version = u16::from_le_bytes([bytes1[4], bytes1[5]]);
    assert_eq!(version, LEXICON_FORMAT_VERSION);

    // BaseLexicon::verify_file returns the exact build SHA-256 digest.
    let verified = BaseLexicon::verify_file(&fixture.lexicon_path).expect("verify compiled file");
    assert_eq!(verified, fixture.stats.sha256);

    // Recompiling identical inputs yields byte-for-byte identical artifact & SHA-256.
    let temp2 = TempDir::new().expect("second temp dir");
    let out2 = temp2.path().join("base_lexicon_2.bin");
    let stats2 = build_base_lexicon(&LexiconBuildConfig {
        pinyin_tsv: fixture.pinyin_tsv.clone(),
        opencc_dir: fixture.opencc_dir.clone(),
        out_path: out2.clone(),
    })
    .expect("second deterministic build");
    let bytes2 = fs::read(&out2).expect("read second build");
    assert_eq!(stats2, fixture.stats);
    assert_eq!(bytes1, bytes2, "C-07 lexicon compilation must be deterministic");
}

/// `C-07`, `E-04`: `BaseLexicon::open` and `BaseLexicon::verify_file` reject missing files,
/// invalid magic, unsupported `format_version`, tampered payload bits (SHA-256 mismatch),
/// and truncated files with `E-04 LexiconCorrupted`.
#[test]
fn c07_e04_corrupted_or_missing_lexicon_rejected() {
    let fixture = LexiconFixture::build();
    let original = fs::read(&fixture.lexicon_path).expect("read valid lexicon");
    let temp = TempDir::new().expect("temp dir");

    // 1. Missing file -> E-04.
    let missing = temp.path().join("missing_lexicon.bin");
    for res in [
        BaseLexicon::verify_file(&missing).map(|_| ()),
        BaseLexicon::open(&missing).map(|_| ()),
    ] {
        let err = res.expect_err("missing lexicon must fail");
        assert!(matches!(err, ImeError::LexiconCorrupted(_)));
        assert_eq!(err.error_id(), "E-04");
    }

    // 2. Invalid magic bytes -> E-04.
    let mut bad_magic = original.clone();
    bad_magic[0] = b'X';
    let bad_magic_path = temp.path().join("bad_magic.bin");
    fs::write(&bad_magic_path, &bad_magic).expect("write bad_magic");
    let err = BaseLexicon::open(&bad_magic_path).expect_err("bad magic must fail");
    assert!(matches!(err, ImeError::LexiconCorrupted(_)));
    assert_eq!(err.error_id(), "E-04");

    // 3. Unsupported format_version (2 instead of 1) -> E-04.
    let mut bad_ver = original.clone();
    bad_ver[4..6].copy_from_slice(&(LEXICON_FORMAT_VERSION + 1).to_le_bytes());
    let bad_ver_path = temp.path().join("bad_version.bin");
    fs::write(&bad_ver_path, &bad_ver).expect("write bad_version");
    let err = BaseLexicon::verify_file(&bad_ver_path).expect_err("bad version must fail");
    assert!(matches!(err, ImeError::LexiconCorrupted(_)));
    assert_eq!(err.error_id(), "E-04");

    // 4. Single-bit payload tamper (SHA-256 mismatch) -> E-04.
    let mut tampered = original.clone();
    let last_idx = tampered.len() - 1;
    tampered[last_idx] ^= 0x01;
    let tampered_path = temp.path().join("tampered.bin");
    fs::write(&tampered_path, &tampered).expect("write tampered");
    let err = BaseLexicon::open(&tampered_path).expect_err("tampered payload must fail");
    assert!(matches!(err, ImeError::LexiconCorrupted(_)));
    assert_eq!(err.error_id(), "E-04");

    // 5. Truncated header -> E-04.
    let truncated_path = temp.path().join("truncated.bin");
    fs::write(&truncated_path, &original[..10]).expect("write truncated");
    let err = BaseLexicon::open(&truncated_path).expect_err("truncated file must fail");
    assert!(matches!(err, ImeError::LexiconCorrupted(_)));
    assert_eq!(err.error_id(), "E-04");
}
