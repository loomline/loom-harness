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

/// Flatten segments whose tier is `<= max_tier`, inserting ` · ` separators.
fn join_segments(
    segments: &[FooterSegment],
    max_tier: FooterTier,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for seg in segments {
        if seg.tier > max_tier || seg.spans.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(Span::styled(" · ", theme.footer));
        }
        out.extend(seg.spans.iter().cloned());
    }
    out
}

/// Compose left and right prioritized segments into one row of `width` cells.
///
/// Tries keeping all tiers (`Low`), then progressively drops `Low`, `Normal`,
/// and `High` until both sides fit with at least one space between them. If
/// even `Critical` alone exceeds `width`, falls back to truncation.
pub(crate) fn compose_prioritized_footer(
    left: &[FooterSegment],
    right: &[FooterSegment],
    width: usize,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    const TIERS: [FooterTier; 4] = [
        FooterTier::Low,
        FooterTier::Normal,
        FooterTier::High,
        FooterTier::Critical,
    ];
    for max_tier in TIERS {
        let l = join_segments(left, max_tier, theme);
        let r = join_segments(right, max_tier, theme);
        if l.is_empty() && r.is_empty() {
            continue;
        }
        let lw = spans_width(&l);
        let rw = spans_width(&r);
        let min_gap = usize::from(!l.is_empty() && !r.is_empty());
        if lw + rw + min_gap <= width {
            return super::footer::compose_footer(l, r, width);
        }
    }
    // Even Critical exceeded width, or Critical/High are empty while Normal/Low
    // overflowed. Truncate the highest non-empty tier present instead of
    // rendering a blank footer.
    for max_tier in [
        FooterTier::Critical,
        FooterTier::High,
        FooterTier::Normal,
        FooterTier::Low,
    ] {
        let l = join_segments(left, max_tier, theme);
        let r = join_segments(right, max_tier, theme);
        if !l.is_empty() || !r.is_empty() {
            return super::footer::compose_footer(l, r, width);
        }
    }
    Vec::new()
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
