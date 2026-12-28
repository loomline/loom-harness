mod common;
mod transcript_support;

use common::{assert_fits, line_text, lines_to_text, max_line_width};
use loom_app_client::{
    CompactionOutcome, CompactionTrigger, ErrorKind, LoomError, MediaKind, Message, Role,
    ToolResult,
};
use loom_protocol::SessionEvent;
use loom_tui::{RenderOptions, Theme, Transcript};
use transcript_support::*;

fn user_prompt(transcript: &mut Transcript, id: &str, message: Message) -> bool {
    transcript.apply_event(&message_end(id, message))
}

#[test]
fn user_cell_renders_marker_attachments_and_hanging_indent() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new();
    assert!(user_prompt(
        &mut transcript,
        "u1",
        Message::new(
            Role::User,
            vec![
                text_block("one two three four"),
                media(MediaKind::Image, Some("pic.png")),
                media(MediaKind::Audio, None),
            ],
        ),
    ));
    let lines = render_all_with(&mut transcript, 20, &theme, options);
    assert_eq!(
        lines_to_text(&lines),
        "› one two three four\n  [image: pic.png]\n  [media: audio]"
    );
    assert_eq!(lines[0].spans[0].content.as_ref(), "› ");
    assert_eq!(lines[0].spans[0].style, theme.user);
    let image_span = lines[1]
        .spans
        .iter()
        .find(|span| span.content.contains("[image: pic.png]"))
        .expect("image placeholder span");
    assert_eq!(image_span.style, theme.dim);
    assert_fits(&lines, 20);

    let mut wrapped = Transcript::new();
    user_prompt(&mut wrapped, "u1", Message::user("one two three four"));
    let lines = render_all_with(&mut wrapped, 10, &theme, options);
    assert_eq!(lines_to_text(&lines), "› one two\n  three\n  four");
    assert_fits(&lines, 10);

    let mut multi = Transcript::new();
    user_prompt(&mut multi, "u1", Message::user("alpha\nbeta"));
    let lines = render_all_with(&mut multi, 20, &theme, options);
    assert_eq!(lines_to_text(&lines), "› alpha\n  beta");

    let mut media_only = Transcript::new();
    user_prompt(
        &mut media_only,
        "u1",
        Message::new(Role::User, vec![media(MediaKind::Image, Some("only.png"))]),
    );
    let lines = render_all_with(&mut media_only, 30, &theme, options);
    assert_eq!(lines_to_text(&lines), "› [image: only.png]");
    assert_eq!(lines[0].spans[0].style, theme.user);
    assert!(
        lines[0]
            .spans
            .iter()
            .any(|span| span.content.contains("[image: only.png]") && span.style == theme.dim)
    );
}

#[test]
fn assistant_cell_renders_text_and_thinking_parts() {
    let theme = Theme::dark();
    let message = Message::assistant(vec![thinking_block("hmm"), text_block("hello **bold**")]);
    let mut hidden = Transcript::from_snapshot(&snapshot(vec![message.clone()]));
    let lines = render_all_with(&mut hidden, 40, &theme, RenderOptions::default());
    assert_eq!(
        lines_to_text(&lines),
        "▸ Thought (3 chars): hmm · Ctrl+T\n\nhello bold"
    );

    let mut visible = Transcript::from_snapshot(&snapshot(vec![message]));
    let lines = render_all_with(
        &mut visible,
        40,
        &theme,
        RenderOptions {
            thinking_visible: true,
            tools_expanded: false,
            ..Default::default()
        },
    );
    assert_eq!(lines_to_text(&lines), "▸ hmm\n\nhello bold");
    assert_eq!(lines[0].spans[0].content.as_ref(), "▸ ");
    assert_eq!(lines[0].spans[0].style, theme.thinking);
    assert_eq!(lines[0].spans[1].style, theme.thinking);
    assert!(lines[1].spans.is_empty());

    let mut thinking_only = Transcript::from_snapshot(&snapshot(vec![
        Message::assistant(vec![thinking_block("secret")]),
        Message::user("after"),
    ]));
    let lines = render_all_with(&mut thinking_only, 40, &theme, RenderOptions::default());
    assert_eq!(
        lines_to_text(&lines),
        "▸ Thought (6 chars): secret · Ctrl+T\n\n› after"
    );
    let lines = render_all_with(
        &mut thinking_only,
        40,
        &theme,
        RenderOptions {
            thinking_visible: true,
            tools_expanded: false,
            ..Default::default()
        },
    );
    assert_eq!(lines_to_text(&lines), "▸ secret\n\n› after");

    let mut wrapped =
        Transcript::from_snapshot(&snapshot(vec![Message::assistant(vec![thinking_block(
            "one two three four",
        )])]));
    let lines = render_all_with(
        &mut wrapped,
        10,
        &theme,
        RenderOptions {
            thinking_visible: true,
            tools_expanded: false,
            ..Default::default()
        },
    );
    assert_eq!(lines_to_text(&lines), "▸ one two\n  three\n  four");
    assert_fits(&lines, 10);
}

