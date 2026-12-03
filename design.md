# Design — PinyinInput (Windows 11 Native Rust TSF IME)

> **Workflow:** Standard SDLC — Phase 1 (The Architect — Combined Contracts & Blueprint)  
> **Scope:** Defines *what* **PinyinInput** (a 100% offline Windows 11 native Rust TSF replacement for Google Pinyin 2.7) must do (Section A — Contracts) and *where* its component, runtime, storage, and trust boundaries lie (Section B — Blueprint). Internal file layouts and implementation pseudocode are intentionally excluded so Phase 2 Coders choose the *how* within these locked boundaries.

---

# Section A — Contracts

## A.1 Requirement-to-Contract Traceability

| Req ID | User Requirement | Contract Clauses |
|---|---|---|
| **REQ-1** | Native Windows 11 System IME (TSF DLL + installer/settings `.exe`) integrated into the Windows language bar across 64-bit, 32-bit, elevated, and UWP/AppContainer apps | `C-01`, `C-02`, `C-06`, `C-07` |
| **REQ-2** | Sentence & phrase Pinyin conversion (full Pinyin + shorthand/jianpin, e.g., `"zg"` → `"中国"`) | `C-03` |
| **REQ-3** | Simplified/Traditional toggle (`简/繁`) + `Shift` key CN/EN switching | `C-01`, `C-03`, `C-05` |
| **REQ-4** | Local user dictionary learning (remembers frequent words & custom phrases locally) | `C-04`, `C-05` |
| **REQ-5** | Fuzzy Pinyin (`模糊音`, e.g., `z/zh`, `c/ch`, `s/sh`, `n/l`, `r/l`, `f/h`, `k/g`, `an/ang`, `en/eng`, `in/ing`, `ian/iang`, `uan/uang`) | `C-03`, `C-05` |
| **REQ-6** | Bundled open-source offline dictionary + 100% offline operation (no cloud daemon, no elevated background process, no handle leaks) | `C-02`, `C-03`, `C-04`, `C-07` |

---

## A.2 Workspace Crate Boundaries & Public API Signatures

The Rust workspace exposes the following public crate boundaries. Phase 1.5 acceptance tests target these exact crate names, types, traits, and function/CLI signatures.

| Workspace Crate | Crate Kind | Owns Contract Clauses | Role |
|---|---|---|---|
| `pinyin_protocol` | `lib` | `C-02`, `C-05`, `E-01`–`E-12` | Shared domain types, closed `ImeError`, bounded IPC wire framing, SID pipe naming, `AppConfig` validation & atomic persistence |
| `pinyin_store` | `lib` | `C-04` | Embedded SQLite WAL local user lexicon store, unigram/bigram learning, custom phrases, atomic TSV import/export |
| `pinyin_engine` | `lib` | `C-03`, `C-07` | Immutable mmap `BaseLexicon` loader (SHA-256 verified), syllable-lattice Pinyin converter, OpenCC S2T converter, deterministic lexicon compiler library |
| `lexicon_build` | `bin` | `C-07` | Build-time CLI compiling Apache-2.0 source dictionaries into `base_lexicon.bin` |
| `pinyin_server` | `lib` + `bin` | `C-02` (server), `C-01`–`C-05` integration | Per-user Medium-Integrity IPC server, session router, Direct2D candidate bar UI host, RAII handle lifecycle |
| `pinyin_tsf` | `rlib` + `cdylib` | `C-01` | Thin in-proc COM/TSF DLL (`x86_64` & `i686`), key/composition/mode state machine, `50 ms` fail-open IPC client |
| `pinyin_ctl` | `lib` + `bin` | `C-06` | Installer/uninstaller (UAC elevated), health `status`, `import-dict`/`export-dict`, native settings UI |

### Shared Contract Types & Error Taxonomy (`pinyin_protocol`)

```rust
pub const PROTOCOL_VERSION: u16 = 1;
pub const CONFIG_SCHEMA_VERSION: u32 = 1;
pub const MAX_IPC_FRAME_BYTES: usize = 65_536;
pub const IPC_TIMEOUT_MS: u64 = 50;
pub const SHIFT_TAP_MAX_MS: u64 = 500;
pub const BIGRAM_WINDOW_SECS: i64 = 30;
pub const MAX_IMPORT_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_IMPORT_MALFORMED_LINES: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arch {
    X64,
    X86,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputLanguage {
    Chinese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScriptMode {
    Simplified,
    Traditional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputModeState {
    pub language: InputLanguage,
    pub script: ScriptMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub win: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEvent {
    pub vk: u16,
    pub scan_code: u16,
    pub is_key_down: bool,
    pub is_repeat: bool,
    pub modifiers: Modifiers,
    /// Monotonic event timestamp in milliseconds (enables deterministic <= 500 ms Shift tap detection).
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub dpi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub vk: u16,
    pub modifiers: Modifiers,
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
    pub struct FuzzyFlags: u16 {
        const Z_ZH     = 1 << 0;
        const C_CH     = 1 << 1;
        const S_SH     = 1 << 2;
        const N_L      = 1 << 3;
        const R_L      = 1 << 4;
        const F_H      = 1 << 5;
        const K_G      = 1 << 6;
        const AN_ANG   = 1 << 7;
        const EN_ENG   = 1 << 8;
        const IN_ING   = 1 << 9;
        const IAN_IANG = 1 << 10;
        const UAN_UANG = 1 << 11;
    }
}

impl FuzzyFlags {
    pub const DEFINED_MASK: u16 = 0x0FFF;
    /// Rejects unknown reserved bits (> 0x0FFF) with E-02 InvalidConfig.
    pub fn from_raw_checked(bits: u16) -> Result<Self, ImeError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateSource {
    UserPhrase,
    UserLearned,
    SystemSentence,
    SystemWord,
    RawAscii,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub text: String,
    pub simplified_key: String,
    pub consumed_len: usize,
    pub source: CandidateSource,
    pub score: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidatePage {
    pub preedit_segmented: String,
    pub page: u16,
    pub has_prev: bool,
    pub has_next: bool,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompositionView {
    pub preedit_raw: String,
    pub preedit_segmented: String,
    pub cursor_pos: usize,
    pub page: CandidatePage,
    pub selected_index: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum KeyAction {
    PassThrough,
    ConsumeAndUpdate(CompositionView),
    CommitAndConsume {
        text: String,
        next_composition: Option<CompositionView>,
    },
    ToggleMode(InputModeState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum ImeError {
    #[error("E-01 InvalidInput: {0}")]
    InvalidInput(String),
    #[error("E-02 InvalidConfig: {0}")]
    InvalidConfig(String),
    #[error("E-03 InvalidImportFormat: {0}")]
    InvalidImportFormat(String),
    #[error("E-04 LexiconCorrupted: {0}")]
    LexiconCorrupted(String),
    #[error("E-05 StorageIoFailure: {0}")]
    StorageIoFailure(String),
    #[error("E-06 StorageSchemaMismatch: {0}")]
    StorageSchemaMismatch(String),
    #[error("E-07 IpcUnavailable: {0}")]
    IpcUnavailable(String),
    #[error("E-08 IpcTimeout: {0}")]
    IpcTimeout(String),
    #[error("E-09 IpcProtocolViolation: {0}")]
    IpcProtocolViolation(String),
    #[error("E-10 IpcVersionMismatch: {0}")]
    IpcVersionMismatch(String),
    #[error("E-11 ElevationRequired: {0}")]
    ElevationRequired(String),
    #[error("E-12 RegistrationFailure: {0}")]
    RegistrationFailure(String),
}

impl ImeError {
    /// Returns the stable error identifier ("E-01" ..= "E-12").
    pub const fn error_id(&self) -> &'static str;
}
```

