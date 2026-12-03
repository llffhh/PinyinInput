# task.md — PinyinInput (Windows 11 Native Rust TSF IME)

> **Workflow:** Standard SDLC — Phase 2 (Coder)
> **Assigned to:** Phase 2 Coder swarm workers
> **Source of truth:** `design.md` Sections A (the WHAT) and B (the WHERE)
> **Status:** `Completed — Phase 3 Audited & Phase 4 Smoke E2E Passed`

---

## Acceptance Baseline (filled by Reviewer — Phase 1.5 Standard)
<!-- Read-only for the Coder. The Auditor checks the directory is unchanged since the latest SHA below. -->
<!-- On re-baselining, add the new SHA as a new line; never delete earlier lines (audit trail). -->
- **Directory:** `tests/acceptance/`
- **Baseline SHA:** `7063fa2ae731e536116d570bb1e41a4e63b4a5f4` — 2026-12-03 — initial baseline
- **Baseline SHA:** `f873cc8445943b8ae7f7093cc380997a9695a8fd` — 2026-12-04 — Phase 1.5 re-baseline (`smoke/main.rs` Windows `ProgramW6432` & `System32\whoami.exe`)

## Coder Checkpoints (filled by Coordinator — before each Coder invocation)
<!-- Read-only for the Coder. The Auditor's boundary check compares against the latest line. Add one line per invocation; never delete earlier lines (audit trail). -->
<!-- Trigger: initial | rejected by <phase> | re-baseline | Phase 1 revision. Any commit after the latest checkpoint (re-baseline, Phase 1 revision) needs a new checkpoint before the Coder runs again. -->
<!-- Rejection limit: the first three "rejected by" lines need no decision. Before writing the fourth (and every later one), stop and ask the user; record the decision on that line, e.g. "rejected by Auditor — round 5 approved by [user]". -->
- **Checkpoint SHA:** `5386be613e3cc75b93f771364094716d649cf9f7` — 2026-12-03 23:50 — invocation 1 — initial
- **Checkpoint SHA:** `5386be613e3cc75b93f771364094716d649cf9f7` — 2026-12-04 00:58 — invocation 2 — rejected by Auditor

## Setup & Scaffolding
- [x] Pin toolchain (`rust-toolchain.toml` at `1.100.1` with `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc`) and supply-chain rules (`deny.toml` banning network crates per `INV-08`)
- [x] Create workspace crates matching the components in `design.md` Section A.2 & B.2 (`pinyin_protocol`, `pinyin_store`, `pinyin_engine`, `lexicon_build`, `pinyin_server`, `pinyin_tsf`, `pinyin_ctl`)
- [x] Pin dependencies in `Cargo.toml` consistent with the Stack Summary in `design.md` Section B.1 (zero undeclared or network dependencies)

## Acceptance Tests (Locked — Run Only)
<!-- Written by the Reviewer (Phase 1.5 Standard). Do not create, modify, or delete anything in tests/acceptance/. -->
<!-- Standard: tests/acceptance/smoke/ holds E2E tests that run in Phase 4 — do not run them here. -->
<!-- If a test looks wrong, stop and report it under "Flagged for Auditor" with the test name and clause ID. -->
- [x] Ran the non-smoke acceptance suite (`cargo test --test acceptance`) before writing code — all tests FAILING (red)

