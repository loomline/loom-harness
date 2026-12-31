//! 4-tier progressive width degradation for the single-row footer.
//!
//! Priority order (highest to lowest):
//! `Critical > High > Normal > Low`.
//! When the full set of segments does not fit within the terminal width,
//! lowest-priority tiers are dropped wholesale before falling back to
//! truncation.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::theme::Theme;

use super::format::spans_width;

/// Degradation priority tier for a footer segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FooterTier {
    /// Must stay visible whenever possible (alerts, approvals, select hint).
    Critical = 0,
    /// Core working context (diagnostics, ctx%, descriptors/model, Vim mode).
    High = 1,
    /// Secondary live metrics (cache%, tok/s, idle background work, ext states).
    Normal = 2,
    /// Ambient labels (brand, session id, scroll percentage).
    Low = 3,
}

/// One prioritized footer segment belonging to the left or right group.
#[derive(Debug, Clone)]
pub(crate) struct FooterSegment {
    pub(crate) tier: FooterTier,
    pub(crate) spans: Vec<Span<'static>>,
}

impl FooterSegment {
    pub(crate) fn text(tier: FooterTier, text: impl Into<String>, style: Style) -> Self {
        Self {
            tier,
            spans: vec![Span::styled(text.into(), style)],
        }
    }

    pub(crate) fn spans(tier: FooterTier, spans: Vec<Span<'static>>) -> Self {
        Self { tier, spans }
    }
}

fn join_selected(segments: &[FooterSegment], keep: &[bool], theme: &Theme) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (seg, &kept) in segments.iter().zip(keep.iter()) {
        if !kept || seg.spans.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(Span::styled(" · ", theme.footer));
        }
        out.extend(seg.spans.iter().cloned());
    }
    out
}

fn fits_width(l: &[Span<'static>], r: &[Span<'static>], width: usize) -> bool {
    if l.is_empty() && r.is_empty() {
        return true;
    }
    let min_gap = usize::from(!l.is_empty() && !r.is_empty());
    spans_width(l) + spans_width(r) + min_gap <= width
}

