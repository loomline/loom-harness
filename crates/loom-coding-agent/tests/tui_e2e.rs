mod tui_support;

use std::time::Duration;

use tui_support::{PtyChild, PtyHarness};

#[tokio::test]
async fn tui_renders_answers_prompt_and_restores_terminal_on_quit() {
    let (harness, _server) = PtyHarness::new("PTY_ANSWER_OK").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    // Initial frame renders the footer with the configured model.
    pty.wait_for_screen("mock-model");

    pty.send(b"hello from pty\r");
    pty.wait_for_screen("PTY_ANSWER_OK");

    // Ctrl+D quits from the composer.
    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom exited with {status:?}\nraw tail:\n{}",
        String::from_utf8_lossy(&pty.raw)
    );
    let raw = String::from_utf8_lossy(&pty.raw);
    assert!(
        raw.contains("\x1b[?1049h"),
        "TUI did not enter the alternate screen"
    );
    assert!(
        raw.contains("\x1b[?1049l"),
        "TUI did not leave the alternate screen before exit"
    );
}

#[tokio::test]
async fn inline_tui_renders_prompt_and_response_without_alternate_screen() {
    let (harness, _server) = PtyHarness::new("INLINE_ANSWER_OK").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    pty.wait_for_screen("mock-model");
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "inline TUI must not enter the alternate screen"
    );
    assert!(
        pty.raw_text().contains("\x1b[?2004h"),
        "inline TUI must enable bracketed paste"
    );

    pty.send(b"hello inline\r");
    pty.wait_for_screen("INLINE_ANSWER_OK");
    let screen = pty.screen_text();
    assert!(screen.contains("hello inline"), "screen:\n{screen}");
    assert!(screen.contains("INLINE_ANSWER_OK"), "screen:\n{screen}");
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "inline TUI entered the alternate screen while rendering"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "inline TUI exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
    let raw = pty.raw_text();
    assert!(
        !raw.contains("\x1b[?1049h") && !raw.contains("\x1b[?1049l"),
        "inline TUI touched the alternate screen:\n{raw}"
    );
    assert!(
        raw.contains("\x1b[?2004l"),
        "inline TUI must disable bracketed paste on exit"
    );
    assert!(
        raw.contains("\x1b[?25h"),
        "inline TUI must restore cursor visibility on exit"
    );
}

#[tokio::test]
async fn inline_tui_scrolls_committed_history_into_scrollback() {
    let lines: Vec<String> = (0..36)
        .map(|index| format!("- SCROLL_LINE_{index:02}"))
        .collect();
    let answer = lines.join("\n");
    let (harness, _server) = PtyHarness::new(&answer).await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    pty.wait_for_screen("mock-model");
    pty.send(b"scrolling prompt\r");
    pty.wait_for_screen("SCROLL_LINE_35");
    // Wait for the turn to settle so the full assistant response commits from
    // the live streaming region into native terminal scrollback.
    pty.wait_for_idle();

    // The first committed rows leave the visible screen and stay in native
    // scrollback instead of being rewritten by the live region.
    assert!(
        !pty.screen_text().contains("SCROLL_LINE_00"),
        "first line should have scrolled off:\n{}",
        pty.screen_text()
    );
    assert!(
        pty.history_contains("SCROLL_LINE_00"),
        "committed history was not preserved in scrollback:\n{}",
        pty.screen_text()
    );
    assert!(
        pty.history_contains("scrolling prompt"),
        "user prompt was not preserved in scrollback"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "inline TUI exited with {status:?}");
    assert!(!pty.raw_text().contains("\x1b[?1049h"));
}

#[tokio::test]
async fn inline_tui_resize_keeps_history_and_redraws_live_region() {
    let (harness, _server) = PtyHarness::new("RESIZE_ANSWER_OK").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "inline", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"resize before\r");
    pty.wait_for_screen("RESIZE_ANSWER_OK");
    pty.wait_for_screen("compaction skipped");
    pty.wait_for_idle();

    pty.resize(18, 64);
    // Escape dismisses the completion palette so Enter submits the command.
    pty.send(b"/help\x1b\r");
    pty.wait_for_screen("Keybindings");
    assert!(
        pty.history_contains("RESIZE_ANSWER_OK"),
        "resize lost committed content:\n{}",
        pty.screen_text()
    );
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "resize switched out of inline mode"
    );

    pty.send(&[0x1b]);
    pty.wait_for_screen_absent("Keybindings");
    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "inline TUI exited with {status:?}");
}

