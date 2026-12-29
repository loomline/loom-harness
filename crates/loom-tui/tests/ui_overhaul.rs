mod app_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{ActiveBackgroundWork, ContentBlock, ContextUsage, Message};
use loom_tui::term::{CapabilityProfile, InlineReflowMode, Multiplexer, TerminalMode};
use loom_tui::{
    Activity, AppState, Effect, Theme, VimSettings, display_width, render_frame, render_markdown,
    render_markdown_with_osc8,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Modifier;

fn render_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            let line = line.trim_end_matches(' ').to_string();
            assert!(
                display_width(&line) <= width as usize,
                "row exceeds width {width}: {line:?}"
            );
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn footer_shows_cache_hit_and_tok_per_sec_without_usd_cost() {
    let mut state = new_state();
    state.context = Some(ContextUsage {
        prompt_tokens: 1_000,
        context_window: 10_000,
        cache_read_input_tokens: Some(750),
        cache_creation_input_tokens: None,
        ..Default::default()
    });
    state.output_tokens_per_sec = Some(48.2);
    let text = render_text(&mut state, 100, 8);
    let footer = text.lines().last().expect("footer row");
    assert!(footer.contains("cache 75%"), "{footer:?}");
    assert!(footer.contains("48 tok/s"), "{footer:?}");
    assert!(
        !footer.contains('$'),
        "single-row footer must omit USD cost: {footer:?}"
    );
    insta::assert_snapshot!("footer_cache_and_tok_per_sec", text);
}

#[test]
fn composer_top_border_embeds_activity_work_and_scroll_hint() {
    let mut state = new_state();
    state.activity = Activity::Working;
    state.spinner_tick = 2;
    state.active_work = Some(ActiveBackgroundWork {
        background_tasks: 1,
        subagents: 2,
    });
    state
        .composer
        .set_text("line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8");
    let text = render_text(&mut state, 80, 14);
    assert!(
        text.contains("⠹ working · 1 task · 2 agents"),
        "expected activity + active work in composer border:\n{text}"
    );
    assert!(
        text.contains("↑ "),
        "expected scroll-more indicator on composer right top border:\n{text}"
    );
    assert!(
        text.contains("more"),
        "expected scroll-more label in composer right top border:\n{text}"
    );

    let narrow = render_text(&mut state, 20, 14);
    assert!(
        narrow.contains('⠹'),
        "expected compact spinner on narrow composer border:\n{narrow}"
    );
}

#[test]
fn narrow_markdown_table_transposes_into_key_value_blocks() {
    let theme = Theme::dark();
    let md = "| Name | Role | Status |\n| --- | --- | --- |\n| Alice | Admin | Active |\n| Bob | User | Idle |";
    // Width 18 is narrower than both the aligned table (20) and cols*8 (24),
    // triggering transposition into key-value record blocks.
    let lines = render_markdown(md, 18, &theme);
    let rendered = lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Name: Alice"), "{rendered}");
    assert!(rendered.contains("Role: Admin"), "{rendered}");
    assert!(rendered.contains("Status: Active"), "{rendered}");
    assert!(
        rendered.contains('─'),
        "expected record separator rule:\n{rendered}"
    );
    assert!(rendered.contains("Name: Bob"), "{rendered}");
    assert!(rendered.contains("Status: Idle"), "{rendered}");
}

#[test]
fn narrow_header_only_markdown_table_does_not_duplicate_headers() {
    let theme = Theme::dark();
    let md = "| ColA | ColB | ColC |\n| --- | --- | --- |";
    let lines = render_markdown(md, 16, &theme);
    let rendered = lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("ColA"), "{rendered}");
    assert!(rendered.contains("ColB"), "{rendered}");
    assert!(rendered.contains("ColC"), "{rendered}");
    assert!(!rendered.contains("ColA: ColA"), "{rendered}");
    assert!(!rendered.contains("ColB: ColB"), "{rendered}");
    assert!(!rendered.contains("ColC: ColC"), "{rendered}");
}