/// Compose left and right prioritized segments into one row of `width` cells.
///
/// Sheds segments one at a time (`Low`, then `Normal`, then `High`; left before
/// right within a tier), recomputing fit after each drop so a single bloated
/// segment never cascades into evicting unrelated segments on the other side.
/// If only `Critical` segments remain and still overflow, truncates the left
/// side first via [`super::footer::compose_footer`].
pub(crate) fn compose_prioritized_footer(
    left: &[FooterSegment],
    right: &[FooterSegment],
    width: usize,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let mut left_keep = vec![true; left.len()];
    let mut right_keep = vec![true; right.len()];
    let compose = |lk: &[bool], rk: &[bool]| {
        super::footer::compose_footer(
            join_selected(left, lk, theme),
            join_selected(right, rk, theme),
            width,
        )
    };
    if left.iter().all(|s| s.spans.is_empty()) && right.iter().all(|s| s.spans.is_empty()) {
        return Vec::new();
    }

    let l = join_selected(left, &left_keep, theme);
    let r = join_selected(right, &right_keep, theme);
    if fits_width(&l, &r, width) {
        return compose(&left_keep, &right_keep);
    }

    let non_empty_count = |lk: &[bool], rk: &[bool]| -> usize {
        left.iter()
            .zip(lk)
            .filter(|(seg, kept)| **kept && !seg.spans.is_empty())
            .count()
            + right
                .iter()
                .zip(rk)
                .filter(|(seg, kept)| **kept && !seg.spans.is_empty())
                .count()
    };

    for tier in [FooterTier::Low, FooterTier::Normal, FooterTier::High] {
        for is_left in [true, false] {
            let mut candidates: Vec<usize> = if is_left {
                left.iter()
                    .enumerate()
                    .filter(|(i, seg)| left_keep[*i] && seg.tier == tier)
                    .map(|(i, _)| i)
                    .collect()
            } else {
                right
                    .iter()
                    .enumerate()
                    .filter(|(i, seg)| right_keep[*i] && seg.tier == tier)
                    .map(|(i, _)| i)
                    .collect()
            };
            // Within the left group shed trailing lower-salience items (thinking,
            // permission) before leading identity items (model).
            if is_left {
                candidates.reverse();
            }
            for idx in candidates {
                if non_empty_count(&left_keep, &right_keep) <= 1 {
                    break;
                }
                if is_left {
                    left_keep[idx] = false;
                    let l = join_selected(left, &left_keep, theme);
                    let r = join_selected(right, &right_keep, theme);
                    if fits_width(&l, &r, width) {
                        return compose(&left_keep, &right_keep);
                    }
                } else {
                    right_keep[idx] = false;
                    let l = join_selected(left, &left_keep, theme);
                    let r = join_selected(right, &right_keep, theme);
                    if fits_width(&l, &r, width) {
                        return compose(&left_keep, &right_keep);
                    }
                    if tier == FooterTier::High {
                        // Never strip High right metrics (ctx) just to leave a
                        // Critical left overflow; left truncation handles that.
                        right_keep[idx] = true;
                    }
                }
            }
        }
    }
    compose(&left_keep, &right_keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(spans: &[Span<'static>]) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn degrades_low_then_normal_then_high_keeping_critical() {
        let theme = Theme::dark();
        let left = vec![
            FooterSegment::text(FooterTier::Low, "brand", theme.accent),
            FooterSegment::text(FooterTier::Critical, "ALERT", theme.error),
            FooterSegment::text(FooterTier::High, "model-x", theme.footer),
            FooterSegment::text(FooterTier::Normal, "ext: ok", theme.footer),
        ];
        let right = vec![
            FooterSegment::text(FooterTier::High, "ctx 50%", theme.footer),
            FooterSegment::text(FooterTier::Normal, "cache 80%", theme.footer),
            FooterSegment::text(FooterTier::Normal, "48 tok/s", theme.footer),
        ];

        let wide = text_of(&compose_prioritized_footer(&left, &right, 100, &theme));
        assert!(wide.contains("brand"));
        assert!(wide.contains("ext: ok"));
        assert!(wide.contains("48 tok/s"));
        assert!(wide.contains("ALERT"));

        // Drops Low ("brand") first.
        let medium = text_of(&compose_prioritized_footer(&left, &right, 60, &theme));
        assert!(!medium.contains("brand"), "{medium:?}");
        assert!(medium.contains("ext: ok"), "{medium:?}");
        assert!(medium.contains("48 tok/s"), "{medium:?}");

        // Drops Normal ("ext: ok", "cache 80%", "48 tok/s") next.
        let tight = text_of(&compose_prioritized_footer(&left, &right, 30, &theme));
        assert!(!tight.contains("ext: ok"), "{tight:?}");
        assert!(!tight.contains("48 tok/s"), "{tight:?}");
        assert!(tight.contains("model-x"), "{tight:?}");
        assert!(tight.contains("ctx 50%"), "{tight:?}");
        assert!(tight.contains("ALERT"), "{tight:?}");

        // Drops High next, keeping Critical.
        let tiny = text_of(&compose_prioritized_footer(&left, &right, 10, &theme));
        assert!(tiny.contains("ALERT"), "{tiny:?}");
        assert!(!tiny.contains("model-x"), "{tiny:?}");
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    fn spans_text(spans: &[Span<'static>]) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn long_left_alert_does_not_evict_right_context_segment() {
        let theme = Theme::dark();
        let left = vec![
            FooterSegment::text(
                FooterTier::Critical,
                "model error: upstream provider timed out while generating a response and retry budget exhausted",
                theme.error,
            ),
            FooterSegment::text(FooterTier::High, "model-x", theme.footer),
        ];
        let right = vec![FooterSegment::text(
            FooterTier::High,
            "ctx 42%",
            theme.footer,
        )];
        let text = spans_text(&compose_prioritized_footer(&left, &right, 80, &theme));
        assert!(text.contains("ctx 42%"), "{text}");
        assert!(spans_width_str(&text) <= 80, "{text}");
    }

    #[test]
    fn dropping_left_normal_segment_preserves_right_normal_cache() {
        let theme = Theme::dark();
        let left = vec![
            FooterSegment::text(FooterTier::High, "model-x", theme.footer),
            FooterSegment::text(FooterTier::Normal, "verbose-extension-status", theme.footer),
        ];
        let right = vec![
            FooterSegment::text(FooterTier::High, "ctx 40%", theme.footer),
            FooterSegment::text(FooterTier::Normal, "cache 88.0%", theme.footer),
        ];
        let text = spans_text(&compose_prioritized_footer(&left, &right, 44, &theme));
        assert!(text.contains("cache 88.0%"), "{text}");
        assert!(text.contains("ctx 40%"), "{text}");
        assert!(!text.contains("verbose-extension-status"), "{text}");
    }

    fn spans_width_str(text: &str) -> usize {
        crate::width::display_width(text)
    }
}
