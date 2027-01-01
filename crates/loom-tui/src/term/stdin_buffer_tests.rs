use super::*;

fn key(code: KeyCode, modifiers: KeyModifiers) -> RawTermEvent {
    RawTermEvent::Input(TermInput::Key(KeyStroke::new(code, modifiers)))
}

#[test]
fn esc_timeout_from_env_handles_local_ssh_and_override() {
    let env_with = |pairs: &[(&str, &str)]| {
        let map: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| {
            map.iter()
                .find(|(key, _)| key == k)
                .map(|(_, val)| val.clone())
        }
    };

    assert_eq!(
        esc_timeout_from_env(&env_with(&[])),
        DEFAULT_LOCAL_ESC_TIMEOUT
    );
    assert_eq!(
        esc_timeout_from_env(&env_with(&[("SSH_TTY", "/dev/pts/0")])),
        DEFAULT_SSH_ESC_TIMEOUT
    );
    assert_eq!(
        esc_timeout_from_env(&env_with(&[
            ("SSH_CONNECTION", "1 2 3 4"),
            ("LOOM_TUI_ESC_TIMEOUT", "42"),
        ])),
        Duration::from_millis(42)
    );
    assert_eq!(
        esc_timeout_from_env(&env_with(&[("LOOM_TUI_ESC_TIMEOUT", "invalid")])),
        DEFAULT_LOCAL_ESC_TIMEOUT
    );
}

#[test]
fn parses_kitty_csi_u_and_ignores_release_events() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let events = parser.push(
        b"\x1b[97;5u\x1b[13;2u\x1b[9;2u\x1b[13;1:2u\x1b[13;1:3u\x1b[65;5u\x1b[57364u",
        now,
    );
    assert_eq!(
        events,
        vec![
            key(KeyCode::Char('a'), KeyModifiers::CONTROL),
            key(KeyCode::Enter, KeyModifiers::SHIFT),
            key(KeyCode::BackTab, KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Char('a'), KeyModifiers::CONTROL),
            key(KeyCode::F(1), KeyModifiers::NONE),
        ]
    );
}

#[test]
fn parses_modify_other_keys_sequences() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let events = parser.push(b"\x1b[27;5;97~\x1b[27;2;13~\x1b[27;6;65~", now);
    assert_eq!(
        events,
        vec![
            key(KeyCode::Char('a'), KeyModifiers::CONTROL),
            key(KeyCode::Enter, KeyModifiers::SHIFT),
            key(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
        ]
    );
}

#[test]
fn parses_wezterm_double_esc_csi_u_quirk_without_extra_esc() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    // Arriving in one chunk.
    let events = parser.push(b"\x1b\x1b[27;1u\x1b\x1b[27;5u", now);
    assert_eq!(
        events,
        vec![
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Esc, KeyModifiers::CONTROL),
        ]
    );

    // Split right after the double ESC.
    assert!(parser.push(b"\x1b\x1b", now).is_empty());
    let events = parser.push(b"[27;1u", now);
    assert_eq!(events, vec![key(KeyCode::Esc, KeyModifiers::NONE)]);
}

#[test]
fn parses_standard_csi_ss3_and_swallows_stray_probe_replies() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let events = parser.push(
        b"\x1b[A\x1b[1;5C\x1b[3;2~\x1b[5~\x1b[6~\x1b[H\x1b[F\x1b[Z\x1b[I\x1b[O\
          \x1bOA\x1bOP\x1bOS\x1b[?62;1;2c\x1b[?1u\x1b[24;1R\x1b[R",
        now,
    );
    assert_eq!(
        events,
        vec![
            key(KeyCode::Up, KeyModifiers::NONE),
            key(KeyCode::Right, KeyModifiers::CONTROL),
            key(KeyCode::Delete, KeyModifiers::SHIFT),
            key(KeyCode::PageUp, KeyModifiers::NONE),
            key(KeyCode::PageDown, KeyModifiers::NONE),
            key(KeyCode::Home, KeyModifiers::NONE),
            key(KeyCode::End, KeyModifiers::NONE),
            key(KeyCode::BackTab, KeyModifiers::NONE),
            RawTermEvent::Input(TermInput::FocusGained),
            RawTermEvent::Input(TermInput::FocusLost),
            key(KeyCode::Up, KeyModifiers::NONE),
            key(KeyCode::F(1), KeyModifiers::NONE),
            key(KeyCode::F(4), KeyModifiers::NONE),
            key(KeyCode::F(3), KeyModifiers::NONE),
        ]
    );
}

