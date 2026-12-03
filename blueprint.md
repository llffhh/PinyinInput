# Blueprint — Pinyin IME (Windows 11 Native Rust TSF)

> **SDLC Phase:** Phase 1 — The Architect (Blueprint)  
> **Scope:** Defines *where* system boundaries lie, pinned stack versions, component topology, trust boundaries, and persistence/migration architecture.

---

## 1. Stack Summary (Pinned Versions)

| Layer | Technology | Pinned Version | Notes / Host Status |
|---|---|---|---|
| **Language** | Rust (Edition `2021`) | `1.85.0` (pinned via `rust-toolchain.toml`) | **Prerequisite:** Install `rustup` + targets `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc` before Phase 3 (not yet installed on host). |
| **Native Linker & SDK** | MSVC Build Tools 2022 + Windows 11 SDK | VS 2022 Build Tools (`VC`) + SDK `10.0.26100.0` | **Verified installed** on host. |
| **Win32 / COM / TSF Bindings** | `windows` + `windows-core` crates | `0.58.0` | Official Microsoft Rust Win32/TSF/Direct2D bindings (MIT / Apache-2.0). |
| **IPC Framing & Serialization** | Windows Named Pipes + `postcard` + `serde` | `postcard 1.1.1`, `serde 1.0.217` | Zero-allocation-friendly compact binary framing (`<= 64 KiB`). |
| **Immutable Base Lexicon** | `fst` + `memmap2` + `sha2` | `fst 0.4.7`, `memmap2 0.9.5`, `sha2 0.10.8` | Zero-copy mmap prefix/FST lookup + SHA-256 verification. |
| **Open-Source Dictionary Data** | `rime-pinyin-simp` + `OpenCC` tables | `rime-pinyin-simp` (pinned commit) + `OpenCC 1.1.9` | Both **Apache-2.0** licensed; 100% offline. |
| **User Lexicon Datastore** | Embedded SQLite via `rusqlite` (`bundled`) | `rusqlite 0.32.1` (SQLite `3.46.1`) | Per-user WAL database under `%LOCALAPPDATA%\PinyinIme\`. |
| **Config Format** | `toml` | `toml 0.8.19` | Human-readable `%LOCALAPPDATA%\PinyinIme\config.toml`. |
| **Candidate Bar & Settings UI** | Native Win32 + Direct2D / DirectWrite (`windows` crate) | SDK `10.0.26100.0` / `windows 0.58.0` | Zero WebView/Electron bloat; crisp HiDPI rendering. |
| **Auth / OS Security** | Windows Token SID & DACL ACLs | Win32 `ConvertStringSecurityDescriptorToSecurityDescriptorW` | Per-user pipe isolation (`S-1-5-...` + AppContainer `ALL APPLICATION PACKAGES` read/write). |
| **Observability** | `tracing` + `tracing-subscriber` + `tracing-appender` | `tracing 0.1.41`, `tracing-subscriber 0.3.19`, `tracing-appender 0.2.3` | Bounded rotating local logs (`<= 5 MB × 3 files`) in `%LOCALAPPDATA%\PinyinIme\logs\`; **never logs typed user text in release builds**. |
| **Testing & Property Verification** | `cargo test` + `proptest` | `proptest 1.6.0` | Property tests for invariants `INV-01`..`INV-12`. |
| **CI & Static Analysis** | GitHub Actions (`windows-2022`) + `clippy` + `cargo-audit` + `cargo-deny` | `cargo-audit 0.21.1`, `cargo-deny 0.16.4` | Builds both `x86_64` and `i686` targets; enforces zero warnings and clean CVEs. |
| **Deployment Target** | Windows 11 (`x86_64`, Build `22000+`, tested on `26200`) | Native installer via `pinyin_ctl.exe` | Supports both 64-bit and 32-bit host apps + UWP/AppContainer apps. |

---

## 2. Component Diagram

```mermaid
flowchart LR
    subgraph HostZone["Host Application Process (64-bit / 32-bit / UWP AppContainer)"]
        HostApp["Host App + Windows TSF Manager · Win11 26200"]
        TsfDll["pinyin_tsf DLL · Rust 1.85 · windows 0.58 · x64/x86 COM"]
    end

    subgraph UserZone["Per-User Unprivileged Session (Medium Integrity — NEVER Admin)"]
        Pipe["Per-User Named Pipe · ACL-Restricted · postcard 1.1"]
        Server["pinyin_server.exe · Rust 1.85 · Win32/Direct2D UI Host"]
        Engine["Pinyin Engine Core · Rust 1.85 · fst 0.4.7 · Viterbi/Fuzzy/OpenCC"]
        UiBar["Candidate Bar Window · Win32 Layered + Direct2D"]
        CtlUser["pinyin_ctl.exe (Settings/Status/Import) · Rust 1.85"]
    end

    subgraph StorageZone["Local Filesystem (100% Offline)"]
        BaseLex["base_lexicon.bin · Read-Only mmap · SHA-256 Verified"]
        UserDb["user_lexicon.db · SQLite 3.46.1 WAL · Per-User ACL"]
        Config["config.toml · Schema v1 · Atomic Write"]
    end

    subgraph AdminZone["On-Demand UAC Elevated Zone (Install / Uninstall Only)"]
        CtlAdmin["pinyin_ctl.exe (install / uninstall) · Rust 1.85 · Elevated"]
        Registry["Windows Registry HKLM COM CLSIDs + TSF Profile + ProgramFiles"]
    end

    subgraph BuildZone["Offline Build Pipeline (Developer / CI Only)"]
        RawDict["rime-pinyin-simp + OpenCC 1.1.9 (Apache-2.0)"]
        LexBuild["lexicon_build CLI · Rust 1.85"]
    end

    HostApp <-->|"C-01: TSF Key/Composition/Caret"| TsfDll
    TsfDll <-->|"C-02: Bounded Binary RPC (<=64KiB, 50ms)"| Pipe
    Pipe <-->|"C-02: Session Dispatch"| Server
    Server -->|"C-03: convert / convert_script"| Engine
    Server -->|"C-01: Caret Rect + CandidatePage"| UiBar
    Engine -->|"Read-only mmap"| BaseLex
    Engine <-->|"C-04: lookup_prefix / record_commit"| UserDb
    Server <-->|"C-05: load_config / ReloadConfig"| Config
    CtlUser <-->|"C-04: import / export"| UserDb
    CtlUser <-->|"C-05: save_config"| Config
    CtlUser <-->|"C-02: Ping / ReloadConfig"| Pipe
    CtlAdmin -->|"C-06: Register x64/x86 COM & TSF Profile"| Registry
    RawDict -->|"C-07: Compile"| LexBuild
    LexBuild -->|"C-07: Emit Signed/Hashed Asset"| BaseLex
