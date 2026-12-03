# Contracts — Pinyin IME (Windows 11 Native Rust TSF)

> **SDLC Phase:** Phase 1 — The Architect (Contracts)  
> **Scope:** Defines *what* the system must do, its typed interfaces, input validation rules, testable output invariants, closed error taxonomy, and side-effect contracts. Implementation layout and code are intentionally excluded.

---

## 1. Requirement-to-Contract Traceability

| Req ID | User Requirement | Contract Clauses |
|---|---|---|
| **REQ-1** | Native Windows 11 System IME (TSF DLL + installer/settings `.exe`) integrated into the Windows language bar across desktop and UWP/AppContainer apps | `C-01`, `C-02`, `C-06`, `C-07` |
| **REQ-2** | Sentence & phrase Pinyin conversion (full Pinyin + shorthand/jianpin, e.g., `"zg"` → `"中国"`) | `C-03` |
| **REQ-3** | Simplified/Traditional toggle (`简/繁`) + `Shift` key CN/EN switching | `C-01`, `C-03`, `C-05` |
| **REQ-4** | Local user dictionary learning (remembers frequent words & custom phrases locally) | `C-04`, `C-05` |
| **REQ-5** | Fuzzy Pinyin (`模糊音`, e.g., `z/zh`, `c/ch`, `s/sh`, `n/l`, `an/ang`, etc.) | `C-03`, `C-05` |
| **REQ-6** | Bundled open-source offline dictionary + 100% offline operation (no cloud daemon, no elevated background process, no handle leaks) | `C-02`, `C-03`, `C-04`, `C-07` |

---

## 2. Interface Signatures

### `C-01`: TSF Input Session & Key Handling Interface (In-Proc TSF DLL)

Handles Windows Text Services Framework keystrokes, composition editing, and mode toggles inside the host process.

- **`on_key_event(session_id: SessionId, key: KeyEvent) -> Result<KeyAction, ImeError>`**
  - `KeyEvent`: `{ vk: u16, scan_code: u16, is_key_down: bool, is_repeat: bool, modifiers: Modifiers { shift: bool, ctrl: bool, alt: bool, win: bool } }`
  - `KeyAction`:
    - `PassThrough` — host application processes the key unmodified.
    - `ConsumeAndUpdate(CompositionView)` — IME consumes key, updates inline pre-edit string in host context, and positions/updates candidate bar.
    - `CommitAndConsume { text: String, next_composition: Option<CompositionView> }` — commits UTF-16 text to host TSF context and either clears or updates remaining composition.
    - `ToggleMode(InputModeState)` — updates CN/EN or Simplified/Traditional state and notifies language bar / status indicator.
- **`on_focus_change(session_id: SessionId, focused: bool, caret_rect: Option<ScreenRect>) -> Result<(), ImeError>`**
  - `ScreenRect`: `{ left: i32, top: i32, right: i32, bottom: i32, dpi: u32 }`
- **`on_composition_terminated(session_id: SessionId) -> Result<(), ImeError>`**
  - Cleans up active composition state without committing unsolicited text.
- **Mode Toggle Rules:**
  - Lone tap-and-release of `Shift` (press followed by release with zero intervening non-modifier keys and duration `<= 500 ms`): toggles `InputLanguage::{Chinese, English}`. If a composition is active when toggling to `English`, the raw ASCII pre-edit buffer is committed verbatim and composition closes.
  - Configurable hotkey (default `Ctrl+Shift+F`): toggles `ScriptMode::{Simplified, Traditional}`.

### `C-02`: TSF-to-Engine Local IPC Protocol (Named Pipe RPC)

Bounded, length-prefixed binary RPC over per-user ACL-restricted Named Pipe `\\.\pipe\PinyinIme.<USER_SID>.v1`.

- **`IpcRequest`** (versioned envelope `{ protocol_version: u16, request_id: u64, payload: RequestPayload }`):
  - `Handshake { client_pid: u32, client_arch: Arch, protocol_version: u16 }`
  - `ProcessKey { session_id: SessionId, key: KeyEvent, caret_rect: Option<ScreenRect> }`
  - `SelectCandidate { session_id: SessionId, index: u8 }`
  - `UpdateCaret { session_id: SessionId, caret_rect: ScreenRect }`
  - `EndSession { session_id: SessionId }`
  - `ReloadConfig`
  - `Ping`
