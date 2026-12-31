//! Single-batch startup terminal probing with type-ahead preservation.
//!
//! Sends Kitty keyboard query (`\x1b[?u`), OSC 10 (foreground), OSC 11
//! (background), optional OSC 4;0..15 palette queries, and a DA1 sentinel
//! (`\x1b[c`) in a single write batch. Any user keystrokes or bracketed paste
//! bytes interleaved with the replies are preserved verbatim in
//! [`StartupProbeResult::replayed_input`].

use std::time::Duration;

use crate::term::osc::{OscColorReply, parse_osc_color_reply};

/// Default timeout for the single-batch terminal startup probe.
pub const STARTUP_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum bytes collected during the startup probe.
pub const STARTUP_PROBE_MAX_BYTES: usize = 64 * 1024;
/// Maximum time allowed for the optional `tmux display-message -p` probe.
pub const TMUX_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Capabilities reported by `tmux display-message -p` when `$TMUX` is set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TmuxProbeInfo {
    /// Whether tmux `allow-passthrough` is `on` or `all`.
    pub allow_passthrough: bool,
    /// Whether tmux `extended-keys` is `on` or `always`.
    pub extended_keys: bool,
    /// Value of tmux `extended-keys-format` (for example `"csi-u"` or `"xterm"`).
    pub extended_keys_format: Option<String>,
    /// Whether `client_termfeatures` advertises `hyperlinks`.
    pub hyperlinks: bool,
    /// Whether `client_termfeatures` advertises `sync`.
    pub sync: bool,
    /// Whether `client_termfeatures` advertises `extkeys`.
    pub extkeys: bool,
    /// Whether `client_termfeatures` advertises `RGB`.
    pub rgb: bool,
}

/// Result of the single-batch startup terminal probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupProbeResult {
    /// Definitive Kitty keyboard protocol support (`Some(true)` if `\x1b[?Nu`
    /// replied, `Some(false)` if DA1 arrived without it, `None` if inconclusive).
    pub kitty_keyboard: Option<bool>,
    /// Default foreground color from OSC 10.
    pub fg_rgb: Option<(u8, u8, u8)>,
    /// Default background color from OSC 11.
    pub bg_rgb: Option<(u8, u8, u8)>,
    /// ANSI 16-color palette entries from OSC 4;0..15.
    pub ansi_palette: [Option<(u8, u8, u8)>; 16],
    /// Whether a DA1 sentinel reply (`\x1b[?...c`) was observed outside paste.
    pub da1_received: bool,
    /// Optional tmux option/feature probe result when `$TMUX` is set.
    pub tmux: Option<TmuxProbeInfo>,
    /// User keystrokes and bracketed paste bytes interleaved during the probe.
    pub replayed_input: Vec<u8>,
}

/// Build the single-batch startup probe query bytes.
pub fn build_startup_probe_query(query_palette: bool) -> Vec<u8> {
    let mut query = Vec::with_capacity(if query_palette { 256 } else { 48 });
    query.extend_from_slice(b"\x1b[?u");
    query.extend_from_slice(b"\x1b]10;?\x1b\\");
    query.extend_from_slice(b"\x1b]11;?\x1b\\");
    if query_palette {
        for index in 0..16u8 {
            query.extend_from_slice(format!("\x1b]4;{index};?\x1b\\").as_bytes());
        }
    }
    query.extend_from_slice(b"\x1b[c");
    query
}

/// Parse the tab-separated output of:
/// `tmux display-message -p "#{allow-passthrough}\t#{extended-keys}\t#{extended-keys-format}\t#{client_termfeatures}"`.
pub fn parse_tmux_probe_output(output: &str) -> TmuxProbeInfo {
    let line = output.lines().next().unwrap_or("").trim_end_matches('\r');
    let mut fields = line.split('\t');
    let passthrough = fields.next().unwrap_or("").trim().to_ascii_lowercase();
    let extended_keys = fields.next().unwrap_or("").trim().to_ascii_lowercase();
    let extended_keys_format = fields
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let features = fields.next().unwrap_or("");

    let mut info = TmuxProbeInfo {
        allow_passthrough: matches!(passthrough.as_str(), "on" | "all"),
        extended_keys: matches!(extended_keys.as_str(), "on" | "always"),
        extended_keys_format,
        ..TmuxProbeInfo::default()
    };

    for token in features.split([':', ',', ' ']).map(str::trim) {
        match token.to_ascii_lowercase().as_str() {
            "hyperlinks" => info.hyperlinks = true,
            "sync" => info.sync = true,
            "extkeys" => info.extkeys = true,
            "rgb" => info.rgb = true,
            _ => {}
        }
    }
    info
}