```

---

## 3. Trust Boundaries

Every crossing below MUST be threat-modeled with STRIDE in Phase 2 (`threat_model.md`).

| Boundary ID | Crossing | Untrusted Side | Trusted Side | Enforcement Controls |
|---|---|---|---|---|
| **TB-1** | **Host App → `pinyin_tsf` DLL** (`C-01`) | Arbitrary host process (browser, game, UWP AppContainer, elevated app) passing keystrokes & COM calls | In-proc TSF DLL state machine | Validate all COM pointers/offsets, catch/prevent any Rust panic from unwinding across FFI (`catch_unwind` at COM boundary), enforce `max_composition_len <= 64`, fail open (`PassThrough`) on error. |
| **TB-2** | **TSF DLL (Host / AppContainer) → Named Pipe → `pinyin_server.exe`** (`C-02`) | Any process running as the current user or AppContainer (`ALL APPLICATION PACKAGES`) connecting to the pipe | Per-user `pinyin_server.exe` holding SQLite write access | Pipe named with user SID (`\\.\pipe\PinyinIme.<SID>.v1`); DACL grants access ONLY to `OWNER_USER` + `ALL APPLICATION PACKAGES` (explicitly denies other local users, `Everyone`, and `NETWORK`). Enforce `protocol_version == 1`, hard `64 KiB` frame cap, `50 ms` read/write timeouts, and strict input validation before decoding. |
| **TB-3** | **External Files (Import Dictionary / `config.toml` / `base_lexicon.bin`) → `pinyin_ctl` & `pinyin_server`** (`C-04`, `C-05`, `C-07`) | User-supplied dictionary import file, manually edited config, or tampered binary asset | Engine & SQLite user store | Verify `base_lexicon.bin` SHA-256 digest before `mmap` (read-only from `%ProgramFiles%\PinyinIme\`, admin-writable only); enforce `50 MiB` cap, UTF-8/control-char filtering, and parameterized SQLite queries (`?1, ?2`) on all imports; atomic temp-file rename for `config.toml`. |
| **TB-4** | **Unprivileged User → UAC Elevation → `pinyin_ctl install/uninstall`** (`C-06`) | Unprivileged caller / working directory | Administrator token writing `HKLM` COM registrations and `%ProgramFiles%\PinyinIme\` | Verify elevation token explicitly (`ElevationRequired` if not admin); quote all binary paths in registry/`HKCU\...\Run` (no unquoted path vulnerabilities); validate source binary paths before copying to `%ProgramFiles%`; never register an elevated service or scheduled task. |

---

## 4. Persistence Map & Expand-Contract Migration Sequence

### 4.1 Data Ownership

| Artifact / Datastore | Location | Owner Component | Access Mode | ACL / Scope |
|---|---|---|---|---|
| `base_lexicon.bin` | `%ProgramFiles%\PinyinIme\base_lexicon.bin` | Built by `lexicon_build`; installed by `pinyin_ctl install` | Read-only (`mmap`) by `pinyin_server.exe` | Admin write, Users + `ALL APPLICATION PACKAGES` read |
| `user_lexicon.db` (+ `-wal`/`-shm`) | `%LOCALAPPDATA%\PinyinIme\user_lexicon.db` | Owned exclusively by `pinyin_server.exe` (and `pinyin_ctl` import/export via SQLite WAL busy-timeout) | Read/Write (`WAL`, `synchronous=NORMAL`) | Current User only (no world/other-user read) |
| `config.toml` | `%LOCALAPPDATA%\PinyinIme\config.toml` | Written by `pinyin_ctl`; read by `pinyin_server.exe` | Atomic write-rename / read | Current User only |
| Rotating diagnostic logs | `%LOCALAPPDATA%\PinyinIme\logs\server.log` | `pinyin_server.exe` | Append (max `5 MiB × 3`) | Current User only; **PII/keystroke redaction enforced** |
| COM & TSF Registration | `HKLM\SOFTWARE\Classes\CLSID\{...}`, `HKLM\SOFTWARE\WOW6432Node\Classes\CLSID\{...}`, TSF Profile Store | `pinyin_ctl install/uninstall` | Write on install/uninstall; OS reads on process load | Admin write, System/Users read |

### 4.2 Initial Logical Schema (`user_lexicon.db`, `PRAGMA user_version = 1`)

- `user_unigrams(pinyin TEXT NOT NULL, simplified_text TEXT NOT NULL, freq INTEGER NOT NULL, is_custom INTEGER NOT NULL DEFAULT 0, last_used_epoch_s INTEGER NOT NULL, PRIMARY KEY (pinyin, simplified_text))`
- `user_bigrams(prev_text TEXT NOT NULL, next_pinyin TEXT NOT NULL, next_text TEXT NOT NULL, freq INTEGER NOT NULL, last_used_epoch_s INTEGER NOT NULL, PRIMARY KEY (prev_text, next_pinyin, next_text))`
- `schema_migrations(version INTEGER PRIMARY KEY, applied_at_epoch_s INTEGER NOT NULL, checksum TEXT NOT NULL)`

### 4.3 Expand-Contract Migration Sequence (Schema & Lexicon Evolution)

All future schema changes to `user_lexicon.db`, `config.toml`, or `base_lexicon.bin` MUST follow a three-stage **Expand → Switchover → Contract** sequence:

1. **Stage 1 — Expand (Additive, Backward-Compatible):**
   - Before modifying `user_lexicon.db`, create a point-in-time backup copy (`user_lexicon.db.v<N>.bak`) via SQLite Online Backup API.
   - Apply strictly additive DDL only (`ADD COLUMN` with defaults, new tables/indexes) inside an exclusive transaction and record the version in `schema_migrations`.
   - *Compatibility:* Both version `N` and version `N+1` binaries can safely read the expanded schema.
   - **Backfill Strategy:** For table backfills (e.g., recomputing normalized syllable keys), execute in batches of **`5,000` rows per transaction** with `SQLITE_BUSY` yielding. Estimated runtime: `< 150 ms` for a typical user lexicon (`10,000` rows) and `< 1.5 s` for a heavy power-user lexicon (`100,000` rows).
   - **Stage 1 Rollback:** Restore `user_lexicon.db.v<N>.bak` atomically (or run `N` binary directly against additive columns without data loss).
2. **Stage 2 — Switchover (Dual-Read / New-Write):**
   - `pinyin_server.exe` (`N+1`) reads from new columns/tables with fallback to legacy columns, writes exclusively to the new schema, and bumps `PRAGMA user_version = N+1`.
   - For `base_lexicon.bin`: installer stages `base_lexicon.bin.new`, verifies SHA-256, and atomically replaces `base_lexicon.bin` after restarting `pinyin_server.exe`.
   - *Compatibility:* Forward-compatible with `N+1`; `N` binary checks `PRAGMA user_version > supported` and returns `StorageSchemaMismatch` rather than corrupting data.
   - **Stage 2 Rollback:** Stop `pinyin_server.exe`, downgrade binary to `N`, and restore `user_lexicon.db.v<N>.bak` (plus optional TSV export of commits made during `N+1`).
3. **Stage 3 — Contract (Destructive Cleanup — Separate Subsequent Release):**
   - Only after a full soak window on `N+1` with zero rollbacks, a subsequent release (`N+2`) removes deprecated columns/tables via SQLite table-rebuild (`CREATE TABLE new → INSERT SELECT → DROP old → RENAME`) and archives `user_lexicon.db.v<N>.bak` (never deleting user backups without retention policy).
   - **Stage 3 Rollback:** Restore pre-contract backup snapshot taken immediately prior to Stage 3 execution.
