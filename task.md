# task.md — PinyinInput (Windows 11 Native Rust TSF IME)

> **Workflow:** Standard SDLC — Phase 2 (Coder)
> **Assigned to:** Phase 2 Coder swarm workers
> **Source of truth:** `design.md` Sections A (the WHAT) and B (the WHERE)
> **Status:** `Pending`

---

## Acceptance Baseline (filled by Reviewer — Phase 1.5 Standard)
<!-- Read-only for the Coder. The Auditor checks the directory is unchanged since the latest SHA below. -->
<!-- On re-baselining, add the new SHA as a new line; never delete earlier lines (audit trail). -->
- **Directory:** `tests/acceptance/`
- **Baseline SHA:** `7063fa2ae731e536116d570bb1e41a4e63b4a5f4` — 2026-12-03 — initial baseline

## Coder Checkpoints (filled by Coordinator — before each Coder invocation)
<!-- Read-only for the Coder. The Auditor's boundary check compares against the latest line. Add one line per invocation; never delete earlier lines (audit trail). -->
<!-- Trigger: initial | rejected by <phase> | re-baseline | Phase 1 revision. Any commit after the latest checkpoint (re-baseline, Phase 1 revision) needs a new checkpoint before the Coder runs again. -->
<!-- Rejection limit: the first three "rejected by" lines need no decision. Before writing the fourth (and every later one), stop and ask the user; record the decision on that line, e.g. "rejected by Auditor — round 5 approved by [user]". -->
- **Checkpoint SHA:** `<sha>` — YYYY-MM-DD HH:MM — invocation 1 — initial

## Setup & Scaffolding
- [ ] Pin toolchain (`rust-toolchain.toml` at `1.85.0` with `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc`) and supply-chain rules (`deny.toml` banning network crates per `INV-08`)
- [ ] Create workspace crates matching the components in `design.md` Section A.2 & B.2 (`pinyin_protocol`, `pinyin_store`, `pinyin_engine`, `lexicon_build`, `pinyin_server`, `pinyin_tsf`, `pinyin_ctl`)
- [ ] Pin dependencies in `Cargo.toml` consistent with the Stack Summary in `design.md` Section B.1 (zero undeclared or network dependencies)

## Acceptance Tests (Locked — Run Only)
<!-- Written by the Reviewer (Phase 1.5 Standard). Do not create, modify, or delete anything in tests/acceptance/. -->
<!-- Standard: tests/acceptance/smoke/ holds E2E tests that run in Phase 4 — do not run them here. -->
<!-- If a test looks wrong, stop and report it under "Flagged for Auditor" with the test name and clause ID. -->
- [ ] Ran the non-smoke acceptance suite (`cargo test --test acceptance`) before writing code — all tests FAILING (red)

