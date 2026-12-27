//! Branded welcome view and terminal half-block logo for `loom-coding-agent`.
//!
//! Rasterizes the geometry of `assets/loom-logo.svg` into a 12×6 Unicode
//! half-block matrix (12×12 sampled pixels paired vertically) with TrueColor
//! gradients and a plain-text fallback for `NO_COLOR` terminals.

use std::path::Path;

use loom_tui::{WelcomeCardLine, WelcomeLogoSpan, WelcomeShortcut, WelcomeSpec, WelcomeTone};

use crate::config::Config;

const LOGO_WIDTH: usize = 12;
const LOGO_PIXEL_HEIGHT: usize = 12;

/// Subtle inline brand mark kept in the footer after conversation starts.
pub const BRAND_LABEL: &str = "◆ loom";

/// Context used to populate the branded empty-state welcome card.
#[derive(Debug, Clone)]
pub struct WelcomeContext {
    pub workspace_display: String,
    pub model_label: String,
    pub provider_configured: bool,
    pub project_trusted: bool,
    pub has_agents_md: bool,
    pub untrusted_items: Option<String>,
}

impl WelcomeContext {
    /// Build welcome context from the primary workspace path and loaded config.
    pub fn from_workspace(workspace: Option<&Path>, config: &Config, has_provider: bool) -> Self {
        let workspace_display = workspace
            .map(shorten_home)
            .unwrap_or_else(|| "(remote)".to_string());
        let has_agents_md = workspace.is_some_and(|dir| dir.join("AGENTS.md").is_file());
        let untrusted_items = if !config.trust_project {
            workspace.and_then(|dir| {
                let inv = crate::frontend::project_onboarding::scan_project_trust_inventory(dir);
                inv.has_any().then(|| inv.summary())
            })
        } else {
            None
        };
        let model_label = if has_provider {
            let model = config
                .model
                .as_deref()
                .unwrap_or(crate::config::DEFAULT_MODEL);
            match config.provider.as_deref() {
                Some(provider) if !provider.trim().is_empty() => format!("{model} ({provider})"),
                _ => model.to_string(),
            }
        } else {
            "Not configured — run /setup".to_string()
        };
        Self {
            workspace_display,
            model_label,
            provider_configured: has_provider,
            project_trusted: config.trust_project,
            has_agents_md,
            untrusted_items,
        }
    }
}

/// Build the full `WelcomeSpec` injected into `loom_tui::RunOptions`.
pub fn build_welcome_spec(ctx: &WelcomeContext) -> WelcomeSpec {
    let model_tone = if ctx.provider_configured {
        WelcomeTone::Success
    } else {
        WelcomeTone::Warning
    };
    let project_status: (String, WelcomeTone) = match (
        ctx.project_trusted,
        ctx.has_agents_md,
        ctx.untrusted_items.as_deref(),
    ) {
        (true, true, _) => (
            "trusted · AGENTS.md found".to_string(),
            WelcomeTone::Success,
        ),
        (true, false, _) => (
            "trusted · no AGENTS.md yet (run /init)".to_string(),
            WelcomeTone::Normal,
        ),
        (false, true, Some(items)) => (
            format!("untrusted ({items}) · AGENTS.md found"),
            WelcomeTone::Warning,
        ),
        (false, false, Some(items)) => (
            format!("untrusted ({items}) · run /init for AGENTS.md"),
            WelcomeTone::Warning,
        ),
        (false, true, None) => (
            "untrusted · AGENTS.md found".to_string(),
            WelcomeTone::Warning,
        ),
        (false, false, None) => (
            "untrusted · no AGENTS.md yet (run /init)".to_string(),
            WelcomeTone::Dim,
        ),
    };
    let compact_hint = if ctx.provider_configured {
        format!("{} · Type / for commands", ctx.model_label)
    } else {
        "No provider configured · Run /setup or `loom setup`".to_string()
    };

    WelcomeSpec::new(format!("loom  v{}", env!("CARGO_PKG_VERSION")))
        .with_brand_label(BRAND_LABEL)
        .with_tagline("Weave code, tools & context")
        .with_logo_color(loom_logo_half_blocks())
        .with_logo_plain(loom_logo_plain())
        .with_card_title("Workspace")
        .with_card_lines(vec![
            WelcomeCardLine::labeled("Path", ctx.workspace_display.clone(), WelcomeTone::Normal),
            WelcomeCardLine::labeled("Model", ctx.model_label.clone(), model_tone),
            WelcomeCardLine::labeled("Project", project_status.0, project_status.1),
        ])
        .with_shortcuts_title("Try asking or type / for commands:")
        .with_examples(vec![
            "Summarize this repository's architecture".to_string(),
            "Find and fix the failing test".to_string(),
        ])
        .with_shortcuts(vec![
            WelcomeShortcut::new("/init", "Create or update AGENTS.md"),
            WelcomeShortcut::new("/model", "Switch provider or model"),
            WelcomeShortcut::new("/setup", "Configure provider and onboarding"),
        ])
        .with_compact_hint(compact_hint)
}

