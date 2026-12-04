//! Syllable-lattice Viterbi beam decoder, fuzzy expansion with exact-first tie-break
//! penalty, jianpin & safe prefix lookup, `UserLexiconStore` integration with graceful
//! `E-05` degradation, deduplication, and pagination (`C-03`, `INV-01`–`INV-06`, `INV-12`).

use std::collections::{BTreeMap, HashMap};

use pinyin_protocol::{Candidate, CandidatePage, CandidateSource, FuzzyFlags, ImeError, ScriptMode};
use pinyin_store::{UserLexiconEntry, UserLexiconStore};

use crate::lexicon::BaseLexicon;
use crate::syllables::{expand_jianpin_fuzzy, is_standard_syllable, SyllableLattice};
use crate::{EngineConfig, PinyinInput};

const MAX_RAW_ASCII_LEN: usize = 64;
const MIN_PAGE_SIZE: u8 = 5;
const MAX_PAGE_SIZE: u8 = 9;
const MAX_PAGE_INDEX: u16 = 999;

/// Strict tie-breaking penalty applied per fuzzy syllable substitution so exact
/// matches rank strictly ahead of equal-frequency fuzzy matches (`INV-04`).
const FUZZY_EPSILON: f32 = 0.05;
const WORD_BOUNDARY_PENALTY: f32 = 0.5;
const JIANPIN_PENALTY: f32 = 2.0;
const PREFIX_PENALTY: f32 = 4.0;
const BEAM_WIDTH: usize = 12;
const MAX_SPAN_SYLLABLES: usize = 6;
const MAX_SPAN_BRANCHES_PER_POS: usize = 24;
const USER_FREQ_SATURATION: u32 = 1_000_000;
const USER_BIGRAM_SATURATION: u32 = 100_000;

/// Validates and normalizes `PinyinInput` per `design.md` Section A.3 (`E-01`).
pub(crate) fn validate_and_normalize_input(input: &PinyinInput) -> Result<String, ImeError> {
    if input.raw_ascii.is_empty() || input.raw_ascii.len() > MAX_RAW_ASCII_LEN {
        return Err(ImeError::InvalidInput(format!(
            "raw_ascii length must be in 1..={MAX_RAW_ASCII_LEN}"
        )));
    }
    if input.cursor_pos > input.raw_ascii.len() || !input.raw_ascii.is_char_boundary(input.cursor_pos)
    {
        return Err(ImeError::InvalidInput(
            "cursor_pos out of bounds for raw_ascii".into(),
        ));
    }
    if !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&input.page_size) {
        return Err(ImeError::InvalidInput(format!(
            "page_size must be in {MIN_PAGE_SIZE}..={MAX_PAGE_SIZE}"
        )));
    }
    if input.page > MAX_PAGE_INDEX {
        return Err(ImeError::InvalidInput(format!(
            "page must be in 0..={MAX_PAGE_INDEX}"
        )));
    }

    let mut normalized = String::with_capacity(input.raw_ascii.len());
    let mut prev_apos = false;
    let mut has_letter = false;

    for b in input.raw_ascii.bytes() {
        match b {
            b'a'..=b'z' => {
                normalized.push(b as char);
                prev_apos = false;
                has_letter = true;
            }
            b'A'..=b'Z' => {
                normalized.push((b + 32) as char);
                prev_apos = false;
                has_letter = true;
            }
            b'\'' => {
                if !prev_apos {
                    normalized.push('\'');
                    prev_apos = true;
                }
            }
            _ => {
                return Err(ImeError::InvalidInput(
                    "raw_ascii must contain only ASCII letters [a-zA-Z] and apostrophe".into(),
                ));
            }
        }
    }

    if !has_letter || normalized == "'" {
        return Err(ImeError::InvalidInput(
            "raw_ascii must contain at least one ASCII letter".into(),
        ));
    }

    Ok(normalized)
}

