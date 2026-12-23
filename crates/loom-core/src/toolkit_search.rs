use std::collections::{BTreeSet, HashMap, HashSet};

use crate::loadout::ToolDescriptor;
use crate::tool::ToolExposure;
use crate::toolkit::ToolGroup;

pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;
pub const MAX_TOOL_SEARCH_LIMIT: usize = 32;

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

const NAME_WEIGHT: f64 = 3.0;
const GROUP_NS_WEIGHT: f64 = 2.5;
const DESC_WEIGHT: f64 = 1.0;

const EXACT_TOOL_BONUS: f64 = 10.0;
const EXACT_GROUP_OR_NS_BONUS: f64 = 6.0;
const PREFIX_TOOL_BONUS: f64 = 3.0;
const PREFIX_GROUP_OR_NS_BONUS: f64 = 2.0;

pub(crate) struct RankedSearchResult {
    pub(crate) matched_tools: Vec<String>,
    pub(crate) matched_groups: Vec<String>,
    pub(crate) matched_namespaces: Vec<String>,
    pub(crate) total_matches: usize,
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{309F}' // Hiragana
            | '\u{30A0}'..='\u{30FF}' // Katakana
            | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
            | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
            | '\u{AC00}'..='\u{D7AF}' // Hangul Syllables
            | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
    )
}

fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }
    for &ch in run.iter() {
        let mut buf = String::with_capacity(ch.len_utf8());
        buf.push(ch);
        out.push(buf);
    }
    for pair in run.windows(2) {
        let mut buf = String::with_capacity(pair[0].len_utf8() + pair[1].len_utf8());
        buf.push(pair[0]);
        buf.push(pair[1]);
        out.push(buf);
    }
    run.clear();
}

fn flush_word(word: &mut String, out: &mut Vec<String>) {
    if !word.is_empty() {
        out.push(std::mem::take(word));
    }
}

/// Tokenize identifiers and natural-language queries for tool search.
///
/// Splits on non-alphanumeric separators (`_`, `-`, `.`, `:`, `/`, whitespace)
/// and camelCase / PascalCase / acronym boundaries, lowercases tokens, and
/// emits unigrams plus adjacent bigrams for contiguous CJK character runs.
pub fn tokenize_search_terms(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut cjk_run = Vec::new();

    for (i, &ch) in chars.iter().enumerate() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut out);
            cjk_run.push(ch);
            continue;
        }
        flush_cjk(&mut cjk_run, &mut out);

        if !ch.is_alphanumeric() {
            flush_word(&mut word, &mut out);
            continue;
        }

        if !word.is_empty() {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            // Split camelCase (`createPull` -> `create`, `pull`) and acronym
            // transitions (`HTTPResponse` -> `http`, `response`).
            let lower_to_upper = prev.is_lowercase() && ch.is_uppercase();
            let acronym_end =
                prev.is_uppercase() && ch.is_uppercase() && next.is_some_and(char::is_lowercase);
            let alpha_digit_boundary = (prev.is_alphabetic() && ch.is_ascii_digit())
                || (prev.is_ascii_digit() && ch.is_alphabetic());
            if lower_to_upper || acronym_end || alpha_digit_boundary {
                flush_word(&mut word, &mut out);
            }
        }

        for lower in ch.to_lowercase() {
            word.push(lower);
        }
    }

    flush_cjk(&mut cjk_run, &mut out);
    flush_word(&mut word, &mut out);
    out
}

fn add_weighted_tokens(tf: &mut HashMap<String, f64>, text: &str, weight: f64) {
    for token in tokenize_search_terms(text) {
        *tf.entry(token).or_insert(0.0) += weight;
    }
}

struct SearchDoc<'a> {
    descriptor: &'a ToolDescriptor,
    groups: Vec<&'a ToolGroup>,
    tf: HashMap<String, f64>,
    len: f64,
}

