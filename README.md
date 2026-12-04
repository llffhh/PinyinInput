# PinyinInput — Windows 11 Native Rust TSF IME

A **100% offline**, zero-elevation, native Windows 11 Text Services Framework (TSF) Simplified/Traditional Chinese Pinyin Input Method Editor written in Rust — built as a clean, modern replacement for legacy Google Pinyin 2.7.

---

## Features

- **Native Windows 11 TSF Integration (`x64` & `x86`):** Thin in-process COM/TSF DLL (`pinyin_tsf_x64.dll` and `pinyin_tsf_x86.dll`) compatible with 64-bit, 32-bit, elevated, and sandboxed UWP/AppContainer apps, with `std::panic::catch_unwind` at every Win32 COM boundary (`TB-1`) and `50 ms` fail-open pass-through (`INV-07`).
- **Full-Sentence & Jianpin Conversion:** Syllable-lattice segmentation + bounded beam Viterbi ranking with full-pinyin phrases, sentences, and shorthand/jianpin (`"zg"` → `"中国"`).
- **12-Pair Symmetric Fuzzy Pinyin (`模糊音`):** Independent flags for `z/zh`, `c/ch`, `s/sh`, `n/l`, `r/l`, `f/h`, `k/g`, `an/ang`, `en/eng`, `in/ing`, `ian/iang`, and `uan/uang` with exact-ahead-of-fuzzy tie-breaking.
- **Phrase-Aware `简/繁` Conversion & `Shift` Toggle:**
  - Lone tap-and-release of `Shift` (`<= 500 ms`) toggles Chinese / English (committing active raw ASCII pre-edit verbatim when switching to English).
  - `Ctrl+Shift+F` (configurable) toggles Simplified / Traditional using longest-match OpenCC `STPhrases` + `STCharacters` (e.g., `"头发"` → `"頭髮"`, `"发展"` → `"發展"`).
- **Local User Dictionary Learning:** Per-user SQLite WAL store (`%LOCALAPPDATA%\PinyinIme\user_lexicon.db`) with session-isolated `<= 30 s` bigram learning, custom phrases, and atomic UTF-8 TSV import/export (compatible with Google Pinyin 2.7 exported word lists).
- **Zero-Elevation, Zero-Network Security Posture:**
  - `pinyin_server.exe` runs strictly at **Medium Integrity** (refuses elevated execution, zero Windows Services or Scheduled Tasks).
  - Per-user Named Pipe (`\\.\pipe\PinyinIme.<USER_SID>.v1`) protected with `PIPE_REJECT_REMOTE_CLIENTS`, `OWNER_USER` + `ALL APPLICATION PACKAGES` (`S-1-15-2-1`) DACL, Low mandatory integrity SACL, pre-allocation `<= 64 KiB` frame bounds, and kernel caller-integrity enforcement on `Shutdown`/`ReloadConfig`.
  - **100% offline (`INV-08`):** Zero network crates (`deny.toml` enforced) and zero `std::net` / WinHTTP / WinInet calls.
  - **PII-safe diagnostics:** Rotating local logs (`<= 5 MiB × 3`) never log typed ASCII, pre-edit strings, candidates, or committed phrases.

---

## Architecture

PinyinInput uses a split-process architecture across 7 Rust workspace crates (see [design.md](design.md) for full contracts, invariants, and trust boundaries):

| Crate | Kind | Responsibility |
|---|---|---|
| `pinyin_protocol` | `lib` | Shared domain types, closed `ImeError` (`E-01`–`E-12`), `FuzzyFlags`, bounded `postcard` IPC framing, SID pipe naming, atomic `AppConfig` load/save |
| `pinyin_store` | `lib` | Per-user SQLite WAL store (`user_lexicon.db`), unigram/bigram learning, fuzzy prefix lookup, atomic TSV import/export |
| `pinyin_engine` | `lib` | SHA-256-verified read-only `mmap` `BaseLexicon` (`fst`), syllable-lattice Viterbi converter, 12-pair fuzzy expansion, OpenCC S2T, lexicon builder library |
| `lexicon_build` | `bin` | Offline build-time CLI compiling Apache-2.0 source dictionaries into `base_lexicon.bin` |
| `pinyin_server` | `lib` + `bin` | Per-user Medium-Integrity Named Pipe IPC server, session router, Direct2D floating candidate bar host, RAII handle lifecycle |
| `pinyin_tsf` | `rlib` + `cdylib` | Thin in-proc COM/TSF DLL (`x86_64` & `i686`), keystroke/mode state machine, `50 ms` fail-open Named Pipe client |
| `pinyin_ctl` | `lib` + `bin` | UAC-gated idempotent installer/uninstaller, unprivileged `status`, `import-dict`/`export-dict`, and native Win32 `settings` GUI |

---

## Prerequisites & Building From Source