/// Split raw bytes read during the startup probe into parsed probe replies and
/// verbatim user type-ahead (`replayed_input`).
///
/// Everything inside a bracketed paste (`\x1b[200~`..`\x1b[201~`) is copied
/// untouched to `replayed_input` so pasted escape sequences can never spoof
/// probe results.
pub fn split_startup_probe_bytes(raw: &[u8]) -> StartupProbeResult {
    let mut result = StartupProbeResult::default();
    let mut kitty_seen = false;
    let mut i = 0usize;

    while i < raw.len() {
        // Bracketed paste: copy verbatim, never interpret interior bytes.
        if raw[i..].starts_with(PASTE_START) {
            let content_start = i + PASTE_START.len();
            if let Some(rel_end) = find_subslice(&raw[content_start..], PASTE_END) {
                let end = content_start + rel_end + PASTE_END.len();
                result.replayed_input.extend_from_slice(&raw[i..end]);
                i = end;
            } else {
                result.replayed_input.extend_from_slice(&raw[i..]);
                break;
            }
            continue;
        }

        if raw[i] == 0x1b && i + 1 < raw.len() {
            match raw[i + 1] {
                b']' => {
                    // OSC sequence terminated by BEL (0x07) or ST (\x1b\).
                    let mut j = i + 2;
                    let mut term_end = None;
                    let mut aborted_at = None;
                    while j < raw.len() {
                        if raw[j] == 0x07 {
                            term_end = Some(j + 1);
                            break;
                        }
                        if raw[j] == 0x1b {
                            if j + 1 < raw.len() && raw[j + 1] == b'\\' {
                                term_end = Some(j + 2);
                            } else if j + 1 < raw.len() {
                                // New ESC started before terminator; preserve prefix.
                                aborted_at = Some(j);
                            }
                            break;
                        }
                        j += 1;
                    }
                    if let Some(end) = term_end {
                        if let Ok(seq) = std::str::from_utf8(&raw[i..end])
                            && let Some(reply) = parse_osc_color_reply(seq)
                        {
                            match reply {
                                OscColorReply::Foreground(rgb) => result.fg_rgb = Some(rgb),
                                OscColorReply::Background(rgb) => result.bg_rgb = Some(rgb),
                                OscColorReply::Palette { index, rgb } => {
                                    result.ansi_palette[index as usize] = Some(rgb);
                                }
                            }
                        } else {
                            result.replayed_input.extend_from_slice(&raw[i..end]);
                        }
                        i = end;
                        continue;
                    }
                    if let Some(abort) = aborted_at {
                        result.replayed_input.extend_from_slice(&raw[i..abort]);
                        i = abort;
                        continue;
                    }
                    // Incomplete OSC at end of buffer: preserve verbatim.
                    result.replayed_input.extend_from_slice(&raw[i..]);
                    break;
                }
                b'[' if i + 2 < raw.len() && raw[i + 2] == b'?' => {
                    let params_start = i + 3;
                    let mut j = params_start;
                    while j < raw.len() && (0x20..=0x3f).contains(&raw[j]) {
                        j += 1;
                    }
                    if j >= raw.len() {
                        result.replayed_input.extend_from_slice(&raw[i..]);
                        break;
                    }
                    if (0x40..=0x7e).contains(&raw[j]) {
                        let params = &raw[params_start..j];
                        let final_byte = raw[j];
                        if final_byte == b'u' && params.iter().all(u8::is_ascii_digit) {
                            kitty_seen = true;
                            i = j + 1;
                            continue;
                        }
                        if final_byte == b'c'
                            && !params.is_empty()
                            && params.iter().all(|b| b.is_ascii_digit() || *b == b';')
                        {
                            result.da1_received = true;
                            i = j + 1;
                            continue;
                        }
                        result.replayed_input.extend_from_slice(&raw[i..=j]);
                        i = j + 1;
                        continue;
                    }
                    // Aborted CSI (e.g. followed by another ESC).
                    result.replayed_input.extend_from_slice(&raw[i..j]);
                    i = j;
                    continue;
                }
                _ => {}
            }
        }

        result.replayed_input.push(raw[i]);
        i += 1;
    }

    result.kitty_keyboard = if kitty_seen {
        Some(true)
    } else if result.da1_received {
        Some(false)
    } else {
        None
    };

    result
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(unix)]
fn contains_da1_outside_paste(raw: &[u8]) -> bool {
    split_startup_probe_bytes(raw).da1_received
}