pub(crate) fn rank_tools(
    descriptors: &[ToolDescriptor],
    groups: &[ToolGroup],
    query: &str,
    limit: usize,
) -> RankedSearchResult {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return RankedSearchResult {
            matched_tools: Vec::new(),
            matched_groups: Vec::new(),
            matched_namespaces: Vec::new(),
            total_matches: 0,
        };
    }
    let limit = limit.clamp(1, MAX_TOOL_SEARCH_LIMIT);

    let mut groups_by_tool: HashMap<&str, Vec<&ToolGroup>> = HashMap::new();
    for group in groups {
        for tool_name in &group.tools {
            groups_by_tool
                .entry(tool_name.as_str())
                .or_default()
                .push(group);
        }
    }

    let mut docs: Vec<SearchDoc<'_>> = Vec::new();
    for descriptor in descriptors {
        if descriptor.exposure == ToolExposure::Hidden {
            continue;
        }
        let tool_groups = groups_by_tool
            .get(descriptor.name.as_str())
            .cloned()
            .unwrap_or_default();
        if tool_groups.is_empty() && descriptor.exposure != ToolExposure::Deferred {
            continue;
        }

        let mut tf = HashMap::new();
        add_weighted_tokens(&mut tf, &descriptor.name, NAME_WEIGHT);
        add_weighted_tokens(&mut tf, &descriptor.description, DESC_WEIGHT);
        if let Some(namespace) = descriptor.namespace.as_deref() {
            add_weighted_tokens(&mut tf, namespace, GROUP_NS_WEIGHT);
        }
        for group in &tool_groups {
            add_weighted_tokens(&mut tf, &group.name, GROUP_NS_WEIGHT);
            add_weighted_tokens(&mut tf, &group.description, DESC_WEIGHT);
        }
        let len: f64 = tf.values().sum();
        docs.push(SearchDoc {
            descriptor,
            groups: tool_groups,
            tf,
            len,
        });
    }

    if docs.is_empty() {
        return RankedSearchResult {
            matched_tools: Vec::new(),
            matched_groups: Vec::new(),
            matched_namespaces: Vec::new(),
            total_matches: 0,
        };
    }

    let mut seen_query = HashSet::new();
    let query_tokens: Vec<String> = tokenize_search_terms(&needle)
        .into_iter()
        .filter(|token| seen_query.insert(token.clone()))
        .collect();

    let n = docs.len() as f64;
    let avgdl = (docs.iter().map(|doc| doc.len).sum::<f64>() / n).max(1.0);

    let mut df: HashMap<&str, f64> = HashMap::new();
    for token in &query_tokens {
        let count = docs
            .iter()
            .filter(|doc| doc.tf.contains_key(token.as_str()))
            .count();
        df.insert(token.as_str(), count as f64);
    }

    let mut scored: Vec<(&SearchDoc<'_>, f64)> = Vec::new();
    for doc in &docs {
        let mut score = 0.0;
        for token in &query_tokens {
            let Some(&tf) = doc.tf.get(token.as_str()) else {
                continue;
            };
            let doc_freq = df.get(token.as_str()).copied().unwrap_or(0.0);
            // Robertson-Sparck Jones IDF with +1 keeps terms strictly positive
            // in small catalogs where a term may appear in every document.
            let idf = ((n - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
            let norm = 1.0 - BM25_B + BM25_B * (doc.len / avgdl);
            score += idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm);
        }

        let name_lower = doc.descriptor.name.to_lowercase();
        if name_lower == needle {
            score += EXACT_TOOL_BONUS;
        } else if name_lower.starts_with(&needle) {
            score += PREFIX_TOOL_BONUS;
        }

        let exact_group = doc
            .groups
            .iter()
            .any(|group| group.name.to_lowercase() == needle);
        let exact_ns = doc
            .descriptor
            .namespace
            .as_deref()
            .is_some_and(|ns| ns.to_lowercase() == needle);
        if exact_group || exact_ns {
            score += EXACT_GROUP_OR_NS_BONUS;
        } else {
            let prefix_group = doc
                .groups
                .iter()
                .any(|group| group.name.to_lowercase().starts_with(&needle));
            let prefix_ns = doc
                .descriptor
                .namespace
                .as_deref()
                .is_some_and(|ns| ns.to_lowercase().starts_with(&needle));
            if prefix_group || prefix_ns {
                score += PREFIX_GROUP_OR_NS_BONUS;
            }
        }

        if score > 0.0 {
            scored.push((doc, score));
        }
    }

    scored.sort_by(|(doc_a, score_a), (doc_b, score_b)| {
        score_b
            .total_cmp(score_a)
            .then_with(|| doc_a.descriptor.name.cmp(&doc_b.descriptor.name))
    });

    let total_matches = scored.len();
    scored.truncate(limit);

    let matched_tools: Vec<String> = scored
        .iter()
        .map(|(doc, _)| doc.descriptor.name.clone())
        .collect();

    let mut represented_groups: HashSet<&str> = HashSet::new();
    let mut matched_namespaces_set: BTreeSet<String> = BTreeSet::new();
    for (doc, _) in &scored {
        for group in &doc.groups {
            represented_groups.insert(group.name.as_str());
        }
        if let Some(namespace) = &doc.descriptor.namespace {
            matched_namespaces_set.insert(namespace.clone());
        }
    }
    let matched_groups: Vec<String> = groups
        .iter()
        .filter(|group| represented_groups.contains(group.name.as_str()))
        .map(|group| group.name.clone())
        .collect();
    let matched_namespaces: Vec<String> = matched_namespaces_set.into_iter().collect();

    RankedSearchResult {
        matched_tools,
        matched_groups,
        matched_namespaces,
        total_matches,
    }
}