#[test]
fn parses_sgr_mouse_and_drops_hover_motion() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let events = parser.push(
        b"\x1b[<0;10;5M\x1b[<0;10;5m\x1b[<32;11;5M\x1b[<35;12;5M\x1b[<64;2;3M\x1b[<81;2;3M",
        now,
    );
    assert_eq!(
        events,
        vec![
            RawTermEvent::Input(TermInput::Mouse(MouseInput {
                action: MouseAction::Down(MouseButton::Left),
                column: 9,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })),
            RawTermEvent::Input(TermInput::Mouse(MouseInput {
                action: MouseAction::Up(MouseButton::Left),
                column: 9,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })),
            RawTermEvent::Input(TermInput::Mouse(MouseInput {
                action: MouseAction::Drag(MouseButton::Left),
                column: 10,
                row: 4,
                modifiers: KeyModifiers::NONE,
            })),
            // Hover motion (35 = 32 | 3) is dropped.
            RawTermEvent::Input(TermInput::Mouse(MouseInput {
                action: MouseAction::ScrollUp,
                column: 1,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })),
            RawTermEvent::Input(TermInput::Mouse(MouseInput {
                action: MouseAction::ScrollDown,
                column: 1,
                row: 2,
                modifiers: KeyModifiers::CONTROL,
            })),
        ]
    );
}

#[test]
fn parses_bracketed_paste_across_chunks() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    assert!(parser.push(b"\x1b[200~hello \x1b[20", now).is_empty());
    assert!(parser.push(b"1", now).is_empty());
    let events = parser.push(b"~after", now);
    assert_eq!(
        events,
        vec![
            RawTermEvent::Input(TermInput::Paste("hello ".into())),
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            key(KeyCode::Char('f'), KeyModifiers::NONE),
            key(KeyCode::Char('t'), KeyModifiers::NONE),
            key(KeyCode::Char('e'), KeyModifiers::NONE),
            key(KeyCode::Char('r'), KeyModifiers::NONE),
        ]
    );
}

#[test]
fn parses_dec2031_color_scheme_and_osc_color_replies() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let events = parser.push(
        b"\x1b[?997;1n\x1b[?997;2n\x1b]10;rgb:ffff/0000/8080\x07\x1b]11;#12141a\x1b\\\x1b]4;2;rgb:0/f/0\x07",
        now,
    );
    assert_eq!(
        events,
        vec![
            RawTermEvent::ColorSchemeChanged(Background::Dark),
            RawTermEvent::ColorSchemeChanged(Background::Light),
            RawTermEvent::PaletteColor(OscColorReply::Foreground((0xff, 0x00, 0x80))),
            RawTermEvent::PaletteColor(OscColorReply::Background((0x12, 0x14, 0x1a))),
            RawTermEvent::PaletteColor(OscColorReply::Palette {
                index: 2,
                rgb: (0x00, 0xff, 0x00),
            }),
        ]
    );
}

#[test]
fn disambiguates_lone_esc_timeout_and_alt_key() {
    let mut parser = StdinParser::new(Duration::from_millis(20));
    let t0 = Instant::now();

    assert!(parser.push(b"\x1b", t0).is_empty());
    assert_eq!(parser.next_deadline(), Some(t0 + Duration::from_millis(20)));
    assert!(
        parser
            .flush_expired(t0 + Duration::from_millis(19))
            .is_empty()
    );
    assert_eq!(
        parser.flush_expired(t0 + Duration::from_millis(20)),
        vec![key(KeyCode::Esc, KeyModifiers::NONE)]
    );

    // Alt+x and Alt+Enter arrive before timeout.
    assert!(parser.push(b"\x1b", t0).is_empty());
    let events = parser.push(b"x\x1b\r", t0 + Duration::from_millis(5));
    assert_eq!(
        events,
        vec![
            key(KeyCode::Char('x'), KeyModifiers::ALT),
            key(KeyCode::Enter, KeyModifiers::ALT),
        ]
    );
    assert_eq!(parser.next_deadline(), None);
}

#[test]
fn parses_utf8_multibyte_across_chunks() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let s = "é中";
    let bytes = s.as_bytes();
    assert!(parser.push(&bytes[..1], now).is_empty());
    let first = parser.push(&bytes[1..3], now);
    assert_eq!(first, vec![key(KeyCode::Char('é'), KeyModifiers::NONE)]);
    assert!(parser.push(&bytes[3..4], now).is_empty());
    let second = parser.push(&bytes[4..], now);
    assert_eq!(second, vec![key(KeyCode::Char('中'), KeyModifiers::NONE)]);
}

#[test]
fn seeds_replayed_input_from_startup_probe() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let seeded = parser.seed(b"ab\x1b[A", now);
    assert_eq!(
        seeded,
        vec![
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            key(KeyCode::Char('b'), KeyModifiers::NONE),
            key(KeyCode::Up, KeyModifiers::NONE),
        ]
    );
    assert!(!parser.has_pending());
}

