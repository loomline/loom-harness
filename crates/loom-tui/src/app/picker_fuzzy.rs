//! Pure fuzzy matching and ranked filtering helpers for picker modals.

use loom_app_client::{ModelSummary, SessionListEntry};

const BONUS_START: i32 = 15;
const BONUS_WORD_BOUNDARY: i32 = 12;
const BONUS_CAMEL_CASE: i32 = 10;
const BONUS_CONSECUTIVE: i32 = 8;
const BONUS_EXACT_SUBSTRING: i32 = 20;
const PENALTY_GAP: i32 = 1;
const PENALTY_LEADING: i32 = 1;

fn is_separator(ch: char) -> bool {
    matches!(ch, '-' | '_' | '/' | '.' | ':' | ' ' | '\t')
}

fn token_score(
    haystack_chars: &[char],
    haystack_lower: &[char],
    token_lower: &[char],
) -> Option<i32> {
    if token_lower.is_empty() {
        return Some(0);
    }
    if token_lower.len() > haystack_lower.len() {
        return None;
    }

    // Fast greedy subsequence check paired with a boundary-aware best score
    // search using a small DP over (token_idx, haystack_idx) only when token
    // fits reasonably; fall back to greedy scan on very long haystacks.
    let n = haystack_lower.len();
    let m = token_lower.len();
    let mut score = 0i32;

    if n * m <= 4096 {
        let neg_inf = i32::MIN / 4;
        // For each position in haystack where token[i] matches, track best
        // score ending there.
        let mut prev_dp = vec![neg_inf; n];
        for (j, &hch) in haystack_lower.iter().enumerate() {
            if hch != token_lower[0] {
                continue;
            }
            let mut match_bonus = 0;
            if j == 0 {
                match_bonus += BONUS_START;
            } else {
                let prev_orig = haystack_chars[j - 1];
                let curr_orig = haystack_chars[j];
                if is_separator(prev_orig) {
                    match_bonus += BONUS_WORD_BOUNDARY;
                } else if prev_orig.is_lowercase() && curr_orig.is_uppercase() {
                    match_bonus += BONUS_CAMEL_CASE;
                }
                match_bonus -= (j.min(16) as i32) * PENALTY_LEADING;
            }
            prev_dp[j] = match_bonus;
        }
        if prev_dp.iter().all(|&s| s == neg_inf) {
            return None;
        }

        for &tch in &token_lower[1..] {
            let mut curr_dp = vec![neg_inf; n];
            let mut best_prior = neg_inf;
            let mut best_prior_idx = 0usize;
            let mut any_match = false;
            for j in 0..n {
                if j > 0 && prev_dp[j - 1] > neg_inf {
                    let gap_adjusted = prev_dp[j - 1];
                    if best_prior == neg_inf
                        || gap_adjusted
                            > best_prior - ((j - 1 - best_prior_idx) as i32) * PENALTY_GAP
                    {
                        best_prior = gap_adjusted;
                        best_prior_idx = j - 1;
                    }
                }
                if haystack_lower[j] != tch {
                    continue;
                }
                let mut boundary_bonus = 0;
                if j > 0 {
                    let prev_orig = haystack_chars[j - 1];
                    let curr_orig = haystack_chars[j];
                    if is_separator(prev_orig) {
                        boundary_bonus += BONUS_WORD_BOUNDARY;
                    } else if prev_orig.is_lowercase() && curr_orig.is_uppercase() {
                        boundary_bonus += BONUS_CAMEL_CASE;
                    }
                }
                let mut best_here = neg_inf;
                if j > 0 && prev_dp[j - 1] > neg_inf {
                    best_here = best_here.max(prev_dp[j - 1] + BONUS_CONSECUTIVE + boundary_bonus);
                }
                if best_prior > neg_inf {
                    let gap = j.saturating_sub(best_prior_idx + 1) as i32;
                    let candidate = best_prior - gap * PENALTY_GAP + boundary_bonus;
                    best_here = best_here.max(candidate);
                }
                if best_here > neg_inf {
                    curr_dp[j] = best_here;
                    any_match = true;
                }
            }
            if !any_match {
                return None;
            }
            prev_dp = curr_dp;
        }
        score = prev_dp.into_iter().max().unwrap_or(neg_inf);
        if score == neg_inf {
            return None;
        }
    } else {
        let mut ti = 0usize;
        let mut prev_match: Option<usize> = None;
        for (j, &hch) in haystack_lower.iter().enumerate() {
            if hch != token_lower[ti] {
                continue;
            }
            if j == 0 {
                score += BONUS_START;
            } else {
                let prev_orig = haystack_chars[j - 1];
                let curr_orig = haystack_chars[j];
                if is_separator(prev_orig) {
                    score += BONUS_WORD_BOUNDARY;
                } else if prev_orig.is_lowercase() && curr_orig.is_uppercase() {
                    score += BONUS_CAMEL_CASE;
                }
            }
            if let Some(prev) = prev_match {
                if j == prev + 1 {
                    score += BONUS_CONSECUTIVE;
                } else {
                    score -= ((j - prev - 1) as i32) * PENALTY_GAP;
                }
            } else {
                score -= (j.min(16) as i32) * PENALTY_LEADING;
            }
            prev_match = Some(j);
            ti += 1;
            if ti == m {
                break;
            }
        }
        if ti < m {
            return None;
        }
    }

    if haystack_lower
        .windows(m)
        .any(|window| window == token_lower)
    {
        score += BONUS_EXACT_SUBSTRING;
    }
    Some(score)
}