#[test]
fn tool_cell_renders_markers_output_errors_and_truncation() {
    let theme = Theme::dark();
    let options = RenderOptions::default();

    let mut transcript = Transcript::new();
    transcript.apply_event(&tool_start("c1", "bash", bash_args("echo hi")));
    let lines = render_all_with(&mut transcript, 40, &theme, options);
    assert_eq!(lines_to_text(&lines), "⠋ bash {\"command\":\"echo hi\"}");
    assert_eq!(lines[0].spans[0].style, theme.dim);

    transcript.apply_event(&stdout_update("c1", "line1\nline2\n"));
    let lines = render_all_with(&mut transcript, 40, &theme, options);
    assert_eq!(
        lines_to_text(&lines),
        "⠋ bash {\"command\":\"echo hi\"}\n  line1\n  line2"
    );

    transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("ok"),
        false,
        None,
        None,
        None,
    ));
    let lines = render_all_with(&mut transcript, 40, &theme, options);
    assert_eq!(
        lines_to_text(&lines),
        "✓ bash {\"command\":\"echo hi\"}\n  ok"
    );
    assert_eq!(lines[0].spans[0].style, theme.success);

    let mut failing = Transcript::new();
    failing.apply_event(&tool_start(
        "c2",
        "read",
        serde_json::json!({"path": "a.rs"}),
    ));
    failing.apply_event(&tool_end(
        "c2",
        "read",
        ToolResult::error("bad"),
        true,
        None,
        Some(7),
        None,
    ));
    let lines = render_all_with(&mut failing, 40, &theme, options);
    assert_eq!(
        lines_to_text(&lines),
        "✗ read {\"path\":\"a.rs\"}\n  error: bad\n  error · 7 ms"
    );
    assert_eq!(lines[0].spans[0].style, theme.error);

    let mut truncated = Transcript::new();
    truncated.apply_event(&tool_start("c3", "bash", bash_args("cmd")));
    truncated.apply_event(&tool_end(
        "c3",
        "bash",
        ToolResult::text("ok"),
        false,
        None,
        None,
        Some(truncated_output()),
    ));
    let lines = render_all_with(&mut truncated, 40, &theme, options);
    assert_eq!(
        lines_to_text(&lines),
        "✓ bash {\"command\":\"cmd\"}\n  ok\n  … output truncated (4096 bytes; Alt+I\n  to inspect)"
    );

    let mut orphan = Transcript::new();
    orphan.apply_event(&tool_end(
        "c4",
        "mystery",
        ToolResult::text("found"),
        false,
        None,
        None,
        None,
    ));
    let lines = render_all_with(&mut orphan, 40, &theme, options);
    assert_eq!(lines_to_text(&lines), "✓ mystery\n  found");
}

