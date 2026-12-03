//! Deterministic offline binary lexicon compiler (`C-07`), SHA-256 verified
//! read-only `memmap2` loader (`E-04`, `TB-3`), `fst 0.4.7` lookup, and
//! phrase-aware OpenCC S2T tables (`INV-05`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use fst::automaton::Str;
use fst::{Automaton, IntoStreamer, Map, MapBuilder, Streamer};
use memmap2::Mmap;
use pinyin_protocol::ImeError;
use sha2::{Digest, Sha256};

use crate::{LexiconBuildConfig, LexiconBuildStats, LEXICON_FORMAT_VERSION, LEXICON_MAGIC};

const FILE_HEADER_LEN: usize = 4 + 2 + 32; // magic (4) + version (2) + sha256 (32) = 38 bytes
const PAYLOAD_HEADER_LEN: usize = 40; // 6 * u32 + 2 * u64 = 40 bytes
const POSTING_RECORD_LEN: usize = 20; // text_off(4) + text_len(2) + py_off(4) + py_len(2) + freq(4) + log_prob(4)

/// Zero-copy slice into an `Arc<Mmap>` implementing `AsRef<[u8]>` for `fst::Map`.
#[derive(Clone)]
struct MmapSlice {
    mmap: Arc<Mmap>,
    start: usize,
    end: usize,
}

impl AsRef<[u8]> for MmapSlice {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.mmap[self.start..self.end]
    }
}

/// Zero-copy decoded lexicon posting record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PostingView<'a> {
    pub text: &'a str,
    pub pinyin: &'a str,
    pub freq: u32,
    #[allow(dead_code)]
    pub quantized_log_prob: i32,
}

/// Immutable, SHA-256-verified, read-only memory-mapped base lexicon (`C-03`, `C-07`).
pub struct BaseLexicon {
    mmap: Arc<Mmap>,
    pinyin_fst: Map<MmapSlice>,
    jianpin_fst: Map<MmapSlice>,
    postings_start: usize,
    posting_count: usize,
    string_pool_start: usize,
    string_pool_end: usize,
    opencc_phrases: HashMap<String, String>,
    opencc_max_phrase_chars: usize,
    opencc_chars: HashMap<char, String>,
    entry_count: u64,
    total_freq: u64,
    sha256: [u8; 32],
}

impl fmt::Debug for BaseLexicon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BaseLexicon")
            .field("entry_count", &self.entry_count)
            .field("total_freq", &self.total_freq)
            .field("opencc_phrases", &self.opencc_phrases.len())
            .field("opencc_chars", &self.opencc_chars.len())
            .field("sha256_prefix", &&self.sha256[..4])
            .finish()
    }
}

