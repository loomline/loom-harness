//! Branded welcome view and terminal half-block logo for `loom-coding-agent`.
//!
//! Rasterizes the geometry of `assets/loom-logo.svg` into a 12×6 Unicode
//! half-block matrix (12×12 sampled pixels paired vertically) with TrueColor
//! gradients and a plain-text fallback for `NO_COLOR` terminals.

use std::path::Path;

use loom_tui::{
    WelcomeCardLine, WelcomeImage, WelcomeLogoSpan, WelcomeShortcut, WelcomeSpec, WelcomeTone,
};

use crate::config::Config;

const LOGO_WIDTH: usize = 12;
const LOGO_PIXEL_HEIGHT: usize = 12;
/// 4× supersampled 160×160 RGBA PNG rasterized from `assets/loom-logo.svg`.
const LOOM_LOGO_PNG: &[u8] = include_bytes!("../../assets/loom-logo.png");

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

    /// Build welcome context dynamically from live [`loom_protocol::SessionInfo`]
    /// metadata so in-session `/setup` and `/trust` updates refresh the card.
    pub fn from_session_info(workspace: Option<&Path>, info: &loom_protocol::SessionInfo) -> Self {
        let workspace_display = workspace
            .map(shorten_home)
            .unwrap_or_else(|| "(remote)".to_string());
        let active_provider = info
            .metadata
            .get("active_provider")
            .and_then(serde_json::Value::as_str)
            .or(info.provider.as_deref());
        let provider_configured = match active_provider {
            Some(name) => name != loom_runtime::UNCONFIGURED_PROVIDER_NAME,
            None => info.model.as_deref().is_some_and(|m| !m.trim().is_empty()),
        };
        let project_trusted = info
            .metadata
            .get("trust_project")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let has_agents_md = workspace.is_some_and(|dir| dir.join("AGENTS.md").is_file());
        let untrusted_items = if !project_trusted {
            workspace.and_then(|dir| {
                let inv = crate::frontend::project_onboarding::scan_project_trust_inventory(dir);
                inv.has_any().then(|| inv.summary())
            })
        } else {
            None
        };
        let model_label = if provider_configured {
            let model = info
                .model
                .as_deref()
                .unwrap_or(crate::config::DEFAULT_MODEL);
            match info.provider.as_deref() {
                Some(provider) if !provider.trim().is_empty() => format!("{model} ({provider})"),
                _ => model.to_string(),
            }
        } else {
            "Not configured — run /setup".to_string()
        };
        Self {
            workspace_display,
            model_label,
            provider_configured,
            project_trusted,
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
            format!("untrusted ({items}) · run /trust · AGENTS.md found"),
            WelcomeTone::Warning,
        ),
        (false, false, Some(items)) => (
            format!("untrusted ({items}) · run /trust"),
            WelcomeTone::Warning,
        ),
        (false, true, None) => (
            "new workspace · AGENTS.md found".to_string(),
            WelcomeTone::Normal,
        ),
        (false, false, None) => (
            "new workspace · no AGENTS.md yet (run /init)".to_string(),
            WelcomeTone::Dim,
        ),
    };
    let compact_hint = if ctx.provider_configured {
        format!("{} · Type / for commands", ctx.model_label)
    } else {
        "No provider configured · Run /setup or `loom setup`".to_string()
    };

    let mut shortcuts = Vec::new();
    if !ctx.has_agents_md {
        shortcuts.push(WelcomeShortcut::new("/init", "Create or update AGENTS.md"));
    }
    shortcuts.push(WelcomeShortcut::new("/model", "Switch provider or model"));
    shortcuts.push(WelcomeShortcut::new(
        "/setup",
        "Configure provider and onboarding",
    ));

    WelcomeSpec::new(format!("loom  v{}", env!("CARGO_PKG_VERSION")))
        .with_brand_label(BRAND_LABEL)
        .with_tagline("Weave code, tools & context")
        .with_logo_image(WelcomeImage::new(LOOM_LOGO_PNG.to_vec(), 12, 6))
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
        .with_shortcuts(shortcuts)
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

/// Hand-aligned 12×12 pixel matrix matching `assets/loom-logo.svg`.
///
/// Every shape aligns to exact half-block row pairs so interior strokes render
/// as crisp solid blocks (`█`) with no jagged fringing, while keeping a clean
/// 1-column gap between the left `L` stroke and the woven white weft bar.
const LOGO_GRID: [&[u8; LOGO_WIDTH]; LOGO_PIXEL_HEIGHT] = [
    b".bbbbbbbbbb.",
    b"bbbbbbbbbbbb",
    b"bb11bb22bbbb",
    b"bb11bb22bbbb",
    b"bb11bWWWWWbb",
    b"bb11bWWWWWbb",
    b"bb11bb22bbbb",
    b"bb11bb22bbbb",
    b"bbGGGGGGGGbb",
    b"bbGGGGGGGGbb",
    b"bbbbbbbbbbbb",
    b".bbbbbbbbbb.",
];