#[test]
fn tool_cell_collapsed_expanded_and_widths_fit() {
    let theme = Theme::dark();
    let output = (1..=10)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let message = Message::assistant(vec![tool_call("c1", "bash", bash_args("run"))]);
    let sn = snapshot(vec![
        message,
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block(&output)],
            false,
        )]),
    ]);

    let mut collapsed = Transcript::from_snapshot(&sn);
    let lines = render_all_with(&mut collapsed, 40, &theme, RenderOptions::default());
    // Header + 4 collapsed lines + wrapped expand notice at width 40.
    assert_eq!(lines.len(), 7);
    assert!(
        lines_to_text(&lines)
            .replace("\n  ", " ")
            .contains("… 6 more lines (click or Ctrl+O to expand)")
    );
    assert_eq!(lines[0].spans[0].content.as_ref(), "✓ ");

    let mut expanded = Transcript::from_snapshot(&sn);
    let lines = render_all_with(
        &mut expanded,
        40,
        &theme,
        RenderOptions {
            tools_expanded: true,
            thinking_visible: false,
            ..Default::default()
        },
    );
    assert_eq!(lines.len(), 11);
    assert!(!lines_to_text(&lines).contains("more lines"));

    for width in [1, 2, 3, 4, 10, 20] {
        let mut narrow = Transcript::new();
        narrow.apply_event(&tool_start(
            "c1",
            "bash",
            bash_args("a very long command line that wraps"),
        ));
        narrow.apply_event(&stdout_update(
            "c1",
            "output line that is also long enough to wrap",
        ));
        narrow.apply_event(&tool_end(
            "c1",
            "bash",
            ToolResult::text("final output with several words"),
            false,
            None,
            Some(9),
            None,
        ));
        let lines = render_all_with(&mut narrow, width, &theme, RenderOptions::default());
        assert_fits(&lines, width);
    }
}

#[test]
fn summary_cells_render_dim_headers_and_markdown() {
    let theme = Theme::dark();
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::user("[compaction summary]\n# Plan\nbody"),
        Message::user("[branch summary]\nold branch"),
    ]));
    let lines = render_all_with(&mut transcript, 40, &theme, RenderOptions::default());
    assert_eq!(
        lines_to_text(&lines),
        "── compaction summary ──\nPlan\n\nbody\n\n── branch summary ──\nold branch"
    );
    assert_eq!(lines[0].spans[0].style, theme.dim);
    assert_eq!(
        lines[0].spans[0].content.as_ref(),
        "── compaction summary ──"
    );
    let header_line = lines
        .iter()
        .find(|line| line_text(line) == "── branch summary ──")
        .expect("branch header");
    assert_eq!(header_line.spans[0].style, theme.dim);

    let mut narrow =
        Transcript::from_snapshot(&snapshot(vec![Message::user("[compaction summary]")]));
    let lines = render_all_with(&mut narrow, 10, &theme, RenderOptions::default());
    assert_fits(&lines, 10);
    assert!(lines_to_text(&lines).contains("──"));
}

#[test]
fn notice_levels_use_theme_styles_and_wrap() {
    let theme = Theme::dark();
    let mut transcript = Transcript::new();
    transcript.apply_event(&SessionEvent::RetryStart {
        attempt: 1,
        delay_ms: 100,
        reason: LoomError::new(ErrorKind::Network, "boom"),
        status_code: None,
        provider_code: None,
    });
    transcript.apply_event(&SessionEvent::RetryEnd {
        attempt: 1,
        outcome: loom_app_client::RetryOutcome::Succeeded,
    });
    transcript.apply_event(&SessionEvent::CompactionStart {
        trigger: CompactionTrigger::Manual,
    });
    transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Failed,
        error: Some(LoomError::new(ErrorKind::Upstream, "x")),
        context: None,
        tokens_before: None,
        summary: None,
    });
    let lines = render_all_with(&mut transcript, 60, &theme, RenderOptions::default());
    assert_eq!(lines_to_text(&lines), "── compaction failed: x ──");
    let notice_lines: Vec<_> = lines.iter().filter(|line| !line.spans.is_empty()).collect();
    assert_eq!(notice_lines.len(), 1);
    assert_eq!(notice_lines[0].spans[0].style, theme.error);
    assert_eq!(notice_lines[0].style, theme.error);

    let mut wrapped = Transcript::new();
    wrapped.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Failed,
        error: Some(LoomError::new(
            ErrorKind::Network,
            "this message wraps around the width",
        )),
        context: None,
        tokens_before: None,
        summary: None,
    });
    let lines = render_all_with(&mut wrapped, 20, &theme, RenderOptions::default());
    assert!(lines.len() > 1);
    assert_fits(&lines, 20);
    for line in &lines {
        assert_eq!(line.spans[0].style, theme.error);
    }
}

