//! Bounded rotating local log appender (`<= 5 MiB x 3`) under `%LOCALAPPDATA%\PinyinIme\logs\` (`B.1`, `B.4`, `B.7`).
//!
//! Privacy guarantee (`TB-3` / `B.7 #6`): release logs NEVER record typed ASCII,
//! preedit strings, candidate text, or committed phrases.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// Maximum size in bytes of a single log file (`5 MiB`).
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum number of retained log files (`server.log`, `server.log.1`, `server.log.2`).
pub const MAX_LOG_FILES: usize = 3;

/// Size-capped rotating writer enforcing `<= MAX_LOG_FILE_BYTES` x `MAX_LOG_FILES`.
pub struct BoundedRotatingFile {
    path: PathBuf,
    max_bytes: u64,
    max_files: usize,
    inner: Mutex<FileState>,
}

struct FileState {
    file: Option<File>,
    written: u64,
}

impl BoundedRotatingFile {
    pub fn open(dir: &Path, filename: &str, max_bytes: u64, max_files: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(filename);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1024),
            max_files: max_files.max(1),
            inner: Mutex::new(FileState {
                file: Some(file),
                written,
            }),
        })
    }

    fn rotate_locked(&self, state: &mut FileState) -> io::Result<()> {
        if let Some(ref mut f) = state.file {
            let _ = f.flush();
        }
        // Close active file handle before renaming on Windows.
        state.file = None;

        // Shift older archives: .(max_files-2) -> .(max_files-1), ..., active -> .1
        for idx in (1..self.max_files).rev() {
            let dst = rotated_path(&self.path, idx);
            let src = if idx == 1 {
                self.path.clone()
            } else {
                rotated_path(&self.path, idx - 1)
            };
            if dst.exists() {
                let _ = fs::remove_file(&dst);
            }
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }

        let fresh = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        state.file = Some(fresh);
        state.written = 0;
        Ok(())
    }
}

fn rotated_path(base: &Path, idx: usize) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{idx}"));
    PathBuf::from(name)
}

impl Write for BoundedRotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}

impl Write for &BoundedRotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.written.saturating_add(buf.len() as u64) > self.max_bytes {
            let _ = self.rotate_locked(&mut state);
        }
        if state.file.is_none() {
            state.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
            );
        }
        let n = state.file.as_mut().unwrap().write(buf)?;
        state.written = state.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut f) = state.file {
            f.flush()?;
        }
        Ok(())
    }
}

/// Initializes non-blocking rotating local logging under `logs_dir/server.log`.
/// Returns `None` if initialization fails (logging never blocks IME startup).
pub fn init_server_logging(logs_dir: &Path) -> Option<WorkerGuard> {
    let writer = BoundedRotatingFile::open(logs_dir, "server.log", MAX_LOG_FILE_BYTES, MAX_LOG_FILES)
        .ok()?;
    let (non_blocking, guard) = tracing_appender::non_blocking(writer);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(non_blocking)
        .try_init();

    Some(guard)
}
