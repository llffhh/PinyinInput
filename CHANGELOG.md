# Changelog

All notable changes to **PinyinInput** are documented in this file.

## [0.1.0] - 2026-12-04

### Added
- **Split-Process Native Windows 11 Rust TSF IME (`C-01`–`C-07`):**
  - `pinyin_protocol`: Shared domain types, closed error taxonomy (`E-01`–`E-12`), strict 12-bit `FuzzyFlags` validation, bounded `<= 64 KiB` pre-allocation-checked `postcard` IPC framing, strict Windows SID pipe naming, and validated atomic `AppConfig` persistence (`C-02`, `C-05`).
  - `pinyin_store`: Per-user SQLite WAL local lexicon store (`PRAGMA user_version = 1`), `E-06` future-schema protection, session-isolated `<= 30 s` bigram learning with `SQLITE_BUSY` retries, custom phrase CRUD, fuzzy prefix lookup, and bounded `<= 50 MiB` atomic UTF-8 TSV import/export (`C-04`).
  - `pinyin_engine` & `lexicon_build`: Deterministic offline `base_lexicon.bin` compiler (`PIME` magic + SHA-256 + `fst` index + quantized unigram/bigram tables + OpenCC `STPhrases`/`STCharacters`), open-handle SHA-256 verification before read-only `memmap2` mapping (`E-04`), syllable-lattice segmentation, jianpin shorthand (`INV-03`), 12-pair symmetric fuzzy expansion with exact-ahead-of-fuzzy tie-breaking (`INV-04`), bounded beam Viterbi ranking, phrase-aware OpenCC `简/繁` conversion (`INV-05`), and graceful read-only fallback on `E-05` (`C-03`, `C-07`).
  - `pinyin_server`: Per-user Medium-Integrity (`INV-09`) Named Pipe server (`D:(A;;GRGW;;;<SID>)(A;;GRGW;;;AC)S:(ML;;NW;;;LW)` + `PIPE_REJECT_REMOTE_CLIENTS`) enforcing `50 ms` I/O deadlines, kernel caller integrity checks (`E-09` immediate disconnect on Low/AppContainer `Shutdown`/`ReloadConfig`), live `ReloadConfig` hot-reload, RAII OS handle safety (`INV-10`), headless-safe Win32/Direct2D candidate bar UI, and PII-redacted bounded rotating local logs (`C-02`).
  - `pinyin_tsf`: Dual-architecture (`x86_64` & `i686`) in-proc Win32 COM/TSF DLL with `catch_unwind` across every `extern "system"` boundary (`TB-1`), deterministic lone `Shift <= 500 ms` CN/EN toggle, `Ctrl+Shift+F` script toggle, and `50 ms` fail-open Named Pipe transport with `5 s` rate-limited on-demand server spawn (`C-01`, `INV-07`).
  - `pinyin_ctl`: UAC-gated idempotent installer/uninstaller with reverse-order rollback (`E-11`, `E-12`, `INV-11`), double-quoted `HKLM` x64/x86 COM & `HKCU\...\Run` paths (`TB-4`), TSF `zh-CN` (`0x0804`) profile registration, `MoveFileExW` locked-DLL cleanup, unprivileged `status [--json]`, `import-dict`/`export-dict`, and native Win32 `settings` GUI (`C-06`).
- **Locked Verification & Security Guardrails:**
  - `deny.toml` and static acceptance gate enforcing zero network crates and zero socket/WinHTTP/WinInet usage (`INV-08`).
  - Locked non-smoke acceptance suite (`41` tests incl. `proptest` invariants & `10,000`-cycle handle soak), workspace unit suite (`52` tests), and live Phase 4 Smoke E2E suite (`J-01`–`J-05`).
  - Configured `.github/workflows/sdlc-ci.yml` for Rust `1.100.1` lint, dual-arch TSF build, unit tests, and locked acceptance tests.
