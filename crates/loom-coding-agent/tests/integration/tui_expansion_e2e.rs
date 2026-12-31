use std::time::Duration;

use crate::tui_support::{PtyChild, PtyHarness};

fn find_text_position(screen: &str, needle: &str) -> Option<(u16, u16)> {
    for (row, line) in screen.lines().enumerate() {
        if let Some(index) = line.find(needle) {
            let column = line[..index].chars().count();
            return Some((row as u16, column as u16));
        }
    }
    None
}

fn decode_base64(input: &str) -> Option<String> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|byte| *byte != b'=').collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut buffer = 0_u32;
        for &byte in chunk {
            buffer = (buffer << 6) | u32::from(value(byte)?);
        }
        match chunk.len() {
            4 => {
                out.push((buffer >> 16) as u8);
                out.push((buffer >> 8) as u8);
                out.push(buffer as u8);
            }
            3 => {
                buffer <<= 6;
                out.push((buffer >> 16) as u8);
                out.push((buffer >> 8) as u8);
            }
            2 => {
                buffer <<= 12;
                out.push((buffer >> 16) as u8);
            }
            _ => return None,
        }
    }
    String::from_utf8(out).ok()
}

fn osc52_payloads(raw: &str) -> Vec<String> {
    const PREFIX: &str = "\x1b]52;c;";
    let mut payloads = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find(PREFIX) {
        let after = &rest[start + PREFIX.len()..];
        let Some(end) = after.find('\x07') else {
            break;
        };
        payloads.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    payloads
}

#[tokio::test]
async fn multi_workspace_tabs_create_switch_close_and_quit() {
    let (harness, _server) = PtyHarness::new("TAB_PROMPT_ANSWER").await;
    let sibling = harness.create_sibling_workspace("ws-two");
    assert!(sibling.is_dir(), "sibling workspace missing");
    let mut pty = PtyChild::spawn(
        &harness,
        &[
            "--ui-mode",
            "fullscreen",
            "--workspace",
            ".",
            "--workspace",
            "../ws-two",
        ],
    );

    pty.wait_for_screen("mock-model");
    pty.wait_until("two-tab bar with both connection labels", |screen| {
        let top = screen.lines().next().unwrap_or("");
        top.contains(" @ . ") && top.contains(" @ ws-two ") && top.matches(" │ ").count() == 1
    });

    // Submit in the first tab and wait for the mock answer.
    pty.send(b"hello tab one\r");
    pty.wait_for_screen("TAB_PROMPT_ANSWER");

    // Ctrl+N opens a new session on the active connection as a third tab and
    // makes it active, so the previous transcript leaves the screen.
    pty.send(&[0x0e]);
    pty.wait_until("third tab active with empty transcript", |screen| {
        let top = screen.lines().next().unwrap_or("");
        top.matches(" │ ").count() == 2
            && top.contains(" @ . ")
            && top.contains(" @ ws-two ")
            && !screen.contains("TAB_PROMPT_ANSWER")
    });

    pty.send(b"gamma");
    pty.wait_for_screen("gamma");

    // Alt+Left moves to the previous tab (the ../ws-two connection session).
    pty.send(b"\x1b[1;3D");
    pty.wait_until("previous tab active with empty composer", |screen| {
        !screen.contains("gamma")
    });
    pty.send(b"delta");
    pty.wait_for_screen("delta");

    // Alt+Right moves back to the third tab, restoring its composer text.
    pty.send(b"\x1b[1;3C");
    pty.wait_until("third tab composer restored", |screen| {
        screen.contains("gamma") && !screen.contains("delta")
    });

    // Alt+Right again wraps to the first tab with its own transcript.
    pty.send(b"\x1b[1;3C");
    pty.wait_until("first tab transcript restored", |screen| {
        screen.contains("TAB_PROMPT_ANSWER")
            && !screen.contains("gamma")
            && !screen.contains("delta")
    });

    // Alt+W closes the idle active tab and updates the tab bar.
    pty.send(b"\x1bw");
    pty.wait_until("idle tab closed and next tab active", |screen| {
        let top = screen.lines().next().unwrap_or("");
        top.matches(" │ ").count() == 1
            && screen.contains("delta")
            && !screen.contains("TAB_PROMPT_ANSWER")
    });

    // Clear the active tab's composer draft so Ctrl+D exits instead of
    // forward-deleting inside the composer.
    pty.send(&[0x15]);
    pty.wait_until("active tab composer cleared before quit", |screen| {
        !screen.contains("delta")
    });
    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
    let raw = pty.raw_text();
    assert!(
        raw.contains("\x1b[?1049h"),
        "fullscreen did not enter alt screen"
    );
    assert!(
        raw.contains("\x1b[?1049l"),
        "fullscreen did not leave alt screen"
    );
}

#[tokio::test]
async fn close_running_tab_confirmation_escape_keeps_and_confirm_cancels() {
    let (harness, _server) =
        PtyHarness::new_delayed("SLOW_TAB_ANSWER", Duration::from_millis(1200)).await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.send(b"slow tab prompt\r");
    pty.wait_for_screen("working");

    pty.send(b"\x1bw");
    pty.wait_for_screen("Close tab");
    pty.wait_for_screen("Cancel run and close");
    pty.wait_for_screen("Leave running");

    // Escape keeps the tab and lets the running turn finish.
    pty.send(&[0x1b]);
    pty.wait_for_screen_absent("Cancel run and close");
    pty.wait_for_screen_absent("Leave running");
    pty.wait_for_screen("SLOW_TAB_ANSWER");
    pty.wait_for_idle();

    // A second running turn: the default choice cancels and closes the tab,
    // which is the only tab so the TUI exits cleanly.
    pty.send(b"slow tab prompt two\r");
    pty.wait_for_screen("working");
    pty.send(b"\x1bw");
    pty.wait_for_screen("Close tab");
    pty.wait_for_screen("Cancel run and close");
    pty.send(b"\r");
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
}

#[tokio::test]
async fn mouse_selection_copy_emits_osc52_in_fullscreen_and_not_inline() {
    let ui_extra = "mouse = \"on\"\ncopy_on_select = true";
    let (harness, _server) =
        PtyHarness::new_with_notifications("CLIPBOARDTARGET", Duration::ZERO, ui_extra).await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();

    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );
    pty.wait_for_screen("mock-model");
    pty.wait_for_raw("\x1b[?1000h");
    pty.wait_for_raw("\x1b[?1006h");

    pty.send(b"copy prompt\r");
    pty.wait_for_screen("CLIPBOARDTARGET");
    pty.wait_for_idle();

    let screen = pty.screen_text();
    let (row, column) =
        find_text_position(&screen, "CLIPBOARDTARGET").expect("target word on screen");
    let end_column = column + u16::try_from("CLIPBOARDTARGET".len()).unwrap();
    // SGR reports 1-based row/column and an exclusive end maps to the cell
    // after the last character.
    let start = format!("\x1b[<0;{};{}M", column + 1, row + 1);
    let drag = format!("\x1b[<32;{};{}M", end_column + 1, row + 1);
    let release = format!("\x1b[<0;{};{}m", end_column + 1, row + 1);
    pty.send(start.as_bytes());
    pty.send(drag.as_bytes());
    pty.send(release.as_bytes());

    pty.wait_for_raw("\x1b]52;c;");
    let raw = pty.raw_text();
    let payloads = osc52_payloads(&raw);
    assert_eq!(payloads.len(), 1, "expected one OSC 52 payload:\n{raw}");
    let decoded = decode_base64(&payloads[0]).expect("valid base64 payload");
    assert_eq!(decoded, "CLIPBOARDTARGET");
    pty.wait_for_screen("copied to clipboard");

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "loom exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
    let raw = pty.raw_text();
    assert!(
        raw.contains("\x1b[?1000l"),
        "fullscreen exit did not disable mouse capture:\n{raw}"
    );
    assert!(
        raw.contains("\x1b[?1006l"),
        "fullscreen exit did not disable SGR mouse reporting:\n{raw}"
    );

    // The same configuration must leave inline mode without mouse capture.
    let mut inline = PtyChild::spawn(
        &harness,
        &["--ui-mode", "inline", "--workspace", &workspace_arg],
    );
    inline.wait_for_screen("mock-model");
    inline.wait_for_raw("\x1b[?2004h");
    let raw = inline.raw_text();
    assert!(
        !raw.contains("?1000") && !raw.contains("?1002") && !raw.contains("?1006"),
        "inline mode must not enable mouse capture:\n{raw}"
    );
    inline.send(&[0x04]);
    let status = inline.wait_for_exit();
    assert!(
        status.success(),
        "inline loom exited with {status:?}\nraw tail:\n{}",
        inline.raw_text()
    );
    let raw = inline.raw_text();
    assert!(
        !raw.contains("?1000") && !raw.contains("?1006"),
        "inline mode must not emit mouse reporting sequences:\n{raw}"
    );
}

