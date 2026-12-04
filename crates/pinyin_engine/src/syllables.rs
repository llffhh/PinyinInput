//! Standard Mandarin Pinyin syllable inventory, symmetric 12-pair `FuzzyFlags`
//! expansion, and syllable-lattice DAG construction.

use std::collections::BTreeMap;

use pinyin_protocol::FuzzyFlags;

/// Maximum byte length of any single Mandarin Pinyin syllable (e.g., `"zhuang"` = 6).
pub(crate) const MAX_SYLLABLE_LEN: usize = 6;

/// Complete sorted table of standard Mandarin Pinyin syllables (plus `ng`/`m`/`n`/`hm`/`hng`
/// omitted except valid standard Pinyin; uses binary search for O(log N) lookup with zero
/// startup allocation).
const STANDARD_SYLLABLES: &[&str] = &[
    "a", "ai", "an", "ang", "ao", "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi",
    "bian", "biao", "bie", "bin", "bing", "bo", "bu", "ca", "cai", "can", "cang", "cao", "ce",
    "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong",
    "chou", "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci", "cong", "cou",
    "cu", "cuan", "cui", "cun", "cuo", "da", "dai", "dan", "dang", "dao", "de", "dei", "den",
    "deng", "di", "dia", "dian", "diao", "die", "ding", "diu", "dong", "dou", "du", "duan", "dui",
    "dun", "duo", "e", "ei", "en", "eng", "er", "fa", "fan", "fang", "fei", "fen", "feng", "fiao",
    "fo", "fou", "fu", "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong",
    "gou", "gu", "gua", "guai", "guan", "guang", "gui", "gun", "guo", "ha", "hai", "han", "hang",
    "hao", "he", "hei", "hen", "heng", "hong", "hou", "hu", "hua", "huai", "huan", "huang", "hui",
    "hun", "huo", "ji", "jia", "jian", "jiang", "jiao", "jie", "jin", "jing", "jiong", "jiu", "ju",
    "juan", "jue", "jun", "ka", "kai", "kan", "kang", "kao", "ke", "kei", "ken", "keng", "kong",
    "kou", "ku", "kua", "kuai", "kuan", "kuang", "kui", "kun", "kuo", "la", "lai", "lan", "lang",
    "lao", "le", "lei", "leng", "li", "lia", "lian", "liang", "liao", "lie", "lin", "ling", "liu",
    "lo", "long", "lou", "lu", "luan", "lue", "lun", "luo", "lv", "lve", "ma", "mai", "man",
    "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie", "min", "ming", "miu",
    "mo", "mou", "mu", "na", "nai", "nan", "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nian",
    "niang", "niao", "nie", "nin", "ning", "niu", "nong", "nou", "nu", "nuan", "nue", "nun", "nuo",
    "nv", "nve", "o", "ou", "pa", "pai", "pan", "pang", "pao", "pei", "pen", "peng", "pi", "pian",
    "piao", "pie", "pin", "ping", "po", "pou", "pu", "qi", "qia", "qian", "qiang", "qiao", "qie",
    "qin", "qing", "qiong", "qiu", "qu", "quan", "que", "qun", "ran", "rang", "rao", "re", "ren",
    "reng", "ri", "rong", "rou", "ru", "rua", "ruan", "rui", "run", "ruo", "sa", "sai", "san",
    "sang", "sao", "se", "sen", "seng", "sha", "shai", "shan", "shang", "shao", "she", "shei",
    "shen", "sheng", "shi", "shou", "shu", "shua", "shuai", "shuan", "shuang", "shui", "shun",
    "shuo", "si", "song", "sou", "su", "suan", "sui", "sun", "suo", "ta", "tai", "tan", "tang",
    "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie", "ting", "tong", "tou", "tu", "tuan",
    "tui", "tun", "tuo", "wa", "wai", "wan", "wang", "wei", "wen", "weng", "wo", "wu", "xi", "xia",
    "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu", "xu", "xuan", "xue", "xun",
    "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo", "yong", "you", "yu", "yuan",
    "yue", "yun", "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng", "zha", "zhai",
    "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi", "zhong", "zhou", "zhu", "zhua",
    "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", "zi", "zong", "zou", "zu", "zuan", "zui",
    "zun", "zuo",
];