- **OS:** Windows 11 (`x86_64`, Build `22000+`)
- **Toolchain:** Rust `1.100.1` (pinned in [rust-toolchain.toml](rust-toolchain.toml)) with `clippy`, `x86_64-pc-windows-msvc`, and `i686-pc-windows-msvc`
- **Build Tools:** Visual Studio 2022 Build Tools + Windows 11 SDK (`10.0.26100.0`)

### Compile Release Binaries

```powershell
# 1. Build x64 binaries (pinyin_server.exe, pinyin_ctl.exe, lexicon_build.exe)
cargo build --release --workspace --bins

# 2. Build 64-bit and 32-bit TSF COM DLLs
cargo build --release -p pinyin_tsf --target x86_64-pc-windows-msvc
cargo build --release -p pinyin_tsf --target i686-pc-windows-msvc
```

### Compile `base_lexicon.bin`

Compile an offline verified base lexicon from Apache-2.0 `rime-pinyin-simp` TSV (`phrase\tpinyin\tfreq`) and `OpenCC 1.1.9` (`STPhrases.txt` + `STCharacters.txt`):

```powershell
.\target\release\lexicon_build.exe `
  --pinyin-tsv path\to\pinyin_simp.tsv `
  --opencc-dir path\to\opencc_1.1.9 `
  --out dist\base_lexicon.bin
```

Stage all 5 install artifacts into `dist\`:
- `dist\pinyin_tsf_x64.dll` (from `target\x86_64-pc-windows-msvc\release\pinyin_tsf.dll`)
- `dist\pinyin_tsf_x86.dll` (from `target\i686-pc-windows-msvc\release\pinyin_tsf.dll`)
- `dist\pinyin_server.exe` (from `target\release\pinyin_server.exe`)
- `dist\pinyin_ctl.exe` (from `target\release\pinyin_ctl.exe`)
- `dist\base_lexicon.bin`

---

## Installation & Usage

### Install (Requires Administrator / UAC Elevation)

Run from an **elevated PowerShell** prompt:

```powershell
.\dist\pinyin_ctl.exe install --source-dir .\dist
```

This copies the 5 artifacts to `%ProgramFiles%\PinyinIme\`, registers 64-bit & 32-bit COM CLSIDs (`{7A4B2C91-5E3D-4F8A-9B12-6D8E4A3C1F05}`), registers the `zh-CN` (`0x0804`) TSF profile (`{9C3E6A12-8B4F-4D21-A7E5-3F9B2C1D8E40}`) with Immersive/AppContainer & SysTray support, and adds a double-quoted per-user logon entry in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

### Everyday Unprivileged Commands

```powershell
# Inspect registration, live server health, handle count, lexicon SHA-256, and SQLite schema version
pinyin_ctl status
pinyin_ctl status --json

# Open the native Win32 settings GUI (fuzzy Pinyin, page size, default script, Shift toggle)
pinyin_ctl settings

# Import / export UTF-8 TSV user dictionary (Google Pinyin 2.7 format supported)
pinyin_ctl import-dict .\my_words.tsv
pinyin_ctl export-dict .\backup_words.tsv
```

### Configuration (`%LOCALAPPDATA%\PinyinIme\config.toml`)

Missing config files default cleanly to Chinese / Simplified, `page_size = 5`, `max_composition_len = 64`, `shift_toggle_enabled = true`, `user_learning_enabled = true`, and `Ctrl+Shift+F` for `简/繁` toggling. Saving via `pinyin_ctl settings` atomically writes `config.toml` and hot-reloads `pinyin_server.exe` without restarting.

### Uninstall (Requires Administrator / UAC Elevation)

```powershell
# Preserves %LOCALAPPDATA%\PinyinIme\ user dictionary & config by default
pinyin_ctl uninstall

# Also remove local user dictionary, config, and logs
pinyin_ctl uninstall --purge-user-data
```

---

## Testing & Verification

```powershell
# Lint (x64 workspace + i686 TSF DLL)
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p pinyin_tsf --target i686-pc-windows-msvc -- -D warnings

# Unit tests across all 7 crates (52 tests)
cargo test --workspace --lib --bins

# Locked non-smoke acceptance suite (41 tests, incl. proptest & 10k-cycle handle soak)
cargo test --test acceptance

# Live Phase 4 Smoke E2E journeys J-01..J-05 (run at Medium Integrity)
cargo build --workspace --bins
cargo test --test smoke
```

---

## Attribution & Licensing

- Built with official Microsoft `windows` / `windows-core` bindings (MIT / Apache-2.0) and bundled SQLite via `rusqlite`.
- Offline base dictionary sources:
  - [`rime-pinyin-simp`](https://github.com/rime/rime-pinyin-simp) — **Apache-2.0**
  - [`OpenCC 1.1.9`](https://github.com/BYVoid/OpenCC) (`STPhrases.txt`, `STCharacters.txt`) — **Apache-2.0**
- See [CHANGELOG.md](CHANGELOG.md) for release history and [design.md](design.md) for architecture contracts.
