# ADR-0004: Syllable-Lattice Fuzzy Pinyin Expansion & Phrase-Aware OpenCC S2T Conversion

- **Status:** Proposed (Phase 1 Architect)
- **Date:** 2026-12-03

## Context

Two core user requirements directly shape the Pinyin decoding pipeline:
1. **Fuzzy Pinyin (`模糊音`):** Users frequently interchange initials (`z/zh`, `c/ch`, `s/sh`, `n/l`, `r/l`, `f/h`, `k/g`) and finals (`an/ang`, `en/eng`, `in/ing`, `ian/iang`, `uan/uang`), while also expecting shorthand/jianpin (`"zg"` → `"中国"`) and full-sentence conversion.
2. **Simplified / Traditional Toggle (`简/繁`):** Naive character-by-character conversion produces incorrect Traditional Chinese in many common phrases (e.g., `头发` → `頭髮` vs. `发现` → `發現`; `皇后` → `皇后` vs. `以后` → `以後`).

## Decision

1. **Syllable-Lattice Expansion for Fuzzy Pinyin & Shorthand:**
   - Perform Pinyin segmentation into a directed acyclic syllable lattice over the normalized ASCII input (`<= 64` chars).
   - When `FuzzyFlags` has pairs enabled, expand matching syllable nodes in the lattice with their fuzzy equivalents, applying a small configurable tie-breaking penalty (`epsilon`) to fuzzy-expanded edges so exact-match syllables rank strictly ahead of fuzzy-mapped ones when frequencies are equal.
   - Run beam-searched Viterbi decoding (bounded beam width to guarantee `< 10 ms` worst-case latency even with all 12 fuzzy pairs enabled on a 64-character input) combining base unigram/bigram scores and local SQLite user lexicon boosts.
2. **Canonical Simplified Storage + Phrase-Aware OpenCC Conversion at Display Boundary:**
   - Both `base_lexicon.bin` and `user_lexicon.db` store canonical Simplified Chinese keys (`simplified_key`).
   - When `ScriptMode::Traditional` is active, apply longest-match phrase conversion followed by character fallback using bundled **OpenCC `1.1.9`** (`STPhrases.txt` + `STCharacters.txt`, Apache-2.0) compiled into `base_lexicon.bin`.

## Consequences

- **Positive:**
  - User learning works identically whether the user types in Simplified or Traditional mode (`INV-05`).
  - Phrase-aware OpenCC tables avoid embarrassing char-by-char Traditional conversion errors (`头发` → `頭髮`, `以后` → `以後`).
  - Bounded beam search prevents exponential blowup when multiple fuzzy pairs are enabled simultaneously on long sentences.
- **Negative / Trade-offs:**
  - Slightly increases `base_lexicon.bin` size (~1–2 MB for OpenCC phrase/char maps).
  - Hong Kong (`HK`) vs. Taiwan (`TW`) regional vocabulary variants (e.g., `软件` → `軟體` vs. `軟件`) default to standard OpenCC `s2t` in v1; `s2twp` variant selection can be added cleanly as an additive `ScriptMode` enum option in a future release.