impl BaseLexicon {
    /// Verifies magic `"PIME"`, `format_version == 1`, and SHA-256 digest on the opened
    /// file handle before creating a read-only `mmap` (`E-04`, `TB-3`).
    pub fn open(path: &Path) -> Result<Self, ImeError> {
        let mut file = File::open(path).map_err(|err| {
            ImeError::LexiconCorrupted(format!("cannot open base lexicon {}: {err}", path.display()))
        })?;

        let (sha256, verified_len) = verify_open_file(&mut file, path)?;

        // SAFETY: The file is opened read-only and verified on this exact handle prior to mapping.
        // We validate every section bound against `mmap.len()` before slicing.
        let mmap = unsafe {
            Mmap::map(&file).map_err(|err| {
                ImeError::LexiconCorrupted(format!(
                    "failed to mmap base lexicon {}: {err}",
                    path.display()
                ))
            })?
        };

        if (mmap.len() as u64) != verified_len || mmap.len() < FILE_HEADER_LEN + PAYLOAD_HEADER_LEN
        {
            return Err(ImeError::LexiconCorrupted(
                "base lexicon length changed or truncated during mmap".into(),
            ));
        }

        let payload = &mmap[FILE_HEADER_LEN..];
        let pinyin_fst_len = read_u32_le(payload, 0)? as usize;
        let jianpin_fst_len = read_u32_le(payload, 4)? as usize;
        let posting_count = read_u32_le(payload, 8)? as usize;
        let string_pool_len = read_u32_le(payload, 12)? as usize;
        let opencc_phrases_len = read_u32_le(payload, 16)? as usize;
        let opencc_chars_len = read_u32_le(payload, 20)? as usize;
        let entry_count = read_u64_le(payload, 24)?;
        let total_freq = read_u64_le(payload, 32)?;

        let mut cursor = FILE_HEADER_LEN + PAYLOAD_HEADER_LEN;
        let pinyin_fst_start = cursor;
        cursor = checked_advance(cursor, pinyin_fst_len, mmap.len())?;
        let pinyin_fst_end = cursor;

        let jianpin_fst_start = cursor;
        cursor = checked_advance(cursor, jianpin_fst_len, mmap.len())?;
        let jianpin_fst_end = cursor;

        let postings_bytes = posting_count
            .checked_mul(POSTING_RECORD_LEN)
            .ok_or_else(|| ImeError::LexiconCorrupted("posting table byte size overflow".into()))?;
        let postings_start = cursor;
        cursor = checked_advance(cursor, postings_bytes, mmap.len())?;

        let string_pool_start = cursor;
        cursor = checked_advance(cursor, string_pool_len, mmap.len())?;
        let string_pool_end = cursor;

        let opencc_phrases_start = cursor;
        cursor = checked_advance(cursor, opencc_phrases_len, mmap.len())?;
        let opencc_phrases_end = cursor;

        let opencc_chars_start = cursor;
        cursor = checked_advance(cursor, opencc_chars_len, mmap.len())?;
        let opencc_chars_end = cursor;

        if cursor != mmap.len() {
            return Err(ImeError::LexiconCorrupted(
                "base lexicon payload length does not match section directory".into(),
            ));
        }

        // Validate UTF-8 string pool once upfront so runtime lookups are O(1).
        std::str::from_utf8(&mmap[string_pool_start..string_pool_end]).map_err(|err| {
            ImeError::LexiconCorrupted(format!("base lexicon string pool invalid UTF-8: {err}"))
        })?;

        let phrase_pairs: Vec<(String, String)> =
            postcard::from_bytes(&mmap[opencc_phrases_start..opencc_phrases_end]).map_err(
                |err| {
                    ImeError::LexiconCorrupted(format!("failed to decode OpenCC phrases: {err}"))
                },
            )?;
        let char_pairs: Vec<(char, String)> =
            postcard::from_bytes(&mmap[opencc_chars_start..opencc_chars_end]).map_err(|err| {
                ImeError::LexiconCorrupted(format!("failed to decode OpenCC chars: {err}"))
            })?;

        let mut opencc_phrases = HashMap::with_capacity(phrase_pairs.len());
        let mut opencc_max_phrase_chars: usize = 0;
        for (simp, trad) in phrase_pairs {
            let char_len = simp.chars().count();
            if char_len > opencc_max_phrase_chars {
                opencc_max_phrase_chars = char_len;
            }
            opencc_phrases.insert(simp, trad);
        }

        let mut opencc_chars = HashMap::with_capacity(char_pairs.len());
        for (simp, trad) in char_pairs {
            opencc_chars.insert(simp, trad);
        }

        let mmap = Arc::new(mmap);
        let pinyin_fst = Map::new(MmapSlice {
            mmap: Arc::clone(&mmap),
            start: pinyin_fst_start,
            end: pinyin_fst_end,
        })
        .map_err(|err| ImeError::LexiconCorrupted(format!("invalid pinyin FST: {err}")))?;

        let jianpin_fst = Map::new(MmapSlice {
            mmap: Arc::clone(&mmap),
            start: jianpin_fst_start,
            end: jianpin_fst_end,
        })
        .map_err(|err| ImeError::LexiconCorrupted(format!("invalid jianpin FST: {err}")))?;

        Ok(Self {
            mmap,
            pinyin_fst,
            jianpin_fst,
            postings_start,
            posting_count,
            string_pool_start,
            string_pool_end,
            opencc_phrases,
            opencc_max_phrase_chars,
            opencc_chars,
            entry_count,
            total_freq,
            sha256,
        })
    }

    /// Verifies file header and SHA-256 digest without retaining a memory mapping (`E-04`).
    pub fn verify_file(path: &Path) -> Result<[u8; 32], ImeError> {
        let mut file = File::open(path).map_err(|err| {
            ImeError::LexiconCorrupted(format!("cannot open base lexicon {}: {err}", path.display()))
        })?;
        let (sha256, _) = verify_open_file(&mut file, path)?;
        Ok(sha256)
    }