---

### `C-01`: TSF Input Session & Key Handling Interface (`pinyin_tsf`)

Handles Windows Text Services Framework keystrokes, composition editing, and mode toggles inside the host process (compiled for both `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc`).

```rust
/// Transport abstraction so TSF state machine and fail-open behavior are
/// deterministically testable without registering a COM DLL in the host OS.
pub trait IpcTransport: Send + Sync {
    fn send(&self, request: &IpcRequest, timeout_ms: u64) -> Result<IpcResponse, ImeError>;
    fn try_spawn_server(&self) -> Result<(), ImeError>;
}

pub struct TsfSession<T: IpcTransport> { /* opaque */ }

impl<T: IpcTransport> TsfSession<T> {
    pub fn new(transport: T, initial_mode: InputModeState, script_hotkey: HotkeySpec) -> Self;
    pub fn mode(&self) -> InputModeState;

    pub fn on_key_event(&mut self, session_id: SessionId, key: KeyEvent) -> Result<KeyAction, ImeError>;
    pub fn on_focus_change(
        &mut self,
        session_id: SessionId,
        focused: bool,
        caret_rect: Option<ScreenRect>,
    ) -> Result<(), ImeError>;
    pub fn on_composition_terminated(&mut self, session_id: SessionId) -> Result<(), ImeError>;
}
```

**Behavioral Rules (`C-01`):**
- `KeyAction::PassThrough`: host application processes the key unmodified.
- `KeyAction::ConsumeAndUpdate(CompositionView)`: IME consumes the key, updates inline pre-edit string in the host context, and positions/updates the candidate bar.
- `KeyAction::CommitAndConsume { text, next_composition }`: commits UTF-16 text to the host TSF context and either clears (`None`) or updates (`Some`) the remaining composition.
- `KeyAction::ToggleMode(InputModeState)`: updates CN/EN or Simplified/Traditional state and notifies the Windows language bar / status indicator.
- **Mode Toggle Rules:**
  - Lone tap-and-release of `Shift` (`VK_SHIFT` / `VK_LSHIFT` / `VK_RSHIFT` press followed by release with zero intervening non-modifier keys and `release.timestamp_ms - press.timestamp_ms <= 500`): toggles `InputLanguage::{Chinese, English}`. If a composition is active when toggling to `English`, the raw ASCII pre-edit buffer is committed verbatim (`CommitAndConsume { text: raw_ascii, next_composition: None }`) and composition closes while mode switches to `English`.
  - Configurable hotkey (default `Ctrl+Shift+F`, i.e., `vk = 0x46`, `ctrl = true, shift = true`): toggles `ScriptMode::{Simplified, Traditional}`.
- **Fail-Open Rule (`INV-07`):** Any `IpcUnavailable` (`E-07`), `IpcTimeout` (`E-08`), `IpcProtocolViolation` (`E-09`), or `IpcVersionMismatch` (`E-10`) from the transport MUST result in `Ok(KeyAction::PassThrough)` at the TSF session boundary (never blocking the host UI thread and never unwinding across COM FFI). On `E-07`, `try_spawn_server()` is rate-limited to at most 1 attempt per `5_000 ms`.
- **Composition Termination:** `on_composition_terminated` clears active composition state without committing unsolicited text.

---

### `C-02`: TSF-to-Engine Local IPC Protocol (`pinyin_protocol` & `pinyin_server`)

Bounded, 4-byte little-endian length-prefixed binary RPC (`postcard 1.1.1`) over per-user ACL-restricted Named Pipe `\\.\pipe\PinyinIme.<USER_SID>.v1`.

```rust
// In pinyin_protocol:
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub protocol_version: u16,
    pub request_id: u64,
    pub payload: RequestPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RequestPayload {
    Handshake {
        client_pid: u32,
        client_arch: Arch,
        protocol_version: u16,
    },
    ProcessKey {
        session_id: SessionId,
        key: KeyEvent,
        caret_rect: Option<ScreenRect>,
    },
    SelectCandidate {
        session_id: SessionId,
        index: u8,
    },
    UpdateCaret {
        session_id: SessionId,
        caret_rect: ScreenRect,
    },
    EndSession {
        session_id: SessionId,
    },
    ReloadConfig,
    Ping,
    /// Graceful server stop (used by `pinyin_ctl uninstall`; requires Medium+ integrity caller).
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub protocol_version: u16,
    pub request_id: u64,
    pub result: Result<ResponsePayload, ImeError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResponsePayload {
    HandshakeAck {
        server_pid: u32,
        mode: InputModeState,
    },
    KeyResult(KeyAction),
    Ack,
    Pong {
        active_sessions: u32,
        open_handles: u32,
        uptime_secs: u64,
    },
}

pub fn pipe_name_for_sid(user_sid: &str) -> Result<String, ImeError>;
pub fn validate_frame_len(len: u32) -> Result<usize, ImeError>;
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, ImeError>;
pub fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<T, ImeError>;
pub fn write_frame<W: std::io::Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), ImeError>;
pub fn read_frame<R: std::io::Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, ImeError>;
```

```rust
// In pinyin_server (lib target for in-process & real Named Pipe dispatch):
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerIntegrity {
    AppContainerOrLow,
    MediumOrHigher,
}

pub struct ServerHandler { /* opaque */ }

impl ServerHandler {
    pub fn new(
        engine: std::sync::Arc<pinyin_engine::PinyinEngine>,
        user_store: Option<std::sync::Arc<pinyin_store::UserLexiconStore>>,
        config_path: std::path::PathBuf,
    ) -> Result<Self, ImeError>;

    pub fn handle_request(&self, req: IpcRequest, caller: CallerIntegrity) -> IpcResponse;
    pub fn active_session_count(&self) -> u32;
}

/// Builds the SDDL string enforcing OWNER_USER + S-1-15-2-1 DACL and Low mandatory label SACL.
pub fn build_pipe_sddl(user_sid: &str) -> Result<String, ImeError>;
```

---

### `C-03`: Pinyin Conversion Engine Interface (`pinyin_engine`)

Pure, deterministic conversion from normalized ASCII Pinyin input to ranked Chinese candidates, plus phrase-aware Simplified ↔ Traditional conversion.

```rust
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

pub struct BaseLexicon { /* opaque mmap-backed verified lexicon */ }

impl BaseLexicon {
    /// Verifies magic "PIME", format_version == 1, and SHA-256 digest before read-only mmap.
    pub fn open(path: &std::path::Path) -> Result<Self, ImeError>;
    /// Verifies file header and SHA-256 digest without retaining a mapping.
    pub fn verify_file(path: &std::path::Path) -> Result<[u8; 32], ImeError>;
}

pub struct PinyinEngine { /* opaque */ }

impl PinyinEngine {
    pub fn new(
        base: std::sync::Arc<BaseLexicon>,
        user_store: Option<std::sync::Arc<pinyin_store::UserLexiconStore>>,
    ) -> Self;

    pub fn convert(&self, input: &PinyinInput, config: &EngineConfig) -> Result<CandidatePage, ImeError>;
    pub fn convert_script(&self, text: &str, target: ScriptMode) -> String;
}
```

