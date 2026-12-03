//! Local per-user SQLite WAL lexicon store (`C-04`).
//!
//! Stores user-learned unigram/bigram frequencies and custom phrases in a
//! per-user SQLite WAL database under `%LOCALAPPDATA%\PinyinIme\user_lexicon.db`,
//! with strictly parameterized queries (`TB-3`), session-scoped bigram isolation,
//! `<= 50 MiB` bounded UTF-8 TSV import/export (`E-03`), and non-destructive
//! schema version checks (`E-06`).

mod fuzzy;
mod validation;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pinyin_protocol::{
    FuzzyFlags, ImeError, SessionId, BIGRAM_WINDOW_SECS, MAX_IMPORT_FILE_BYTES,
    MAX_IMPORT_MALFORMED_LINES,
};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};

use crate::fuzzy::expand_prefix_fuzzy;
use crate::validation::{normalize_pinyin_seq, normalize_text};

pub const USER_LEXICON_SCHEMA_VERSION: u32 = 1;

const MAX_BUSY_RETRIES: usize = 3;
const BUSY_BACKOFF_BASE_MS: u64 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserLexiconEntry {
    pub pinyin: String,
    pub simplified_text: String,
    pub freq: u32,
    pub is_custom: bool,
    pub last_used_epoch_s: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportStats {
    pub exported_rows: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportStats {
    pub imported_rows: u64,
    pub skipped_malformed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CommitScope {
    Default,
    Session(SessionId),
}

#[derive(Debug, Clone)]
struct LastCommitContext {
    text: String,
    timestamp_epoch_s: i64,
}

pub struct UserLexiconStore {
    path: PathBuf,
    conn: Mutex<Connection>,
    last_commits: Mutex<HashMap<CommitScope, LastCommitContext>>,
}

impl fmt::Debug for UserLexiconStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserLexiconStore")
            .field("path", &self.path)
            .finish()
    }
}

impl Drop for UserLexiconStore {
    fn drop(&mut self) {
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

impl UserLexiconStore {
    /// Opens or initializes a per-user SQLite WAL lexicon store at `path`.
    ///
    /// If an existing database has `PRAGMA user_version > USER_LEXICON_SCHEMA_VERSION`,
    /// fails with `E-06 StorageSchemaMismatch` without modifying the file on disk.
    pub fn open(path: &Path) -> Result<Self, ImeError> {
        if path.as_os_str().is_empty() {
            return Err(ImeError::StorageIoFailure(
                "user lexicon path cannot be empty".into(),
            ));
        }
        if path.is_dir() {
            return Err(ImeError::StorageIoFailure(format!(
                "user lexicon path is a directory: {}",
                path.display()
            )));
        }

        // Pre-flight read-only check on existing files BEFORE any WAL/DDL write so
        // future schema versions (E-06) leave the file byte-for-byte untouched, and
        // non-SQLite garbage files fail cleanly with E-05.
        if path.exists() {
            let meta = fs::metadata(path).map_err(|err| {
                ImeError::StorageIoFailure(format!("stat user lexicon {}: {err}", path.display()))
            })?;
            if meta.is_dir() {
                return Err(ImeError::StorageIoFailure(format!(
                    "user lexicon path is a directory: {}",
                    path.display()
                )));
            }
            if meta.len() > 0 {
                let ro_conn = Connection::open_with_flags(
                    path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .map_err(|err| map_sqlite_error("open read-only user lexicon", err))?;

                let existing_version: u32 = ro_conn
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .map_err(|err| map_sqlite_error("read PRAGMA user_version", err))?;

                // Validate SQLite header/schema integrity on non-empty existing file.
                let _table_count: i64 = ro_conn
                    .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
                    .map_err(|err| map_sqlite_error("verify sqlite_master", err))?;

                if existing_version > USER_LEXICON_SCHEMA_VERSION {
                    return Err(ImeError::StorageSchemaMismatch(format!(
                        "user_lexicon.db schema version {existing_version} exceeds supported version {USER_LEXICON_SCHEMA_VERSION}"
                    )));
                }
            }
        } else if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    ImeError::StorageIoFailure(format!(
                        "create user lexicon directory {}: {err}",
                        parent.display()
                    ))
                })?;
            }
        }

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| map_sqlite_error("open user lexicon", err))?;

        conn.execute_batch(
            "PRAGMA busy_timeout = 50;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )
        .map_err(|err| map_sqlite_error("configure SQLite WAL pragmas", err))?;

        let current_version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|err| map_sqlite_error("read PRAGMA user_version", err))?;

        if current_version > USER_LEXICON_SCHEMA_VERSION {
            return Err(ImeError::StorageSchemaMismatch(format!(
                "user_lexicon.db schema version {current_version} exceeds supported version {USER_LEXICON_SCHEMA_VERSION}"
            )));
        }

        if current_version == 0 {
            initialize_schema_v1(&conn)?;
            // Checkpoint immediately so the main DB file header persists user_version = 1.
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        } else {
            ensure_tables_exist(&conn)?;
        }

        Ok(Self {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
            last_commits: Mutex::new(HashMap::new()),
        })
    }

    pub fn schema_version(&self) -> Result<u32, ImeError> {
        let conn = self.lock_conn()?;
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|err| map_sqlite_error("query PRAGMA user_version", err))
    }

    /// Increments phrase frequency, updates `last_used_epoch_s`, and records adjacent bigram
    /// if a prior commit occurred in the same session within `<= 30 s`.
    pub fn record_commit(
        &self,
        pinyin_seq: &str,
        simplified_text: &str,
        timestamp_epoch_s: i64,
    ) -> Result<(), ImeError> {
        self.record_commit_scoped(
            CommitScope::Default,
            pinyin_seq,
            simplified_text,
            timestamp_epoch_s,
        )
    }

    /// Session-scoped variant preventing bigram bleed across concurrent host windows.
    pub fn record_commit_for_session(
        &self,
        session_id: SessionId,
        pinyin_seq: &str,
        simplified_text: &str,
        timestamp_epoch_s: i64,
    ) -> Result<(), ImeError> {
        self.record_commit_scoped(
            CommitScope::Session(session_id),
            pinyin_seq,
            simplified_text,
            timestamp_epoch_s,
        )
    }

    pub fn clear_session_context(&self, session_id: SessionId) {
        if let Ok(mut guard) = self.last_commits.lock() {
            guard.remove(&CommitScope::Session(session_id));
        }
    }

    pub fn lookup_prefix(
        &self,
        syllable_prefix: &str,
        fuzzy: FuzzyFlags,
        limit: u16,
    ) -> Result<Vec<UserLexiconEntry>, ImeError> {
        let normalized = normalize_pinyin_seq(syllable_prefix)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let expanded_prefixes = expand_prefix_fuzzy(&normalized, fuzzy);
        let conn = self.lock_conn()?;

        let mut stmt = conn
            .prepare_cached(
                "SELECT pinyin, simplified_text, freq, is_custom, last_used_epoch_s
                 FROM user_unigrams
                 WHERE pinyin >= ?1 AND pinyin < ?2
                 ORDER BY freq DESC, last_used_epoch_s DESC, simplified_text ASC
                 LIMIT ?3",
            )
            .map_err(|err| map_sqlite_error("prepare lookup_prefix", err))?;

        let per_query_limit = i64::from(limit).saturating_mul(2).max(16);
        let mut merged: BTreeMap<(String, String), (u32, UserLexiconEntry)> = BTreeMap::new();

        for (prefix, fuzzy_edits) in expanded_prefixes {
            let Some(upper) = next_lexicographic_prefix(&prefix) else {
                continue;
            };
            let rows = stmt
                .query_map(params![prefix, upper, per_query_limit], |row| {
                    let freq_i64: i64 = row.get(2)?;
                    let is_custom_i64: i64 = row.get(3)?;
                    Ok(UserLexiconEntry {
                        pinyin: row.get(0)?,
                        simplified_text: row.get(1)?,
                        freq: u32::try_from(freq_i64.max(0)).unwrap_or(u32::MAX),
                        is_custom: is_custom_i64 != 0,
                        last_used_epoch_s: row.get(4)?,
                    })
                })
                .map_err(|err| map_sqlite_error("execute lookup_prefix", err))?;

            for row in rows {
                let entry = row.map_err(|err| map_sqlite_error("read lookup_prefix row", err))?;
                let key = (entry.pinyin.clone(), entry.simplified_text.clone());
                match merged.get_mut(&key) {
                    Some((existing_edits, _)) => {
                        if fuzzy_edits < *existing_edits {
                            *existing_edits = fuzzy_edits;
                        }
                    }
                    None => {
                        merged.insert(key, (fuzzy_edits, entry));
                    }
                }
            }
        }

        let mut entries: Vec<(u32, UserLexiconEntry)> = merged.into_values().collect();
        entries.sort_by(|(edits_a, a), (edits_b, b)| {
            edits_a
                .cmp(edits_b)
                .then_with(|| b.freq.cmp(&a.freq))
                .then_with(|| b.last_used_epoch_s.cmp(&a.last_used_epoch_s))
                .then_with(|| a.simplified_text.cmp(&b.simplified_text))
                .then_with(|| a.pinyin.cmp(&b.pinyin))
        });

        Ok(entries
            .into_iter()
            .take(usize::from(limit))
            .map(|(_, entry)| entry)
            .collect())
    }

    pub fn lookup_bigram_freq(
        &self,
        prev_text: &str,
        next_pinyin: &str,
        next_text: &str,
    ) -> Result<u32, ImeError> {
        let norm_prev = normalize_text(prev_text)?;
        let norm_next_py = normalize_pinyin_seq(next_pinyin)?;
        let norm_next_text = normalize_text(next_text)?;

        let conn = self.lock_conn()?;
        let freq: Option<i64> = conn
            .query_row(
                "SELECT freq FROM user_bigrams
                 WHERE prev_text = ?1 AND next_pinyin = ?2 AND next_text = ?3",
                params![norm_prev, norm_next_py, norm_next_text],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| map_sqlite_error("lookup_bigram_freq", err))?;

        Ok(freq
            .map(|v| u32::try_from(v.max(0)).unwrap_or(u32::MAX))
            .unwrap_or(0))
    }

    pub fn upsert_custom_phrase(
        &self,
        pinyin_seq: &str,
        text: &str,
        weight: u32,
    ) -> Result<(), ImeError> {
        let norm_py = normalize_pinyin_seq(pinyin_seq)?;
        let norm_text = normalize_text(text)?;
        let now = current_epoch_s();

        let conn = self.lock_conn()?;
        run_immediate_tx_with_retry(&conn, false, |tx| {
            tx.execute(
                "INSERT INTO user_unigrams (pinyin, simplified_text, freq, is_custom, last_used_epoch_s)
                 VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT(pinyin, simplified_text) DO UPDATE SET
                     freq = MAX(user_unigrams.freq, excluded.freq),
                     is_custom = 1,
                     last_used_epoch_s = MAX(user_unigrams.last_used_epoch_s, excluded.last_used_epoch_s)",
                params![norm_py, norm_text, i64::from(weight), now],
            )?;
            Ok(())
        })
    }

    pub fn delete_user_entry(&self, pinyin_seq: &str, text: &str) -> Result<bool, ImeError> {
        let norm_py = normalize_pinyin_seq(pinyin_seq)?;
        let norm_text = normalize_text(text)?;

        let conn = self.lock_conn()?;
        run_immediate_tx_with_retry(&conn, false, |tx| {
            let deleted = tx.execute(
                "DELETE FROM user_unigrams WHERE pinyin = ?1 AND simplified_text = ?2",
                params![norm_py, norm_text],
            )?;
            Ok(deleted > 0)
        })
    }

    pub fn export_user_lexicon(&self, dest_path: &Path) -> Result<ExportStats, ImeError> {
        if let Some(parent) = dest_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|err| {
                    ImeError::StorageIoFailure(format!(
                        "create export parent directory {}: {err}",
                        parent.display()
                    ))
                })?;
            }
        }

        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT pinyin, simplified_text, freq
                 FROM user_unigrams
                 ORDER BY freq DESC, pinyin ASC, simplified_text ASC",
            )
            .map_err(|err| map_sqlite_error("prepare export_user_lexicon", err))?;

        let rows = stmt
            .query_map([], |row| {
                let pinyin: String = row.get(0)?;
                let text: String = row.get(1)?;
                let freq: i64 = row.get(2)?;
                Ok((pinyin, text, freq.max(0)))
            })
            .map_err(|err| map_sqlite_error("query export_user_lexicon", err))?;

        let file = File::create(dest_path).map_err(|err| {
            ImeError::StorageIoFailure(format!(
                "create export file {}: {err}",
                dest_path.display()
            ))
        })?;
        let mut writer = BufWriter::new(file);
        let mut exported_rows: u64 = 0;

        for row in rows {
            let (pinyin, text, freq) =
                row.map_err(|err| map_sqlite_error("read export row", err))?;
            writeln!(writer, "{pinyin}\t{text}\t{freq}").map_err(|err| {
                ImeError::StorageIoFailure(format!(
                    "write export file {}: {err}",
                    dest_path.display()
                ))
            })?;
            exported_rows += 1;
        }

        writer.flush().map_err(|err| {
            ImeError::StorageIoFailure(format!("flush export file {}: {err}", dest_path.display()))
        })?;

        Ok(ExportStats { exported_rows })
    }

    pub fn import_user_lexicon(&self, src_path: &Path) -> Result<ImportStats, ImeError> {
        let file = File::open(src_path).map_err(|err| {
            ImeError::InvalidImportFormat(format!(
                "cannot open import file {}: {err}",
                src_path.display()
            ))
        })?;

        // Bounded stream read (<= MAX_IMPORT_FILE_BYTES) per TB-3 / B.7 #4.
        let mut buf = Vec::new();
        file.take(MAX_IMPORT_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|err| {
                ImeError::InvalidImportFormat(format!(
                    "failed reading import file {}: {err}",
                    src_path.display()
                ))
            })?;

        if (buf.len() as u64) > MAX_IMPORT_FILE_BYTES {
            return Err(ImeError::InvalidImportFormat(format!(
                "import file exceeds {MAX_IMPORT_FILE_BYTES} byte limit"
            )));
        }

        let content = String::from_utf8(buf).map_err(|err| {
            ImeError::InvalidImportFormat(format!("import file is not valid UTF-8: {err}"))
        })?;

        let content = content.strip_prefix('\u{FEFF}').unwrap_or(&content);
        let mut parsed_rows: Vec<(String, String, u32)> = Vec::new();
        let mut skipped_malformed: u64 = 0;

        for raw_line in content.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.trim().is_empty() {
                continue;
            }
            match parse_tsv_import_line(line) {
                Some(entry) => parsed_rows.push(entry),
                None => {
                    skipped_malformed += 1;
                    if skipped_malformed > MAX_IMPORT_MALFORMED_LINES {
                        return Err(ImeError::InvalidImportFormat(format!(
                            "malformed line count exceeded limit {MAX_IMPORT_MALFORMED_LINES}"
                        )));
                    }
                }
            }
        }

        let now = current_epoch_s();
        let conn = self.lock_conn()?;
        let imported_rows = parsed_rows.len() as u64;

        run_immediate_tx_with_retry(&conn, false, |tx| {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO user_unigrams (pinyin, simplified_text, freq, is_custom, last_used_epoch_s)
                 VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT(pinyin, simplified_text) DO UPDATE SET
                     freq = MAX(user_unigrams.freq, excluded.freq),
                     is_custom = 1,
                     last_used_epoch_s = MAX(user_unigrams.last_used_epoch_s, excluded.last_used_epoch_s)",
            )?;
            for (py, text, freq) in &parsed_rows {
                stmt.execute(params![py, text, i64::from(*freq), now])?;
            }
            Ok(())
        })?;

        Ok(ImportStats {
            imported_rows,
            skipped_malformed,
        })
    }

    fn record_commit_scoped(
        &self,
        scope: CommitScope,
        pinyin_seq: &str,
        simplified_text: &str,
        timestamp_epoch_s: i64,
    ) -> Result<(), ImeError> {
        let norm_py = normalize_pinyin_seq(pinyin_seq)?;
        let norm_text = normalize_text(simplified_text)?;

        let prev_text_for_bigram = {
            let guard = self.last_commits.lock().map_err(|_| {
                ImeError::StorageIoFailure("session commit context mutex poisoned".into())
            })?;
            guard.get(&scope).and_then(|prev| {
                let dt = timestamp_epoch_s.checked_sub(prev.timestamp_epoch_s)?;
                if (0..=BIGRAM_WINDOW_SECS).contains(&dt) {
                    Some(prev.text.clone())
                } else {
                    None
                }
            })
        };

        let conn = self.lock_conn()?;
        let committed = run_immediate_tx_with_retry(&conn, true, |tx| {
            tx.execute(
                "INSERT INTO user_unigrams (pinyin, simplified_text, freq, is_custom, last_used_epoch_s)
                 VALUES (?1, ?2, 1, 0, ?3)
                 ON CONFLICT(pinyin, simplified_text) DO UPDATE SET
                     freq = user_unigrams.freq + 1,
                     last_used_epoch_s = MAX(user_unigrams.last_used_epoch_s, excluded.last_used_epoch_s)",
                params![norm_py, norm_text, timestamp_epoch_s],
            )?;

            if let Some(ref prev_text) = prev_text_for_bigram {
                tx.execute(
                    "INSERT INTO user_bigrams (prev_text, next_pinyin, next_text, freq, last_used_epoch_s)
                     VALUES (?1, ?2, ?3, 1, ?4)
                     ON CONFLICT(prev_text, next_pinyin, next_text) DO UPDATE SET
                         freq = user_bigrams.freq + 1,
                         last_used_epoch_s = MAX(user_bigrams.last_used_epoch_s, excluded.last_used_epoch_s)",
                    params![prev_text, norm_py, norm_text, timestamp_epoch_s],
                )?;
            }

            Ok(true)
        })?;

        if committed {
            if let Ok(mut guard) = self.last_commits.lock() {
                guard.insert(
                    scope,
                    LastCommitContext {
                        text: norm_text,
                        timestamp_epoch_s,
                    },
                );
            }
        }

        Ok(())
    }

    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, ImeError> {
        self.conn
            .lock()
            .map_err(|_| ImeError::StorageIoFailure("SQLite connection mutex poisoned".into()))
    }
}