#[test]
fn ctrl_and_ascii_whitespace_keys() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let events = parser.push(b"\x03\x00\r\t\x7f", now);
    assert_eq!(
        events,
        vec![
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            key(KeyCode::Char(' '), KeyModifiers::CONTROL),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Tab, KeyModifiers::NONE),
            key(KeyCode::Backspace, KeyModifiers::NONE),
        ]
    );
}

#[test]
fn bracketed_paste_caps_at_max_bytes_and_discards_remainder_until_end() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    assert!(parser.push(b"\x1b[200~", now).is_empty());
    let chunk = vec![b'x'; 1024 * 1024];
    for _ in 0..5 {
        assert!(parser.push(&chunk, now).is_empty());
    }
    let events = parser.push(b"tail\x1b[201~z", now);
    assert_eq!(events.len(), 2);
    match &events[0] {
        RawTermEvent::Input(TermInput::Paste(text)) => {
            assert_eq!(text.len(), MAX_PASTE_BYTES);
            assert!(text.bytes().all(|b| b == b'x'));
        }
        other => panic!("expected capped Paste event, got {other:?}"),
    }
    assert_eq!(events[1], key(KeyCode::Char('z'), KeyModifiers::NONE));
    assert!(!parser.has_pending());
}

#[test]
fn bracketed_paste_eof_enforces_max_bytes() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    assert!(parser.push(b"\x1b[200~", now).is_empty());
    let chunk = vec![b'a'; MAX_PASTE_BYTES + 256];
    assert!(parser.push(&chunk, now).is_empty());
    let flushed = parser.flush_all();
    assert_eq!(flushed.len(), 1);
    match &flushed[0] {
        RawTermEvent::Input(TermInput::Paste(text)) => assert_eq!(text.len(), MAX_PASTE_BYTES),
        other => panic!("expected capped Paste event, got {other:?}"),
    }
}

#[test]
fn oversized_osc_payload_never_emits_synthetic_keystrokes() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    let mut oversized = b"\x1b]9999;".to_vec();
    oversized.extend(std::iter::repeat_n(b'p', MAX_OSC_LEN + 64));
    assert!(parser.push(&oversized, now).is_empty());
    assert!(parser.has_pending());

    // Continuation containing printable text and CR/LF is discarded until BEL/ST.
    assert!(parser.push(b"a\r\n", now).is_empty());
    let events = parser.push(b"b\r\n\x07z", now);
    assert_eq!(events, vec![key(KeyCode::Char('z'), KeyModifiers::NONE)]);
    assert!(!parser.has_pending());

    // Split ST (`ESC` | `\`) also terminates discard cleanly.
    assert!(parser.push(&oversized, now).is_empty());
    assert!(parser.push(b"a\r\n\x1b", now).is_empty());
    let events = parser.push(b"\\q", now);
    assert_eq!(events, vec![key(KeyCode::Char('q'), KeyModifiers::NONE)]);
    assert!(!parser.has_pending());

    // Single-chunk oversized OSC ending in ESC stays bounded and discards payload.
    let mut trailing_esc = b"\x1b]9999;".to_vec();
    trailing_esc.extend(std::iter::repeat_n(b'p', MAX_OSC_LEN + 64));
    trailing_esc.extend_from_slice(b"a\r\n\x1b");
    assert!(parser.push(&trailing_esc, now).is_empty());
    assert_eq!(
        parser.push(b"\\k", now),
        vec![key(KeyCode::Char('k'), KeyModifiers::NONE)]
    );
}

#[test]
fn oversized_dcs_and_apc_payloads_never_emit_synthetic_keystrokes() {
    for introducer in [b"\x1bP" as &[u8], b"\x1b_"] {
        let mut parser = StdinParser::new(Duration::from_millis(10));
        let now = Instant::now();

        let mut payload = introducer.to_vec();
        payload.extend(std::iter::repeat_n(b'p', MAX_OSC_LEN + 64));
        assert!(parser.push(&payload, now).is_empty());
        // BEL does not terminate DCS/APC; payload stays discarded until ST.
        assert!(parser.push(b"a\r\n\x07a\r\n", now).is_empty());
        let events = parser.push(b"\x1b\\z", now);
        assert_eq!(events, vec![key(KeyCode::Char('z'), KeyModifiers::NONE)]);
        assert!(!parser.has_pending());
    }
}