#[tokio::test]
async fn vim_mode_edits_in_insert_and_submits_from_normal() {
    let (harness, _server) =
        PtyHarness::new_with_notifications("VIM_ANSWER", Duration::ZERO, "vim = true").await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );

    pty.wait_for_screen("mock-model");
    pty.wait_for_screen("NORMAL");

    // A plain Normal-mode character key must not insert text or submit.
    pty.send(b"x");
    pty.drain(Duration::from_millis(200));
    assert!(pty.screen_text().contains("NORMAL"));
    assert!(!pty.screen_text().contains("VIM_ANSWER"));

    pty.send(b"i");
    pty.wait_for_screen("INSERT");
    pty.send(b"hello vim");
    pty.wait_for_screen("hello vim");
    pty.send(&[0x1b]);
    pty.wait_until("insert mode exits on escape", |screen| {
        screen.contains("NORMAL") && !screen.contains("INSERT")
    });

    // Normal-mode Enter submits the composer.
    pty.send(b"\r");
    pty.wait_for_screen("VIM_ANSWER");
    let screen = pty.screen_text();
    assert!(screen.contains("hello vim"), "screen:\n{screen}");
    assert!(
        !screen.contains("xhello vim"),
        "Normal-mode x was inserted into the prompt:\n{screen}"
    );
    assert!(
        !pty.raw_text().contains("xhello vim"),
        "Normal-mode x reached the submitted prompt"
    );

    pty.send(&[0x04]);
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "vim session exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
}

#[tokio::test]
async fn configured_f6_keybinding_closes_tab() {
    let (harness, _server) = PtyHarness::new_with_notifications(
        "UNUSED_F6_ANSWER",
        Duration::ZERO,
        "[ui.keymap.global]\nclose_tab = \"F6\"",
    )
    .await;
    let workspace_arg = harness.workspace.to_str().unwrap().to_string();
    let mut pty = PtyChild::spawn(
        &harness,
        &["--ui-mode", "fullscreen", "--workspace", &workspace_arg],
    );
    pty.wait_for_screen("mock-model");

    // The override replaces the default Alt+W binding.
    pty.send(b"\x1bw");
    pty.drain(Duration::from_millis(200));
    assert!(
        pty.is_running(),
        "Alt+W closed the tab after close_tab was rebound to F6"
    );

    pty.send(b"\x1b[17~");
    let status = pty.wait_for_exit();
    assert!(
        status.success(),
        "F6 close exited with {status:?}\nraw tail:\n{}",
        pty.raw_text()
    );
}