#[test]
fn expanded_thinking_renders_markdown_styled_as_thinking() {
    let theme = Theme::dark();
    let snapshot = snapshot_with(vec![entry(
        "a1",
        Message::assistant(vec![ContentBlock::thinking(
            "First step **important**\n\n- check A\n- check B",
        )]),
    )]);
    let mut state = state_with(&snapshot);
    state.options.thinking_visible = false;
    let collapsed = state.transcript.render_rows(80, 10, &theme, state.options);
    let collapsed_text: String = collapsed
        .iter()
        .map(|r| {
            r.line
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        collapsed_text.contains("Thought (") && collapsed_text.contains("First step"),
        "{collapsed_text}"
    );

    state.options.thinking_visible = true;
    let expanded = state.transcript.render_rows(80, 10, &theme, state.options);
    let expanded_text: String = expanded
        .iter()
        .map(|r| {
            r.line
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        expanded_text.contains("▸ First step important"),
        "{expanded_text}"
    );
    assert!(expanded_text.contains("• check A"), "{expanded_text}");
    assert!(
        expanded[0]
            .line
            .spans
            .iter()
            .any(|s| s.style.add_modifier.contains(Modifier::ITALIC)
                && s.style.fg == theme.thinking.fg),
        "expanded thinking must use italic thinking style: {:?}",
        expanded[0].line.spans
    );
}

#[test]
fn question_mark_opens_categorized_help_only_when_composer_empty() {
    let mut state = new_state();
    let _ = press(&mut state, ch('?'));
    match state.modals.top() {
        Some(loom_tui::Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Help");
            assert!(body.contains("Navigation & views:"));
            assert!(body.contains("Editing & prompts:"));
            assert!(body.contains("Tabs & agents:"));
            assert!(body.contains("Session & system:"));
        }
        other => panic!("expected help modal, got {other:?}"),
    }

    // Typing `?` into non-empty composer inserts text instead of opening help.
    state.modals.clear();
    type_text(&mut state, "why?");
    assert!(state.modals.is_empty());
    assert_eq!(state.composer.expanded_text(), "why?");

    // In Vim insert mode, `?` inserts text even when composer is empty.
    state.composer.clear();
    state.set_vim_settings(VimSettings::enabled(true));
    let _ = press(&mut state, ch('i'));
    let _ = press(&mut state, ch('?'));
    assert!(state.modals.is_empty());
    assert_eq!(state.composer.expanded_text(), "?");
}

#[test]
fn transcript_pager_expands_content_and_restores_options_on_exit() {
    let mut state = new_state();
    state.terminal_mode = TerminalMode::Inline;
    state.options.tools_expanded = false;
    state.options.thinking_visible = false;

    let open = run_slash(&mut state, "/transcript");
    assert_eq!(open, vec![Effect::SetTranscriptPager(true)]);
    assert!(state.transcript_pager_active);
    assert!(state.options.tools_expanded);
    assert!(state.options.thinking_visible);

    let close = press(&mut state, key(KeyCode::Esc));
    assert_eq!(close, vec![Effect::SetTranscriptPager(false)]);
    assert!(!state.transcript_pager_active);
    assert!(!state.options.tools_expanded);
    assert!(!state.options.thinking_visible);
}

#[test]
fn inline_reflow_mode_and_resume_summary_contract() {
    assert_eq!(InlineReflowMode::default(), InlineReflowMode::Off);
    assert_eq!(
        InlineReflowMode::parse("nonmux"),
        Some(InlineReflowMode::NonMux)
    );
    assert_eq!(
        InlineReflowMode::parse("always"),
        Some(InlineReflowMode::Always)
    );
    assert_eq!(InlineReflowMode::parse("off"), Some(InlineReflowMode::Off));

    let local = CapabilityProfile {
        is_tty: true,
        multiplexer: None,
        ..CapabilityProfile::default()
    };
    let muxed = CapabilityProfile {
        is_tty: true,
        multiplexer: Some(Multiplexer::Tmux),
        ..CapabilityProfile::default()
    };
    assert!(!InlineReflowMode::Off.should_reflow(&local));
    assert!(InlineReflowMode::NonMux.should_reflow(&local));
    assert!(!InlineReflowMode::NonMux.should_reflow(&muxed));
    assert!(InlineReflowMode::Always.should_reflow(&muxed));

    assert_eq!(
        loom_tui::run::format_resume_summary("sess-42", None).as_deref(),
        Some("Session: sess-42")
    );
    assert_eq!(
        loom_tui::run::format_resume_summary("sess-42", Some("Resume: app --resume {id}"))
            .as_deref(),
        Some("Resume: app --resume sess-42")
    );
    assert_eq!(loom_tui::run::format_resume_summary("  ", None), None);
}

#[test]
fn osc8_markdown_links_wrap_only_when_enabled() {
    let theme = Theme::dark();
    let plain = render_markdown("[docs](https://example.com)", 80, &theme);
    let plain_text: String = plain[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(plain_text, "docs (https://example.com)");

    let linked = render_markdown_with_osc8("[docs](https://example.com)", 80, &theme, true);
    let linked_text: String = linked[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(
        linked_text,
        "\x1b]8;;https://example.com\x07docs\x1b]8;;\x07"
    );
}