/// Rasterize `assets/loom-logo.svg` into 6 rows × 12 columns of half-blocks.
pub fn loom_logo_half_blocks() -> Vec<Vec<WelcomeLogoSpan>> {
    let mut rows = Vec::with_capacity(LOGO_PIXEL_HEIGHT / 2);
    for pair in 0..(LOGO_PIXEL_HEIGHT / 2) {
        let mut row = Vec::with_capacity(LOGO_WIDTH);
        let top_row = LOGO_GRID[pair * 2];
        let bot_row = LOGO_GRID[pair * 2 + 1];
        for (col, (&top_cell, &bot_cell)) in top_row.iter().zip(bot_row.iter()).enumerate() {
            let top = color_for_cell(top_cell, col, pair * 2);
            let bot = color_for_cell(bot_cell, col, pair * 2 + 1);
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

fn color_for_cell(cell: u8, col: usize, row: usize) -> Option<(u8, u8, u8)> {
    let t_bg = ((col + row) as f32 / (2.0 * (LOGO_WIDTH - 1) as f32)).clamp(0.0, 1.0);
    let bg = lerp_rgb((0x1E, 0x1B, 0x4B), (0x31, 0x2E, 0x81), t_bg);
    match cell {
        b'.' => None,
        b'b' => Some(bg),
        b'1' => {
            let t = ((col as f32 * 0.7 + row as f32) / 17.0).clamp(0.0, 1.0);
            Some(lerp_rgb((0x38, 0xBD, 0xF8), (0x81, 0x8C, 0xF8), t))
        }
        b'2' => {
            let t = ((col as f32 * 0.7 + row as f32) / 17.0).clamp(0.0, 1.0);
            let weave1 = lerp_rgb((0x38, 0xBD, 0xF8), (0x81, 0x8C, 0xF8), t);
            Some(lerp_rgb(bg, weave1, 0.85))
        }
        b'W' => Some(lerp_rgb(bg, (0xFF, 0xFF, 0xFF), 0.92)),
        b'G' => {
            // SVG weave2 gradient runs from (208, 48) -> (48, 208): teal/cyan on
            // the right transitioning to royal blue on the left.
            let t = ((col.saturating_sub(2)) as f32 / 7.0).clamp(0.0, 1.0);
            Some(lerp_rgb((0x3A, 0x8C, 0xEC), (0x37, 0xAD, 0xC6), t))
        }
        _ => Some(bg),
    }
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let mix = |ca: u8, cb: u8| -> u8 { (ca as f32 + (cb as f32 - ca as f32) * t).round() as u8 };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

const MAX_WORKSPACE_DISPLAY_CHARS: usize = 52;

fn shorten_home(path: &Path) -> String {
    let display =
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            if !home.is_empty()
                && let Ok(rest) = path.strip_prefix(&home)
            {
                let rest_str = rest.display().to_string();
                if rest_str.is_empty() {
                    "~".to_string()
                } else {
                    format!("~{}{rest_str}", std::path::MAIN_SEPARATOR)
                }
            } else {
                path.display().to_string()
            }
        } else {
            path.display().to_string()
        };
    compact_middle_path(&display, MAX_WORKSPACE_DISPLAY_CHARS)
}

fn compact_middle_path(display: &str, max_chars: usize) -> String {
    if display.chars().count() <= max_chars {
        return display.to_string();
    }
    let sep = if display.contains('\\') && !display.contains('/') {
        '\\'
    } else {
        '/'
    };
    let parts: Vec<&str> = display.split(sep).collect();
    if parts.len() <= 2 {
        return display.to_string();
    }
    let head = parts[0];
    let tail = parts[parts.len() - 1];
    let candidate = format!("{head}{sep}…{sep}{tail}");
    if candidate.chars().count() <= max_chars && parts.len() >= 3 {
        let mut suffix_start = parts.len() - 1;
        let mut best = candidate;
        while suffix_start > 1 {
            let next_start = suffix_start - 1;
            let next = format!(
                "{head}{sep}…{sep}{}",
                parts[next_start..].join(&sep.to_string())
            );
            if next.chars().count() <= max_chars {
                best = next;
                suffix_start = next_start;
            } else {
                break;
            }
        }
        return best;
    }
    candidate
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
    fn welcome_spec_labels_empty_new_workspace_without_untrusted_warning() {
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
        assert!(spec.shortcuts.iter().any(|s| s.key == "/init"));
        assert_eq!(spec.shortcuts.len(), 3);
        assert_eq!(spec.examples.len(), 2);
        let project_line = spec
            .card_lines
            .iter()
            .find(|line| line.label.as_deref() == Some("Project"))
            .unwrap();
        assert_eq!(
            project_line.value,
            "new workspace · no AGENTS.md yet (run /init)"
        );
        assert_eq!(project_line.tone, WelcomeTone::Dim);
        assert!(!project_line.value.contains("untrusted"));
    }

    #[test]
    fn hides_init_shortcut_when_agents_md_exists() {
        let ctx = WelcomeContext {
            workspace_display: "~/demo".to_string(),
            model_label: "Not configured — run /setup".to_string(),
            provider_configured: false,
            project_trusted: false,
            has_agents_md: true,
            untrusted_items: None,
        };
        let spec = build_welcome_spec(&ctx);
        assert!(!spec.shortcuts.iter().any(|s| s.key == "/init"));
        assert_eq!(spec.shortcuts.len(), 2);
        assert_eq!(spec.card_lines[1].tone, WelcomeTone::Warning);
        let project_line = spec
            .card_lines
            .iter()
            .find(|line| line.label.as_deref() == Some("Project"))
            .unwrap();
        assert_eq!(project_line.value, "new workspace · AGENTS.md found");
        assert_eq!(project_line.tone, WelcomeTone::Normal);
        assert!(
            spec.compact_hint
                .as_deref()
                .unwrap_or_default()
                .contains("/setup")
        );
    }

    #[test]
    fn welcome_spec_distinguishes_untrusted_resources_and_trusted_workspace() {
        let untrusted_with_resources = WelcomeContext {
            workspace_display: "~/repo".to_string(),
            model_label: "claude-sonnet-4-5".to_string(),
            provider_configured: true,
            project_trusted: false,
            has_agents_md: false,
            untrusted_items: Some(".loom/config.toml".to_string()),
        };
        let spec = build_welcome_spec(&untrusted_with_resources);
        let line = &spec.card_lines[2];
        assert_eq!(line.value, "untrusted (.loom/config.toml) · run /trust");
        assert_eq!(line.tone, WelcomeTone::Warning);

        let untrusted_with_agents = WelcomeContext {
            has_agents_md: true,
            ..untrusted_with_resources
        };
        let spec = build_welcome_spec(&untrusted_with_agents);
        let line = &spec.card_lines[2];
        assert_eq!(
            line.value,
            "untrusted (.loom/config.toml) · run /trust · AGENTS.md found"
        );
        assert_eq!(line.tone, WelcomeTone::Warning);

        let trusted = WelcomeContext {
            workspace_display: "~/repo".to_string(),
            model_label: "claude-sonnet-4-5".to_string(),
            provider_configured: true,
            project_trusted: true,
            has_agents_md: true,
            untrusted_items: None,
        };
        let spec = build_welcome_spec(&trusted);
        let line = &spec.card_lines[2];
        assert_eq!(line.value, "trusted · AGENTS.md found");
        assert_eq!(line.tone, WelcomeTone::Success);
    }

    #[test]
    fn compact_middle_path_preserves_head_and_tail_for_long_paths() {
        let long = "~/workspace/organization/division/team/nested/project-name";
        let compacted = compact_middle_path(long, 40);
        assert!(compacted.chars().count() <= 40, "{compacted}");
        assert!(compacted.starts_with("~/…/"), "{compacted}");
        assert!(compacted.ends_with("/project-name"), "{compacted}");

        let short = "~/workspace/demo";
        assert_eq!(compact_middle_path(short, 40), short);
    }

    #[test]
    fn session_info_with_model_and_no_provider_marks_configured() {
        let mut info = loom_protocol::SessionInfo::default();
        info.model = Some("gpt-4.1".to_string());
        let ctx = WelcomeContext::from_session_info(None, &info);
        assert!(ctx.provider_configured);
        assert_eq!(ctx.model_label, "gpt-4.1");

        let mut unconfigured = loom_protocol::SessionInfo::default();
        unconfigured.model = Some("gpt-4.1".to_string());
        unconfigured.metadata.insert(
            "active_provider".to_string(),
            serde_json::Value::String(loom_runtime::UNCONFIGURED_PROVIDER_NAME.to_string()),
        );
        let unconf_ctx = WelcomeContext::from_session_info(None, &unconfigured);
        assert!(!unconf_ctx.provider_configured);
        assert_eq!(unconf_ctx.model_label, "Not configured — run /setup");
    }
}