#[test]
fn error_cell_uses_error_prefix_and_wraps() {
    let theme = Theme::dark();
    let mut transcript = Transcript::new();
    transcript.apply_event(&SessionEvent::Error {
        error: LoomError::new(ErrorKind::Upstream, "hello world"),
        turn_id: None,
    });
    let lines = render_all_with(&mut transcript, 20, &theme, RenderOptions::default());
    let text = lines_to_text(&lines);
    assert!(text.contains("┃ [upstream]"), "{text}");
    assert!(text.contains("retryable"), "{text}");
    assert!(text.contains("hello world"), "{text}");
    assert!(text.contains("→ transient"), "{text}");
    assert_eq!(lines[0].spans[0].content.as_ref(), "┃ ");
    assert_eq!(lines[0].spans[0].style, theme.error);
    assert_fits(&lines, 20);

    let mut unbroken = Transcript::new();
    unbroken.apply_event(&SessionEvent::Error {
        error: LoomError::new(ErrorKind::Session, "abcdefghij"),
        turn_id: None,
    });
    let lines = render_all_with(&mut unbroken, 12, &theme, RenderOptions::default());
    assert_eq!(lines_to_text(&lines), "┃ [session]\n┃ abcdefghij");
    assert_fits(&lines, 12);
}

#[test]
fn separators_skip_empty_cells_without_leading_or_trailing_blanks() {
    let theme = Theme::dark();
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::assistant(vec![]),
        Message::user("first"),
        Message::assistant(vec![thinking_block("secret")]),
        Message::user("   "),
        Message::user("second"),
    ]));
    let lines = render_all_with(&mut transcript, 40, &theme, RenderOptions::default());
    assert_eq!(
        lines_to_text(&lines),
        "› first\n\n▸ Thought (6 chars): secret · Ctrl+T\n\n› second"
    );
    assert_eq!(lines.len(), 5);

    let lines = render_all_with(
        &mut transcript,
        40,
        &theme,
        RenderOptions {
            thinking_visible: true,
            tools_expanded: false,
            ..Default::default()
        },
    );
    assert_eq!(lines_to_text(&lines), "› first\n\n▸ secret\n\n› second");
}

#[test]
fn cjk_long_lines_and_zero_width_fit_width() {
    let theme = Theme::dark();
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![Message::new(
        Role::User,
        vec![text_block("你好世界你好世界")],
    )]));
    let lines = render_all_with(&mut transcript, 8, &theme, RenderOptions::default());
    assert_eq!(lines_to_text(&lines), "› 你好世\n  界你好\n  世界");
    assert_fits(&lines, 8);

    let mut markdown =
        Transcript::from_snapshot(&snapshot(vec![Message::assistant(vec![text_block(
            "你好世界你好世界",
        )])]));
    let lines = render_all_with(&mut markdown, 10, &theme, RenderOptions::default());
    assert_eq!(lines.len(), 2);
    assert_fits(&lines, 10);

    let mut zero = Transcript::from_snapshot(&snapshot(vec![Message::user("abc")]));
    let lines = render_all_with(&mut zero, 0, &theme, RenderOptions::default());
    assert_eq!(lines_to_text(&lines), "›\na\nb\nc");
    assert_fits(&lines, 1);
    assert_eq!(zero.viewport_width(), 1);

    let mut long = Transcript::new();
    long.apply_event(&message_end(
        "m1",
        Message::assistant(vec![text_block(
            "averyveryverylongwordwithoutspaces and some normal words too",
        )]),
    ));
    for width in [10, 20, 40] {
        let lines = render_all_with(&mut long, width, &theme, RenderOptions::default());
        assert!(max_line_width(&lines) <= width);
        assert_fits(&lines, width);
    }
}