/// Monochrome fallback logo for `NO_COLOR` terminals.
pub fn loom_logo_plain() -> Vec<String> {
    vec![
        "┌──────────┐".to_string(),
        "│  █   █   │".to_string(),
        "│  █  ▀▀▀  │".to_string(),
        "│  █   █   │".to_string(),
        "│  ██████  │".to_string(),
        "└──────────┘".to_string(),
    ]
}

/// Rasterize `assets/loom-logo.svg` into 6 rows × 12 columns of half-blocks.
pub fn loom_logo_half_blocks() -> Vec<Vec<WelcomeLogoSpan>> {
    let mut rows = Vec::with_capacity(LOGO_PIXEL_HEIGHT / 2);
    for pair in 0..(LOGO_PIXEL_HEIGHT / 2) {
        let mut row = Vec::with_capacity(LOGO_WIDTH);
        for col in 0..LOGO_WIDTH {
            let x = (col as f32 + 0.5) * (256.0 / LOGO_WIDTH as f32);
            let y_top = (pair as f32 * 2.0 + 0.5) * (256.0 / LOGO_PIXEL_HEIGHT as f32);
            let y_bot = (pair as f32 * 2.0 + 1.5) * (256.0 / LOGO_PIXEL_HEIGHT as f32);
            let top = sample_svg_pixel(x, y_top);
            let bot = sample_svg_pixel(x, y_bot);
            let span = match (top, bot) {
                (None, None) => WelcomeLogoSpan::new(" ", None, None),
                (Some(fg), None) => WelcomeLogoSpan::new("▀", Some(fg), None),
                (None, Some(fg)) => WelcomeLogoSpan::new("▄", Some(fg), None),
                (Some(fg), Some(bg)) if fg == bg => WelcomeLogoSpan::new("█", Some(fg), None),
                (Some(fg), Some(bg)) => WelcomeLogoSpan::new("▀", Some(fg), Some(bg)),
            };
            row.push(span);
        }
        rows.push(row);
    }
    rows
}

/// Exact geometric sampler matching `crates/loom-coding-agent/assets/loom-logo.svg`.
fn sample_svg_pixel(x: f32, y: f32) -> Option<(u8, u8, u8)> {
    if !in_rounded_rect(x, y, 0.0, 0.0, 256.0, 256.0, 56.0) {
        return None;
    }
    let t_bg = ((x + y) / 512.0).clamp(0.0, 1.0);
    let mut color = lerp_rgb((0x1E, 0x1B, 0x4B), (0x31, 0x2E, 0x81), t_bg);

    let t_w1 = (((x - 48.0) + (y - 48.0)) / 320.0).clamp(0.0, 1.0);
    let weave1 = lerp_rgb((0x38, 0xBD, 0xF8), (0x81, 0x8C, 0xF8), t_w1);
    if in_rounded_rect(x, y, 64.0, 56.0, 36.0, 144.0, 18.0) {
        color = weave1;
    }
    if in_rounded_rect(x, y, 136.0, 56.0, 36.0, 104.0, 18.0) {
        color = blend_rgb(color, weave1, 0.85);
    }

    let t_w2 = (((208.0 - x) + (y - 48.0)) / 320.0).clamp(0.0, 1.0);
    let weave2 = lerp_rgb((0x34, 0xD3, 0x99), (0x3B, 0x82, 0xF6), t_w2);
    if in_rounded_rect(x, y, 64.0, 164.0, 128.0, 36.0, 18.0) {
        color = weave2;
    }
    if in_rounded_rect(x, y, 108.0, 92.0, 84.0, 36.0, 18.0) {
        color = blend_rgb(color, (0xFF, 0xFF, 0xFF), 0.92);
    }

    Some(color)
}