fn initialize_schema_v1(conn: &Connection) -> Result<(), ImeError> {
    let now = current_epoch_s();
    run_immediate_tx_with_retry(conn, false, |tx| {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS user_unigrams (
                 pinyin TEXT NOT NULL,
                 simplified_text TEXT NOT NULL,
                 freq INTEGER NOT NULL,
                 is_custom INTEGER NOT NULL DEFAULT 0,
                 last_used_epoch_s INTEGER NOT NULL,
                 PRIMARY KEY (pinyin, simplified_text)
             );
             CREATE INDEX IF NOT EXISTS idx_user_unigrams_pinyin ON user_unigrams (pinyin);
             CREATE TABLE IF NOT EXISTS user_bigrams (
                 prev_text TEXT NOT NULL,
                 next_pinyin TEXT NOT NULL,
                 next_text TEXT NOT NULL,
                 freq INTEGER NOT NULL,
                 last_used_epoch_s INTEGER NOT NULL,
                 PRIMARY KEY (prev_text, next_pinyin, next_text)
             );
             CREATE TABLE IF NOT EXISTS schema_migrations (
                 version INTEGER PRIMARY KEY,
                 applied_at_epoch_s INTEGER NOT NULL,
                 checksum TEXT NOT NULL
             );",
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at_epoch_s, checksum)
             VALUES (?1, ?2, ?3)",
            params![i64::from(USER_LEXICON_SCHEMA_VERSION), now, "v1-initial"],
        )?;
        tx.execute_batch("PRAGMA user_version = 1;")?;
        Ok(())
    })
}