/// Scores how well `query` matches `haystack`.
///
/// Splits `query` on whitespace so every token must match (AND semantics),
/// rewarding start-of-string, word boundaries, camelCase transitions,
/// consecutive characters, and exact substrings. Empty queries return `Some(0)`.
pub(crate) fn fuzzy_score(haystack: &str, query: &str) -> Option<i32> {
    let tokens: Vec<Vec<char>> = query
        .split_whitespace()
        .map(|tok| tok.chars().flat_map(char::to_lowercase).collect())
        .filter(|tok: &Vec<char>| !tok.is_empty())
        .collect();
    if tokens.is_empty() {
        return Some(0);
    }
    let haystack_chars: Vec<char> = haystack.chars().collect();
    let haystack_lower: Vec<char> = haystack_chars
        .iter()
        .flat_map(|ch| ch.to_lowercase())
        .collect();
    // Keep character alignment simple when lowercasing expands a char (rare).
    let aligned_chars = if haystack_lower.len() == haystack_chars.len() {
        haystack_chars
    } else {
        haystack_lower.clone()
    };
    let mut total = 0i32;
    for token in &tokens {
        total += token_score(&aligned_chars, &haystack_lower, token)?;
    }
    Some(total)
}

fn ranked_filter<T: Clone>(
    items: &[T],
    query: &str,
    mut score_item: impl FnMut(&T, &str) -> Option<i32>,
) -> Vec<T> {
    if query.trim().is_empty() {
        return items.to_vec();
    }
    let mut scored: Vec<(i32, usize, T)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| score_item(item, query).map(|score| (score, idx, item.clone())))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

/// Fuzzy-filters and ranks models against `query` across id, provider, and api.
#[allow(dead_code)]
pub(crate) fn fuzzy_filter_models(models: &[ModelSummary], query: &str) -> Vec<ModelSummary> {
    ranked_filter(models, query, |model, q| {
        let mut combined = format!("{} {}", model.provider, model.id);
        if let Some(api) = &model.api {
            combined.push(' ');
            combined.push_str(api);
        }
        let slash = format!("{}/{}", model.provider, model.id);
        [
            model.id.as_str(),
            model.provider.as_str(),
            slash.as_str(),
            combined.as_str(),
        ]
        .into_iter()
        .filter_map(|field| fuzzy_score(field, q))
        .max()
    })
}