fn transcript_with_users(count: usize) -> Transcript {
    let mut transcript = Transcript::new();
    for index in 0..count {
        transcript.apply_event(&message_end(
            &format!("u{index}"),
            Message::user(format!("m{index}")),
        ));
    }
    transcript
}

#[test]
fn follow_tail_and_scroll_up_down_clamp_to_document() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = transcript_with_users(10);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m7\n\n› m8\n\n› m9");
    assert!(transcript.is_following());
    assert_eq!(transcript.viewport_total(), 19);
    assert_eq!(transcript.viewport_offset(), 14);
    assert_eq!(transcript.viewport_width(), 30);
    assert_eq!(transcript.viewport_height(), 5);

    transcript.scroll_up(2);
    assert!(!transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 12);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m6\n\n› m7\n\n› m8");

    transcript.scroll_up(100);
    assert_eq!(transcript.viewport_offset(), 0);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m0\n\n› m1\n\n› m2");

    transcript.scroll_down(2);
    assert!(!transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 2);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m1\n\n› m2\n\n› m3");

    transcript.scroll_down(100);
    assert!(transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 14);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m7\n\n› m8\n\n› m9");

    transcript.scroll_up(0);
    assert!(transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 14);
}

#[test]
fn scroll_top_bottom_and_unseen_marker() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = transcript_with_users(10);
    transcript.render_visible(30, 5, &theme, options);

    transcript.scroll_top();
    assert!(!transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 0);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m0\n\n› m1\n\n› m2");
    assert!(!transcript.has_unseen_output());

    // No-op events do not mark output unseen while scrolled up.
    assert!(!transcript.apply_event(&SessionEvent::AgentStart));
    assert!(!transcript.has_unseen_output());

    assert!(user_prompt(&mut transcript, "u10", Message::user("m10")));
    assert!(transcript.has_unseen_output());
    assert_eq!(transcript.viewport_offset(), 0);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m0\n\n› m1\n\n› m2");
    assert_eq!(transcript.viewport_total(), 21);
    assert_eq!(transcript.viewport_offset(), 0);
    assert!(transcript.has_unseen_output());

    transcript.scroll_down(5);
    assert!(!transcript.is_following());
    assert!(transcript.has_unseen_output());
    assert_eq!(transcript.viewport_offset(), 5);

    transcript.scroll_bottom();
    assert!(transcript.is_following());
    assert!(!transcript.has_unseen_output());
    assert_eq!(transcript.viewport_offset(), 16);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m8\n\n› m9\n\n› m10");

    // Appending while following does not set the unseen marker.
    assert!(user_prompt(&mut transcript, "u11", Message::user("m11")));
    assert!(transcript.is_following());
    assert!(!transcript.has_unseen_output());
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m9\n\n› m10\n\n› m11");
}

#[test]
fn scrolling_before_render_is_conservative() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = transcript_with_users(10);
    transcript.scroll_up(3);
    assert!(!transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 0);
    let lines = transcript.render_visible(30, 5, &theme, options);
    assert_eq!(lines_to_text(&lines), "› m0\n\n› m1\n\n› m2");

    let mut empty = Transcript::new();
    empty.scroll_up(2);
    assert!(!empty.is_following());
    assert_eq!(empty.viewport_offset(), 0);
    empty.scroll_down(1);
    assert!(empty.is_following());
}

#[test]
fn resizing_viewport_clamps_without_jumping_to_tail() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = transcript_with_users(10);

    transcript.render_visible(30, 5, &theme, options);
    assert_eq!(transcript.viewport_offset(), 14);
    transcript.render_visible(30, 8, &theme, options);
    assert_eq!(transcript.viewport_offset(), 11);
    assert_eq!(transcript.render_visible(30, 8, &theme, options).len(), 8);
    let all = transcript.render_visible(30, 25, &theme, options);
    assert_eq!(transcript.viewport_offset(), 0);
    assert_eq!(all.len(), 19);

    transcript.render_visible(30, 5, &theme, options);
    assert_eq!(transcript.viewport_offset(), 14);
    transcript.scroll_up(5);
    assert_eq!(transcript.viewport_offset(), 9);
    transcript.render_visible(30, 5, &theme, options);
    assert_eq!(transcript.viewport_offset(), 9);

    transcript.render_visible(30, 15, &theme, options);
    assert!(!transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 4);
    transcript.render_visible(30, 25, &theme, options);
    assert!(!transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 0);
    transcript.scroll_down(1);
    assert!(transcript.is_following());
    assert_eq!(transcript.viewport_offset(), 0);
    transcript.render_visible(30, 5, &theme, options);
    assert_eq!(transcript.viewport_offset(), 14);
}