**Behavioral Rules (`C-03`):**
- Normalizes `raw_ascii` per Section A.3 before decoding; rejects invalid input with `E-01 InvalidInput`.
- Supports full-sentence Pinyin conversion, multi-syllable phrases, shorthand/jianpin (`"zg"` → `"中国"`), and all 12 independent `FuzzyFlags` pairs (`INV-03`, `INV-04`).
- Applies a tie-breaking penalty (`epsilon`) to fuzzy-expanded syllable edges so exact Pinyin matches rank strictly ahead of fuzzy matches at equal frequency.
- If a valid normalized `raw_ascii` matches no Chinese candidate in base or user lexicons, returns a single fallback `Candidate { text: normalized_ascii, simplified_key: normalized_ascii, consumed_len, source: CandidateSource::RawAscii, score: 0.0 }`.
- If `user_store` returns `E-05 StorageIoFailure`, degrades gracefully to the read-only `BaseLexicon` without failing `convert()`.
- `convert_script(text, ScriptMode::Traditional)` applies longest-match phrase conversion (`STPhrases`) followed by character fallback (`STCharacters`) from the immutable OpenCC tables embedded in `base_lexicon.bin`; `ScriptMode::Simplified` returns canonical Simplified text.

---

### `C-04`: Local User Lexicon Store Interface (`pinyin_store`)

Records user selections and custom phrases locally in per-user SQLite WAL (`user_lexicon.db`) with zero network activity.

```rust
pub const USER_LEXICON_SCHEMA_VERSION: u32 = 1;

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

pub struct UserLexiconStore { /* opaque SQLite WAL handle */ }

impl UserLexiconStore {
    pub fn open(path: &std::path::Path) -> Result<Self, ImeError>;
    pub fn schema_version(&self) -> Result<u32, ImeError>;

    /// Increments phrase frequency, updates last_used_epoch_s, and records adjacent bigram
    /// if a prior commit occurred in the same session within <= 30 s.
    pub fn record_commit(
        &self,
        pinyin_seq: &str,
        simplified_text: &str,
        timestamp_epoch_s: i64,
    ) -> Result<(), ImeError>;

    /// Session-scoped variant preventing bigram bleed across concurrent host windows.
    pub fn record_commit_for_session(
        &self,
        session_id: SessionId,
        pinyin_seq: &str,
        simplified_text: &str,
        timestamp_epoch_s: i64,
    ) -> Result<(), ImeError>;

    pub fn clear_session_context(&self, session_id: SessionId);

    pub fn lookup_prefix(
        &self,
        syllable_prefix: &str,
        fuzzy: FuzzyFlags,
        limit: u16,
    ) -> Result<Vec<UserLexiconEntry>, ImeError>;

    pub fn lookup_bigram_freq(
        &self,
        prev_text: &str,
        next_pinyin: &str,
        next_text: &str,
    ) -> Result<u32, ImeError>;

    pub fn upsert_custom_phrase(
        &self,
        pinyin_seq: &str,
        text: &str,
        weight: u32,
    ) -> Result<(), ImeError>;

    pub fn delete_user_entry(&self, pinyin_seq: &str, text: &str) -> Result<bool, ImeError>;
    pub fn export_user_lexicon(&self, dest_path: &std::path::Path) -> Result<ExportStats, ImeError>;
    pub fn import_user_lexicon(&self, src_path: &std::path::Path) -> Result<ImportStats, ImeError>;
}
```

**Behavioral Rules (`C-04`):**
- `import_user_lexicon` accepts UTF-8 TSV (`pinyin\tphrase[\tfrequency]`), including Google Pinyin 2.7 exported word-list format, inside a single atomic SQLite transaction (upsert max/merge semantics).
- Opening a database whose `PRAGMA user_version > USER_LEXICON_SCHEMA_VERSION` MUST fail with `E-06 StorageSchemaMismatch` without modifying the database file.

---

### `C-05`: Settings & Configuration Interface (`pinyin_protocol`)

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub schema_version: u32,            // must equal 1
    pub default_language: InputLanguage, // default: Chinese
    pub default_script: ScriptMode,     // default: Simplified
    pub shift_toggle_enabled: bool,     // default: true
    pub script_toggle_hotkey: HotkeySpec, // default: Ctrl+Shift+F (vk = 0x46)
    pub page_size: u8,                  // 5..=9, default: 5
    pub fuzzy: FuzzyFlags,              // default: FuzzyFlags::empty()
    pub user_learning_enabled: bool,    // default: true
    pub max_composition_len: u8,        // 16..=64, default: 64
}

impl Default for AppConfig { /* defaults listed above */ }

impl AppConfig {
    pub fn validate(&self) -> Result<(), ImeError>;
}

/// Returns Ok(AppConfig::default()) if `path` does not exist; returns E-02 InvalidConfig
/// on syntax error, unsupported schema_version, unknown fuzzy bits, or out-of-range fields.
pub fn load_config(path: &std::path::Path) -> Result<AppConfig, ImeError>;

/// Validates `config`, then writes atomically via temp-file + fsync + rename.
pub fn save_config(path: &std::path::Path, config: &AppConfig) -> Result<(), ImeError>;
```

---

### `C-06`: Installer, TSF Registration & Management CLI (`pinyin_ctl`)

**CLI Surface (`pinyin_ctl.exe`):**
- `pinyin_ctl install [--install-dir <Path>] [--source-dir <Path>]` *(requires UAC elevation)*
  - Copies `pinyin_tsf_x64.dll`, `pinyin_tsf_x86.dll`, `pinyin_server.exe`, `pinyin_ctl.exe`, and `base_lexicon.bin` to `%ProgramFiles%\PinyinIme\` (default), registers COM CLSIDs in both 64-bit and 32-bit registry views, registers TSF profile under `zh-CN` (`0x0804`) with `GUID_TFCAT_TIP_KEYBOARD`, `GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT`, and `GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT`, and configures unprivileged logon autostart in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` with a double-quoted path.
- `pinyin_ctl uninstall [--install-dir <Path>] [--purge-user-data]` *(requires UAC elevation)*
  - Sends `RequestPayload::Shutdown` to gracefully stop `pinyin_server.exe`, unregisters TSF profile and 64-bit/32-bit COM CLSIDs, removes logon entry, and removes program files (leaving `%LOCALAPPDATA%\PinyinIme\` intact unless `--purge-user-data` is explicitly passed; if a DLL is locked in a running host app, schedules cleanup via `MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT)`).
- `pinyin_ctl status [--json]` *(unprivileged)*
  - Outputs JSON or human-readable health report: x64/x86 COM & TSF registration state, `pinyin_server` liveness, `open_handles`, `private_memory_bytes`, `base_lexicon.bin` SHA-256 verification status, and SQLite schema version.
- `pinyin_ctl import-dict <path>` / `pinyin_ctl export-dict <path>` *(unprivileged)*
- `pinyin_ctl settings` *(unprivileged native Win32 GUI)*

**Library Testability Boundary (`pinyin_ctl` lib):**
```rust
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

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub install_dir: std::path::PathBuf,
    pub source_dir: std::path::PathBuf,
}

#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub install_dir: std::path::PathBuf,
    pub user_data_dir: std::path::PathBuf,
    pub purge_user_data: bool,
}

pub trait PrivilegeChecker {
    fn is_elevated(&self) -> bool;
}

