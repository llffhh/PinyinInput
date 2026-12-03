//! Bounded symmetric fuzzy-Pinyin syllable expansion for `UserLexiconStore::lookup_prefix`.

use std::collections::BTreeMap;

use pinyin_protocol::FuzzyFlags;

const MAX_EXPANDED_PREFIXES: usize = 64;

/// Expands a normalized space-separated pinyin prefix into fuzzy variants,
/// ordered by ascending `fuzzy_edits` (exact match first).
pub(crate) fn expand_prefix_fuzzy(normalized: &str, fuzzy: FuzzyFlags) -> Vec<(String, u32)> {
    if fuzzy.is_empty() {
        return vec![(normalized.to_string(), 0)];
    }

    let tokens: Vec<&str> = normalized.split(' ').collect();
    let mut current: Vec<(String, u32)> = vec![(String::new(), 0)];

    for (idx, token) in tokens.iter().enumerate() {
        let variants = expand_syllable_token(token, fuzzy);
        let mut next: BTreeMap<String, u32> = BTreeMap::new();

        for (prefix, base_edits) in &current {
            for (var, var_edits) in &variants {
                let mut combined = String::with_capacity(prefix.len() + var.len() + 1);
                if idx > 0 {
                    combined.push_str(prefix);
                    combined.push(' ');
                }
                combined.push_str(var);
                let total_edits = base_edits.saturating_add(*var_edits);
                match next.get_mut(&combined) {
                    Some(existing) if *existing <= total_edits => {}
                    Some(existing) => *existing = total_edits,
                    None => {
                        next.insert(combined, total_edits);
                    }
                }
            }
        }

        let mut ranked: Vec<(String, u32)> = next.into_iter().collect();
        ranked.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_EXPANDED_PREFIXES);
        current = ranked;
    }

    current
}

fn expand_syllable_token(token: &str, fuzzy: FuzzyFlags) -> Vec<(String, u32)> {
    let mut stage1: Vec<(String, u32)> = vec![(token.to_string(), 0)];

    // Initial pairs (check 2-char zh/ch/sh before 1-char z/c/s).
    if fuzzy.contains(FuzzyFlags::Z_ZH) {
        if let Some(rest) = token.strip_prefix("zh") {
            stage1.push((format!("z{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('z') {
            stage1.push((format!("zh{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::C_CH) {
        if let Some(rest) = token.strip_prefix("ch") {
            stage1.push((format!("c{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('c') {
            stage1.push((format!("ch{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::S_SH) {
        if let Some(rest) = token.strip_prefix("sh") {
            stage1.push((format!("s{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('s') {
            stage1.push((format!("sh{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::N_L) {
        if let Some(rest) = token.strip_prefix('n') {
            stage1.push((format!("l{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('l') {
            stage1.push((format!("n{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::R_L) {
        if let Some(rest) = token.strip_prefix('r') {
            stage1.push((format!("l{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('l') {
            stage1.push((format!("r{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::F_H) {
        if let Some(rest) = token.strip_prefix('f') {
            stage1.push((format!("h{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('h') {
            stage1.push((format!("f{rest}"), 1));
        }
    }
    if fuzzy.contains(FuzzyFlags::K_G) {
        if let Some(rest) = token.strip_prefix('k') {
            stage1.push((format!("g{rest}"), 1));
        } else if let Some(rest) = token.strip_prefix('g') {
            stage1.push((format!("k{rest}"), 1));
        }
    }

    // Final pairs (longer ian/iang and uan/uang kept independent of plain an/ang).
    let mut results: BTreeMap<String, u32> = BTreeMap::new();
    for (syl, edits) in stage1 {
        insert_min(&mut results, syl.clone(), edits);

        if let Some(stem) = syl.strip_suffix("iang") {
            if fuzzy.contains(FuzzyFlags::IAN_IANG) {
                insert_min(&mut results, format!("{stem}ian"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("ian") {
            if fuzzy.contains(FuzzyFlags::IAN_IANG) {
                insert_min(&mut results, format!("{stem}iang"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("uang") {
            if fuzzy.contains(FuzzyFlags::UAN_UANG) {
                insert_min(&mut results, format!("{stem}uan"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("uan") {
            if fuzzy.contains(FuzzyFlags::UAN_UANG) {
                insert_min(&mut results, format!("{stem}uang"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("ang") {
            if fuzzy.contains(FuzzyFlags::AN_ANG) {
                insert_min(&mut results, format!("{stem}an"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("an") {
            if fuzzy.contains(FuzzyFlags::AN_ANG) {
                insert_min(&mut results, format!("{stem}ang"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("eng") {
            if fuzzy.contains(FuzzyFlags::EN_ENG) {
                insert_min(&mut results, format!("{stem}en"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("en") {
            if fuzzy.contains(FuzzyFlags::EN_ENG) {
                insert_min(&mut results, format!("{stem}eng"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("ing") {
            if fuzzy.contains(FuzzyFlags::IN_ING) {
                insert_min(&mut results, format!("{stem}in"), edits + 1);
            }
        } else if let Some(stem) = syl.strip_suffix("in") {
            if fuzzy.contains(FuzzyFlags::IN_ING) {
                insert_min(&mut results, format!("{stem}ing"), edits + 1);
            }
        }
    }

    let mut out: Vec<(String, u32)> = results.into_iter().collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn insert_min(map: &mut BTreeMap<String, u32>, key: String, edits: u32) {
    match map.get_mut(&key) {
        Some(existing) if *existing <= edits => {}
        Some(existing) => *existing = edits,
        None => {
            map.insert(key, edits);
        }
    }
}