#[test]
fn resizing_viewport_while_following_stays_pinned_to_bottom() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new();
    for i in 0..12 {
        user_prompt(
            &mut transcript,
            &format!("u{i}"),
            Message::user(format!(
                "message {i} with enough words to rewrap across narrow widths"
            )),
        );
    }

    let lines = transcript.render_visible(80, 6, &theme, options);
    assert!(transcript.is_following());
    assert_eq!(
        transcript.viewport_offset(),
        transcript.viewport_total().saturating_sub(6)
    );
    assert!(lines_to_text(&lines).contains("message 11"));

    // Narrower and shorter viewport increases wrapped line count.
    let lines = transcript.render_visible(20, 4, &theme, options);
    assert!(transcript.is_following());
    assert_eq!(
        transcript.viewport_offset(),
        transcript.viewport_total().saturating_sub(4)
    );
    assert!(lines_to_text(&lines).contains("widths"));

    // Wider and taller viewport decreases wrapped line count.
    let lines = transcript.render_visible(100, 10, &theme, options);
    assert!(transcript.is_following());
    assert_eq!(
        transcript.viewport_offset(),
        transcript.viewport_total().saturating_sub(10)
    );
    assert!(lines_to_text(&lines).contains("message 11"));
}

#[test]
fn cached_cells_are_not_rerendered_until_mutated() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new();
    user_prompt(&mut transcript, "u1", Message::user("hi"));
    transcript.apply_event(&message_start("a1", Role::Assistant));
    transcript.apply_event(&text_delta("a1", 0, "one"));
    transcript.apply_event(&message_end(
        "a1",
        Message::assistant(vec![text_block("one")]),
    ));
    transcript.apply_event(&tool_start("c1", "bash", bash_args("ls")));
    assert_eq!(transcript.cells().len(), 3);

    let lines = transcript.render_visible(40, 100, &theme, options);
    let first_text = lines_to_text(&lines);
    for cell in transcript.cells() {
        assert_eq!(cell.render_count(), 1);
    }
    let lines = transcript.render_visible(40, 100, &theme, options);
    assert_eq!(lines_to_text(&lines), first_text);
    for cell in transcript.cells() {
        assert_eq!(cell.render_count(), 1);
    }

    let tool_revision = transcript.cells()[2].revision();
    transcript.apply_event(&stdout_update("c1", "changed"));
    assert!(transcript.cells()[2].revision() > tool_revision);
    let lines = transcript.render_visible(40, 100, &theme, options);
    assert_ne!(lines_to_text(&lines), first_text);
    assert_eq!(transcript.cells()[0].render_count(), 1);
    assert_eq!(transcript.cells()[1].render_count(), 1);
    assert_eq!(transcript.cells()[2].render_count(), 2);

    transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("ok"),
        false,
        None,
        None,
        None,
    ));
    let lines = transcript.render_visible(40, 100, &theme, options);
    assert!(lines_to_text(&lines).contains("ok"));
    assert_eq!(transcript.cells()[0].render_count(), 1);
    assert_eq!(transcript.cells()[1].render_count(), 1);
    assert_eq!(transcript.cells()[2].render_count(), 3);
}

