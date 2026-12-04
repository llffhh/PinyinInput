//! Offline lexicon compiler CLI (`C-07`).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use pinyin_engine::{build_base_lexicon, LexiconBuildConfig, LexiconBuildStats};
use pinyin_protocol::ImeError;

#[derive(Debug, Parser)]
#[command(
    name = "lexicon_build",
    about = "Compile offline PinyinInput base_lexicon.bin"
)]
struct Args {
    #[arg(long = "pinyin-tsv")]
    pinyin_tsv: PathBuf,
    #[arg(long = "opencc-dir")]
    opencc_dir: PathBuf,
    #[arg(long = "out")]
    out_path: PathBuf,
}

fn run(args: Args) -> Result<LexiconBuildStats, ImeError> {
    let cfg = LexiconBuildConfig {
        pinyin_tsv: args.pinyin_tsv,
        opencc_dir: args.opencc_dir,
        out_path: args.out_path,
    };
    build_base_lexicon(&cfg)
}

fn format_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(stats) => {
            println!(
                "built base_lexicon.bin: entries={}, opencc_phrases={}, opencc_chars={}, bytes={}, sha256={}",
                stats.entry_count,
                stats.opencc_phrase_count,
                stats.opencc_char_count,
                stats.total_bytes,
                format_hex(&stats.sha256)
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use pinyin_engine::BaseLexicon;

    use super::*;

    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pinyin_lexicon_build_test_{}_{}",
                std::process::id(),
                id
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cli_args_parse_and_build_valid_lexicon() {
        let dir = TestDir::new();
        let tsv = dir.0.join("pinyin.tsv");
        let opencc = dir.0.join("opencc");
        let out = dir.0.join("base_lexicon.bin");
        fs::create_dir_all(&opencc).unwrap();
        fs::write(&tsv, "中国\tzhong guo\t100000\n").unwrap();
        fs::write(opencc.join("STPhrases.txt"), "中国\t中國\n").unwrap();
        fs::write(opencc.join("STCharacters.txt"), "国\t國\n").unwrap();

        let args = Args::try_parse_from([
            "lexicon_build",
            "--pinyin-tsv",
            tsv.to_str().unwrap(),
            "--opencc-dir",
            opencc.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ])
        .unwrap();

        let stats = run(args).unwrap();
        assert_eq!(stats.entry_count, 1);
        assert_eq!(stats.opencc_phrase_count, 1);
        assert_eq!(stats.opencc_char_count, 1);
        assert_eq!(format_hex(&stats.sha256).len(), 64);
        assert_eq!(BaseLexicon::verify_file(&out).unwrap(), stats.sha256);
    }

    #[test]
    fn cli_returns_error_on_missing_input() {
        let dir = TestDir::new();
        let args = Args {
            pinyin_tsv: dir.0.join("missing.tsv"),
            opencc_dir: dir.0.join("opencc"),
            out_path: dir.0.join("out.bin"),
        };
        let err = run(args).unwrap_err();
        assert_eq!(err.error_id(), "E-04");
    }
}