- **`IpcResponse`** (`{ protocol_version: u16, request_id: u64, result: Result<ResponsePayload, ImeError> }`):
  - `HandshakeAck { server_pid: u32, mode: InputModeState }`
  - `KeyResult(KeyAction)`
  - `Ack`
  - `Pong { active_sessions: u32, open_handles: u32, uptime_secs: u64 }`

### `C-03`: Pinyin Conversion Engine Interface (Core Library)

Pure, deterministic conversion from normalized ASCII Pinyin input to ranked Chinese candidates.

- **`convert(input: &PinyinInput, config: &EngineConfig) -> Result<CandidatePage, ImeError>`**
  - `PinyinInput`: `{ raw_ascii: String, cursor_pos: usize, page: u16, page_size: u8 }`
  - `EngineConfig`: `{ script: ScriptMode, fuzzy: FuzzyFlags, max_candidates: u16 }`
  - `FuzzyFlags` (bitmask of independent pairs):
    - Initials: `Z_ZH`, `C_CH`, `S_SH`, `N_L`, `R_L`, `F_H`, `K_G`
    - Finals: `AN_ANG`, `EN_ENG`, `IN_ING`, `IAN_IANG`, `UAN_UANG`
  - `CandidatePage`:
    - `preedit_segmented: String` (syllables separated by spaces or explicit `'`, e.g. `"zhong guo"`)
    - `page: u16`, `has_prev: bool`, `has_next: bool`
    - `candidates: Vec<Candidate>` where `Candidate { text: String, simplified_key: String, consumed_len: usize, source: CandidateSource, score: f32 }`
    - `CandidateSource`: `UserPhrase | UserLearned | SystemSentence | SystemWord | RawAscii`
- **`convert_script(text: &str, target: ScriptMode) -> String`**
  - Phrase-aware Simplified ↔ Traditional conversion using immutable OpenCC mappings.

### `C-04`: Local User Lexicon Store Interface (SQLite Persistence)

Records user selections and custom phrases locally with zero network activity.

- **`record_commit(pinyin_seq: &str, simplified_text: &str, timestamp_epoch_s: i64) -> Result<(), ImeError>`**
  - Increments phrase frequency, updates `last_used_epoch_s`, and records adjacent bigram transition if a prior commit occurred in the same session within `<= 30 s`.
- **`lookup_prefix(syllable_prefix: &str, fuzzy: FuzzyFlags, limit: u16) -> Result<Vec<UserLexiconEntry>, ImeError>`**
- **`upsert_custom_phrase(pinyin_seq: &str, text: &str, weight: u32) -> Result<(), ImeError>`**
- **`delete_user_entry(pinyin_seq: &str, text: &str) -> Result<bool, ImeError>`**
- **`export_user_lexicon(dest_path: &Path) -> Result<ExportStats, ImeError>`**
- **`import_user_lexicon(src_path: &Path) -> Result<ImportStats, ImeError>`**
  - Accepts UTF-8 TSV (`pinyin\tphrase[\tfrequency]`) including Google Pinyin 2.7 exported word-list format.

### `C-05`: Settings & Configuration Interface (`pinyin_ctl` & `pinyin_server`)

- **`load_config(path: &Path) -> Result<AppConfig, ImeError>`**
- **`save_config(path: &Path, config: &AppConfig) -> Result<(), ImeError>`**
- `AppConfig` (`schema_version: u32 = 1`):
  - `default_language: InputLanguage` (`Chinese` | `English`)
  - `default_script: ScriptMode` (`Simplified` | `Traditional`)
  - `shift_toggle_enabled: bool`
  - `script_toggle_hotkey: HotkeySpec`
  - `page_size: u8` (`5..=9`, default `5`)
  - `fuzzy: FuzzyFlags` (default: all `false`)
  - `user_learning_enabled: bool` (default: `true`)
  - `max_composition_len: u8` (`16..=64`, default `64`)