#[test]
fn streaming_deltas_invalidate_only_the_assistant_cell() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new();
    user_prompt(&mut transcript, "u1", Message::user("prompt"));
    transcript.apply_event(&message_start("a1", Role::Assistant));
    transcript.apply_event(&text_delta("a1", 0, "one"));
    let lines = transcript.render_visible(40, 100, &theme, options);
    assert!(lines_to_text(&lines).contains("one"));
    assert_eq!(transcript.cells()[0].render_count(), 1);
    assert_eq!(transcript.cells()[1].render_count(), 1);
    let revision = transcript.cells()[1].revision();

    transcript.apply_event(&text_delta("a1", 0, " two"));
    assert!(transcript.cells()[1].revision() > revision);
    let lines = transcript.render_visible(40, 100, &theme, options);
    assert!(lines_to_text(&lines).contains("one two"));
    assert_eq!(transcript.cells()[0].render_count(), 1);
    assert_eq!(transcript.cells()[1].render_count(), 2);
}

#[test]
fn option_toggles_change_lines_and_rerender() {
    let theme = Theme::dark();
    let output = (1..=10)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::assistant(vec![thinking_block("secret"), text_block("answer")]),
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block(&output)],
            false,
        )]),
    ]));
    // The orphan tool result creates a Done tool cell.
    let tool_line_count = |lines: &[ratatui::text::Line<'static>]| {
        lines
            .iter()
            .filter(|line| line_text(line).starts_with("✓ ") || line_text(line).starts_with("  "))
            .count()
    };

    let default_lines = transcript.render_visible(40, 100, &theme, RenderOptions::default());
    assert!(lines_to_text(&default_lines).contains("Thought (6 chars): secret · Ctrl+T"));
    let collapsed_count = tool_line_count(&default_lines);
    assert_eq!(transcript.cells()[0].render_count(), 1);
    assert_eq!(transcript.cells()[1].render_count(), 1);

    let thinking_lines = transcript.render_visible(
        40,
        100,
        &theme,
        RenderOptions {
            thinking_visible: true,
            tools_expanded: false,
            ..Default::default()
        },
    );
    assert!(lines_to_text(&thinking_lines).contains("▸ secret"));
    assert_eq!(transcript.cells()[0].render_count(), 2);
    assert_eq!(transcript.cells()[1].render_count(), 2);

    let expanded_lines = transcript.render_visible(
        40,
        100,
        &theme,
        RenderOptions {
            thinking_visible: false,
            tools_expanded: true,
            ..Default::default()
        },
    );
    assert!(lines_to_text(&expanded_lines).contains("Thought (6 chars): secret · Ctrl+T"));
    assert!(tool_line_count(&expanded_lines) > collapsed_count);
    assert_eq!(transcript.cells()[0].render_count(), 3);
    assert_eq!(transcript.cells()[1].render_count(), 3);

    let again = transcript.render_visible(40, 100, &theme, RenderOptions::default());
    assert_eq!(lines_to_text(&again), lines_to_text(&default_lines));
    assert_eq!(transcript.cells()[0].render_count(), 4);
    assert_eq!(transcript.cells()[1].render_count(), 4);
}

#[test]
fn width_and_theme_changes_reflow_and_restyle() {
    let dark = Theme::dark();
    let light = Theme::light();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new();
    user_prompt(
        &mut transcript,
        "u1",
        Message::user("a user prompt that wraps across several narrow lines"),
    );

    let wide = transcript.render_visible(80, 100, &dark, options);
    assert_eq!(wide.len(), 1);
    assert_eq!(transcript.cells()[0].render_count(), 1);

    let narrow = transcript.render_visible(20, 100, &dark, options);
    assert!(narrow.len() > 1);
    assert_fits(&narrow, 20);
    assert_eq!(transcript.cells()[0].render_count(), 2);
    let narrow_again = transcript.render_visible(20, 100, &dark, options);
    assert_eq!(lines_to_text(&narrow_again), lines_to_text(&narrow));
    assert_eq!(transcript.cells()[0].render_count(), 2);

    assert_eq!(wide[0].spans[0].style, dark.user);
    let lit = transcript.render_visible(20, 100, &light, options);
    assert_eq!(transcript.cells()[0].render_count(), 3);
    assert_eq!(lit[0].spans[0].style, light.user);
    assert_ne!(lit[0].spans[0].style, narrow[0].spans[0].style);
    assert_fits(&lit, 20);
}