## Core Implementation
<!-- Implement only what is needed to satisfy design.md and make the locked acceptance tests pass. -->
<!-- Respect component and trust boundaries in design.md Section B. Internal HOW is the Coder's choice. -->
- [ ] **Protocol, Framing & Configuration (`pinyin_protocol`)** — Shared domain types, closed `ImeError` (`E-01`–`E-12`), `FuzzyFlags` validation, bounded `postcard` IPC framing (`<= 64 KiB`, `protocol_version == 1`), SID pipe naming (`C-02`), and validated atomic `AppConfig` load/save (`C-05`)
- [ ] **Local User Lexicon Store (`pinyin_store`)** — Per-user SQLite WAL store (`PRAGMA user_version = 1`), `E-06` future-schema protection, unigram/bigram `record_commit` with `<= 30 s` session window and `SQLITE_BUSY` retry, custom phrase CRUD, prefix/fuzzy lookup, and atomic Google Pinyin UTF-8 TSV import/export (`C-04`, `E-01`, `E-03`, `E-05`)
- [ ] **Pinyin Conversion Engine & Lexicon Compiler (`pinyin_engine` + `lexicon_build`)** — Deterministic `base_lexicon.bin` builder CLI & library (`C-07`, magic `PIME`, SHA-256 digest, `fst` + quantized unigram/bigram + OpenCC `1.1.9` tables), verified read-only `mmap` loader (`E-04`), syllable-lattice segmentation, jianpin shorthand, 12-pair fuzzy expansion with tie-break penalty, beam-searched Viterbi ranking, phrase-aware OpenCC S2T conversion, and read-only degradation on `E-05` (`C-03`, `INV-01`–`INV-06`, `INV-12`)
- [ ] **Per-User IPC Server & Candidate Bar Host (`pinyin_server`)** — SID-scoped Named Pipe server with `OWNER_USER` + `S-1-15-2-1` DACL, `S:(ML;;NW;;;LW)` SACL, and `PIPE_REJECT_REMOTE_CLIENTS` (`TB-2`), Medium-Integrity startup guard (`INV-09`), caller integrity enforcement on `Shutdown`/`ReloadConfig` (`E-09`), session dispatch & config hot-reload (`C-02`, `C-05`), RAII handle wrappers verified for bounded handle count (`INV-10`), native Win32/Direct2D floating candidate bar UI, and PII-redacted rotating logs
- [ ] **In-Proc TSF COM DLL (`pinyin_tsf`)** — Keystroke/focus/composition state machine, deterministic lone `Shift` (`<= 500 ms`) CN/EN toggle, `Ctrl+Shift+F` script toggle, bounded `50 ms` fail-open Named Pipe client with rate-limited on-demand server spawn (`C-01`, `E-07`, `E-08`, `INV-07`), Win32 COM/TSF exports (`x86_64` and `i686`) wrapped in `catch_unwind` (`TB-1`)
- [ ] **Installer, TSF Registration & Management CLI/UI (`pinyin_ctl`)** — UAC-gated `install` / `uninstall` with explicit elevation check (`E-11`), rollback on failure (`E-12`), idempotency (`INV-11`), quoted registry/`HKCU\...\Run` paths (`TB-4`), and `MoveFileExW` reboot cleanup; unprivileged `status` (`--json`), `import-dict`, `export-dict`, and native Win32 `settings` UI (`C-06`)
- [ ] **Inline Security Flags Addressed** — Verify all Phase 1 security signals in `design.md` Section B.7 are enforced (pre-allocation frame bound, SACL/DACL + `Shutdown` integrity check, `catch_unwind` at COM FFI, parameterized SQLite + `50 MiB` streaming cap, keystroke log redaction, zero network crates)
- [ ] All non-smoke acceptance tests now PASSING

## Unit Tests
<!-- Unit tests live outside tests/acceptance/. -->
- [ ] Write unit tests for `pinyin_protocol` (framing bounds, error IDs `E-01`–`E-12`, config validation & atomic save)
- [ ] Write unit tests for `pinyin_store` (WAL CRUD, 30s bigram window, TSV import/export edge cases, `E-06` schema mismatch)
- [ ] Write unit tests for `pinyin_engine` & `lexicon_build` (lexicon round-trip, SHA-256 tamper rejection, jianpin, fuzzy symmetry, OpenCC S2T)
- [ ] Write unit tests for `pinyin_server` (SDDL generation, session routing, `Shutdown` integrity gating, RAII handle stability)
- [ ] Write unit tests for `pinyin_tsf` (Shift tap timing boundaries, `Ctrl+Shift+F`, fail-open on timeout/unavailable, spawn rate limit)
- [ ] Write unit tests for `pinyin_ctl` (elevation gate `E-11`, partial-install rollback `E-12`, idempotent install/uninstall `INV-11`, status serialization)
- [ ] All unit tests pass locally (`cargo test --workspace`)

## Checklist Before Handoff to Auditor
- [ ] All above tasks checked off
- [ ] Linter (`cargo clippy --workspace --all-targets -- -D warnings`) passes with zero findings
- [ ] `cargo-deny` check passes with zero network crates (`INV-08`)
- [ ] Full non-smoke acceptance suite passes
- [ ] Nothing in `tests/acceptance/` created, modified, or deleted
- [ ] Component and trust boundaries in code match `design.md` Section B
- [ ] No hardcoded secrets or credentials in code
- [ ] No debug print or unredacted keystroke log statements left in production code
- [ ] Both `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc` (`pinyin_tsf`) compile cleanly
- [ ] All new files listed in the Coder's final summary

---

## Coder Notes
<!-- The Coder fills this section. APPEND-ONLY: each invocation adds a new Iteration block; prior iterations are part of the audit trail and must not be edited or removed. -->

### Iteration 1 — YYYY-MM-DD HH:MM
**Triggered by:** initial invocation

**Assumptions made:**
-

**Deviations from plan:**
-

**Flagged for Auditor:**
-