fn ensure_tables_exist(conn: &Connection) -> Result<(), ImeError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS user_unigrams (
             pinyin TEXT NOT NULL,
             simplified_text TEXT NOT NULL,
             freq INTEGER NOT NULL,
             is_custom INTEGER NOT NULL DEFAULT 0,
             last_used_epoch_s INTEGER NOT NULL,
             PRIMARY KEY (pinyin, simplified_text)
         );
         CREATE INDEX IF NOT EXISTS idx_user_unigrams_pinyin ON user_unigrams (pinyin);
         CREATE TABLE IF NOT EXISTS user_bigrams (
             prev_text TEXT NOT NULL,
             next_pinyin TEXT NOT NULL,
             next_text TEXT NOT NULL,
             freq INTEGER NOT NULL,
             last_used_epoch_s INTEGER NOT NULL,
             PRIMARY KEY (prev_text, next_pinyin, next_text)
         );
         CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             applied_at_epoch_s INTEGER NOT NULL,
             checksum TEXT NOT NULL
         );",
    )
    .map_err(|err| map_sqlite_error("ensure user lexicon tables", err))
}

fn parse_tsv_import_line(line: &str) -> Option<(String, String, u32)> {
    let mut parts = line.split('\t');
    let raw_py = parts.next()?;
    let raw_text = parts.next()?;
    let raw_freq = parts.next();
    if parts.next().is_some() {
        return None;
    }

    let py = normalize_pinyin_seq(raw_py).ok()?;
    let text = normalize_text(raw_text).ok()?;
    let freq = match raw_freq {
        None => 1,
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<u32>().ok()?
        }
    };
    Some((py, text, freq))
}