/// Fuzzy-filters and ranks sessions against `query` across name, id, preview,
/// model, and status.
#[allow(dead_code)]
pub(crate) fn fuzzy_filter_sessions(
    entries: &[SessionListEntry],
    query: &str,
) -> Vec<SessionListEntry> {
    ranked_filter(entries, query, |entry, q| {
        let mut combined = entry.session_id.clone();
        for part in [
            entry.name.as_deref(),
            entry.last_user_message.as_deref(),
            entry.model.as_deref(),
            entry.status.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            combined.push(' ');
            combined.push_str(part);
        }
        fuzzy_score(&combined, q)
    })
}

/// Fuzzy-filters and ranks thinking-level options against `query`.
#[allow(dead_code)]
pub(crate) fn fuzzy_filter_thinking(options: &[String], query: &str) -> Vec<String> {
    ranked_filter(options, query, |opt, q| fuzzy_score(opt, q))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, provider: &str) -> ModelSummary {
        ModelSummary {
            id: id.to_string(),
            provider: provider.to_string(),
            api: None,
            context_window: 100_000,
            max_output_tokens: 4096,
            capabilities: None,
            pricing: None,
            base_url_override: None,
            context_window_overridden: None,
        }
    }

    fn session(id: &str, name: Option<&str>, preview: Option<&str>) -> SessionListEntry {
        SessionListEntry {
            session_id: id.to_string(),
            name: name.map(str::to_string),
            leaf: None,
            entry_count: 1,
            message_count: 1,
            updated_at: Some(1),
            model: Some("claude-sonnet-4".to_string()),
            last_user_message: preview.map(str::to_string),
            status: Some("idle".to_string()),
            resumable: false,
            relationship: None,
            subsession: None,
        }
    }

    #[test]
    fn fuzzy_score_empty_and_non_match() {
        assert_eq!(fuzzy_score("anything", ""), Some(0));
        assert_eq!(fuzzy_score("anything", "   "), Some(0));
        assert_eq!(fuzzy_score("claude-sonnet", "zzz"), None);
        assert_eq!(fuzzy_score("ab", "abc"), None);
    }

    #[test]
    fn fuzzy_score_supports_multi_token_queries() {
        assert!(fuzzy_score("anthropic claude-sonnet-4", "anth son4").is_some());
        assert!(fuzzy_score("anthropic claude-sonnet-4", "anth gpt").is_none());
    }

    #[test]
    fn fuzzy_score_prefers_word_boundaries_and_camel_case() {
        let boundary = fuzzy_score("claude-sonnet-4", "cs4").unwrap();
        let scattered = fuzzy_score("xcyzsa4", "cs4").unwrap();
        assert!(
            boundary > scattered,
            "expected boundary score ({boundary}) > scattered ({scattered})"
        );

        let camel = fuzzy_score("myAwesomeModel", "mAM").unwrap();
        let flat = fuzzy_score("myawesomemodel", "mAM").unwrap();
        assert!(
            camel > flat,
            "expected camelCase score ({camel}) > flat ({flat})"
        );
    }

    #[test]
    fn fuzzy_filter_models_ranks_and_supports_provider_tokens() {
        let models = vec![
            model("gpt-4o-mini", "openai"),
            model("claude-sonnet-4", "anthropic"),
            model("claude-opus-4", "anthropic"),
        ];
        assert_eq!(fuzzy_filter_models(&models, "").len(), 3);
        let hits = fuzzy_filter_models(&models, "anth son");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "claude-sonnet-4");

        let exact = fuzzy_filter_models(&models, "claude");
        assert_eq!(exact.len(), 2);
    }

    #[test]
    fn fuzzy_filter_sessions_and_thinking() {
        let sessions = vec![
            session("s-1", Some("Bug triage"), Some("fix auth timeout")),
            session("s-2", Some("Release notes"), Some("summarize PRs")),
        ];
        let hits = fuzzy_filter_sessions(&sessions, "triage auth");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "s-1");

        let levels = vec![
            "off".to_string(),
            "minimal".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
            "xhigh".to_string(),
        ];
        let matched = fuzzy_filter_thinking(&levels, "xh");
        assert_eq!(matched, vec!["xhigh".to_string()]);
        assert_eq!(fuzzy_filter_thinking(&levels, "").len(), 6);
    }
}