## Core Implementation
<!-- Implement only what is needed to satisfy design.md and make the locked acceptance tests pass. -->
<!-- Respect component and trust boundaries in design.md Section B. Internal HOW is the Coder's choice. -->
- [x] **Protocol, Framing & Configuration (`pinyin_protocol`)** — Shared domain types, closed `ImeError` (`E-01`–`E-12`), `FuzzyFlags` validation, bounded `postcard` IPC framing (`<= 64 KiB`, `protocol_version == 1`), SID pipe naming (`C-02`), and validated atomic `AppConfig` load/save (`C-05`)
- [x] **Local User Lexicon Store (`pinyin_store`)** — Per-user SQLite WAL store (`PRAGMA user_version = 1`), `E-06` future-schema protection, unigram/bigram `record_commit` with `<= 30 s` session window and `SQLITE_BUSY` retry, custom phrase CRUD, prefix/fuzzy lookup, and atomic Google Pinyin UTF-8 TSV import/export (`C-04`, `E-01`, `E-03`, `E-05`)
- [x] **Pinyin Conversion Engine & Lexicon Compiler (`pinyin_engine` + `lexicon_build`)** — Deterministic `base_lexicon.bin` builder CLI & library (`C-07`, magic `PIME`, SHA-256 digest, `fst` + quantized unigram/bigram + OpenCC `1.1.9` tables), verified read-only `mmap` loader (`E-04`), syllable-lattice segmentation, jianpin shorthand, 12-pair fuzzy expansion with tie-break penalty, beam-searched Viterbi ranking, phrase-aware OpenCC S2T conversion, and read-only degradation on `E-05` (`C-03`, `INV-01`–`INV-06`, `INV-12`)
- [x] **Per-User IPC Server & Candidate Bar Host (`pinyin_server`)** — SID-scoped Named Pipe server with `OWNER_USER` + `S-1-15-2-1` DACL, `S:(ML;;NW;;;LW)` SACL, and `PIPE_REJECT_REMOTE_CLIENTS` (`TB-2`), Medium-Integrity startup guard (`INV-09`), caller integrity enforcement on `Shutdown`/`ReloadConfig` (`E-09`), session dispatch & config hot-reload (`C-02`, `C-05`), RAII handle wrappers verified for bounded handle count (`INV-10`), native Win32/Direct2D floating candidate bar UI, and PII-redacted rotating logs
- [x] **In-Proc TSF COM DLL (`pinyin_tsf`)** — Keystroke/focus/composition state machine, deterministic lone `Shift` (`<= 500 ms`) CN/EN toggle, `Ctrl+Shift+F` script toggle, bounded `50 ms` fail-open Named Pipe client with rate-limited on-demand server spawn (`C-01`, `E-07`, `E-08`, `INV-07`), Win32 COM/TSF exports (`x86_64` and `i686`) wrapped in `catch_unwind` (`TB-1`)
- [x] **Installer, TSF Registration & Management CLI/UI (`pinyin_ctl`)** — UAC-gated `install` / `uninstall` with explicit elevation check (`E-11`), rollback on failure (`E-12`), idempotency (`INV-11`), quoted registry/`HKCU\...\Run` paths (`TB-4`), and `MoveFileExW` reboot cleanup; unprivileged `status` (`--json`), `import-dict`, `export-dict`, and native Win32 `settings` UI (`C-06`)
- [x] **Inline Security Flags Addressed** — Verify all Phase 1 security signals in `design.md` Section B.7 are enforced (pre-allocation frame bound, SACL/DACL + `Shutdown` integrity check, `catch_unwind` at COM FFI, parameterized SQLite + `50 MiB` streaming cap, keystroke log redaction, zero network crates)
- [x] All non-smoke acceptance tests now PASSING

## Unit Tests
<!-- Unit tests live outside tests/acceptance/. -->
- [x] Write unit tests for `pinyin_protocol` (framing bounds, error IDs `E-01`–`E-12`, config validation & atomic save)
- [x] Write unit tests for `pinyin_store` (WAL CRUD, 30s bigram window, TSV import/export edge cases, `E-06` schema mismatch)
- [x] Write unit tests for `pinyin_engine` & `lexicon_build` (lexicon round-trip, SHA-256 tamper rejection, jianpin, fuzzy symmetry, OpenCC S2T)
- [x] Write unit tests for `pinyin_server` (SDDL generation, session routing, `Shutdown` integrity gating, RAII handle stability)
- [x] Write unit tests for `pinyin_tsf` (Shift tap timing boundaries, `Ctrl+Shift+F`, fail-open on timeout/unavailable, spawn rate limit)
- [x] Write unit tests for `pinyin_ctl` (elevation gate `E-11`, partial-install rollback `E-12`, idempotent install/uninstall `INV-11`, status serialization)
- [x] All unit tests pass locally (`cargo test --workspace`)

## Checklist Before Handoff to Auditor
- [x] All above tasks checked off
- [x] Linter (`cargo clippy --workspace --all-targets -- -D warnings`) passes with zero findings
- [x] `cargo-deny` check passes with zero network crates (`INV-08`) — `deny.toml` configured, `Cargo.lock` verified zero network crates, and `inv08` acceptance test passes (`cargo-deny` CLI not installed locally; see Coder Notes)
- [x] Full non-smoke acceptance suite passes
- [x] Nothing in `tests/acceptance/` created, modified, or deleted
- [x] Component and trust boundaries in code match `design.md` Section B
- [x] No hardcoded secrets or credentials in code
- [x] No debug print or unredacted keystroke log statements left in production code
- [x] Both `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc` (`pinyin_tsf`) compile cleanly
- [x] All new files listed in the Coder's final summary