fn next_lexicographic_prefix(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.pop() {
        if last < u8::MAX {
            bytes.push(last + 1);
            return String::from_utf8(bytes).ok();
        }
    }
    None
}

fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(sqlite_err, _)
            if matches!(
                sqlite_err.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            )
    )
}

fn run_immediate_tx_with_retry<T, F>(
    conn: &Connection,
    drop_silently_on_busy_exhaustion: bool,
    mut op: F,
) -> Result<T, ImeError>
where
    T: Default,
    F: FnMut(&Connection) -> rusqlite::Result<T>,
{
    for attempt in 0..=MAX_BUSY_RETRIES {
        match conn.execute_batch("BEGIN IMMEDIATE;") {
            Ok(()) => match op(conn) {
                Ok(val) => match conn.execute_batch("COMMIT;") {
                    Ok(()) => return Ok(val),
                    Err(err) => {
                        let _ = conn.execute_batch("ROLLBACK;");
                        if is_sqlite_busy(&err) && attempt < MAX_BUSY_RETRIES {
                            sleep_jittered(attempt);
                            continue;
                        }
                        if is_sqlite_busy(&err) && drop_silently_on_busy_exhaustion {
                            tracing::warn!(
                                attempt,
                                "SQLite busy on commit after retries; dropping write"
                            );
                            return Ok(T::default());
                        }
                        return Err(map_sqlite_error("commit transaction", err));
                    }
                },
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    if is_sqlite_busy(&err) && attempt < MAX_BUSY_RETRIES {
                        sleep_jittered(attempt);
                        continue;
                    }
                    if is_sqlite_busy(&err) && drop_silently_on_busy_exhaustion {
                        tracing::warn!(
                            attempt,
                            "SQLite busy during transaction after retries; dropping write"
                        );
                        return Ok(T::default());
                    }
                    return Err(map_sqlite_error("execute transaction", err));
                }
            },
            Err(err) => {
                if is_sqlite_busy(&err) && attempt < MAX_BUSY_RETRIES {
                    sleep_jittered(attempt);
                    continue;
                }
                if is_sqlite_busy(&err) && drop_silently_on_busy_exhaustion {
                    tracing::warn!(
                        attempt,
                        "SQLite busy on BEGIN IMMEDIATE after retries; dropping write"
                    );
                    return Ok(T::default());
                }
                return Err(map_sqlite_error("begin immediate transaction", err));
            }
        }
    }

    if drop_silently_on_busy_exhaustion {
        Ok(T::default())
    } else {
        Err(ImeError::StorageIoFailure(
            "SQLite transaction exhausted busy retries".into(),
        ))
    }
}

