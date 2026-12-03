//! Unprivileged health inspection (`pinyin_ctl status [--json]`, `C-06`).

use std::path::Path;

use pinyin_engine::BaseLexicon;
use pinyin_store::UserLexiconStore;
use serde::{Deserialize, Serialize};

use crate::ipc_client;
use crate::win_registrar::{
    is_com_x64_registered, is_com_x86_registered, is_tsf_profile_registered,
};

/// Structured health report emitted by `pinyin_ctl status --json` (`C-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub x64_registered: bool,
    pub x86_registered: bool,
    pub tsf_profile_registered: bool,
    pub server_running: bool,
    pub server_pid: Option<u32>,
    pub open_handles: Option<u32>,
    pub private_memory_bytes: Option<u64>,
    pub lexicon_sha256_valid: bool,
    pub sqlite_schema_version: Option<u32>,
}

/// Collects live registration, IPC server, base lexicon, and user store health metrics.
pub fn collect_status(install_dir: &Path, user_data_dir: &Path) -> StatusReport {
    let x64_registered = is_com_x64_registered();
    let x86_registered = is_com_x86_registered();
    let tsf_profile_registered = is_tsf_profile_registered();

    let probe = ipc_client::probe_server_health();

    let base_lexicon_path = install_dir.join("base_lexicon.bin");
    let lexicon_sha256_valid = BaseLexicon::verify_file(&base_lexicon_path).is_ok();

    let db_path = user_data_dir.join("user_lexicon.db");
    let sqlite_schema_version = if db_path.is_file() {
        UserLexiconStore::open(&db_path)
            .ok()
            .and_then(|store| store.schema_version().ok())
    } else {
        None
    };

    StatusReport {
        x64_registered,
        x86_registered,
        tsf_profile_registered,
        server_running: probe.running,
        server_pid: probe.server_pid,
        open_handles: probe.open_handles,
        private_memory_bytes: probe.private_memory_bytes,
        lexicon_sha256_valid,
        sqlite_schema_version,
    }
}

/// Formats `StatusReport` into a concise human-readable report.
pub fn format_human_status(report: &StatusReport) -> String {
    let pid = report
        .server_pid
        .map(|p| p.to_string())
        .unwrap_or_else(|| "n/a".into());
    let handles = report
        .open_handles
        .map(|h| h.to_string())
        .unwrap_or_else(|| "n/a".into());
    let mem = report
        .private_memory_bytes
        .map(|b| format!("{:.2} MiB ({b} bytes)", b as f64 / (1024.0 * 1024.0)))
        .unwrap_or_else(|| "n/a".into());
    let schema = report
        .sqlite_schema_version
        .map(|v| v.to_string())
        .unwrap_or_else(|| "not initialized".into());

    format!(
        "PinyinInput Status\n\
         - COM x64 registered:      {}\n\
         - COM x86 registered:      {}\n\
         - TSF profile registered:  {}\n\
         - Server running:          {}\n\
         - Server PID:              {pid}\n\
         - Open OS handles:         {handles}\n\
         - Private memory:          {mem}\n\
         - Base lexicon SHA-256:    {}\n\
         - User DB schema version:  {schema}",
        report.x64_registered,
        report.x86_registered,
        report.tsf_profile_registered,
        report.server_running,
        if report.lexicon_sha256_valid {
            "valid"
        } else {
            "invalid/missing"
        }
    )
}