/// Probe the terminal on startup using a single query batch over a duplicated
/// `O_NONBLOCK` stdin descriptor with RAII flag and termios restoration.
#[cfg(unix)]
pub fn probe_terminal_startup(timeout: Duration, query_palette: bool) -> StartupProbeResult {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::Instant;

    if timeout.is_zero() || unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return StartupProbeResult::default();
    }

    let deadline = Instant::now() + timeout;

    let mut result = unsafe {
        let mut original: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
            return StartupProbeResult::default();
        }
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO);
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
            return StartupProbeResult::default();
        }

        struct TermiosGuard {
            fd: i32,
            original: libc::termios,
        }
        impl Drop for TermiosGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
                }
            }
        }
        let _termios_guard = TermiosGuard {
            fd: libc::STDIN_FILENO,
            original,
        };

        let orig_flags = libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL, 0);
        if orig_flags < 0 {
            return StartupProbeResult::default();
        }
        let dup_fd = libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0);
        if dup_fd < 0 {
            return StartupProbeResult::default();
        }

        struct NonBlockFdGuard {
            fd: i32,
            orig_flags: i32,
        }
        impl Drop for NonBlockFdGuard {
            fn drop(&mut self) {
                // O_NONBLOCK is shared across dup'd descriptors referencing the
                // same open file description, so restore before closing.
                unsafe {
                    libc::fcntl(self.fd, libc::F_SETFL, self.orig_flags);
                    libc::close(self.fd);
                }
            }
        }
        let fd_guard = NonBlockFdGuard {
            fd: dup_fd,
            orig_flags,
        };
        if libc::fcntl(fd_guard.fd, libc::F_SETFL, orig_flags | libc::O_NONBLOCK) < 0 {
            return StartupProbeResult::default();
        }

        let query = build_startup_probe_query(query_palette);
        let wrote = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open("/dev/tty")
        {
            Ok(mut tty) => tty.write_all(&query).and_then(|_| tty.flush()).is_ok(),
            Err(_) => false,
        };
        if !wrote {
            let mut stdout = std::io::stdout();
            if stdout
                .write_all(&query)
                .and_then(|_| stdout.flush())
                .is_err()
            {
                return StartupProbeResult::default();
            }
        }

        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        while buffer.len() < STARTUP_PROBE_MAX_BYTES {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: fd_guard.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = libc::poll(&mut pfd, 1, remaining_ms);
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if ready == 0 {
                break;
            }
            if pfd.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
                if pfd.revents & libc::POLLERR != 0 {
                    break;
                }
                continue;
            }
            let space = STARTUP_PROBE_MAX_BYTES - buffer.len();
            let to_read = chunk.len().min(space);
            let n = libc::read(
                fd_guard.fd,
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                to_read,
            );
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n as usize]);
            if contains_da1_outside_paste(&buffer) {
                break;
            }
        }

        split_startup_probe_bytes(&buffer)
    };

    if std::env::var_os("TMUX").is_some_and(|v| !v.is_empty()) {
        result.tmux = probe_tmux(TMUX_PROBE_TIMEOUT);
    }

    result
}

/// Non-Unix platforms skip the active terminal startup probe.
#[cfg(not(unix))]
pub fn probe_terminal_startup(_timeout: Duration, _query_palette: bool) -> StartupProbeResult {
    StartupProbeResult::default()
}

