//! Side-table OSC 8 hyperlink layer.
//!
//! Keeping hyperlink metadata in a side table leaves `ratatui::Buffer` cells as
//! pure visible text (zero escape sequences inside cell contents), so layout,
//! width accounting, wrapping, and differential cell comparison stay exact.

use std::io;
use std::process::{Command, Stdio};

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

use super::inline::write_sgr_style;
use super::output::is_bidi_control;
use crate::width::display_width;

/// Maximum accepted length of a hyperlink URL in bytes.
pub const MAX_HYPERLINK_URL_BYTES: usize = 8192;

/// A single hyperlink spanning half-open columns `[start_col, end_col)` on `row`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperlinkSpan {
    /// Zero-based buffer row index.
    pub row: u16,
    /// Inclusive zero-based start column.
    pub start_col: u16,
    /// Exclusive zero-based end column.
    pub end_col: u16,
    /// Validated destination URL.
    pub url: String,
}

/// Side-table overlay of clickable OSC 8 hyperlink spans for a rendered frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HyperlinkOverlay {
    spans: Vec<HyperlinkSpan>,
}

impl HyperlinkOverlay {
    /// Create an empty hyperlink overlay.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a hyperlink span after validating its URL and column range.
    ///
    /// Invalid URLs and empty ranges (`start_col >= end_col`) are ignored and
    /// return `false`.
    pub fn push(&mut self, span: HyperlinkSpan) -> bool {
        if span.start_col >= span.end_col {
            return false;
        }
        let Some(url) = sanitize_hyperlink_url(&span.url) else {
            return false;
        };
        self.spans.push(HyperlinkSpan {
            row: span.row,
            start_col: span.start_col,
            end_col: span.end_col,
            url,
        });
        true
    }

    /// Remove all recorded hyperlink spans.
    pub fn clear(&mut self) {
        self.spans.clear();
    }

    /// Whether the overlay contains no spans.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Borrow all recorded hyperlink spans.
    pub fn spans(&self) -> &[HyperlinkSpan] {
        &self.spans
    }

    /// Return the topmost hyperlink URL covering cell `(col, row)`, if any.
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&str> {
        self.spans
            .iter()
            .rev()
            .find(|span| span.row == row && col >= span.start_col && col < span.end_col)
            .map(|span| span.url.as_str())
    }

    fn row_has_spans(&self, row: u16) -> bool {
        self.spans.iter().any(|span| span.row == row)
    }
}

fn strip_scheme_ascii<'a>(url: &'a str, scheme: &str) -> Option<&'a str> {
    let prefix = url.get(..scheme.len())?;
    prefix
        .eq_ignore_ascii_case(scheme)
        .then(|| &url[scheme.len()..])
}

/// Validate and normalize an external hyperlink URL for OSC 8 emission.
///
/// Only `http://`, `https://`, and local `file://` URLs (empty or `localhost`
/// authority with a non-root path) are accepted. Control characters (C0, DEL,
/// C1), bidi controls, whitespace, ASCII quotes (`"`, `'`, `` ` ``), and URLs
/// longer than [`MAX_HYPERLINK_URL_BYTES`] are rejected across the entire URL.
pub fn sanitize_hyperlink_url(url: &str) -> Option<String> {
    if url.is_empty() || url.len() > MAX_HYPERLINK_URL_BYTES {
        return None;
    }
    if url.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '"' | '\'' | '`')
            || is_bidi_control(ch)
    }) {
        return None;
    }
    if let Some(rest) =
        strip_scheme_ascii(url, "http://").or_else(|| strip_scheme_ascii(url, "https://"))
    {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() {
            return None;
        }
        return Some(url.to_string());
    }
    if let Some(rest) = strip_scheme_ascii(url, "file://") {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let path = &rest[authority_end..];
        let local_authority = authority.is_empty() || authority.eq_ignore_ascii_case("localhost");
        if !local_authority || !path.starts_with('/') || path.len() <= 1 {
            return None;
        }
        return Some(url.to_string());
    }
    None
}

/// Validate a URL for launching via the operating system's default handler.
///
/// Strictly permits only `http://` and `https://` URLs that pass
/// [`sanitize_hyperlink_url`]; all `file://` URLs are rejected so clicking an
/// untrusted link can never execute local files or initiate SMB/UNC auth.
pub fn sanitize_external_launch_url(url: &str) -> Option<String> {
    let safe_url = sanitize_hyperlink_url(url)?;
    let is_http = strip_scheme_ascii(&safe_url, "http://").is_some()
        || strip_scheme_ascii(&safe_url, "https://").is_some();
    is_http.then_some(safe_url)
}