pub trait SystemRegistrar {
    fn copy_binaries(&mut self, source_dir: &std::path::Path, install_dir: &std::path::Path) -> Result<(), ImeError>;
    fn register_com_x64(&mut self, dll_path: &std::path::Path) -> Result<(), ImeError>;
    fn register_com_x86(&mut self, dll_path: &std::path::Path) -> Result<(), ImeError>;
    fn register_tsf_profile(&mut self) -> Result<(), ImeError>;
    fn register_autostart(&mut self, server_exe: &std::path::Path) -> Result<(), ImeError>;

    fn stop_server(&mut self) -> Result<(), ImeError>;
    fn unregister_autostart(&mut self) -> Result<(), ImeError>;
    fn unregister_tsf_profile(&mut self) -> Result<(), ImeError>;
    fn unregister_com_x86(&mut self) -> Result<(), ImeError>;
    fn unregister_com_x64(&mut self) -> Result<(), ImeError>;
    fn remove_binaries(&mut self, install_dir: &std::path::Path) -> Result<(), ImeError>;
    fn purge_user_data(&mut self, user_data_dir: &std::path::Path) -> Result<(), ImeError>;
}

pub fn run_install(
    opts: &InstallOptions,
    privileges: &dyn PrivilegeChecker,
    registrar: &mut dyn SystemRegistrar,
) -> Result<(), ImeError>;

pub fn run_uninstall(
    opts: &UninstallOptions,
    privileges: &dyn PrivilegeChecker,
    registrar: &mut dyn SystemRegistrar,
) -> Result<(), ImeError>;
```

---

### `C-07`: Offline Lexicon Compiler (`pinyin_engine` + `lexicon_build`)

- **CLI:** `lexicon_build --pinyin-tsv <Path> --opencc-dir <Path> --out <Path>`
- **Library API (`pinyin_engine`):**
```rust
pub const LEXICON_MAGIC: [u8; 4] = *b"PIME";
pub const LEXICON_FORMAT_VERSION: u16 = 1;