fn in_rounded_rect(x: f32, y: f32, rx: f32, ry: f32, rw: f32, rh: f32, r: f32) -> bool {
    if x < rx || x > rx + rw || y < ry || y > ry + rh {
        return false;
    }
    let cx = if x < rx + r {
        rx + r
    } else if x > rx + rw - r {
        rx + rw - r
    } else {
        return true;
    };
    let cy = if y < ry + r {
        ry + r
    } else if y > ry + rh - r {
        ry + rh - r
    } else {
        return true;
    };
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= r * r
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let mix = |ca: u8, cb: u8| -> u8 { (ca as f32 + (cb as f32 - ca as f32) * t).round() as u8 };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn blend_rgb(dst: (u8, u8, u8), src: (u8, u8, u8), alpha: f32) -> (u8, u8, u8) {
    lerp_rgb(dst, src, alpha)
}

fn shorten_home(path: &Path) -> String {
    let display = path.display().to_string();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home_str = home.to_string_lossy();
        if !home_str.is_empty() && display.starts_with(home_str.as_ref()) {
            let rest = &display[home_str.len()..];
            return if rest.is_empty() {
                "~".to_string()
            } else {
                format!("~{rest}")
            };
        }
    }
    display
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_block_logo_has_six_rows_of_twelve_cells() {
        let rows = loom_logo_half_blocks();
        assert_eq!(rows.len(), 6);
        for row in &rows {
            assert_eq!(row.len(), 12);
        }
        // Rounded corners should be transparent (no color) or half-transparent.
        assert!(rows[0][0].fg.is_none() || rows[0][0].bg.is_none());
        // Center-bottom horizontal weft stroke should be bright/colored.
        assert!(rows[4][5].fg.is_some());
    }

    #[test]
    fn welcome_spec_includes_brand_shortcuts_and_status() {
        let ctx = WelcomeContext {
            workspace_display: "~/workspace/demo".to_string(),
            model_label: "claude-sonnet-4-5".to_string(),
            provider_configured: true,
            project_trusted: false,
            has_agents_md: false,
            untrusted_items: None,
        };
        let spec = build_welcome_spec(&ctx);
        assert_eq!(spec.brand_label.as_deref(), Some("◆ loom"));
        assert!(spec.title.starts_with("loom  v"));
        assert_eq!(spec.shortcuts.len(), 3);
        assert_eq!(spec.examples.len(), 2);
        assert!(
            spec.card_lines
                .iter()
                .any(|line| line.value.contains("no AGENTS.md yet"))
        );
    }

    #[test]
    fn unconfigured_provider_shows_setup_warning() {
        let ctx = WelcomeContext {
            workspace_display: "~/demo".to_string(),
            model_label: "Not configured — run /setup".to_string(),
            provider_configured: false,
            project_trusted: false,
            has_agents_md: true,
            untrusted_items: None,
        };
        let spec = build_welcome_spec(&ctx);
        assert_eq!(spec.card_lines[1].tone, WelcomeTone::Warning);
        assert!(
            spec.compact_hint
                .as_deref()
                .unwrap_or_default()
                .contains("/setup")
        );
    }
}