#[tokio::test]
async fn display_command_switches_modes_and_preserves_session() {
    let (harness, _server) = PtyHarness::new("MODE_SWITCH_ANSWER").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "inline", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"switch prompt\r");
    pty.wait_for_screen("MODE_SWITCH_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.wait_for_idle();
    let initial_raw = pty.raw_text();
    assert!(
        !initial_raw.contains("\x1b[?1049h") && !initial_raw.contains("\x1b[?1049l"),
        "inline session touched the alternate screen:\n{initial_raw}"
    );

    pty.send(b"/display fullscreen\r");
    pty.wait_for_raw("\x1b[?1049h");
    pty.wait_for_screen("MODE_SWITCH_ANSWER");

    pty.send(b"/display inline\r");
    pty.wait_for_raw("\x1b[?1049l");
    pty.wait_for_screen("MODE_SWITCH_ANSWER");
    let screen = pty.screen_text();
    assert!(screen.contains("switch prompt"), "screen:\n{screen}");
    assert!(pty.history_contains("switch prompt"));

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "mode-switch session exited with {status:?}"
    );
    let raw = pty.raw_text();
    assert_eq!(
        raw.matches("\x1b[?1049h").count(),
        1,
        "expected one fullscreen transition:\n{raw}"
    );
    assert_eq!(
        raw.matches("\x1b[?1049l").count(),
        1,
        "expected one inline transition:\n{raw}"
    );
}

#[tokio::test]
async fn display_switch_is_blocked_during_active_turn() {
    let (harness, _server) =
        PtyHarness::new_delayed("SLOW_ANSWER", Duration::from_millis(700)).await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--workspace", &workspace_arg]);

    pty.wait_for_screen("mock-model");
    pty.send(b"slow prompt\r");
    pty.wait_for_screen("working");

    pty.send(b"/display fullscreen\r");
    pty.wait_for_screen("cannot switch display mode during a dialog or active turn");
    assert!(
        !pty.raw_text().contains("\x1b[?1049h"),
        "blocked switch must keep inline mode active"
    );

    pty.wait_for_screen("SLOW_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.wait_for_idle();
    pty.send(b"/display fullscreen\r");
    pty.wait_for_raw("\x1b[?1049h");

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "blocked-switch session exited with {status:?}"
    );
}

#[tokio::test]
async fn notifications_emit_osc_after_focus_lost_and_agent_end() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "NOTIFY_ANSWER",
        Duration::ZERO,
        "[ui.notifications]\nmethod = \"osc777\"\n",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.wait_for_raw("\x1b[?1004h");

    // Focus reporting enables delivery; a focus-lost report followed by a
    // normal completion emits OSC 777 outside synchronized frames.
    pty.send(b"\x1b[O");
    pty.send(b"notify prompt\r");
    pty.wait_for_screen("NOTIFY_ANSWER");
    pty.wait_for_raw("\x1b]777;notify;loom: ");
    pty.wait_for_raw("agent completed");

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "loom exited with {status:?}");
    let raw = pty.raw_text();
    assert!(
        raw.contains("\x1b[?1004l"),
        "focus reporting must be disabled on restore:\n{raw}"
    );
}

#[tokio::test]
async fn focused_terminal_suppresses_default_unfocused_notification() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "FOCUSED_ANSWER",
        Duration::ZERO,
        "[ui.notifications]\nmethod = \"osc777\"\n",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.wait_for_raw("\x1b[?1004h");
    pty.send(b"\x1b[I");
    pty.send(b"focused prompt\r");
    pty.wait_for_screen("FOCUSED_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.send(b"\x1b[I");
    // Give the runner a frame interval to process any queued notification.
    pty.drain(Duration::from_millis(200));
    assert!(
        !pty.raw_text().contains("\x1b]777;notify;"),
        "focused terminal must not notify:\n{}",
        pty.raw_text()
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "loom exited with {status:?}");
}

#[tokio::test]
async fn notifications_off_suppresses_sequences_and_focus_reporting() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "OFF_ANSWER",
        Duration::ZERO,
        "[ui.notifications]\nmode = \"off\"\ncondition = \"always\"\n",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"\x1b[O");
    pty.send(b"off prompt\r");
    pty.wait_for_screen("OFF_ANSWER");
    pty.wait_for_screen("compaction skipped");
    pty.drain(Duration::from_millis(200));
    let raw = pty.raw_text();
    assert!(
        !raw.contains("\x1b[?1004h") && !raw.contains("\x1b[?1004l"),
        "mode off must not enable focus reporting:\n{raw}"
    );
    assert!(
        !raw.contains("\x1b]777;notify;") && !raw.contains("\x1b]9;"),
        "mode off must not emit notifications:\n{raw}"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(status.success(), "loom exited with {status:?}");
    let raw = pty.raw_text();
    assert!(
        !raw.contains("\x1b[?1004"),
        "focus reporting touched:\n{raw}"
    );
}

#[tokio::test]
async fn repl_flag_stays_on_line_repl_in_a_terminal() {
    let (harness, _server) = PtyHarness::new("UNUSED_REPLY").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(&harness, &["--repl", "--workspace", &workspace_arg]);

    pty.wait_for_screen("model mock-model");
    pty.send(b"/quit\n");
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom --repl exited with {status:?}\nraw tail:\n{}",
        String::from_utf8_lossy(&pty.raw)
    );
    let raw = String::from_utf8_lossy(&pty.raw);
    assert!(
        !raw.contains("\x1b[?1049h"),
        "--repl must not enter the alternate screen"
    );
}