#[cfg(unix)]
#[test]
fn unix_stdin_stream_stop_reader_does_not_deadlock_when_channel_is_full() {
    use std::sync::mpsc;
    use stdin_buffer_unix::OwnedFd;

    let mut pipe_fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    let read_fd = OwnedFd(pipe_fds[0]);
    let write_fd = OwnedFd(pipe_fds[1]);

    let mut stream =
        UnixStdinStream::from_fds(read_fd, None, Duration::from_millis(10), &[]).expect("stream");

    let writer = std::thread::spawn(move || {
        // Write well over 64 chunks of 4 KiB to saturate the bounded channel
        // so the reader thread blocks inside `tx.blocking_send`.
        let chunk = [b'x'; 4096];
        for _ in 0..80 {
            let n = unsafe { libc::write(write_fd.0, chunk.as_ptr().cast(), chunk.len()) };
            if n <= 0 {
                break;
            }
        }
    });

    // Give the reader thread time to fill all 64 slots and block on send.
    std::thread::sleep(Duration::from_millis(100));

    let (done_tx, done_rx) = mpsc::channel();
    let stopper = std::thread::spawn(move || {
        stream.stop_reader();
        drop(stream);
        let _ = done_tx.send(());
    });

    done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("stop_reader/Drop deadlocked with full channel");
    stopper.join().expect("stopper thread panicked");
    let _ = writer.join();
}

#[test]
fn invalid_csi_discards_cleanly_without_injecting_enter_or_stalling() {
    let mut parser = StdinParser::new(Duration::from_millis(10));
    let now = Instant::now();

    for payload in [
        b"\x1b[\rhi" as &[u8],
        b"\x1b[\x1fhi",
        b"\x1b[\xc3\xa9hi",
        b"\x1b[\r\x1b[A",
    ] {
        let events = parser.push(payload, now);
        assert!(
            !events.iter().any(
                |e| matches!(e, RawTermEvent::Input(TermInput::Key(k)) if k.code == KeyCode::Enter)
            ),
            "malformed CSI {payload:?} must not inject Enter: {events:?}"
        );
        assert!(
            events.contains(&key(KeyCode::Char('h'), KeyModifiers::NONE))
                || events.contains(&key(KeyCode::Up, KeyModifiers::NONE)),
            "subsequent valid input after malformed CSI {payload:?} must parse: {events:?}"
        );
    }

    // Oversized incomplete CSI payload enters DiscardMode::Csi so remaining
    // parameter bytes and its final terminator are swallowed cleanly without
    // emitting stray digits or Esc.
    let mut big = b"\x1b[".to_vec();
    big.resize(MAX_CSI_LEN + 32, b'0');
    assert!(parser.push(&big, now).is_empty());
    assert!(parser.has_pending());
    assert_eq!(
        parser.push(b"0000;5mok", now),
        vec![
            key(KeyCode::Char('o'), KeyModifiers::NONE),
            key(KeyCode::Char('k'), KeyModifiers::NONE),
        ]
    );
    assert!(!parser.has_pending());
}

#[test]
fn oversized_chunked_single_and_double_esc_csi_discard_cleanly_without_stray_esc() {
    for introducer in [b"\x1b[" as &[u8], b"\x1b\x1b["] {
        let mut parser = StdinParser::new(Duration::from_millis(10));
        let now = Instant::now();

        let mut payload = introducer.to_vec();
        payload.resize(MAX_CSI_LEN + 32, b'1');
        assert!(parser.push(&payload, now).is_empty());
        assert!(parser.has_pending());

        // Tail parameter bytes across chunks are discarded; final byte 'u' ends discard.
        assert!(parser.push(b"234;567", now).is_empty());
        let events = parser.push(b"uok", now);
        assert_eq!(
            events,
            vec![
                key(KeyCode::Char('o'), KeyModifiers::NONE),
                key(KeyCode::Char('k'), KeyModifiers::NONE),
            ],
            "oversized CSI {introducer:?} must not emit stray Esc or parameter digits"
        );
        assert!(!parser.has_pending());

        // A new ESC aborts the discarded CSI cleanly before parsing the next sequence.
        assert!(parser.push(&payload, now).is_empty());
        let events = parser.push(b"99\x1b[A", now);
        assert_eq!(events, vec![key(KeyCode::Up, KeyModifiers::NONE)]);
        assert!(!parser.has_pending());
    }
}

#[test]
fn incomplete_ss3_and_alt_utf8_preserve_esc_deadline_and_flush_on_timeout() {
    let timeout = Duration::from_millis(10);
    for seq in [b"\x1bO" as &[u8], b"\x1b\xc3"] {
        let mut parser = StdinParser::new(timeout);
        let t0 = Instant::now();
        assert!(parser.push(seq, t0).is_empty());
        assert_eq!(
            parser.next_deadline(),
            Some(t0 + timeout),
            "incomplete sequence {seq:?} must preserve ESC timeout deadline"
        );
        assert!(parser.flush_expired(t0 + timeout / 2).is_empty());
        let flushed = parser.flush_expired(t0 + timeout);
        assert_eq!(flushed, vec![key(KeyCode::Esc, KeyModifiers::NONE)]);
        assert!(!parser.has_pending());
    }
}