    /// Exact full-pinyin lookup (e.g. `"zhong guo"`).
    pub(crate) fn lookup_pinyin(&self, canonical_pinyin: &str) -> Vec<PostingView<'_>> {
        match self.pinyin_fst.get(canonical_pinyin) {
            Some(packed) => self.read_postings(packed),
            None => Vec::new(),
        }
    }

    /// Fast O(key_len) check whether any key in `pinyin_fst` starts with `prefix`.
    pub(crate) fn has_pinyin_prefix(&self, prefix: &str) -> bool {
        let raw = self.pinyin_fst.as_fst();
        let mut node = raw.root();
        for &b in prefix.as_bytes() {
            match node.find_input(b) {
                Some(idx) => {
                    let addr = node.transition_addr(idx);
                    node = raw.node(addr);
                }
                None => return false,
            }
        }
        true
    }

    /// Prefix search over `pinyin_fst` (bounded to `max_keys` FST keys).
    pub(crate) fn lookup_pinyin_prefix(&self, prefix: &str, max_keys: usize) -> Vec<PostingView<'_>> {
        let aut = Str::new(prefix).starts_with();
        let mut stream = self.pinyin_fst.search(aut).into_stream();
        let mut out = Vec::new();
        let mut keys_seen = 0;

        while let Some((_, packed)) = stream.next() {
            out.extend(self.read_postings(packed));
            keys_seen += 1;
            if keys_seen >= max_keys {
                break;
            }
        }
        out
    }

    /// Exact jianpin shorthand lookup (e.g. `"zg"`, `"jsj"`).
    pub(crate) fn lookup_jianpin(&self, jianpin: &str) -> Vec<PostingView<'_>> {
        match self.jianpin_fst.get(jianpin) {
            Some(packed) => self.read_postings(packed),
            None => Vec::new(),
        }
    }

    /// Longest-match phrase conversion (`STPhrases`) followed by character fallback (`STCharacters`).
    pub(crate) fn convert_s2t(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        let max_len = self.opencc_max_phrase_chars.max(1);
        let mut out = String::with_capacity(text.len());
        let mut idx = 0;

        while idx < n {
            let mut matched = false;
            if self.opencc_max_phrase_chars >= 2 {
                let upper = (n - idx).min(max_len);
                for span in (2..=upper).rev() {
                    let key: String = chars[idx..idx + span].iter().collect();
                    if let Some(trad) = self.opencc_phrases.get(&key) {
                        out.push_str(trad);
                        idx += span;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                let ch = chars[idx];
                if let Some(trad) = self.opencc_chars.get(&ch) {
                    out.push_str(trad);
                } else {
                    out.push(ch);
                }
                idx += 1;
            }
        }
        out
    }

    fn read_postings(&self, packed: u64) -> Vec<PostingView<'_>> {
        let start = (packed >> 24) as usize;
        let count = (packed & 0x00FF_FFFF) as usize;
        let end = start.saturating_add(count).min(self.posting_count);
        if start >= end {
            return Vec::new();
        }

        let pool = &self.mmap[self.string_pool_start..self.string_pool_end];
        let mut out = Vec::with_capacity(end - start);

        for i in start..end {
            let off = self.postings_start + i * POSTING_RECORD_LEN;
            let rec = &self.mmap[off..off + POSTING_RECORD_LEN];
            let text_off = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
            let text_len = u16::from_le_bytes([rec[4], rec[5]]) as usize;
            let py_off = u32::from_le_bytes([rec[6], rec[7], rec[8], rec[9]]) as usize;
            let py_len = u16::from_le_bytes([rec[10], rec[11]]) as usize;
            let freq = u32::from_le_bytes([rec[12], rec[13], rec[14], rec[15]]);
            let quantized_log_prob = i32::from_le_bytes([rec[16], rec[17], rec[18], rec[19]]);

            let Some(text_bytes) = pool.get(text_off..text_off.saturating_add(text_len)) else {
                continue;
            };
            let Some(py_bytes) = pool.get(py_off..py_off.saturating_add(py_len)) else {
                continue;
            };
            let (Ok(text), Ok(pinyin)) =
                (std::str::from_utf8(text_bytes), std::str::from_utf8(py_bytes))
            else {
                continue;
            };
            out.push(PostingView {
                text,
                pinyin,
                freq,
                quantized_log_prob,
            });
        }
        out
    }
}