#[derive(Debug, Clone)]
pub struct LexiconBuildConfig {
    pub pinyin_tsv: std::path::PathBuf,
    pub opencc_dir: std::path::PathBuf,
    pub out_path: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexiconBuildStats {
    pub entry_count: u64,
    pub opencc_phrase_count: u64,
    pub opencc_char_count: u64,
    pub sha256: [u8; 32],
    pub total_bytes: u64,
}

pub fn build_base_lexicon(cfg: &LexiconBuildConfig) -> Result<LexiconBuildStats, ImeError>;
```
- Compiles Apache-2.0 source dictionaries (`rime-pinyin-simp` TSV + `OpenCC 1.1.9` `STPhrases.txt` & `STCharacters.txt`) into a single deterministic, immutable `base_lexicon.bin` containing 4-byte magic (`PIME`), `u16` format version (`1`), 32-byte `SHA-256` payload digest, `fst 0.4.7` index, quantized log-probability unigram/bigram tables, and OpenCC phrase/character conversion maps.

---

## A.3 Input Validation Rules

| Field / Input | Accepted Range / Format | Required | Normalization | Rejection Error |
|---|---|---|---|---|
| `PinyinInput.raw_ascii` | ASCII `[a-z']`, length `1..=64` | Yes | Lowercase; collapse consecutive `''` into single `'`; reject leading `'` if alone | `E-01` (`InvalidInput`) |
| `PinyinInput.cursor_pos` | `0..=raw_ascii.len()` | Yes | Clamp not permitted; must be exact byte index on ASCII boundary | `E-01` (`InvalidInput`) |
| `PinyinInput.page_size` | `5..=9` | Yes | None | `E-01` (`InvalidInput`) |
| `PinyinInput.page` | `0..=999` | Yes | None | `E-01` (`InvalidInput`) |
| `FuzzyFlags` | Only defined 12-bit mask `0x0000..=0x0FFF` | Yes | Reject unknown reserved bits | `E-02` (`InvalidConfig`) |
| `IpcRequest` frame size | `1..=65536` bytes | Yes | None; reject oversized or zero length prefix before allocation | `E-09` (`IpcProtocolViolation`) |
| `IpcRequest.protocol_version` | Must equal `1` | Yes | None | `E-10` (`IpcVersionMismatch`) |
| `UserLexicon` `pinyin_seq` | Lowercase ASCII `[a-z ]`, `1..=128` bytes, space-separated valid syllables | Yes | Trim whitespace; collapse internal spaces to single space | `E-01` (`InvalidInput`) |
| `UserLexicon` `text` | Valid UTF-8, `1..=32` Unicode scalar values, no ASCII control chars (`< 0x20` or `0x7F`) | Yes | Unicode NFC normalization | `E-01` (`InvalidInput`) |
| `ImportDict` file size & lines | File `<= 50 MiB`; valid UTF-8; malformed lines counted and skipped (max `10,000` invalid lines before abort) | Yes | Strip UTF-8 BOM and `\r\n` | `E-03` (`InvalidImportFormat`) |
| `AppConfig.page_size` | `5..=9` | Optional (default `5`) | None | `E-02` (`InvalidConfig`) |
| `AppConfig.max_composition_len` | `16..=64` | Optional (default `64`) | None | `E-02` (`InvalidConfig`) |
| `AppConfig.schema_version` | Must equal `1` | Yes | None | `E-02` (`InvalidConfig`) |
| `base_lexicon.bin` header | Magic `PIME`, `format_version == 1`, SHA-256 matches payload | Yes | None | `E-04` (`LexiconCorrupted`) |

---

## A.4 Output Invariants (Testable as Written)

1. **`INV-01` (Conversion Determinism):** Given identical `PinyinInput`, `EngineConfig`, `base_lexicon.bin`, and `user_lexicon.db` snapshot, `convert()` always produces byte-for-byte identical `CandidatePage` output.
2. **`INV-02` (Candidate Ordering Monotonicity):** For every `CandidatePage` returned by `convert()`, candidates are strictly sorted in non-increasing order of `score` (`candidates[i].score >= candidates[i+1].score`), with deterministic lexicographic tie-breaking on `text`, and contain zero duplicate `text` values across the full result set.
3. **`INV-03` (Shorthand / Jianpin Coverage):** For any multi-syllable phrase in the active lexicon whose syllable initials form string `s` (e.g., `"zhong guo"` → `"zg"`), `convert("zg")` includes `"中国"` (or `"中國"` in `Traditional` mode) in the candidate set when `raw_ascii` matches `s`.
4. **`INV-04` (Fuzzy Symmetry):** When a fuzzy pair `(A, B)` is enabled in `FuzzyFlags` (e.g., `Z_ZH`), querying with `A` (e.g., `"zongguo"`) includes the canonical candidates for `B` (`"中国"`), and disabling that flag removes cross-mapped candidates that do not match the exact Pinyin.
5. **`INV-05` (Script Consistency):** When `ScriptMode::Traditional` is active, every candidate's `text` equals `convert_script(&candidate.simplified_key, ScriptMode::Traditional)`, and `record_commit` always normalizes the learning key to `simplified_key` so learning persists symmetrically across `简/繁` toggles.
6. **`INV-06` (User Learning Monotonicity):** After `record_commit(pinyin, phrase, t)` is called `k` times with `user_learning_enabled = true`, the score of `(pinyin, phrase)` in subsequent `convert(pinyin)` calls is strictly greater than its pre-commit score (up to the configured recency/frequency saturation ceiling).
7. **`INV-07` (Fail-Open Host Safety):** If `pinyin_server.exe` is unreachable, crashes, or exceeds the `50 ms` IPC deadline, `pinyin_tsf` returns `KeyAction::PassThrough` (never hangs the host application's UI thread and never panics across an FFI/COM boundary).
8. **`INV-08` (Zero Network Activity):** Neither `pinyin_tsf`, `pinyin_server.exe`, nor `pinyin_ctl.exe` ever opens a TCP, UDP, or WinHTTP/WinInet socket under any code path.
9. **`INV-09` (Zero Admin Background Execution):** `pinyin_server.exe` refuses to elevate and operates strictly at Medium Integrity (standard user). Only explicit `pinyin_ctl install` / `uninstall` invocations require elevation.
10. **`INV-10` (Bounded OS Handle Stability):** Under a sustained soak test of `10,000` sequential `ProcessKey` / `convert` / `record_commit` / `EndSession` cycles, `pinyin_server.exe` open OS handle count remains bounded (`delta <= 16` handles between cycle `500` and cycle `10,000`).
11. **`INV-11` (Idempotent Registration & Unregistration):** Running `pinyin_ctl install` twice in a row succeeds and leaves registry/files identical to a single run; running `pinyin_ctl uninstall` when already uninstalled succeeds without error.
12. **`INV-12` (Candidate Page Bounds):** For every `CandidatePage`, `candidates.len() <= input.page_size as usize`, and `has_prev == (input.page > 0)`.

---

## A.5 Closed Error Taxonomy

Every fallible operation MUST return one of these exact 12 categories (`E-01`–`E-12`). Errors outside this closed set are defects.

| Error ID | Error Category | Trigger Condition | Caller-Facing Behavior |
|---|---|---|---|
| **`E-01`** | `InvalidInput` | Any input fails Section A.3 validation (invalid ASCII, out-of-bounds cursor/page, control chars) | Reject operation; preserve prior composition/store state |
| **`E-02`** | `InvalidConfig` | `config.toml` syntax error, unsupported `schema_version`, unknown fuzzy bits, or out-of-range config value | Fall back to safe defaults on server startup (log warning); reject save in `pinyin_ctl` |
| **`E-03`** | `InvalidImportFormat` | Dictionary import file missing, `> 50 MiB`, non-UTF-8, or exceeds `10,000` malformed lines | Abort import atomically; zero partial rows committed |
| **`E-04`** | `LexiconCorrupted` | `base_lexicon.bin` missing, invalid magic/version, or SHA-256 mismatch | Refuse engine start; surface actionable error in `pinyin_ctl status`; TSF fails open |
| **`E-05`** | `StorageIoFailure` | SQLite open/write/checkpoint failure, disk full, or OS permission denied on `%LOCALAPPDATA%\PinyinIme\` | Degrade gracefully to read-only base lexicon (never drop user keystrokes) |
| **`E-06`** | `StorageSchemaMismatch` | `user_lexicon.db` has an unknown future `user_version` or failed migration | Refuse destructive overwrite; preserve existing DB untouched; surface error |
| **`E-07`** | `IpcUnavailable` | Named pipe does not exist or connection refused (`pinyin_server.exe` not running) | TSF attempts bounded on-demand spawn (rate-limited: max 1 attempt per `5 s`) and returns `PassThrough` |
| **`E-08`** | `IpcTimeout` | Named pipe read/write exceeds `50 ms` deadline | Cancel pending RPC; close/reset pipe handle; TSF returns `PassThrough` |
| **`E-09`** | `IpcProtocolViolation` | Malformed binary frame, frame `== 0` or `> 64 KiB`, client SID/integrity check failure, or unauthorized `Shutdown` from AppContainer | Drop pipe connection immediately; log security/protocol event |
| **`E-10`** | `IpcVersionMismatch` | Client and server `protocol_version` differ | Reject handshake; TSF fails open (`PassThrough`) |
| **`E-11`** | `ElevationRequired` | `pinyin_ctl install` or `uninstall` invoked without Administrator token | Exit non-zero with explicit elevation instruction; make zero partial changes |
| **`E-12`** | `RegistrationFailure` | Win32 COM registry write or `ITfInputProcessorProfileMgr` call returns failure `HRESULT` | Roll back any partial registry entries written during the failed operation |

---

## A.6 Side-Effect & Idempotency Contract

| Operation | Writes / Emits / Schedules | Idempotent? | Retry Semantics |
|---|---|---|---|
| `on_key_event` (`pinyin_tsf`) | Mutates in-memory TSF composition range in host app; sends bounded RPC over local Named Pipe. Zero disk writes, zero registry writes. | No (stateful per keystroke) | On `E-07`/`E-08`, do NOT retry synchronously on UI thread; return `PassThrough` immediately. |
| `convert` (`pinyin_engine`) | Pure read against mmap `base_lexicon.bin` and read-only SQLite snapshot. Zero writes. | Yes | Safe to retry arbitrarily. |
| `record_commit` (`pinyin_store`) | Appends/updates row in SQLite WAL (`user_lexicon.db`) inside an atomic transaction (`BEGIN IMMEDIATE`). | No (increments frequency counter) | Retry up to 3 times on `SQLITE_BUSY` with `5 ms` jittered backoff; drop silently after exhaustion (never block typing). |
| `upsert_custom_phrase` / `delete_user_entry` | Atomic SQLite transaction in `user_lexicon.db`. | Yes | Safe to retry on `SQLITE_BUSY`. |
| `import_user_lexicon` | Single atomic SQLite transaction upserting parsed entries. | Yes (upsert max/merge semantics) | Safe to re-run; partial failure rolls back entire transaction. |
| `save_config` | Atomic write-temp-fsync-rename to `%LOCALAPPDATA%\PinyinIme\config.toml`, then `pinyin_ctl` sends `ReloadConfig` RPC. | Yes | Safe to retry; old file stays intact if write fails. |
| `pinyin_ctl install` | Writes binaries to `%ProgramFiles%\PinyinIme\`, HKLM COM CLSIDs (`x64`+`x86`), TSF profile registration, and quoted `HKCU\...\Run` entry. Zero scheduled tasks, zero Windows services. | Yes (`INV-11`) | Safe to re-run; failures roll back partial registration (`E-12`). |
| `pinyin_ctl uninstall` | Signals graceful `Shutdown` to `pinyin_server.exe`, removes TSF profile, HKLM COM CLSIDs, `HKCU\...\Run`, and `%ProgramFiles%\PinyinIme\`. | Yes (`INV-11`) | Safe to re-run; if a DLL is still loaded in a running host app, marks file for reboot cleanup via `MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT)`. |

---

# Section B — Blueprint

## B.1 Stack Summary (Pinned Versions)

**Strict Offline Guarantee (`INV-08`):** Zero network crates (`reqwest`, `hyper`, `ureq`, `tokio`, WinHTTP/WinInet, or `std::net` sockets) are permitted anywhere in the dependency graph; `cargo-deny` enforces this ban in CI.

| Layer | Technology / Crate | Pinned Version | Notes |
|---|---|---|---|
| **Language & Toolchain** | Rust (Edition `2021`) | `rust 1.100.1` (`rust-toolchain.toml`) | Targets: `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc` |
| **Native Linker & SDK** | MSVC Build Tools 2022 + Windows 11 SDK | VS 2022 Build Tools + SDK `10.0.26100.0` | Verified installed on Windows 11 host |
| **Win32 / COM / TSF / Direct2D** | `windows`, `windows-core` | `windows 0.58.0`, `windows-core 0.58.0` | Official Microsoft Rust bindings (MIT / Apache-2.0) |
| **IPC Framing & Serialization** | Windows Named Pipes + `postcard`, `serde`, `serde_json` | `postcard 1.1.1`, `serde 1.0.217`, `serde_json 1.0.138` | `postcard` for `<= 64 KiB` binary IPC; `serde_json` for `pinyin_ctl status --json` |
| **Immutable Base Lexicon** | `fst`, `memmap2`, `sha2` | `fst 0.4.7`, `memmap2 0.9.5`, `sha2 0.10.8` | Zero-copy mmap prefix/FST lookup + SHA-256 verification |
| **Open-Source Dictionary Data** | `rime-pinyin-simp` + `OpenCC` | `rime-pinyin-simp` (pinned commit) + `OpenCC 1.1.9` | Both **Apache-2.0** licensed; 100% offline |
| **User Lexicon Datastore** | `rusqlite` (`bundled` SQLite `3.46.1`) | `rusqlite 0.32.1` | Per-user SQLite WAL under `%LOCALAPPDATA%\PinyinIme\` |
| **Config, Flags, CLI & Text** | `toml`, `bitflags`, `clap`, `thiserror`, `unicode-normalization` | `toml 0.8.19`, `bitflags 2.8.0`, `clap 4.5.29`, `thiserror 2.0.11`, `unicode-normalization 0.1.24` | Config serialization, 12-bit `FuzzyFlags`, CLI parsing, typed errors, NFC normalization |
| **Observability** | `tracing`, `tracing-subscriber`, `tracing-appender` | `tracing 0.1.41`, `tracing-subscriber 0.3.19`, `tracing-appender 0.2.3` | Bounded rotating local logs (`<= 5 MiB × 3`) in `%LOCALAPPDATA%\PinyinIme\logs\`; never logs typed user text in release builds |
| **Auth / OS Security** | Windows Token SID, DACL & SACL ACLs | Win32 SDDL (`windows 0.58.0`) | Per-user pipe isolation (`OWNER_USER` + `S-1-15-2-1` DACL + `S:(ML;;NW;;;LW)` SACL + `PIPE_REJECT_REMOTE_CLIENTS`) |
| **Test Framework** | `cargo test` + `proptest` + `tempfile` | `proptest 1.6.0`, `tempfile 3.16.0` | Unit tests, contract tests, and property tests for `INV-01`–`INV-12` |
| **Acceptance Test Directory** | Locked workspace acceptance suite | `tests/acceptance/` | Read-only for Coders after Phase 1.5 baseline; non-smoke tests run via `cargo test --test acceptance` |
| **E2E / Smoke Runner** | `cargo test --test smoke` | `tests/acceptance/smoke/` | Runs real `pinyin_server.exe` + Named Pipe + `pinyin_ctl.exe` smoke journeys `J-01`–`J-05` (Phase 4 only) |
| **CI & Supply-Chain Audit** | `clippy` + `cargo-audit` + `cargo-deny` | `cargo-audit 0.21.1`, `cargo-deny 0.16.4` | Builds `x86_64` & `i686`, enforces zero warnings, clean CVEs, and zero network crates |
| **Deployment Target** | Windows 11 (`x86_64`, Build `22000+`) | Native installer via `pinyin_ctl.exe` | Supports 64-bit, 32-bit, elevated, and UWP/AppContainer host apps |

---

## B.2 Component Diagram

```mermaid
flowchart LR
    subgraph HostZone["Host Application Process (64-bit / 32-bit / Elevated / UWP AppContainer)"]
        HostApp["Host App + Windows TSF Manager · Win11 SDK 10.0.26100.0"]
        TsfDll["pinyin_tsf DLL · Rust 1.100.1 · windows 0.58.0 · x64/x86 COM"]
    end

    subgraph UserZone["Per-User Unprivileged Session (Medium Integrity — NEVER Admin)"]
        Pipe["Per-User Named Pipe · DACL+SACL · postcard 1.1.1"]
        Server["pinyin_server.exe · Rust 1.100.1 · Win32/Direct2D Host"]
        Engine["pinyin_engine · Rust 1.100.1 · fst 0.4.7 · Viterbi/Fuzzy/OpenCC"]
        Store["pinyin_store · Rust 1.100.1 · rusqlite 0.32.1 (SQLite 3.46.1)"]
        UiBar["Candidate Bar Window · Win32 Layered + Direct2D"]
        CtlUser["pinyin_ctl.exe (Settings/Status/Import) · clap 4.5.29"]
    end

    subgraph StorageZone["Local Filesystem (100% Offline)"]
        BaseLex["base_lexicon.bin · Read-Only memmap2 0.9.5 · sha2 0.10.8"]
        UserDb["user_lexicon.db · SQLite WAL · Per-User ACL"]
        Config["config.toml · toml 0.8.19 · Schema v1"]
    end

    subgraph AdminZone["On-Demand UAC Elevated Zone (Install / Uninstall Only)"]
        CtlAdmin["pinyin_ctl.exe (install / uninstall) · Elevated Token"]
        Registry["HKLM COM CLSIDs (x64/x86) + TSF Profile + ProgramFiles"]
    end

    subgraph BuildZone["Offline Build Pipeline (Developer / CI Only)"]
        RawDict["rime-pinyin-simp + OpenCC 1.1.9 (Apache-2.0)"]
        LexBuild["lexicon_build CLI · Rust 1.100.1"]
    end

    HostApp <-->|"C-01: TSF Key/Composition/Caret"| TsfDll
    TsfDll <-->|"C-02: Bounded Binary RPC (<=64KiB, 50ms)"| Pipe
    Pipe <-->|"C-02: Session Dispatch"| Server
    Server -->|"C-03: convert / convert_script"| Engine
    Server -->|"C-01: Caret Rect + CandidatePage"| UiBar
    Engine -->|"Read-only mmap"| BaseLex
    Engine -->|"C-04: lookup_prefix"| Store
    Server -->|"C-04: record_commit"| Store
    Store <-->|"SQLite WAL"| UserDb
    Server <-->|"C-05: load_config / ReloadConfig"| Config
    CtlUser <-->|"C-04: import / export"| Store
    CtlUser <-->|"C-05: save_config"| Config
    CtlUser <-->|"C-02: Ping / ReloadConfig / Shutdown"| Pipe
    CtlAdmin -->|"C-06: Register x64/x86 COM & TSF Profile"| Registry
    RawDict -->|"C-07: Compile"| LexBuild
    LexBuild -->|"C-07: Emit Verified Asset"| BaseLex
```

---

## B.3 Trust Boundaries

| Boundary ID | Crossing | Untrusted Side | Trusted Side | Enforcement Controls |
|---|---|---|---|---|
| **TB-1** | **Host App → `pinyin_tsf` DLL** (`C-01`) | Arbitrary host process (browser, game, UWP AppContainer, elevated app) passing keystrokes & COM calls | In-proc TSF DLL state machine | Validate all COM pointers/offsets, wrap every `extern "system"` COM entry point in `catch_unwind`, enforce `max_composition_len <= 64`, fail open (`PassThrough`) on any error (`INV-07`). |
| **TB-2** | **TSF DLL / `pinyin_ctl` → Named Pipe → `pinyin_server.exe`** (`C-02`) | Any process running as the current user or AppContainer (`S-1-15-2-1`) connecting to the pipe | Per-user `pinyin_server.exe` holding SQLite write access | Pipe path `\\.\pipe\PinyinIme.<SID>.v1`; `PIPE_REJECT_REMOTE_CLIENTS`; DACL grants access ONLY to `OWNER_USER` + `S-1-15-2-1`; SACL sets `S:(ML;;NW;;;LW)`; enforce `protocol_version == 1` (`E-10`), validate `1..=65536` frame cap *before* allocation (`E-09`), enforce `50 ms` timeout (`E-08`), and reject `Shutdown`/`ReloadConfig` from Low/AppContainer tokens (`E-09`). |
| **TB-3** | **External Files (Import TSV / `config.toml` / `base_lexicon.bin`) → `pinyin_ctl` & `pinyin_server`** (`C-04`, `C-05`, `C-07`) | User-supplied dictionary import file, manually edited config, or tampered binary asset | Engine & SQLite user store | Verify `base_lexicon.bin` magic/version/SHA-256 before `mmap` (`E-04`); enforce `<= 50 MiB` cap, UTF-8/NFC/control-char filtering (`E-03`), and parameterized SQLite queries (`?1, ?2`); atomic temp-file + fsync + rename for `config.toml`. |
| **TB-4** | **Unprivileged User → UAC Elevation → `pinyin_ctl install/uninstall`** (`C-06`) | Unprivileged caller / working directory | Administrator token writing `HKLM` COM registrations and `%ProgramFiles%\PinyinIme\` | Verify Administrator token explicitly (`E-11`); double-quote all binary paths in registry & `HKCU\...\Run`; verify source binaries before copying; never register an elevated service or scheduled task (`INV-09`). |

---

## B.4 Persistence Map & Expand-Contract Migration Sequence

### Data Ownership

| Artifact / Datastore | Location | Owner Component | Access Mode | ACL / Scope |
|---|---|---|---|---|
| `base_lexicon.bin` | `%ProgramFiles%\PinyinIme\base_lexicon.bin` | Built by `lexicon_build`; installed by `pinyin_ctl install` | Read-only (`mmap`) by `pinyin_server.exe` | Admin write, Users + `ALL APPLICATION PACKAGES` read |
| `user_lexicon.db` (+ `-wal`/`-shm`) | `%LOCALAPPDATA%\PinyinIme\user_lexicon.db` | Owned by `pinyin_store` (via `pinyin_server.exe` & `pinyin_ctl` WAL busy-timeout) | Read/Write (`WAL`, `synchronous=NORMAL`) | Current User only |
| `config.toml` | `%LOCALAPPDATA%\PinyinIme\config.toml` | Written by `pinyin_ctl`; read by `pinyin_server.exe` | Atomic write-rename / read | Current User only |
| Rotating diagnostic logs | `%LOCALAPPDATA%\PinyinIme\logs\server.log` | `pinyin_server.exe` | Append (`<= 5 MiB × 3`) | Current User only; **PII/keystroke redaction enforced** |
| COM & TSF Registration | `HKLM\SOFTWARE\Classes\CLSID\{...}`, `HKLM\SOFTWARE\WOW6432Node\Classes\CLSID\{...}`, TSF Profile Store | `pinyin_ctl install/uninstall` | Write on install/uninstall; OS reads on load | Admin write, System/Users read |

### Initial Logical Schema (`user_lexicon.db`, `PRAGMA user_version = 1`)

- `user_unigrams(pinyin TEXT NOT NULL, simplified_text TEXT NOT NULL, freq INTEGER NOT NULL, is_custom INTEGER NOT NULL DEFAULT 0, last_used_epoch_s INTEGER NOT NULL, PRIMARY KEY (pinyin, simplified_text))`
- `user_bigrams(prev_text TEXT NOT NULL, next_pinyin TEXT NOT NULL, next_text TEXT NOT NULL, freq INTEGER NOT NULL, last_used_epoch_s INTEGER NOT NULL, PRIMARY KEY (prev_text, next_pinyin, next_text))`
- `schema_migrations(version INTEGER PRIMARY KEY, applied_at_epoch_s INTEGER NOT NULL, checksum TEXT NOT NULL)`

### Expand-Contract Migration Sequence

All future schema changes to `user_lexicon.db`, `config.toml`, or `base_lexicon.bin` follow three stages:

1. **Stage 1 — Expand (Additive, Backward-Compatible):** Create a point-in-time backup (`user_lexicon.db.v<N>.bak`) via SQLite Online Backup API; apply strictly additive DDL (`ADD COLUMN` with defaults, new tables/indexes) inside an exclusive transaction and record in `schema_migrations`. Backfill in batches of `5,000` rows per transaction with `SQLITE_BUSY` yielding (`< 150 ms` for `10k` rows; `< 1.5 s` for `100k` rows). *Rollback:* restore `user_lexicon.db.v<N>.bak` atomically or run version `N` directly against additive columns.
2. **Stage 2 — Switchover (Dual-Read / New-Write):** Version `N+1` reads new columns with fallback to legacy columns, writes exclusively to new columns, and bumps `PRAGMA user_version = N+1`. For `base_lexicon.bin`, installer stages `base_lexicon.bin.new`, verifies SHA-256, stops `pinyin_server.exe`, and atomically swaps. Older version `N` binaries encountering `user_version > supported` fail safely with `E-06 StorageSchemaMismatch`. *Rollback:* stop `pinyin_server.exe`, downgrade binary to `N`, and restore `user_lexicon.db.v<N>.bak`.
3. **Stage 3 — Contract (Destructive Cleanup — Separate Subsequent Release `N+2`):** After a full soak window on `N+1`, remove deprecated columns/tables via SQLite table-rebuild (`CREATE TABLE new → INSERT SELECT → DROP old → RENAME`) after taking a pre-contract backup snapshot. *Rollback:* restore the pre-contract snapshot.

---

## B.5 Inline Architecture Decisions (Summary of ADRs `0001`–`0004`)

- **Decision 1 — Split-Process TSF Architecture (`adr/0001`):** Adopt a thin in-proc Rust TSF COM DLL (`pinyin_tsf`, compiled for both `x86_64` and `i686`) communicating with a single per-user unprivileged `pinyin_server.exe` (`x86_64`) over a local Named Pipe. This avoids deprecated IMM32 (broken in Win11 UWP/WinUI apps), prevents multiplying dictionary/SQLite RAM across dozens of host processes, allows sandboxed AppContainers to reach the engine without `%LOCALAPPDATA%` write access, and keeps host apps safe via `50 ms` fail-open (`INV-07`) and COM-boundary `catch_unwind`.
- **Decision 2 — Immutable Mmap Base Lexicon + SQLite WAL User Store (`adr/0002`):** Split dictionary storage into an immutable SHA-256-verified read-only mmap `base_lexicon.bin` compiled from Apache-2.0 `rime-pinyin-simp` + `OpenCC 1.1.9` (`fst 0.4.7`, `memmap2 0.9.5`) and a mutable per-user SQLite WAL database (`user_lexicon.db` via `rusqlite 0.32.1`, SQLite `3.46.1`) keyed by canonical `simplified_key`. This delivers `< 20 ms` startup, low resident RAM, ACID crash safety, and clean permissive supply-chain licensing.
- **Decision 3 — Zero-Elevation IPC, DACL+SACL Hardening & RAII Handle Safety (`adr/0003`):** `pinyin_server.exe` runs strictly at Medium Integrity (never an Admin service or elevated Scheduled Task, eliminating legacy Google Pinyin 2.7's Admin daemon attack surface). The per-user pipe `\\.\pipe\PinyinIme.<USER_SID>.v1` enforces `PIPE_REJECT_REMOTE_CLIENTS`, a DACL granting read/write solely to `OWNER_USER` and `S-1-15-2-1` (`ALL APPLICATION PACKAGES`), and a Low mandatory integrity SACL `S:(ML;;NW;;;LW)` so both sandboxed AppContainer apps (Low/AppContainer) and elevated host apps (High Integrity) can connect safely without exposing the pipe to other local users or network clients. All Win32/COM/Direct2D handles are wrapped in RAII types verified by `INV-10`.
- **Decision 4 — Syllable-Lattice Fuzzy Expansion & Phrase-Aware OpenCC S2T (`adr/0004`):** Segment normalized ASCII into a directed acyclic syllable lattice, expand enabled `FuzzyFlags` pairs with a small tie-breaking penalty `epsilon` (so exact matches outrank fuzzy matches at equal frequency), and run bounded beam-searched Viterbi decoding (`< 10 ms` worst case on 64-char inputs with all 12 fuzzy pairs enabled). Store canonical Simplified keys and apply longest-match OpenCC `STPhrases` + `STCharacters` conversion at the display boundary (`INV-05`).

---

## B.6 Primary User Journeys (Smoke E2E Scope — `tests/acceptance/smoke/`)

Executed in Phase 4 via `cargo test --test smoke` against real built `lexicon_build.exe`, `pinyin_server.exe`, Named Pipe, and `pinyin_ctl.exe`:

1. **`J-01` (Full Pinyin & Jianpin Conversion over Live Pipe):** Compile a base lexicon with `lexicon_build.exe`, launch `pinyin_server.exe`, connect over the per-user Named Pipe (`C-02`), send `Handshake` + `ProcessKey` for `"zhongguo"` and `"zg"`, and confirm `"中国"` is returned and committed (`REQ-2`, `C-01`–`C-03`).
2. **`J-02` (CN/EN `Shift` Toggle & Phrase-Aware `简/繁` Conversion):** Tap `Shift` (`<= 500 ms`) to switch to English (`PassThrough`), tap `Shift` back to Chinese, trigger `Ctrl+Shift+F` to switch to `Traditional`, and confirm `"toufa"` produces `"頭髮"` and `"zhongguo"` produces `"中國"` (`REQ-3`, `C-01`, `C-03`, `C-05`).
3. **`J-03` (Local User Learning & Restart Persistence):** Commit a lower-ranked phrase repeatedly over the live server, verify its candidate rank increases (`INV-06`), gracefully restart `pinyin_server.exe`, and confirm learned frequency persists in `user_lexicon.db` (`REQ-4`, `C-04`).
4. **`J-04` (Live Fuzzy Pinyin Configuration Reload):** Save `FuzzyFlags::Z_ZH` to `config.toml`, issue `ReloadConfig` over the Named Pipe, and confirm `"zongguo"` returns `"中国"` without restarting `pinyin_server.exe` (`REQ-5`, `C-02`, `C-03`, `C-05`, `INV-04`).
5. **`J-05` (Offline Health Status, Dictionary Import/Export & Graceful Shutdown):** Run `pinyin_ctl import-dict`, `pinyin_ctl export-dict`, and `pinyin_ctl status --json` against live `pinyin_server.exe` verifying valid lexicon SHA-256, schema version `1`, Medium Integrity execution (`INV-09`), bounded handles (`INV-10`), and clean `Shutdown` termination (`REQ-1`, `REQ-6`, `C-04`, `C-06`).

---

## B.7 Inline Plan Review (Security & Logic Lite)

### Security Signals (Must Be Resolved in Phase 2 Implementation)

1. **Named Pipe SDDL & Privileged RPC Authorization (`TB-2`):** Build pipe security descriptor with `D:(A;;GRGW;;;<USER_SID>)(A;;GRGW;;;AC)S:(ML;;NW;;;LW)` and `PIPE_REJECT_REMOTE_CLIENTS`. Additionally, `pinyin_server` MUST inspect the connecting client token (via `ImpersonateNamedPipeClient` + `GetTokenInformation(TokenIntegrityLevel)`) and reject `RequestPayload::Shutdown` and `RequestPayload::ReloadConfig` with `E-09 IpcProtocolViolation` if the caller is Low/AppContainer integrity, preventing a sandboxed app from stopping the server.
2. **Pre-Allocation Frame Bound (`TB-2`):** Validate the 4-byte length prefix (`1..=65536`) *before* allocating the receive buffer so a malicious local process cannot trigger OOM via a forged length header.
3. **COM / FFI Panic Containment (`TB-1`):** Every `extern "system"` COM callback in `pinyin_tsf` must wrap Rust execution in `std::panic::catch_unwind`, converting any panic into `PassThrough` / safe `HRESULT` so panics never unwind across Win32 ABI boundaries.
4. **Import Size Cap, SQL Injection & Lexicon TOCTOU (`TB-3`):** Enforce the `50 MiB` import cap via bounded streaming (`std::io::Read::take(MAX_IMPORT_FILE_BYTES + 1)`), use strictly parameterized `rusqlite` statements, normalize to NFC and reject control characters `< 0x20` / `0x7F`, and verify `base_lexicon.bin` SHA-256 on the opened read-only file handle before creating the `mmap`.
5. **Elevation Hygiene & Path Quoting (`TB-4`, `INV-09`):** `pinyin_ctl install/uninstall` must verify an elevated token (`E-11`) before touching registry or filesystem, double-quote executable paths in `HKCU\...\Run` and COM `InprocServer32`, and never create a Windows Service or Elevated Scheduled Task. `pinyin_server.exe` must check its own token integrity level at startup and refuse to run if elevated (`>= High Integrity`).
6. **Keystroke Privacy & Zero Network (`INV-08`):** Release builds must never log `raw_ascii`, pre-edit strings, candidate text, or committed phrases via `tracing`. `deny.toml` must ban network crates, and Phase 3 Auditor must verify zero `std::net` or WinHTTP/WinInet usage.

### Logical Completeness Signals (Resolved in This Design)

1. **Deterministic Shift Tap Duration (`C-01`):** Added `timestamp_ms: u64` to `KeyEvent` so the `<= 500 ms` lone-Shift rule is deterministic and testable without wall-clock sleeps.
2. **Graceful Server Shutdown (`C-02` / `C-06`):** Added `RequestPayload::Shutdown` to `C-02` so `pinyin_ctl uninstall` and smoke tests stop `pinyin_server.exe` cleanly without `TerminateProcess`.
3. **Multi-Session Bigram Isolation (`C-04`):** Added `record_commit_for_session` and `clear_session_context` alongside `record_commit` so concurrent host-app windows cannot cross-contaminate `<= 30 s` bigram transitions.
4. **First-Run vs. Corrupted Config (`C-05` / `E-02`):** Explicitly defined missing `config.toml` as `Ok(AppConfig::default())`, whereas malformed/out-of-range files return `E-02 InvalidConfig`.
5. **No-Match Pinyin Fallback (`C-03`):** Defined deterministic `CandidateSource::RawAscii` fallback when valid normalized Pinyin matches zero Chinese lexicon entries.
6. **Closed Error IDs (`E-01`–`E-12`):** Assigned stable IDs and `ImeError::error_id()` to all 12 categories for unambiguous Phase 1.5 test binding and Phase 3 traceability.
7. **Concurrency & Locking (`C-02`, `C-04`):** Specified SQLite `WAL` + `BEGIN IMMEDIATE` + 3× `5 ms` jittered retry on `SQLITE_BUSY` for `record_commit`, and bounded per-connection `50 ms` I/O deadlines in `pinyin_server`.