/// Emit a single buffer row into `out`, coalescing adjacent cells that share
/// the same hyperlink URL into one OSC 8 sequence.
///
/// SGR styles are re-emitted cleanly on hyperlink transitions and both OSC 8
/// and SGR are closed at row end so links and styles never bleed across rows.
pub fn emit_hyperlink_row_overlay(
    out: &mut Vec<u8>,
    buf: &Buffer,
    y: u16,
    overlay: &HyperlinkOverlay,
    osc8_enabled: bool,
) {
    let area = buf.area;
    let end_x = area.x.saturating_add(area.width);
    let mut x = area.x;
    let mut active_link: Option<&str> = None;
    let mut active_style: Option<(Color, Color, Modifier)> = None;

    while x < end_x {
        let cell = &buf[(x, y)];
        let raw_symbol = cell.symbol();
        let symbol = if raw_symbol.is_empty() || raw_symbol.chars().any(char::is_control) {
            " "
        } else {
            raw_symbol
        };
        let symbol_width = display_width(symbol).max(1) as u16;
        if x.saturating_add(symbol_width) > end_x {
            break;
        }

        let link = if osc8_enabled {
            overlay.hit_test(x, y)
        } else {
            None
        };
        let style_key = (cell.fg, cell.bg, cell.modifier);

        if link != active_link {
            if active_link.is_some() {
                out.extend_from_slice(b"\x1b]8;;\x07");
            }
            if let Some(url) = link {
                out.extend_from_slice(b"\x1b]8;;");
                out.extend_from_slice(url.as_bytes());
                out.push(0x07);
            }
            active_link = link;
            // Force SGR re-emission across OSC 8 transitions for terminals that
            // reset or re-tint attributes when opening/closing hyperlinks.
            write_sgr_style(out, style_key.0, style_key.1, style_key.2);
            active_style = Some(style_key);
        } else if active_style != Some(style_key) {
            write_sgr_style(out, style_key.0, style_key.1, style_key.2);
            active_style = Some(style_key);
        }

        out.extend_from_slice(symbol.as_bytes());
        x = x.saturating_add(symbol_width);
    }

    if active_link.is_some() {
        out.extend_from_slice(b"\x1b]8;;\x07");
    }
    if active_style.is_some() {
        out.extend_from_slice(b"\x1b[0m");
    }
}

/// Render `buf` with optional row diffing against `prev` and coalesced OSC 8
/// hyperlink sequences from `overlay`.
///
/// Rows whose cells match `prev` and that carry no active hyperlink spans are
/// skipped. Pass `prev = None` to force a full repaint (for example after an
/// overlay-only change that removed links).
pub fn render_buffer_with_hyperlinks(
    buf: &Buffer,
    prev: Option<&Buffer>,
    overlay: &HyperlinkOverlay,
    osc8_enabled: bool,
) -> Vec<u8> {
    let area = buf.area;
    let mut out = Vec::new();
    let end_y = area.y.saturating_add(area.height);
    let end_x = area.x.saturating_add(area.width);
    let comparable_prev = prev.filter(|p| p.area == area);

    for y in area.y..end_y {
        let row_dirty = match comparable_prev {
            None => true,
            Some(previous) => {
                (osc8_enabled && overlay.row_has_spans(y))
                    || (area.x..end_x).any(|x| buf[(x, y)] != previous[(x, y)])
            }
        };
        if !row_dirty {
            continue;
        }
        let term_row = y.saturating_add(1);
        let term_col = area.x.saturating_add(1);
        out.extend_from_slice(format!("\x1b[{term_row};{term_col}H").as_bytes());
        emit_hyperlink_row_overlay(&mut out, buf, y, overlay, osc8_enabled);
    }
    out
}

/// Open a validated external `http://` or `https://` URL with the platform
/// default handler.
///
/// Rejects `file://`, invalid schemes, whitespace, quotes, bidi controls,
/// control characters, and oversized URLs before spawning a detached child with
/// null stdio so the launcher cannot corrupt raw-mode terminal state.
pub fn open_external_url(url: &str) -> io::Result<()> {
    let safe_url = sanitize_external_launch_url(url).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or unsupported hyperlink URL",
        )
    })?;
    spawn_external_url(&safe_url)
}