#[derive(Debug, Clone)]
struct SpanCandidate {
    end_pos: usize,
    pinyin: String,
    simplified_text: String,
    score: f32,
    source: CandidateSource,
    fuzzy_edits: u32,
}

#[derive(Debug, Clone)]
struct BeamHyp {
    score: f32,
    text: String,
    last_word: String,
    word_count: usize,
    source: CandidateSource,
}

/// Per-`convert()` cache for `UserLexiconStore` lookups, degrading gracefully to empty
/// results if the store returns `E-05 StorageIoFailure` (`C-03`).
struct UserQueryCache<'a> {
    store: Option<&'a UserLexiconStore>,
    degraded: bool,
    exact_cache: HashMap<String, Vec<UserLexiconEntry>>,
    prefix_cache: HashMap<String, Vec<UserLexiconEntry>>,
    bigram_cache: HashMap<(String, String, String), u32>,
}

impl<'a> UserQueryCache<'a> {
    fn new(store: Option<&'a UserLexiconStore>) -> Self {
        Self {
            store,
            degraded: false,
            exact_cache: HashMap::new(),
            prefix_cache: HashMap::new(),
            bigram_cache: HashMap::new(),
        }
    }

    fn lookup_exact(&mut self, canonical_py: &str) -> &[UserLexiconEntry] {
        if self.store.is_none() || self.degraded {
            return &[];
        }
        if !self.exact_cache.contains_key(canonical_py) {
            let store = self.store.unwrap();
            let entries = match store.lookup_prefix(canonical_py, FuzzyFlags::empty(), 32) {
                Ok(all) => all
                    .into_iter()
                    .filter(|e| e.pinyin == canonical_py)
                    .collect(),
                Err(ImeError::StorageIoFailure(_)) => {
                    tracing::warn!("user_store returned E-05 during lookup; degrading to BaseLexicon");
                    self.degraded = true;
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };
            self.exact_cache.insert(canonical_py.to_string(), entries);
        }
        self.exact_cache
            .get(canonical_py)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn lookup_prefix(&mut self, prefix: &str, fuzzy: FuzzyFlags) -> &[UserLexiconEntry] {
        if self.store.is_none() || self.degraded {
            return &[];
        }
        let key = format!("{prefix}#{}", fuzzy.bits());
        if !self.prefix_cache.contains_key(&key) {
            let store = self.store.unwrap();
            let entries = match store.lookup_prefix(prefix, fuzzy, 24) {
                Ok(all) => all,
                Err(ImeError::StorageIoFailure(_)) => {
                    tracing::warn!("user_store returned E-05 during prefix lookup; degrading to BaseLexicon");
                    self.degraded = true;
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };
            self.prefix_cache.insert(key.clone(), entries);
        }
        self.prefix_cache
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn lookup_bigram(&mut self, prev: &str, next_py: &str, next_text: &str) -> u32 {
        if self.store.is_none() || self.degraded || prev.is_empty() {
            return 0;
        }
        let key = (prev.to_string(), next_py.to_string(), next_text.to_string());
        if let Some(&cached) = self.bigram_cache.get(&key) {
            return cached;
        }
        let store = self.store.unwrap();
        let freq = match store.lookup_bigram_freq(prev, next_py, next_text) {
            Ok(f) => f,
            Err(ImeError::StorageIoFailure(_)) => {
                tracing::warn!("user_store returned E-05 during bigram lookup; degrading to BaseLexicon");
                self.degraded = true;
                0
            }
            Err(_) => 0,
        };
        self.bigram_cache.insert(key, freq);
        freq
    }
}

pub(crate) fn run_convert(
    base: &BaseLexicon,
    user_store: Option<&UserLexiconStore>,
    input: &PinyinInput,
    config: &EngineConfig,
) -> Result<CandidatePage, ImeError> {
    let normalized = validate_and_normalize_input(input)?;
    let lattice = SyllableLattice::build(&normalized, config.fuzzy);
    let start_pos = SyllableLattice::start_pos(&normalized);
    let target_end = normalized.trim_end_matches('\'').len();
    let full_consumed = normalized.len();

    let mut user_cache = UserQueryCache::new(user_store);
    let mut raw_candidates: Vec<Candidate> = Vec::new();

    // 1. Enumerate multi-syllable word/phrase spans per lattice start position.
    let mut spans_by_pos: Vec<Vec<SpanCandidate>> = vec![Vec::new(); lattice.len + 1];
    let has_user_store = user_store.is_some();

    for pos in start_pos..target_end {
        if lattice.edges_from[pos].is_empty() {
            continue;
        }
        let multi_spans = collect_multi_syllable_spans(
            base,
            &mut user_cache,
            &lattice,
            pos,
            target_end,
            has_user_store,
        );
        spans_by_pos[pos] = multi_spans;
    }

    // 2. Emit all direct full-span phrase matches (ensures every competing homophone
    //    for a full phrase like "zhong guo" is available for multi-page pagination!).
    for span in &spans_by_pos[start_pos] {
        if reaches_target(span.end_pos, target_end, &normalized) {
            raw_candidates.push(Candidate {
                text: span.simplified_text.clone(),
                simplified_key: span.simplified_text.clone(),
                consumed_len: full_consumed,
                source: span.source,
                score: normalize_score(span.score),
            });
        }
    }

    // 3. Bounded Viterbi beam decoding for full-sentence conversion (e.g., "woaizhongguo" -> "我爱中国").
    let mut beam: Vec<Vec<BeamHyp>> = vec![Vec::new(); lattice.len + 1];
    beam[start_pos].push(BeamHyp {
        score: 0.0,
        text: String::new(),
        last_word: String::new(),
        word_count: 0,
        source: CandidateSource::SystemWord,
    });

    for pos in start_pos..target_end {
        if beam[pos].is_empty() || spans_by_pos[pos].is_empty() {
            continue;
        }
        // Take top-K spans per end position to keep beam expansion strictly bounded.
        let current_hyps = beam[pos].clone();
        let top_spans = select_top_spans_for_beam(&spans_by_pos[pos], 6);

        for hyp in &current_hyps {
            for span in &top_spans {
                let bigram_boost = if !hyp.last_word.is_empty() {
                    let bf = user_cache.lookup_bigram(
                        &hyp.last_word,
                        &span.pinyin,
                        &span.simplified_text,
                    );
                    if bf > 0 {
                        bigram_score_boost(bf)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };

                let boundary_cost = if hyp.word_count > 0 {
                    WORD_BOUNDARY_PENALTY
                } else {
                    0.0
                };
                let next_score = hyp.score + span.score + bigram_boost - boundary_cost;
                let next_word_count = hyp.word_count + 1;
                let next_source = if next_word_count > 1 {
                    CandidateSource::SystemSentence
                } else {
                    span.source
                };

                let mut next_text =
                    String::with_capacity(hyp.text.len() + span.simplified_text.len());
                next_text.push_str(&hyp.text);
                next_text.push_str(&span.simplified_text);

                let dest = if reaches_target(span.end_pos, target_end, &normalized) {
                    target_end
                } else {
                    span.end_pos
                };

                beam[dest].push(BeamHyp {
                    score: next_score,
                    text: next_text,
                    last_word: span.simplified_text.clone(),
                    word_count: next_word_count,
                    source: next_source,
                });
            }
        }

        // Prune any newly populated future beam buckets lazily when we reach them,
        // and prune `target_end` at the end.
        if pos < target_end && beam[pos + 1].len() > BEAM_WIDTH * 2 {
            prune_beam(&mut beam[pos + 1], BEAM_WIDTH);
        }
    }

    prune_beam(&mut beam[target_end], BEAM_WIDTH * 2);
    for hyp in &beam[target_end] {
        if hyp.word_count > 0 {
            raw_candidates.push(Candidate {
                text: hyp.text.clone(),
                simplified_key: hyp.text.clone(),
                consumed_len: full_consumed,
                source: hyp.source,
                score: normalize_score(hyp.score),
            });
        }
    }

    // 4. Shorthand / Jianpin lookup (`INV-03`, e.g., `"zg"` -> `"中国"`, `"jsj"` -> `"计算机"`).
    let no_apos: String = normalized.chars().filter(|&c| c != '\'').collect();
    if (2..=8).contains(&no_apos.len()) {
        for (jp, fuzzy_edits) in expand_jianpin_fuzzy(&no_apos, config.fuzzy) {
            let postings = base.lookup_jianpin(&jp);
            for post in postings {
                let mut score = base_freq_score(post.freq)
                    - JIANPIN_PENALTY
                    - FUZZY_EPSILON * (fuzzy_edits as f32);
                let mut source = CandidateSource::SystemWord;

                if let Some(u_entry) = user_cache
                    .lookup_exact(post.pinyin)
                    .iter()
                    .find(|e| e.simplified_text == post.text)
                {
                    score += user_freq_boost(u_entry.freq, u_entry.is_custom);
                    source = if u_entry.is_custom {
                        CandidateSource::UserPhrase
                    } else {
                        CandidateSource::UserLearned
                    };
                }

                raw_candidates.push(Candidate {
                    text: post.text.to_string(),
                    simplified_key: post.text.to_string(),
                    consumed_len: full_consumed,
                    source,
                    score: normalize_score(score),
                });
            }
        }
    }

    // 5. Safe prefix candidates for incomplete typing (e.g., `"z"`, `"zh"`, `"zhongg"`).
    //    CRITICAL (`INV-04`): When the last token is ALREADY a complete valid syllable
    //    (e.g., `"jin"` in `"beijin"`), only match space-delimited continuations (`"bei jin "`)
    //    so `"beijin"` with `IN_ING` disabled NEVER falsely matches `"bei jing"`!
    collect_safe_prefix_candidates(
        base,
        &mut user_cache,
        &lattice,
        &normalized,
        config.fuzzy,
        full_consumed,
        &mut raw_candidates,
    );

    // 6. Apply script conversion (`INV-05`), deduplicate by display `text` keeping
    //    highest score (`INV-02`), sort deterministically (`INV-01`, `INV-02`), and paginate (`INV-12`).
    let mut best_by_text: BTreeMap<String, Candidate> = BTreeMap::new();
    for mut cand in raw_candidates {
        cand.score = normalize_score(cand.score);
        if config.script == ScriptMode::Traditional {
            cand.text = base.convert_s2t(&cand.simplified_key);
        } else {
            cand.text = cand.simplified_key.clone();
        }
        match best_by_text.get_mut(&cand.text) {
            Some(existing) => {
                let is_better = cand.score.total_cmp(&existing.score).is_gt()
                    || (cand.score.to_bits() == existing.score.to_bits()
                        && cand.simplified_key < existing.simplified_key);
                if is_better {
                    *existing = cand;
                }
            }
            None => {
                best_by_text.insert(cand.text.clone(), cand);
            }
        }
    }

    let mut all_candidates: Vec<Candidate> = best_by_text.into_values().collect();
    all_candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.text.cmp(&b.text))
    });

    if config.max_candidates > 0 {
        all_candidates.truncate(usize::from(config.max_candidates));
    }

    // Fallback to RawAscii if zero Chinese candidates matched (`C-03`).
    if all_candidates.is_empty() {
        let display_text = if config.script == ScriptMode::Traditional {
            base.convert_s2t(&normalized)
        } else {
            normalized.clone()
        };
        all_candidates.push(Candidate {
            text: display_text,
            simplified_key: normalized.clone(),
            consumed_len: full_consumed,
            source: CandidateSource::RawAscii,
            score: 0.0,
        });
    }

    let page_size = usize::from(input.page_size);
    let start_idx = usize::from(input.page).saturating_mul(page_size);
    let page_candidates = if start_idx < all_candidates.len() {
        let end_idx = start_idx.saturating_add(page_size).min(all_candidates.len());
        all_candidates[start_idx..end_idx].to_vec()
    } else {
        Vec::new()
    };

    let has_prev = input.page > 0;
    let has_next = start_idx.saturating_add(page_size) < all_candidates.len();

    Ok(CandidatePage {
        preedit_segmented: lattice.segmented_preedit,
        page: input.page,
        has_prev,
        has_next,
        candidates: page_candidates,
    })
}

/// Enumerates multi-syllable spans (1..=6 syllables) starting at `start_pos` in the lattice,
/// pruning dead branches via `BaseLexicon::has_pinyin_prefix` while also checking `UserLexiconStore`
/// exact spans.
fn collect_multi_syllable_spans(
    base: &BaseLexicon,
    user_cache: &mut UserQueryCache<'_>,
    lattice: &SyllableLattice,
    start_pos: usize,
    target_end: usize,
    has_user_store: bool,
) -> Vec<SpanCandidate> {
    struct PartialSpan {
        end_pos: usize,
        pinyin: String,
        fuzzy_edits: u32,
        syllable_count: usize,
    }

    let mut frontier: Vec<PartialSpan> = Vec::new();
    for edge in &lattice.edges_from[start_pos] {
        for (syl, edits) in &edge.variants {
            frontier.push(PartialSpan {
                end_pos: edge.end,
                pinyin: syl.clone(),
                fuzzy_edits: *edits,
                syllable_count: 1,
            });
        }
    }
    frontier.sort_by(|a, b| a.fuzzy_edits.cmp(&b.fuzzy_edits).then_with(|| a.pinyin.cmp(&b.pinyin)));
    frontier.truncate(MAX_SPAN_BRANCHES_PER_POS);

    let mut out: Vec<SpanCandidate> = Vec::new();

    while !frontier.is_empty() {
        let mut next_frontier: Vec<PartialSpan> = Vec::new();

        for part in frontier {
            // Query BaseLexicon exact match for `part.pinyin`.
            let base_postings = base.lookup_pinyin(&part.pinyin);
            let user_entries: Vec<UserLexiconEntry> = if has_user_store
                && (part.syllable_count <= 4 || part.end_pos >= target_end)
            {
                user_cache.lookup_exact(&part.pinyin).to_vec()
            } else {
                Vec::new()
            };

            let mut matched_user: HashMap<&str, &UserLexiconEntry> = HashMap::new();
            for ue in &user_entries {
                matched_user.insert(ue.simplified_text.as_str(), ue);
            }

            for post in &base_postings {
                let mut score =
                    base_freq_score(post.freq) - FUZZY_EPSILON * (part.fuzzy_edits as f32);
                let mut source = CandidateSource::SystemWord;
                if let Some(ue) = matched_user.remove(post.text) {
                    score += user_freq_boost(ue.freq, ue.is_custom);
                    source = if ue.is_custom {
                        CandidateSource::UserPhrase
                    } else {
                        CandidateSource::UserLearned
                    };
                }
                out.push(SpanCandidate {
                    end_pos: part.end_pos,
                    pinyin: part.pinyin.clone(),
                    simplified_text: post.text.to_string(),
                    score,
                    source,
                    fuzzy_edits: part.fuzzy_edits,
                });
            }

            // Emit user-only entries not present in BaseLexicon.
            for (_, ue) in matched_user {
                let score = user_only_score(ue.freq, ue.is_custom)
                    - FUZZY_EPSILON * (part.fuzzy_edits as f32);
                let source = if ue.is_custom {
                    CandidateSource::UserPhrase
                } else {
                    CandidateSource::UserLearned
                };
                out.push(SpanCandidate {
                    end_pos: part.end_pos,
                    pinyin: part.pinyin.clone(),
                    simplified_text: ue.simplified_text.clone(),
                    score,
                    source,
                    fuzzy_edits: part.fuzzy_edits,
                });
            }

            // Extend to next syllable if within max span length and either base FST has prefix
            // or user store is enabled (up to 4 syllables).
            if part.syllable_count < MAX_SPAN_SYLLABLES && part.end_pos < target_end {
                let mut prefix_with_space = String::with_capacity(part.pinyin.len() + 1);
                prefix_with_space.push_str(&part.pinyin);
                prefix_with_space.push(' ');
                let base_has_more = base.has_pinyin_prefix(&prefix_with_space);
                let user_may_have_more = has_user_store && part.syllable_count < 4;

                if base_has_more || user_may_have_more {
                    for edge in &lattice.edges_from[part.end_pos] {
                        for (syl, edits) in &edge.variants {
                            let mut extended =
                                String::with_capacity(prefix_with_space.len() + syl.len());
                            extended.push_str(&prefix_with_space);
                            extended.push_str(syl);
                            let in_base = base_has_more && base.has_pinyin_prefix(&extended);
                            if in_base || user_may_have_more {
                                next_frontier.push(PartialSpan {
                                    end_pos: edge.end,
                                    pinyin: extended,
                                    fuzzy_edits: part.fuzzy_edits.saturating_add(*edits),
                                    syllable_count: part.syllable_count + 1,
                                });
                            }
                        }
                    }
                }
            }
        }

        next_frontier.sort_by(|a, b| {
            a.fuzzy_edits
                .cmp(&b.fuzzy_edits)
                .then_with(|| a.pinyin.cmp(&b.pinyin))
                .then_with(|| a.end_pos.cmp(&b.end_pos))
        });
        next_frontier.dedup_by(|a, b| a.end_pos == b.end_pos && a.pinyin == b.pinyin);
        next_frontier.truncate(MAX_SPAN_BRANCHES_PER_POS);
        frontier = next_frontier;
    }

    out
}

fn collect_safe_prefix_candidates(
    base: &BaseLexicon,
    user_cache: &mut UserQueryCache<'_>,
    lattice: &SyllableLattice,
    normalized: &str,
    fuzzy: FuzzyFlags,
    full_consumed: usize,
    raw_candidates: &mut Vec<Candidate>,
) {
    let tokens: Vec<&str> = lattice
        .segmented_preedit
        .split('\'')
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return;
    }
    let last_token = tokens[tokens.len() - 1];
    let last_is_complete = is_standard_syllable(last_token);
    let spaced = tokens.join(" ");

    // If the last token is already a complete syllable, ONLY allow space-delimited continuations
    // (e.g., `"zhong "` -> `"zhong guo"`, NEVER `"bei jin"` -> `"bei jing"`).
    // If the last token is incomplete (e.g., `"zh"` or `"zhong g"`), allow syllable-prefix continuation.
    let prefix_query = if last_is_complete {
        format!("{spaced} ")
    } else {
        spaced.clone()
    };

    if base.has_pinyin_prefix(&prefix_query) {
        for post in base.lookup_pinyin_prefix(&prefix_query, 12) {
            let score = base_freq_score(post.freq) - PREFIX_PENALTY;
            raw_candidates.push(Candidate {
                text: post.text.to_string(),
                simplified_key: post.text.to_string(),
                consumed_len: full_consumed,
                source: CandidateSource::SystemWord,
                score: normalize_score(score),
            });
        }
    }

    // Also query user_store prefix safely (only matching entries that respect the syllable boundary).
    let user_hits = user_cache.lookup_prefix(&spaced, fuzzy);
    for entry in user_hits {
        let valid_boundary = if last_is_complete {
            entry.pinyin == spaced || entry.pinyin.starts_with(&prefix_query)
        } else {
            true
        };
        if valid_boundary && (!last_is_complete || entry.pinyin.starts_with(&prefix_query)) {
            let score = user_only_score(entry.freq, entry.is_custom) - PREFIX_PENALTY;
            raw_candidates.push(Candidate {
                text: entry.simplified_text.clone(),
                simplified_key: entry.simplified_text.clone(),
                consumed_len: full_consumed,
                source: if entry.is_custom {
                    CandidateSource::UserPhrase
                } else {
                    CandidateSource::UserLearned
                },
                score: normalize_score(score),
            });
        }
    }

    // If single raw token without apostrophe is incomplete (e.g. "zho"), check direct base prefix.
    if !last_is_complete
        && !normalized.contains('\'')
        && normalized != prefix_query
        && base.has_pinyin_prefix(normalized)
    {
        for post in base.lookup_pinyin_prefix(normalized, 12) {
            let score = base_freq_score(post.freq) - PREFIX_PENALTY;
            raw_candidates.push(Candidate {
                text: post.text.to_string(),
                simplified_key: post.text.to_string(),
                consumed_len: full_consumed,
                source: CandidateSource::SystemWord,
                score: normalize_score(score),
            });
        }
    }
}

fn select_top_spans_for_beam(spans: &[SpanCandidate], per_end_limit: usize) -> Vec<SpanCandidate> {
    let mut grouped: BTreeMap<usize, Vec<&SpanCandidate>> = BTreeMap::new();
    for s in spans {
        grouped.entry(s.end_pos).or_default().push(s);
    }
    let mut selected = Vec::new();
    for (_, mut list) in grouped {
        list.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.fuzzy_edits.cmp(&b.fuzzy_edits))
                .then_with(|| a.simplified_text.cmp(&b.simplified_text))
        });
        for item in list.into_iter().take(per_end_limit) {
            selected.push(item.clone());
        }
    }
    selected
}