#[inline]
pub(crate) fn is_standard_syllable(s: &str) -> bool {
    STANDARD_SYLLABLES.binary_search(&s).is_ok()
}

/// Expands a candidate syllable string into valid standard Mandarin syllables under
/// the active `FuzzyFlags`, returning `(canonical_syllable, fuzzy_edits)` pairs
/// sorted by ascending `fuzzy_edits` (exact match with `0` edits always first).
pub(crate) fn expand_valid_syllables(raw: &str, fuzzy: FuzzyFlags) -> Vec<(String, u32)> {
    if fuzzy.is_empty() {
        return if is_standard_syllable(raw) {
            vec![(raw.to_string(), 0)]
        } else {
            Vec::new()
        };
    }

    let mut stage1: Vec<(String, u32)> = vec![(raw.to_string(), 0)];

    // Initial pairs (check 2-char zh/ch/sh before 1-char z/c/s).
    if fuzzy.contains(FuzzyFlags::Z_ZH) {
        if let Some(rest) = raw.strip_prefix("zh") {
            stage1.push((format!("z{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('z') {
            stage1.push((format!("zh{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::C_CH) {
        if let Some(rest) = raw.strip_prefix("ch") {
            stage1.push((format!("c{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('c') {
            stage1.push((format!("ch{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::S_SH) {
        if let Some(rest) = raw.strip_prefix("sh") {
            stage1.push((format!("s{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('s') {
            stage1.push((format!("sh{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::N_L) {
        if let Some(rest) = raw.strip_prefix('n') {
            stage1.push((format!("l{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('l') {
            stage1.push((format!("n{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::R_L) {
        if let Some(rest) = raw.strip_prefix('r') {
            stage1.push((format!("l{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('l') {
            stage1.push((format!("r{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::F_H) {
        if let Some(rest) = raw.strip_prefix('f') {
            stage1.push((format!("h{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('h') {
            stage1.push((format!("f{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::K_G) {
        if let Some(rest) = raw.strip_prefix('k') {
            stage1.push((format!("g{rest}"), 1));
        } else if let Some(rest) = raw.strip_prefix('g') {
            stage1.push((format!("k{rest}"), 1));
        }
    }

    // Final pairs (keep ian/iang and uan/uang strictly independent from plain an/ang).
    let mut valid: BTreeMap<String, u32> = BTreeMap::new();
    for (syl, edits) in stage1 {
        insert_if_standard(&mut valid, &syl, edits);

        if let Some(stem) = syl.strip_suffix("iang") {
            if fuzzy.contains(FuzzyFlags::IAN_IANG) {
                insert_if_standard(&mut valid, &format!("{stem}ian"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("ian") {
            if fuzzy.contains(FuzzyFlags::IAN_IANG) {
                insert_if_standard(&mut valid, &format!("{stem}iang"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("uang") {
            if fuzzy.contains(FuzzyFlags::UAN_UANG) {
                insert_if_standard(&mut valid, &format!("{stem}uan"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("uan") {
            if fuzzy.contains(FuzzyFlags::UAN_UANG) {
                insert_if_standard(&mut valid, &format!("{stem}uang"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("ang") {
            if fuzzy.contains(FuzzyFlags::AN_ANG) {
                insert_if_standard(&mut valid, &format!("{stem}an"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("an") {
            if fuzzy.contains(FuzzyFlags::AN_ANG) {
                insert_if_standard(&mut valid, &format!("{stem}ang"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("eng") {
            if fuzzy.contains(FuzzyFlags::EN_ENG) {
                insert_if_standard(&mut valid, &format!("{stem}en"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("en") {
            if fuzzy.contains(FuzzyFlags::EN_ENG) {
                insert_if_standard(&mut valid, &format!("{stem}eng"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("ing") {
            if fuzzy.contains(FuzzyFlags::IN_ING) {
                insert_if_standard(&mut valid, &format!("{stem}in"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("in") {
            if fuzzy.contains(FuzzyFlags::IN_ING) {
                insert_if_standard(&mut valid, &format!("{stem}ing"), edits + 1);
            }
        }
    }

    let mut out: Vec<(String, u32)> = valid.into_iter().collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn insert_if_standard(map: &mut BTreeMap<String, u32>, candidate: &str, edits: u32) {
    if !is_standard_syllable(candidate) {
        return;
    }
    match map.get_mut(candidate) {
        Some(existing) if *existing <= edits => {}
        Some(existing) => *existing = edits,
        None => {
            map.insert(candidate.to_string(), edits);
        }
    }
}

/// Directed edge in the syllable lattice covering `start..end` of a normalized input string.
#[derive(Debug, Clone)]
pub(crate) struct LatticeEdge {
    pub end: usize,
    pub variants: Vec<(String, u32)>,
}

/// Syllable lattice built over a normalized ASCII Pinyin string (respecting `'` boundaries).
#[derive(Debug)]
pub(crate) struct SyllableLattice {
    pub len: usize,
    pub edges_from: Vec<Vec<LatticeEdge>>,
    pub segmented_preedit: String,
}

impl SyllableLattice {
    /// Builds the syllable lattice over `normalized` (already lowercased `[a-z']` with
    /// collapsed `''`). Apostrophe `'` acts as a forced syllable boundary.
    pub(crate) fn build(normalized: &str, fuzzy: FuzzyFlags) -> Self {
        let len = normalized.len();
        let bytes = normalized.as_bytes();
        let mut edges_from: Vec<Vec<LatticeEdge>> = vec![Vec::new(); len + 1];

        for start in 0..len {
            if bytes[start] == b'\'' {
                continue;
            }
            let max_end = (start + MAX_SYLLABLE_LEN).min(len);
            for end in (start + 1)..=max_end {
                if bytes[end - 1] == b'\'' {
                    break;
                }
                let slice = &normalized[start..end];
                let variants = expand_valid_syllables(slice, fuzzy);
                if !variants.is_empty() {
                    // Advance past a single trailing apostrophe if present so consecutive chunks link seamlessly.
                    let next_pos = if end < len && bytes[end] == b'\'' {
                        end + 1
                    } else {
                        end
                    };
                    edges_from[start].push(LatticeEdge {
                        end: next_pos,
                        variants,
                    });
                }
            }
        }

        let segmented_preedit = compute_segmented_preedit(normalized, &edges_from);

        Self {
            len,
            edges_from,
            segmented_preedit,
        }
    }

    /// Returns the starting byte position of the first non-apostrophe character.
    pub(crate) fn start_pos(normalized: &str) -> usize {
        normalized.bytes().take_while(|&b| b == b'\'').count()
    }
}

/// Produces a clean, deterministic apostrophe-segmented pre-edit string (e.g., `"zhong'guo"`).
fn compute_segmented_preedit(normalized: &str, edges_from: &[Vec<LatticeEdge>]) -> String {
    let bytes = normalized.as_bytes();
    let len = normalized.len();
    let mut parts: Vec<&str> = Vec::new();
    let mut pos = 0;

    while pos < len {
        if bytes[pos] == b'\'' {
            pos += 1;
            continue;
        }
        // Prefer the longest valid syllable edge (with preference for exact match) from `pos`.
        if let Some(best) = edges_from[pos].iter().max_by_key(|edge| {
            let raw_end = if edge.end > pos && bytes[edge.end - 1] == b'\'' {
                edge.end - 1
            } else {
                edge.end
            };
            let has_exact = u8::from(edge.variants.iter().any(|(_, edits)| *edits == 0));
            (raw_end - pos, has_exact)
        }) {
            let raw_end = if best.end > pos && bytes[best.end - 1] == b'\'' {
                best.end - 1
            } else {
                best.end
            };
            parts.push(&normalized[pos..raw_end]);
            pos = best.end;
        } else {
            // Unmatched single char (e.g., jianpin initial or partial prefix): advance 1 byte.
            parts.push(&normalized[pos..pos + 1]);
            pos += 1;
        }
    }

    parts.join("'")
}

/// Expands a jianpin shorthand string (e.g., `"zg"` or `"lj"`) using enabled initial-letter
/// fuzzy pairs (`N_L`, `R_L`, `F_H`, `K_G`). (`Z_ZH`, `C_CH`, `S_SH` share the same initial byte.)
pub(crate) fn expand_jianpin_fuzzy(jianpin: &str, fuzzy: FuzzyFlags) -> Vec<(String, u32)> {
    const MAX_JIANPIN_VARIANTS: usize = 32;
    let initial_fuzzy = fuzzy & (FuzzyFlags::N_L | FuzzyFlags::R_L | FuzzyFlags::F_H | FuzzyFlags::K_G);
    if initial_fuzzy.is_empty() {
        return vec![(jianpin.to_string(), 0)];
    }

    let mut current: Vec<(String, u32)> = vec![(String::new(), 0)];
    for b in jianpin.bytes() {
        let mut choices: Vec<(u8, u32)> = vec![(b, 0)];
        if initial_fuzzy.contains(FuzzyFlags::N_L) {
            if b == b'n' {
                choices.push((b'l', 1));
            } else if b == b'l' {
                choices.push((b'n', 1));
            }
        }
        if initial_fuzzy.contains(FuzzyFlags::R_L) {
            if b == b'r' {
                choices.push((b'l', 1));
            } else if b == b'l' {
                choices.push((b'r', 1));
            }
        }
        if initial_fuzzy.contains(FuzzyFlags::F_H) {
            if b == b'f' {
                choices.push((b'h', 1));
            } else if b == b'h' {
                choices.push((b'f', 1));
            }
        }
        if initial_fuzzy.contains(FuzzyFlags::K_G) {
            if b == b'k' {
                choices.push((b'g', 1));
            } else if b == b'g' {
                choices.push((b'k', 1));
            }
        }

        let mut next: BTreeMap<String, u32> = BTreeMap::new();
        for (prefix, base_edits) in &current {
            for &(ch, e) in &choices {
                let mut s = prefix.clone();
                s.push(ch as char);
                let total = base_edits.saturating_add(e);
                match next.get_mut(&s) {
                    Some(existing) if *existing <= total => {}
                    Some(existing) => *existing = total,
                    None => {
                        next.insert(s, total);
                    }
                }
            }
        }
        let mut ranked: Vec<(String, u32)> = next.into_iter().collect();
        ranked.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_JIANPIN_VARIANTS);
        current = ranked;
    }

    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_syllable_table_is_sorted_and_unique() {
        for pair in STANDARD_SYLLABLES.windows(2) {
            assert!(
                pair[0] < pair[1],
                "STANDARD_SYLLABLES out of order: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(is_standard_syllable("zhong"));
        assert!(is_standard_syllable("guo"));
        assert!(!is_standard_syllable("len"));
        assert!(!is_standard_syllable("qqq"));
    }

    #[test]
    fn r_l_fuzzy_recognizes_len_as_ren() {
        assert!(expand_valid_syllables("len", FuzzyFlags::empty()).is_empty());
        let exp = expand_valid_syllables("len", FuzzyFlags::R_L);
        assert_eq!(exp, vec![("ren".to_string(), 1)]);
    }

    #[test]
    fn final_fuzzy_flags_are_independent() {
        // xian ends with ian -> IAN_IANG expands to xiang, AN_ANG does NOT.
        assert_eq!(
            expand_valid_syllables("xian", FuzzyFlags::AN_ANG),
            vec![("xian".to_string(), 0)]
        );
        assert_eq!(
            expand_valid_syllables("xian", FuzzyFlags::IAN_IANG),
            vec![("xian".to_string(), 0), ("xiang".to_string(), 1)]
        );
        // guan ends with uan -> UAN_UANG expands to guang, AN_ANG does NOT.
        assert_eq!(
            expand_valid_syllables("guan", FuzzyFlags::AN_ANG),
            vec![("guan".to_string(), 0)]
        );
        assert_eq!(
            expand_valid_syllables("guan", FuzzyFlags::UAN_UANG),
            vec![("guan".to_string(), 0), ("guang".to_string(), 1)]
        );
        // fan ends with plain an -> AN_ANG expands to fang.
        assert_eq!(
            expand_valid_syllables("fan", FuzzyFlags::AN_ANG),
            vec![("fan".to_string(), 0), ("fang".to_string(), 1)]
        );
    }
}