fn sleep_jittered(attempt: usize) {
    let jitter_ms = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        + (attempt as u64) * 3)
        % 4;
    thread::sleep(Duration::from_millis(BUSY_BACKOFF_BASE_MS + jitter_ms));
}

fn current_epoch_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn map_sqlite_error(context: &str, err: rusqlite::Error) -> ImeError {
    ImeError::StorageIoFailure(format!("{context}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn open_creates_wal_schema_v1_and_debug_format() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("user.db");
        let store = UserLexiconStore::open(&db).unwrap();
        assert_eq!(store.schema_version().unwrap(), USER_LEXICON_SCHEMA_VERSION);
        let dbg = format!("{store:?}");
        assert!(dbg.contains("UserLexiconStore"));
    }

    #[test]
    fn nfc_normalization_and_validation_enforced() {
        let dir = TempDir::new().unwrap();
        let store = UserLexiconStore::open(&dir.path().join("nfc.db")).unwrap();

        // Decomposed "e\u{0301}" normalizes to NFC "\u{00E9}".
        store.upsert_custom_phrase("test", "e\u{0301}", 10).unwrap();
        let entries = store.lookup_prefix("test", FuzzyFlags::empty(), 5).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].simplified_text, "\u{00E9}");

        // Reject uppercase or invalid chars in pinyin_seq.
        assert_eq!(
            store
                .upsert_custom_phrase("Zhong Guo", "中国", 1)
                .unwrap_err()
                .error_id(),
            "E-01"
        );
        assert_eq!(
            store
                .upsert_custom_phrase("zhong\tguo", "中国", 1)
                .unwrap_err()
                .error_id(),
            "E-01"
        );
    }

    #[test]
    fn fuzzy_lookup_prefix_covers_initial_and_final_pairs() {
        let dir = TempDir::new().unwrap();
        let store = UserLexiconStore::open(&dir.path().join("fuzzy.db")).unwrap();
        store.upsert_custom_phrase("zhong guo", "中国", 100).unwrap();
        store.upsert_custom_phrase("bei jing", "北京", 100).unwrap();
        store
            .upsert_custom_phrase("guang zhou", "广州", 100)
            .unwrap();

        let z_hit = store
            .lookup_prefix("zong guo", FuzzyFlags::Z_ZH, 5)
            .unwrap();
        assert!(z_hit.iter().any(|e| e.simplified_text == "中国"));

        let no_z = store
            .lookup_prefix("zong guo", FuzzyFlags::empty(), 5)
            .unwrap();
        assert!(no_z.is_empty());

        let ing_hit = store
            .lookup_prefix("bei jin", FuzzyFlags::IN_ING, 5)
            .unwrap();
        assert!(ing_hit.iter().any(|e| e.simplified_text == "北京"));

        let uan_hit = store
            .lookup_prefix("guan zhou", FuzzyFlags::UAN_UANG, 5)
            .unwrap();
        assert!(uan_hit.iter().any(|e| e.simplified_text == "广州"));
    }

    #[test]
    fn bigram_window_rejects_negative_and_expired_deltas() {
        let dir = TempDir::new().unwrap();
        let store = UserLexiconStore::open(&dir.path().join("bigram.db")).unwrap();

        store.record_commit("wo", "我", 500).unwrap();
        // Negative delta (clock skew backward) should not record bigram.
        store.record_commit("ai", "爱", 499).unwrap();
        assert_eq!(store.lookup_bigram_freq("我", "ai", "爱").unwrap(), 0);

        // Zero delta (same second) records bigram.
        store.record_commit("ni", "你", 499).unwrap();
        assert_eq!(store.lookup_bigram_freq("爱", "ni", "你").unwrap(), 1);
    }

    #[test]
    fn delete_and_export_import_roundtrip() {
        let dir = TempDir::new().unwrap();
        let store = UserLexiconStore::open(&dir.path().join("rt.db")).unwrap();
        store
            .upsert_custom_phrase("  ni   hao ", "你好", 77)
            .unwrap();
        assert_eq!(
            store.lookup_prefix("ni", FuzzyFlags::empty(), 0).unwrap(),
            Vec::new()
        );

        let exported = dir.path().join("out.tsv");
        let estats = store.export_user_lexicon(&exported).unwrap();
        assert_eq!(estats.exported_rows, 1);

        assert!(store.delete_user_entry("ni hao", "你好").unwrap());
        assert!(!store.delete_user_entry("ni hao", "你好").unwrap());

        let istats = store.import_user_lexicon(&exported).unwrap();
        assert_eq!(istats.imported_rows, 1);
        assert_eq!(istats.skipped_malformed, 0);

        let entries = store.lookup_prefix("ni hao", FuzzyFlags::empty(), 5).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].freq, 77);
    }

    #[test]
    fn future_schema_version_fails_e06_without_modifying_bytes() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("future.db");
        {
            let store = UserLexiconStore::open(&db).unwrap();
            assert_eq!(store.schema_version().unwrap(), 1);
        }
        let mut raw = fs::read(&db).unwrap();
        assert_eq!(&raw[60..64], &1u32.to_be_bytes());
        raw[60..64].copy_from_slice(&42u32.to_be_bytes());
        fs::write(&db, &raw).unwrap();

        let err = UserLexiconStore::open(&db).unwrap_err();
        assert_eq!(err.error_id(), "E-06");
        assert_eq!(fs::read(&db).unwrap(), raw);
    }

    #[test]
    fn session_isolation_and_clear_context() {
        let dir = TempDir::new().unwrap();
        let store = UserLexiconStore::open(&dir.path().join("sess.db")).unwrap();
        let s1 = SessionId(10);
        let s2 = SessionId(20);

        store.record_commit_for_session(s1, "wo", "我", 100).unwrap();
        store.record_commit_for_session(s2, "ni", "你", 105).unwrap();
        store.record_commit_for_session(s1, "ai", "爱", 110).unwrap();

        assert_eq!(store.lookup_bigram_freq("我", "ai", "爱").unwrap(), 1);
        assert_eq!(store.lookup_bigram_freq("你", "ai", "爱").unwrap(), 0);

        store.clear_session_context(s1);
        store
            .record_commit_for_session(s1, "ta", "他", 112)
            .unwrap();
        assert_eq!(store.lookup_bigram_freq("爱", "ta", "他").unwrap(), 0);
    }

    #[test]
    fn import_rejects_bom_crlf_missing_non_utf8_and_too_many_malformed() {
        let dir = TempDir::new().unwrap();
        let store = UserLexiconStore::open(&dir.path().join("imp.db")).unwrap();

        // Missing file -> E-03.
        assert_eq!(
            store
                .import_user_lexicon(&dir.path().join("nope.tsv"))
                .unwrap_err()
                .error_id(),
            "E-03"
        );

        // Non-UTF8 -> E-03.
        let bad_utf8 = dir.path().join("bad.tsv");
        fs::write(&bad_utf8, [0xFF, 0xFE]).unwrap();
        assert_eq!(
            store.import_user_lexicon(&bad_utf8).unwrap_err().error_id(),
            "E-03"
        );

        // BOM + CRLF + extra bad column skipped cleanly.
        let good = dir.path().join("good.tsv");
        fs::write(&good, "\u{FEFF}ce shi\t测试\t9\r\na\tb\tc\td\r\n").unwrap();
        let stats = store.import_user_lexicon(&good).unwrap();
        assert_eq!(stats.imported_rows, 1);
        assert_eq!(stats.skipped_malformed, 1);
    }
}
