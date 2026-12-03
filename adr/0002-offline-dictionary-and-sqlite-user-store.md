# ADR-0002: Immutable Memory-Mapped Apache-2.0 Base Lexicon + Local SQLite WAL User Lexicon

- **Status:** Proposed (Phase 1 Architect)
- **Date:** 2026-12-03

## Context

The user requires:
- Sentence and phrase Pinyin conversion (full Pinyin + shorthand/jianpin like `"zg"` → `"中国"`),
- Local user dictionary learning (remembering frequent words and custom phrases),
- A bundled open-source offline dictionary with **100% offline operation and zero cloud daemon**.

We need a storage design that delivers sub-5 ms candidate lookup latency, low memory footprint, crash-safe local learning, and clean permissive licensing for Phase 2's Supply Chain Check.

## Decision

Split dictionary persistence into two strictly separated layers:

1. **Immutable Compiled Base Lexicon (`base_lexicon.bin`, read-only `mmap`):**
   - Sourced from **`rime-pinyin-simp`** (Apache-2.0) and **`OpenCC 1.1.9`** conversion tables (Apache-2.0) — avoiding copyleft/unclear-license corpora.
   - Pre-compiled at build time by `lexicon_build` into a versioned binary artifact (`magic = PIME`, `format_version = 1`, `SHA-256` payload digest) using `fst` (`0.4.7`) for prefix/exact Pinyin indexing plus quantized log-probability unigram/bigram tables.
   - Installed read-only under `%ProgramFiles%\PinyinIme\` and mapped read-only by `pinyin_server.exe` via `memmap2`.
2. **Mutable Local User Lexicon (`%LOCALAPPDATA%\PinyinIme\user_lexicon.db`, SQLite `3.46.1` via `rusqlite 0.32.1` bundled):**
   - Runs in `WAL` mode with `synchronous = NORMAL` and parameterized statements only.
   - Stores learned unigrams, bigrams, and custom phrases keyed by canonical `simplified_key` (so learning transfers seamlessly across Simplified/Traditional toggles).
   - Supports atomic UTF-8 TSV import/export (including Google Pinyin 2.7 exported word lists).

## Consequences

- **Positive:**
  - Startup time is `< 20 ms` (no text dictionary parsing at boot) and resident RAM stays minimal because OS pages in only active portions of `base_lexicon.bin`.
  - SHA-256 verification before `mmap` guarantees corrupted or tampered base dictionaries are rejected cleanly (`LexiconCorrupted`).
  - SQLite WAL provides ACID crash safety even across unexpected power loss or fast-startup failures, with zero external database service required.
  - Apache-2.0 base data + MIT/Apache-2.0 Rust crates pass supply-chain licensing review cleanly.
- **Negative / Trade-offs:**
  - Updating the base dictionary requires running `lexicon_build` and shipping a new `base_lexicon.bin` via `pinyin_ctl install`.
  - Requires explicit expand-contract schema migrations (`PRAGMA user_version`) whenever `user_lexicon.db` evolves.