#[cfg(unix)]
fn probe_tmux(timeout: Duration) -> Option<TmuxProbeInfo> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut child = Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "#{allow-passthrough}\t#{extended-keys}\t#{extended-keys-format}\t#{client_termfeatures}",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = child.stdout.take()?;
                let mut output = String::new();
                stdout.read_to_string(&mut output).ok()?;
                return Some(parse_tmux_probe_output(&output));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_startup_probe_query_batches_expected_sequences() {
        let minimal = String::from_utf8(build_startup_probe_query(false)).unwrap();
        assert_eq!(minimal, "\x1b[?u\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[c");

        let full = String::from_utf8(build_startup_probe_query(true)).unwrap();
        assert!(full.starts_with("\x1b[?u\x1b]10;?\x1b\\\x1b]11;?\x1b\\"));
        assert!(full.contains("\x1b]4;0;?\x1b\\"));
        assert!(full.contains("\x1b]4;15;?\x1b\\"));
        assert!(full.ends_with("\x1b[c"));
    }

    #[test]
    fn split_startup_probe_parses_all_replies_and_preserves_typeahead() {
        let raw = concat!(
            "hi",
            "\x1b[?1u",
            "\x1b]10;rgb:e2e2/e6e6/ecec\x1b\\",
            "\x1b[A",
            "\x1b]11;#12141a\x07",
            "\x1b]4;1;rgb:f/0/0\x1b\\",
            "\x1b]4;15;rgb:fff/fff/fff\x07",
            "\x1b[?62;1;2;6c",
            "!"
        );
        let parsed = split_startup_probe_bytes(raw.as_bytes());
        assert_eq!(parsed.kitty_keyboard, Some(true));
        assert_eq!(parsed.fg_rgb, Some((0xe2, 0xe6, 0xec)));
        assert_eq!(parsed.bg_rgb, Some((0x12, 0x14, 0x1a)));
        assert_eq!(parsed.ansi_palette[1], Some((0xff, 0x00, 0x00)));
        assert_eq!(parsed.ansi_palette[15], Some((0xff, 0xff, 0xff)));
        assert!(parsed.ansi_palette[0].is_none());
        assert!(parsed.da1_received);
        assert_eq!(parsed.replayed_input, b"hi\x1b[A!");
    }

    #[test]
    fn split_startup_probe_marks_kitty_false_when_only_da1_arrives() {
        let parsed = split_startup_probe_bytes(b"\x1b[?62;1;2c");
        assert!(parsed.da1_received);
        assert_eq!(parsed.kitty_keyboard, Some(false));
        assert!(parsed.replayed_input.is_empty());

        // Timeout / no DA1 leaves kitty inconclusive.
        let inconclusive = split_startup_probe_bytes(b"typed");
        assert!(!inconclusive.da1_received);
        assert_eq!(inconclusive.kitty_keyboard, None);
        assert_eq!(inconclusive.replayed_input, b"typed");
    }

    #[test]
    fn split_startup_probe_never_consumes_inside_bracketed_paste() {
        let pasted =
            b"\x1b[200~\x1b[?1u\x1b]11;rgb:ff/ff/ff\x07\x1b[?62;1c\x1b[201~\x1b[?0u\x1b[?62;4c";
        let parsed = split_startup_probe_bytes(pasted);
        assert_eq!(parsed.kitty_keyboard, Some(true));
        assert_eq!(parsed.bg_rgb, None);
        assert!(parsed.da1_received);
        assert_eq!(
            parsed.replayed_input,
            b"\x1b[200~\x1b[?1u\x1b]11;rgb:ff/ff/ff\x07\x1b[?62;1c\x1b[201~"
        );
    }

    #[test]
    fn split_startup_probe_preserves_unterminated_paste_and_unknown_osc() {
        let unterminated = b"a\x1b[200~\x1b[?62;1cb";
        let parsed = split_startup_probe_bytes(unterminated);
        assert!(!parsed.da1_received);
        assert_eq!(parsed.replayed_input, unterminated);

        let unknown_osc = b"\x1b]52;c;aGk=\x07\x1b[?997;1n\x1b[?62;1c";
        let parsed = split_startup_probe_bytes(unknown_osc);
        assert!(parsed.da1_received);
        assert_eq!(parsed.replayed_input, b"\x1b]52;c;aGk=\x07\x1b[?997;1n");
    }

    #[test]
    fn split_startup_probe_recovers_from_aborted_osc_and_incomplete_tail() {
        let aborted = b"\x1b]11;rgb:ff\x1b[?62;1c";
        let parsed = split_startup_probe_bytes(aborted);
        assert!(parsed.da1_received);
        assert_eq!(parsed.kitty_keyboard, Some(false));
        assert_eq!(parsed.replayed_input, b"\x1b]11;rgb:ff");

        let incomplete = b"\x1b[?62;";
        let parsed = split_startup_probe_bytes(incomplete);
        assert!(!parsed.da1_received);
        assert_eq!(parsed.replayed_input, incomplete);
    }

    #[test]
    fn parse_tmux_probe_output_extracts_options_and_features() {
        let info = parse_tmux_probe_output("on\ton\tcsi-u\t256:RGB:hyperlinks:sync:extkeys\n");
        assert!(info.allow_passthrough);
        assert!(info.extended_keys);
        assert_eq!(info.extended_keys_format.as_deref(), Some("csi-u"));
        assert!(info.hyperlinks);
        assert!(info.sync);
        assert!(info.extkeys);
        assert!(info.rgb);

        let minimal = parse_tmux_probe_output("all\talways\txterm\tmouse:focus\n");
        assert!(minimal.allow_passthrough);
        assert!(minimal.extended_keys);
        assert_eq!(minimal.extended_keys_format.as_deref(), Some("xterm"));
        assert!(!minimal.hyperlinks);
        assert!(!minimal.sync);
        assert!(!minimal.extkeys);
        assert!(!minimal.rgb);

        let off = parse_tmux_probe_output("off\toff\t\t\n");
        assert!(!off.allow_passthrough);
        assert!(!off.extended_keys);
        assert_eq!(off.extended_keys_format, None);
    }
}