#[cfg(target_os = "macos")]
fn spawn_external_url(safe_url: &str) -> io::Result<()> {
    Command::new("open")
        .arg("--")
        .arg(safe_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_external_url(safe_url: &str) -> io::Result<()> {
    Command::new("xdg-open")
        .arg(safe_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(target_os = "windows")]
fn spawn_external_url(safe_url: &str) -> io::Result<()> {
    Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", safe_url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[cfg(not(any(unix, target_os = "windows")))]
fn spawn_external_url(_safe_url: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "external URL opening is not supported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    use ratatui::text::Line;

    fn buffer_with_text(width: u16, height: u16, lines: &[&str]) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        for (row, text) in lines.iter().enumerate() {
            if (row as u16) < height {
                buf.set_line(0, row as u16, &Line::raw(*text), width);
            }
        }
        buf
    }

    #[test]
    fn sanitize_hyperlink_url_accepts_only_safe_schemes_and_valid_targets() {
        assert_eq!(
            sanitize_hyperlink_url("https://example.com/docs?a=1&b=2#top").as_deref(),
            Some("https://example.com/docs?a=1&b=2#top")
        );
        assert_eq!(
            sanitize_hyperlink_url("http://localhost:8080").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(
            sanitize_hyperlink_url("HTTPS://EXAMPLE.COM/path").as_deref(),
            Some("HTTPS://EXAMPLE.COM/path")
        );
        assert_eq!(
            sanitize_hyperlink_url("file:///tmp/example.rs").as_deref(),
            Some("file:///tmp/example.rs")
        );
        assert_eq!(
            sanitize_hyperlink_url("file://localhost/tmp/example.rs").as_deref(),
            Some("file://localhost/tmp/example.rs")
        );

        assert_eq!(sanitize_hyperlink_url(""), None);
        assert_eq!(sanitize_hyperlink_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_hyperlink_url("data:text/html,hi"), None);
        assert_eq!(sanitize_hyperlink_url("ftp://example.com/file"), None);
        assert_eq!(sanitize_hyperlink_url("https://"), None);
        assert_eq!(sanitize_hyperlink_url("http:///only-path"), None);
        assert_eq!(sanitize_hyperlink_url("https://bad host/path"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/a b"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\"x\""), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/'x'"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/`x`"), None);
        assert_eq!(sanitize_hyperlink_url("file://"), None);
        assert_eq!(sanitize_hyperlink_url("file:///"), None);
        assert_eq!(sanitize_hyperlink_url("file://   "), None);
        assert_eq!(sanitize_hyperlink_url("file://localhost"), None);
        assert_eq!(
            sanitize_hyperlink_url("file://attacker.invalid/share/payload.exe"),
            None
        );

        // Control chars: C0, DEL, C1, and bidi controls.
        assert_eq!(sanitize_hyperlink_url("https://example.com/\x07"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\x1b[31m"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\n"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\x7f"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{0085}"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{009b}"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{202e}"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{2066}"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{200e}"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{200f}"), None);
        assert_eq!(sanitize_hyperlink_url("https://example.com/\u{061c}"), None);

        // Length cap.
        let at_limit = format!(
            "https://example.com/{}",
            "a".repeat(MAX_HYPERLINK_URL_BYTES - "https://example.com/".len())
        );
        assert_eq!(at_limit.len(), MAX_HYPERLINK_URL_BYTES);
        assert!(sanitize_hyperlink_url(&at_limit).is_some());
        let over_limit = format!("{at_limit}a");
        assert_eq!(sanitize_hyperlink_url(&over_limit), None);
    }

    #[test]
    fn overlay_validates_push_clears_and_hit_tests_topmost_span() {
        let mut overlay = HyperlinkOverlay::new();
        assert!(overlay.is_empty());

        assert!(!overlay.push(HyperlinkSpan {
            row: 0,
            start_col: 2,
            end_col: 5,
            url: "javascript:alert(1)".to_string(),
        }));
        assert!(!overlay.push(HyperlinkSpan {
            row: 0,
            start_col: 4,
            end_col: 4,
            url: "https://example.com".to_string(),
        }));
        assert!(overlay.is_empty());

        assert!(overlay.push(HyperlinkSpan {
            row: 1,
            start_col: 2,
            end_col: 8,
            url: "https://first.example".to_string(),
        }));
        assert!(overlay.push(HyperlinkSpan {
            row: 1,
            start_col: 5,
            end_col: 9,
            url: "https://second.example".to_string(),
        }));
        assert_eq!(overlay.spans().len(), 2);
        assert_eq!(overlay.hit_test(1, 1), None);
        assert_eq!(overlay.hit_test(2, 1), Some("https://first.example"));
        assert_eq!(overlay.hit_test(5, 1), Some("https://second.example"));
        assert_eq!(overlay.hit_test(8, 1), Some("https://second.example"));
        assert_eq!(overlay.hit_test(9, 1), None);
        assert_eq!(overlay.hit_test(5, 0), None);

        overlay.clear();
        assert!(overlay.is_empty());
        assert_eq!(overlay.hit_test(5, 1), None);
    }

    #[test]
    fn emit_hyperlink_row_coalesces_consecutive_cells_and_closes_at_boundaries() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        buf.set_string(0, 0, "see docs!!", Style::default().fg(Color::Cyan));
        let mut overlay = HyperlinkOverlay::new();
        assert!(overlay.push(HyperlinkSpan {
            row: 0,
            start_col: 4,
            end_col: 8,
            url: "https://example.com/docs".to_string(),
        }));

        let mut out = Vec::new();
        emit_hyperlink_row_overlay(&mut out, &buf, 0, &overlay, true);
        let text = String::from_utf8_lossy(&out);
        let open = "\x1b]8;;https://example.com/docs\x07";
        assert_eq!(
            text.matches(open).count(),
            1,
            "adjacent linked cells must coalesce into a single OSC 8 open: {text:?}"
        );
        assert!(text.contains("docs\x1b]8;;\x07"), "{text:?}");
        assert!(text.ends_with("\x1b[0m"), "{text:?}");

        // Disabled flag emits zero OSC 8 sequences.
        let mut plain = Vec::new();
        emit_hyperlink_row_overlay(&mut plain, &buf, 0, &overlay, false);
        assert!(!String::from_utf8_lossy(&plain).contains("\x1b]8;;"));
    }

    #[test]
    fn emit_hyperlink_row_closes_open_link_at_row_end() {
        let buf = buffer_with_text(4, 1, &["link"]);
        let mut overlay = HyperlinkOverlay::new();
        assert!(overlay.push(HyperlinkSpan {
            row: 0,
            start_col: 0,
            end_col: 4,
            url: "https://example.com".to_string(),
        }));

        let mut out = Vec::new();
        emit_hyperlink_row_overlay(&mut out, &buf, 0, &overlay, true);
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.ends_with("\x1b]8;;\x07\x1b[0m"),
            "link reaching row end must close OSC 8 before SGR reset: {text:?}"
        );
    }

    #[test]
    fn render_buffer_with_hyperlinks_diffs_unchanged_rows() {
        let prev = buffer_with_text(12, 2, &["UNCHANGED", "OLD_ROW"]);
        let next = buffer_with_text(12, 2, &["UNCHANGED", "NEW_ROW"]);
        let mut overlay = HyperlinkOverlay::new();
        assert!(overlay.push(HyperlinkSpan {
            row: 1,
            start_col: 0,
            end_col: 7,
            url: "https://example.com/new".to_string(),
        }));

        let bytes = render_buffer_with_hyperlinks(&next, Some(&prev), &overlay, true);
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("UNCHANGED"),
            "unchanged row without links should be skipped: {text:?}"
        );
        assert!(text.contains("\x1b[2;1H"), "{text:?}");
        assert!(text.contains("\x1b]8;;https://example.com/new\x07"));
        assert!(text.contains("NEW_ROW"));
    }

    #[test]
    fn open_external_url_rejects_unsafe_input_without_spawning() {
        for bad in [
            "javascript:alert(1)",
            "https://example.com/\x07bad",
            "file:///tmp/evil.command",
            "file://localhost/tmp/evil.command",
            "file://attacker.invalid/share/payload.exe",
            "https://example.com/a b",
            "https://example.com/\"x\"",
            "https://example.com/'x'",
            "https://example.com/`x`",
        ] {
            let err = open_external_url(bad).expect_err(&format!("should reject {bad:?}"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "url={bad:?}");
        }
    }
}