### `C-06`: Installer, TSF Registration & Management CLI (`pinyin_ctl.exe`)

- **`pinyin_ctl install [--install-dir <Path>]`** *(requires UAC elevation)*
  - Copies `pinyin_tsf_x64.dll`, `pinyin_tsf_x86.dll`, `pinyin_server.exe`, `pinyin_ctl.exe`, and `base_lexicon.bin` to `%ProgramFiles%\PinyinIme\` (default), registers COM CLSIDs in both 64-bit and 32-bit registry views, registers TSF profile under `zh-CN` (`0x0804`) with `GUID_TFCAT_TIP_KEYBOARD`, `GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT`, and `GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT`, and configures unprivileged logon autostart in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
- **`pinyin_ctl uninstall [--purge-user-data]`** *(requires UAC elevation)*
  - Gracefully stops `pinyin_server.exe`, unregisters TSF profile and 64-bit/32-bit COM CLSIDs, removes logon entry, and removes program files (leaving `%LOCALAPPDATA%\PinyinIme\` intact unless `--purge-user-data` is explicitly passed).
- **`pinyin_ctl status`** *(unprivileged)*
  - Returns JSON or human-readable health report: registration state (x64/x86), `pinyin_server` liveness, `open_handles`, `private_memory_bytes`, lexicon SHA-256 verification status, and SQLite schema version.
- **`pinyin_ctl import-dict <path>` / `export-dict <path>`** *(unprivileged)*
- **`pinyin_ctl settings`** *(unprivileged GUI)*

### `C-07`: Offline Lexicon Compiler CLI (`lexicon_build` — Build-Time Only)

- **`lexicon_build --pinyin-tsv <Path> --opencc-dir <Path> --out <Path>`**
  - Compiles raw Apache-2.0 source dictionaries into a single deterministic, immutable `base_lexicon.bin` containing magic bytes (`PIME`), format version (`u16`), SHA-256 integrity digest, FST/trie index, quantized log-probability unigram/bigram tables, and OpenCC phrase/character conversion maps.

---

## 3. Input Validation Rules

| Field / Input | Accepted Range / Format | Required | Normalization | Rejection Error |
|---|---|---|---|---|
| `PinyinInput.raw_ascii` | ASCII `[a-z']`, length `1..=64` | Yes | Lowercase; collapse consecutive `''` into single `'`; reject leading `'` if alone | `InvalidInput` |
| `PinyinInput.cursor_pos` | `0..=raw_ascii.len()` | Yes | Clamp not permitted; must be exact byte index on ASCII boundary | `InvalidInput` |
| `PinyinInput.page_size` | `5..=9` | Yes | None | `InvalidInput` |
| `PinyinInput.page` | `0..=999` | Yes | None | `InvalidInput` |
| `FuzzyFlags` | Only defined 12-bit mask `0x0000..=0x0FFF` | Yes | Reject unknown reserved bits | `InvalidConfig` |
| `IpcRequest` frame size | `1..=65536` bytes | Yes | None; reject oversized length prefix before allocation | `IpcProtocolViolation` |
| `IpcRequest.protocol_version` | Must equal `1` | Yes | None | `IpcVersionMismatch` |
| `UserLexicon` `pinyin_seq` | Lowercase ASCII `[a-z ]`, `1..=128` bytes, space-separated valid syllables | Yes | Trim whitespace; collapse internal spaces to single space | `InvalidInput` |
| `UserLexicon` `text` | Valid UTF-8, `1..=32` Unicode scalar values, no ASCII control chars (`< 0x20` or `0x7F`) | Yes | NFC normalization | `InvalidInput` |
| `ImportDict` file size & lines | File `<= 50 MiB`; valid UTF-8; malformed lines counted and skipped (max `10,000` invalid lines before abort) | Yes | Strip UTF-8 BOM and `\r\n` | `InvalidImportFormat` |
| `AppConfig.max_composition_len` | `16..=64` | Optional (default `64`) | None | `InvalidConfig` |
| `base_lexicon.bin` header | Magic `PIME`, `format_version == 1`, SHA-256 matches payload | Yes | None | `LexiconCorrupted` |

---

## 4. Output Invariants (Testable as Written)

1. **INV-01 (Conversion Determinism):** Given identical `PinyinInput`, `EngineConfig`, `base_lexicon.bin`, and `user_lexicon.db` snapshot, `convert()` always produces byte-for-byte identical `CandidatePage` output.
2. **INV-02 (Candidate Ordering Monotonicity):** For every `CandidatePage` returned by `convert()`, candidates are strictly sorted in non-increasing order of `score` (`candidates[i].score >= candidates[i+1].score`), with deterministic lexicographic tie-breaking on `text`, and contain zero duplicate `text` values within a full result set.
3. **INV-03 (Shorthand / Jianpin Coverage):** For any multi-syllable phrase in the active lexicon whose syllable initials form string `s` (e.g., `"zhong guo"` → `"zg"`), `convert("zg")` includes `"中国"` (or `"中國"` in `Traditional` mode) in the candidate set when `raw_ascii` matches `s`.
4. **INV-04 (Fuzzy Symmetry):** When a fuzzy pair `(A, B)` is enabled in `FuzzyFlags` (e.g., `Z_ZH`), querying with `A` (e.g., `"zongguo"`) includes the canonical candidates for `B` (`"中国"`), and disabling that flag removes cross-mapped candidates that do not match the exact Pinyin.
5. **INV-05 (Script Consistency):** When `ScriptMode::Traditional` is active, every candidate's `text` equals `convert_script(candidate.simplified_key, ScriptMode::Traditional)`, and `record_commit` always normalizes the learning key to `simplified_key` so learning persists symmetrically across `簡/繁` toggles.
6. **INV-06 (User Learning Monotonicity):** After `record_commit(pinyin, phrase, t)` is called `k` times with `user_learning_enabled = true`, the score of `(pinyin, phrase)` in subsequent `convert(pinyin)` calls is strictly greater than its pre-commit score (up to the configured recency/frequency saturation ceiling).
7. **INV-07 (Fail-Open Host Safety):** If `pinyin_server.exe` is unreachable, crashes, or exceeds the `50 ms` IPC deadline, `pinyin_tsf` returns `KeyAction::PassThrough` (never hangs the host application's UI thread and never panics across an FFI/COM boundary).
8. **INV-08 (Zero Network Activity):** Neither `pinyin_tsf`, `pinyin_server.exe`, nor `pinyin_ctl.exe` ever opens a TCP, UDP, or WinHTTP/WinInet socket under any code path.
9. **INV-09 (Zero Admin Background Execution):** `pinyin_server.exe` refuses to elevate and operates strictly at Medium Integrity (standard user). Only explicit `pinyin_ctl install` / `uninstall` invocations require elevation.
10. **INV-10 (Bounded OS Handle Stability):** Under a sustained soak test of `10,000` sequential `ProcessKey` / `convert` / `record_commit` / `EndSession` cycles, `pinyin_server.exe` open OS handle count remains bounded (`delta <= 16` handles between cycle `500` and cycle `10,000`).
11. **INV-11 (Idempotent Registration & Unregistration):** Running `pinyin_ctl install` twice in a row succeeds and leaves registry/files identical to a single run; running `pinyin_ctl uninstall` when already uninstalled succeeds without error.
12. **INV-12 (Candidate Page Bounds):** For every `CandidatePage`, `candidates.len() <= input.page_size as usize`, and `has_prev == (input.page > 0)`.

---

## 5. Closed Error Taxonomy

Every fallible operation MUST return one of these exact categories. Errors outside this closed set are defects.

| Error Category | Trigger Condition | Caller-Facing Behavior |
|---|---|---|
| `InvalidInput` | Any input fails Section 3 validation (invalid ASCII, out-of-bounds cursor/page, control chars) | Reject operation; preserve prior composition/store state |
| `InvalidConfig` | `config.toml` syntax error, unsupported `schema_version`, or out-of-range config value | Fall back to safe defaults on startup (log warning); reject save in `pinyin_ctl` |
| `InvalidImportFormat` | Dictionary import file missing, `> 50 MiB`, non-UTF-8, or exceeds `10,000` malformed lines | Abort import atomically; zero partial rows committed |
| `LexiconCorrupted` | `base_lexicon.bin` missing, invalid magic/version, or SHA-256 mismatch | Refuse engine start; surface actionable error in `pinyin_ctl status`; TSF fails open |
| `StorageIoFailure` | SQLite open/write/checkpoint failure, disk full, or OS permission denied on `%LOCALAPPDATA%\PinyinIme\` | Degrade gracefully to read-only base lexicon (never drop user keystrokes) |
| `StorageSchemaMismatch` | `user_lexicon.db` has an unknown future `user_version` or failed migration | Refuse destructive overwrite; preserve existing DB untouched; surface error |
| `IpcUnavailable` | Named pipe does not exist or connection refused (`pinyin_server.exe` not running) | TSF attempts bounded on-demand spawn (rate-limited: max 1 attempt per 5s) and returns `PassThrough` |
| `IpcTimeout` | Named pipe read/write exceeds `50 ms` deadline | Cancel pending RPC; close/reset pipe handle; TSF returns `PassThrough` |
| `IpcProtocolViolation` | Malformed binary frame, frame `> 64 KiB`, or client SID/integrity check failure | Drop pipe connection immediately; log security/protocol event |
| `IpcVersionMismatch` | Client and server `protocol_version` differ | Reject handshake; TSF fails open (`PassThrough`) |
| `ElevationRequired` | `pinyin_ctl install` or `uninstall` invoked without Administrator token | Exit non-zero with explicit elevation instruction; make zero partial changes |
| `RegistrationFailure` | Win32 COM registry write or `ITfInputProcessorProfileMgr` call returns failure `HRESULT` | Roll back any partial registry entries written during the failed operation |

---

## 6. Side-Effect Contract

| Operation | Writes / Emits / Schedules | Idempotent? | Retry Semantics |
|---|---|---|---|
| `on_key_event` (TSF DLL) | Mutates in-memory TSF composition range in host app; sends bounded RPC over local Named Pipe. Zero disk writes, zero registry writes. | No (stateful per keystroke) | On `IpcTimeout`/`IpcUnavailable`, do NOT retry synchronously on UI thread; return `PassThrough` immediately. |
| `convert` (Engine) | Pure read against mmap `base_lexicon.bin` and read-only SQLite snapshot. Zero writes. | Yes | Safe to retry arbitrarily. |
| `record_commit` (Store) | Appends/updates row in SQLite WAL (`user_lexicon.db`) inside an atomic transaction (`BEGIN IMMEDIATE`). | No (increments frequency counter) | Retry up to 3 times on `SQLITE_BUSY` with 5 ms jittered backoff; drop silently after exhaustion (never block typing). |
| `upsert_custom_phrase` / `delete_user_entry` | Atomic SQLite transaction in `user_lexicon.db`. | Yes | Safe to retry on `SQLITE_BUSY`. |
| `import_user_lexicon` | Single atomic SQLite transaction upserting parsed entries. | Yes (upsert max/merge semantics) | Safe to re-run; partial failure rolls back entire transaction. |
| `save_config` | Atomic write-temp-fsync-rename to `%LOCALAPPDATA%\PinyinIme\config.toml`, then sends `ReloadConfig` RPC. | Yes | Safe to retry; old file stays intact if write fails. |
| `pinyin_ctl install` | Writes binaries to `%ProgramFiles%\PinyinIme\`, HKLM COM CLSIDs (x64+x86), TSF profile registration, and `HKCU\...\Run` entry. Zero scheduled tasks, zero Windows services. | Yes (`INV-11`) | Safe to re-run; failures roll back partial registration. |
| `pinyin_ctl uninstall` | Signals graceful stop to `pinyin_server.exe`, removes TSF profile, HKLM COM CLSIDs, `HKCU\...\Run`, and `%ProgramFiles%\PinyinIme\`. | Yes (`INV-11`) | Safe to re-run; if DLL is still loaded in a running host app, marks file for reboot cleanup via `MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT)`. |