/// Compiles Apache-2.0 source dictionaries (`rime-pinyin-simp` TSV + `OpenCC 1.1.9`
/// `STPhrases.txt` & `STCharacters.txt`) into a deterministic, SHA-256-verified
/// immutable `base_lexicon.bin` (`C-07`).
pub fn build_base_lexicon(cfg: &LexiconBuildConfig) -> Result<LexiconBuildStats, ImeError> {
    let tsv_raw = fs::read_to_string(&cfg.pinyin_tsv).map_err(|err| {
        ImeError::LexiconCorrupted(format!(
            "cannot read pinyin TSV {}: {err}",
            cfg.pinyin_tsv.display()
        ))
    })?;

    let phrases_path = cfg.opencc_dir.join("STPhrases.txt");
    let chars_path = cfg.opencc_dir.join("STCharacters.txt");

    let opencc_phrases_raw = fs::read_to_string(&phrases_path).map_err(|err| {
        ImeError::LexiconCorrupted(format!(
            "cannot read OpenCC STPhrases.txt {}: {err}",
            phrases_path.display()
        ))
    })?;
    let opencc_chars_raw = fs::read_to_string(&chars_path).map_err(|err| {
        ImeError::LexiconCorrupted(format!(
            "cannot read OpenCC STCharacters.txt {}: {err}",
            chars_path.display()
        ))
    })?;

    // Parse pinyin TSV deterministically into BTreeMap<pinyin, BTreeMap<text, freq>>.
    let mut pinyin_entries: BTreeMap<String, BTreeMap<String, u32>> = BTreeMap::new();
    let tsv_clean = tsv_raw.strip_prefix('\u{FEFF}').unwrap_or(&tsv_raw);

    for raw_line in tsv_clean.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let Some(phrase_raw) = cols.next() else {
            continue;
        };
        let Some(pinyin_raw) = cols.next() else {
            continue;
        };
        let freq: u32 = match cols.next() {
            Some(f) if !f.trim().is_empty() => match f.trim().parse::<u32>() {
                Ok(v) => v,
                Err(_) => continue,
            },
            _ => 1,
        };

        let phrase = phrase_raw.trim();
        let Some(pinyin) = normalize_build_pinyin(pinyin_raw) else {
            continue;
        };
        if phrase.is_empty() || phrase.len() > usize::from(u16::MAX) || pinyin.len() > usize::from(u16::MAX) {
            continue;
        }

        let bucket = pinyin_entries.entry(pinyin).or_default();
        bucket
            .entry(phrase.to_string())
            .and_modify(|existing| *existing = (*existing).max(freq))
            .or_insert(freq);
    }

    if pinyin_entries.is_empty() {
        return Err(ImeError::LexiconCorrupted(
            "pinyin TSV contained zero valid lexicon entries".into(),
        ));
    }

    // Parse OpenCC STPhrases.txt & STCharacters.txt deterministically.
    let opencc_phrases_map = parse_opencc_phrases(&opencc_phrases_raw);
    let opencc_chars_map = parse_opencc_chars(&opencc_chars_raw);

    let mut entry_count: u64 = 0;
    let mut total_freq: u64 = 0;
    for phrases in pinyin_entries.values() {
        for &freq in phrases.values() {
            entry_count += 1;
            total_freq = total_freq.saturating_add(u64::from(freq));
        }
    }

    // Intern strings deterministically into UTF-8 string pool.
    let mut pool = StringPoolBuilder::new();
    let mut postings_bytes: Vec<u8> = Vec::new();
    let mut posting_count: u32 = 0;

    // 1. Build pinyin FST & postings.
    let mut pinyin_fst_builder = MapBuilder::memory();
    let mut jianpin_map: BTreeMap<String, Vec<(String, String, u32)>> = BTreeMap::new();

    for (pinyin, phrase_map) in &pinyin_entries {
        let mut items: Vec<(&str, u32)> = phrase_map.iter().map(|(t, &f)| (t.as_str(), f)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

        let start_idx = posting_count;
        let py_span = pool.intern(pinyin)?;

        for &(text, freq) in &items {
            let text_span = pool.intern(text)?;
            let qlog = quantize_log_prob(freq, total_freq, entry_count);
            write_posting_record(&mut postings_bytes, text_span, py_span, freq, qlog);
            posting_count = posting_count
                .checked_add(1)
                .ok_or_else(|| ImeError::LexiconCorrupted("posting count overflow".into()))?;
        }

        let count = items.len() as u64;
        let packed = (u64::from(start_idx) << 24) | count;
        pinyin_fst_builder
            .insert(pinyin, packed)
            .map_err(|err| ImeError::LexiconCorrupted(format!("build pinyin FST: {err}")))?;

        // Collect jianpin shorthand for multi-syllable phrases (>= 2 syllables).
        if let Some(jp) = extract_jianpin(pinyin) {
            let jp_bucket = jianpin_map.entry(jp).or_default();
            for &(text, freq) in &items {
                jp_bucket.push((text.to_string(), pinyin.clone(), freq));
            }
        }
    }
    let pinyin_fst_bytes = pinyin_fst_builder
        .into_inner()
        .map_err(|err| ImeError::LexiconCorrupted(format!("finalize pinyin FST: {err}")))?;

    // 2. Build jianpin FST & postings.
    let mut jianpin_fst_builder = MapBuilder::memory();
    for (jp, mut items) in jianpin_map {
        items.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });

        let start_idx = posting_count;
        for (text, pinyin, freq) in &items {
            let text_span = pool.intern(text)?;
            let py_span = pool.intern(pinyin)?;
            let qlog = quantize_log_prob(*freq, total_freq, entry_count);
            write_posting_record(&mut postings_bytes, text_span, py_span, *freq, qlog);
            posting_count = posting_count
                .checked_add(1)
                .ok_or_else(|| ImeError::LexiconCorrupted("posting count overflow".into()))?;
        }

        let count = items.len() as u64;
        let packed = (u64::from(start_idx) << 24) | count;
        jianpin_fst_builder
            .insert(&jp, packed)
            .map_err(|err| ImeError::LexiconCorrupted(format!("build jianpin FST: {err}")))?;
    }
    let jianpin_fst_bytes = jianpin_fst_builder
        .into_inner()
        .map_err(|err| ImeError::LexiconCorrupted(format!("finalize jianpin FST: {err}")))?;

    // 3. Serialize sorted OpenCC tables deterministically.
    let opencc_phrases_vec: Vec<(String, String)> = opencc_phrases_map.into_iter().collect();
    let opencc_chars_vec: Vec<(char, String)> = opencc_chars_map.into_iter().collect();
    let opencc_phrase_count = opencc_phrases_vec.len() as u64;
    let opencc_char_count = opencc_chars_vec.len() as u64;

    let opencc_phrases_bytes = postcard::to_stdvec(&opencc_phrases_vec).map_err(|err| {
        ImeError::LexiconCorrupted(format!("encode OpenCC phrases: {err}"))
    })?;
    let opencc_chars_bytes = postcard::to_stdvec(&opencc_chars_vec).map_err(|err| {
        ImeError::LexiconCorrupted(format!("encode OpenCC chars: {err}"))
    })?;

    let string_pool_bytes = pool.into_bytes();

    // 4. Assemble payload deterministically.
    let mut payload = Vec::with_capacity(
        PAYLOAD_HEADER_LEN
            + pinyin_fst_bytes.len()
            + jianpin_fst_bytes.len()
            + postings_bytes.len()
            + string_pool_bytes.len()
            + opencc_phrases_bytes.len()
            + opencc_chars_bytes.len(),
    );
    payload.extend_from_slice(&u32::try_from(pinyin_fst_bytes.len()).map_err(len_overflow)?.to_le_bytes());
    payload.extend_from_slice(&u32::try_from(jianpin_fst_bytes.len()).map_err(len_overflow)?.to_le_bytes());
    payload.extend_from_slice(&posting_count.to_le_bytes());
    payload.extend_from_slice(&u32::try_from(string_pool_bytes.len()).map_err(len_overflow)?.to_le_bytes());
    payload.extend_from_slice(&u32::try_from(opencc_phrases_bytes.len()).map_err(len_overflow)?.to_le_bytes());
    payload.extend_from_slice(&u32::try_from(opencc_chars_bytes.len()).map_err(len_overflow)?.to_le_bytes());
    payload.extend_from_slice(&entry_count.to_le_bytes());
    payload.extend_from_slice(&total_freq.to_le_bytes());

    payload.extend_from_slice(&pinyin_fst_bytes);
    payload.extend_from_slice(&jianpin_fst_bytes);
    payload.extend_from_slice(&postings_bytes);
    payload.extend_from_slice(&string_pool_bytes);
    payload.extend_from_slice(&opencc_phrases_bytes);
    payload.extend_from_slice(&opencc_chars_bytes);

    let digest = Sha256::digest(&payload);
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&digest);

    // 5. Write header + payload to `cfg.out_path`.
    if let Some(parent) = cfg.out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                ImeError::LexiconCorrupted(format!(
                    "cannot create output directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
    }

    let mut out_file = File::create(&cfg.out_path).map_err(|err| {
        ImeError::LexiconCorrupted(format!(
            "cannot create output lexicon {}: {err}",
            cfg.out_path.display()
        ))
    })?;
    out_file.write_all(&LEXICON_MAGIC).map_err(write_err)?;
    out_file
        .write_all(&LEXICON_FORMAT_VERSION.to_le_bytes())
        .map_err(write_err)?;
    out_file.write_all(&sha256).map_err(write_err)?;
    out_file.write_all(&payload).map_err(write_err)?;
    out_file.sync_all().map_err(write_err)?;

    let total_bytes = (FILE_HEADER_LEN + payload.len()) as u64;

    Ok(LexiconBuildStats {
        entry_count,
        opencc_phrase_count,
        opencc_char_count,
        sha256,
        total_bytes,
    })
}

