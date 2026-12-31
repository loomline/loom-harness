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
