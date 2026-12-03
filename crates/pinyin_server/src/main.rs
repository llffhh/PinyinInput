//! Per-user Medium-Integrity `pinyin_server.exe` entry point (`C-02`, `INV-09`, `INV-10`).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use pinyin_engine::{BaseLexicon, PinyinEngine};
use pinyin_protocol::ImeError;
use pinyin_server::logging::init_server_logging;
use pinyin_server::pipe::run_pipe_server;
use pinyin_server::security::{current_user_sid, ensure_medium_integrity};
use pinyin_server::ui::CandidateUiHost;
use pinyin_server::ServerHandler;
use pinyin_store::UserLexiconStore;
use tracing::{error, info, warn};

fn resolve_program_files_dir() -> PathBuf {
    env::var_os("PROGRAMFILES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("PinyinIme")
}

fn resolve_user_data_dir() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("PinyinIme")
}

fn run() -> Result<(), ImeError> {
    // 1. Medium Integrity Guard (INV-09): refuse to run elevated (>= High Integrity).
    ensure_medium_integrity()?;

    let program_dir = resolve_program_files_dir();
    let user_data_dir = resolve_user_data_dir();
    let logs_dir = user_data_dir.join("logs");

    if let Err(err) = fs::create_dir_all(&user_data_dir) {
        eprintln!("pinyin_server: warning: unable to create user data dir: {err}");
    }

    // 2. Bounded rotating local logging (<= 5 MiB x 3, zero keystroke/PII logging).
    let _log_guard = init_server_logging(&logs_dir);

    let user_sid = current_user_sid()?;
    let base_lexicon_path = program_dir.join("base_lexicon.bin");
    let user_db_path = user_data_dir.join("user_lexicon.db");
    let config_path = user_data_dir.join("config.toml");

    // 3. Load and verify immutable BaseLexicon (SHA-256 verified before mmap, E-04).
    let base_lexicon = Arc::new(BaseLexicon::open(&base_lexicon_path)?);

    // 4. Open local per-user SQLite WAL store; degrade gracefully to read-only BaseLexicon on E-05.
    let user_store = match UserLexiconStore::open(&user_db_path) {
        Ok(store) => Some(Arc::new(store)),
        Err(ImeError::StorageSchemaMismatch(msg)) => {
            error!(
                error_id = "E-06",
                "user_lexicon.db schema mismatch; preserving DB untouched and degrading to read-only"
            );
            warn!("schema mismatch detail: {msg}");
            None
        }
        Err(err) => {
            warn!(
                error_id = err.error_id(),
                "failed to open user_lexicon.db; degrading to read-only base lexicon"
            );
            None
        }
    };

    let engine = Arc::new(PinyinEngine::new(base_lexicon, user_store.clone()));
    let handler = Arc::new(ServerHandler::new(engine, user_store, config_path)?);

    // 5. Start headless-safe Direct2D floating candidate bar UI host.
    let ui_host = CandidateUiHost::start();
    handler.set_ui_sink(Arc::clone(&ui_host) as _);

    info!(pid = std::process::id(), "pinyin_server initialized");

    // 6. Run ACL-hardened per-user Named Pipe server loop until graceful Shutdown.
    let server_res = run_pipe_server(&user_sid, Arc::clone(&handler));

    // 7. Deterministic cleanup of UI window & worker threads before exit.
    ui_host.shutdown();

    server_res
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("pinyin_server error ({}): {err}", err.error_id());
            ExitCode::FAILURE
        }
    }
}