fn prune_beam(hyps: &mut Vec<BeamHyp>, limit: usize) {
    let mut best_by_text: BTreeMap<String, BeamHyp> = BTreeMap::new();
    for hyp in hyps.drain(..) {
        match best_by_text.get_mut(&hyp.text) {
            Some(existing) if existing.score.total_cmp(&hyp.score).is_ge() => {}
            Some(existing) => *existing = hyp,
            None => {
                best_by_text.insert(hyp.text.clone(), hyp);
            }
        }
    }
    let mut deduped: Vec<BeamHyp> = best_by_text.into_values().collect();
    deduped.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.text.cmp(&b.text))
    });
    deduped.truncate(limit);
    *hyps = deduped;
}

#[inline]
fn reaches_target(end_pos: usize, target_end: usize, normalized: &str) -> bool {
    end_pos >= target_end || end_pos == normalized.len()
}

#[inline]
fn base_freq_score(freq: u32) -> f32 {
    ((f64::from(freq) + 1.0).ln()) as f32
}

#[inline]
fn user_freq_boost(user_freq: u32, is_custom: bool) -> f32 {
    let capped = f64::from(user_freq.min(USER_FREQ_SATURATION));
    let freq_part = (1.5 * (capped + 1.0).ln()) as f32;
    let custom_part = if is_custom { 1.0 } else { 0.0 };
    freq_part + custom_part
}

#[inline]
fn user_only_score(user_freq: u32, is_custom: bool) -> f32 {
    let capped = f64::from(user_freq.min(USER_FREQ_SATURATION));
    let freq_part = (1.5 * (capped + 1.0).ln()) as f32;
    let custom_part = if is_custom { 2.0 } else { 0.5 };
    freq_part + custom_part
}

#[inline]
fn bigram_score_boost(bigram_freq: u32) -> f32 {
    let capped = f64::from(bigram_freq.min(USER_BIGRAM_SATURATION));
    (0.8 * (capped + 1.0).ln()) as f32
}

#[inline]
fn normalize_score(score: f32) -> f32 {
    if !score.is_finite() || score == 0.0 {
        0.0
    } else {
        score
    }
}