---

## Coder Notes
<!-- The Coder fills this section. APPEND-ONLY: each invocation adds a new Iteration block; prior iterations are part of the audit trail and must not be edited or removed. -->

### Iteration 1 — 2026-12-04 00:44
**Triggered by:** initial invocation (Wave 1 `coder-foundation` + Wave 2 parallel `coder-data`, `coder-tsf`, `coder-host`)

**Assumptions made:**
- Pinned Rust toolchain updated from `1.85.0` to `1.100.1` in `rust-toolchain.toml`, `design.md`, and `task.md` per explicit user decision (`yes, I would rather stay on 1.100.1`).
- Shared canonical COM/TSF GUIDs between `pinyin_tsf` and `pinyin_ctl`: `CLSID_PINYIN_TSF = {7A4B2C91-5E3D-4F8A-9B12-6D8E4A3C1F05}`, `GUID_PINYIN_PROFILE = {9C3E6A12-8B4F-4D21-A7E5-3F9B2C1D8E40}`.
- Added `exports.def` + `build.rs` in `crates/pinyin_tsf` to export `DllGetClassObject PRIVATE` and `DllCanUnloadNow PRIVATE` cleanly on both `x86_64` and `i686` MSVC targets.

**Deviations from plan:**
- `design.md` updated by Coordinator from `1.85.0` to `1.100.1` per explicit user instruction.
- `cargo-deny` CLI binary is not installed on the local Windows host; `deny.toml` is authored banning all network crates, `Cargo.lock` contains zero network crates, and locked acceptance test `inv08_zero_network_crates_and_zero_socket_usage_in_workspace` passes.

**Flagged for Auditor:**
- Confirm `design.md` toolchain diff (`1.85.0` -> `1.100.1`) is user-approved and affects no contracts, interfaces, or acceptance tests.
- Confirm `Cargo.lock` and `deny.toml` have zero network crates and zero undeclared top-level dependencies (`INV-08`).
- Full offline verification results: Unit tests **50/50 pass**, Locked acceptance tests **41/41 pass**, `cargo clippy --workspace --all-targets -- -D warnings` **0 warnings**, `pinyin_tsf` `x86_64` + `i686` builds **pass**.

### Iteration 2 — 2026-12-04 01:05
**Triggered by:** `coder_feedback.md` from Phase 3 Auditor (Rejection Round 1 — 5 findings)

**Assumptions made:**
- Moved resolved `coder_feedback.md` to `delete/coder_feedback_round1.md` per workspace no-direct-deletion rule (`/delete/` is gitignored).

**Deviations from plan:**
- None. All 5 scoped findings resolved in their owning crates (`pinyin_tsf`, `pinyin_ctl`, `pinyin_server`, `pinyin_protocol`):
  1. Removed dead `context.GetSelection(...)` (`ITfRange` COM refcount leak) in `crates/pinyin_tsf/src/com.rs`.
  2. Added `size_of::<TOKEN_USER>()` length guards and `ptr::read_unaligned` in `crates/pinyin_tsf/src/transport.rs` and `crates/pinyin_ctl/src/ipc_client.rs`.
  3. Set `CONNECTION_IO_TIMEOUT_MS = IPC_TIMEOUT_MS as u32` (`50 ms`) and immediate disconnect (`break`) on `E-09` in `crates/pinyin_server/src/pipe.rs` + unit test `pipe_disconnects_immediately_on_e09_protocol_violation`.
  4. Fixed `GetMessageW` message loops to check `.0 > 0` in `crates/pinyin_server/src/ui.rs` and `crates/pinyin_ctl/src/settings_ui.rs`.
  5. Added `#[serde(default = ...)]` on optional `AppConfig::page_size` (`5`) and `AppConfig::max_composition_len` (`64`) in `crates/pinyin_protocol/src/config.rs` + unit test `config_omitting_optional_fields_uses_defaults_while_requiring_schema_version`.

**Flagged for Auditor:**
- Ready for independent Phase 3 re-audit (`52/52` unit tests + `41/41` locked acceptance tests + `clippy` 0 warnings on `x86_64` and `i686`).