fn verify_open_file(file: &mut File, path: &Path) -> Result<([u8; 32], u64), ImeError> {
    file.seek(SeekFrom::Start(0)).map_err(|err| {
        ImeError::LexiconCorrupted(format!("seek lexicon {}: {err}", path.display()))
    })?;

    let mut header = [0u8; FILE_HEADER_LEN];
    file.read_exact(&mut header).map_err(|err| {
        ImeError::LexiconCorrupted(format!(
            "truncated or unreadable lexicon header {}: {err}",
            path.display()
        ))
    })?;

    if header[0..4] != LEXICON_MAGIC {
        return Err(ImeError::LexiconCorrupted(format!(
            "invalid lexicon magic in {}",
            path.display()
        )));
    }

    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != LEXICON_FORMAT_VERSION {
        return Err(ImeError::LexiconCorrupted(format!(
            "unsupported lexicon format version {version} (expected {LEXICON_FORMAT_VERSION})"
        )));
    }

    let mut expected_sha = [0u8; 32];
    expected_sha.copy_from_slice(&header[6..38]);

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32_768];
    let mut payload_bytes: u64 = 0;

    loop {
        let n = file.read(&mut buf).map_err(|err| {
            ImeError::LexiconCorrupted(format!(
                "read lexicon payload {}: {err}",
                path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        payload_bytes = payload_bytes.saturating_add(n as u64);
    }

    if payload_bytes < (PAYLOAD_HEADER_LEN as u64) {
        return Err(ImeError::LexiconCorrupted(format!(
            "truncated lexicon payload in {}",
            path.display()
        )));
    }

    let actual = hasher.finalize();
    if actual.as_slice() != expected_sha {
        return Err(ImeError::LexiconCorrupted(format!(
            "SHA-256 verification failed for {}",
            path.display()
        )));
    }

    Ok((expected_sha, (FILE_HEADER_LEN as u64) + payload_bytes))
}

struct StringPoolBuilder {
    buf: Vec<u8>,
    offsets: BTreeMap<String, (u32, u16)>,
}

impl StringPoolBuilder {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            offsets: BTreeMap::new(),
        }
    }

    fn intern(&mut self, s: &str) -> Result<(u32, u16), ImeError> {
        if let Some(&span) = self.offsets.get(s) {
            return Ok(span);
        }
        let off = u32::try_from(self.buf.len()).map_err(len_overflow)?;
        let len = u16::try_from(s.len()).map_err(len_overflow)?;
        self.buf.extend_from_slice(s.as_bytes());
        self.offsets.insert(s.to_string(), (off, len));
        Ok((off, len))
    }

    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

fn write_posting_record(
    buf: &mut Vec<u8>,
    text_span: (u32, u16),
    py_span: (u32, u16),
    freq: u32,
    quantized_log_prob: i32,
) {
    buf.extend_from_slice(&text_span.0.to_le_bytes());
    buf.extend_from_slice(&text_span.1.to_le_bytes());
    buf.extend_from_slice(&py_span.0.to_le_bytes());
    buf.extend_from_slice(&py_span.1.to_le_bytes());
    buf.extend_from_slice(&freq.to_le_bytes());
    buf.extend_from_slice(&quantized_log_prob.to_le_bytes());
}

fn quantize_log_prob(freq: u32, total_freq: u64, vocab_size: u64) -> i32 {
    let num = f64::from(freq) + 1.0;
    let den = (total_freq as f64) + (vocab_size as f64).max(1.0);
    ((num / den).ln() * 10_000.0).round() as i32
}

fn normalize_build_pinyin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_space = false;
    for b in trimmed.bytes() {
        match b {
            b'a'..=b'z' => {
                out.push(b as char);
                prev_space = false;
            }
            b'A'..=b'Z' => {
                out.push((b + 32) as char);
                prev_space = false;
            }
            b' ' | b'\'' => {
                if !prev_space && !out.is_empty() {
                    out.push(' ');
                    prev_space = true;
                }
            }
            _ => return None,
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn extract_jianpin(canonical_pinyin: &str) -> Option<String> {
    let mut initials = String::new();
    let mut count = 0usize;
    for syl in canonical_pinyin.split(' ') {
        if let Some(first) = syl.bytes().next() {
            initials.push(first as char);
            count += 1;
        }
    }
    if count >= 2 {
        Some(initials)
    } else {
        None
    }
}

fn parse_opencc_phrases(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    for raw_line in clean.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let (Some(simp), Some(trad_list)) = (cols.next(), cols.next()) else {
            continue;
        };
        let simp = simp.trim();
        let Some(first_trad) = trad_list.split_whitespace().next() else {
            continue;
        };
        if !simp.is_empty() && !first_trad.is_empty() {
            map.insert(simp.to_string(), first_trad.to_string());
        }
    }
    map
}

fn parse_opencc_chars(raw: &str) -> BTreeMap<char, String> {
    let mut map = BTreeMap::new();
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    for raw_line in clean.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let (Some(simp), Some(trad_list)) = (cols.next(), cols.next()) else {
            continue;
        };
        let mut simp_chars = simp.trim().chars();
        let (Some(ch), None) = (simp_chars.next(), simp_chars.next()) else {
            continue;
        };
        let Some(first_trad) = trad_list.split_whitespace().next() else {
            continue;
        };
        if !first_trad.is_empty() {
            map.insert(ch, first_trad.to_string());
        }
    }
    map
}

fn read_u32_le(slice: &[u8], off: usize) -> Result<u32, ImeError> {
    let bytes: [u8; 4] = slice
        .get(off..off + 4)
        .ok_or_else(|| ImeError::LexiconCorrupted("truncated u32 field in lexicon header".into()))?
        .try_into()
        .map_err(|_| ImeError::LexiconCorrupted("failed converting u32 header field".into()))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(slice: &[u8], off: usize) -> Result<u64, ImeError> {
    let bytes: [u8; 8] = slice
        .get(off..off + 8)
        .ok_or_else(|| ImeError::LexiconCorrupted("truncated u64 field in lexicon header".into()))?
        .try_into()
        .map_err(|_| ImeError::LexiconCorrupted("failed converting u64 header field".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

fn checked_advance(cursor: usize, delta: usize, limit: usize) -> Result<usize, ImeError> {
    let next = cursor
        .checked_add(delta)
        .ok_or_else(|| ImeError::LexiconCorrupted("section offset overflow".into()))?;
    if next > limit {
        return Err(ImeError::LexiconCorrupted(
            "lexicon section exceeds file size".into(),
        ));
    }
    Ok(next)
}

fn len_overflow<E: fmt::Display>(err: E) -> ImeError {
    ImeError::LexiconCorrupted(format!("lexicon size overflow: {err}"))
}

fn write_err(err: std::io::Error) -> ImeError {
    ImeError::LexiconCorrupted(format!("write base lexicon failed: {err}"))
}
