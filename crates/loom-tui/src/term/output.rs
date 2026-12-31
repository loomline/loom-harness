//! Serialized terminal output: synchronized frames plus control sequences.
//!
//! [`TerminalOutput`] is the single write path for frames and control
//! operations. Control operations are only emitted outside synchronized
//! output frames, and capabilities the profile does not claim are skipped
//! with a deterministic outcome instead of being guessed.

use std::io::Write;

use super::capability::{CapabilityProfile, Multiplexer, NotificationMethod};
use super::{SYNC_BEGIN, SYNC_END};

/// Maximum clipboard payload accepted by [`TerminalOutput::copy_to_clipboard`].
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
/// Maximum sanitized notification title length in characters.
pub const MAX_NOTIFICATION_TITLE_CHARS: usize = 128;
/// Maximum sanitized notification body length in characters.
pub const MAX_NOTIFICATION_BODY_CHARS: usize = 1024;
/// Maximum raw control sequence length in bytes.
pub const MAX_RAW_CONTROL_BYTES: usize = 4096;

/// Terminal capability required by a control operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// OSC 52 clipboard write.
    ClipboardOsc52,
    /// Desktop notification sequences.
    Notifications,
    /// Passthrough through a tmux/screen outer terminal.
    MultiplexerPassthrough,
}

/// What a successful control write emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmittedControl {
    /// OSC 52 clipboard write.
    ClipboardOsc52,
    /// Desktop notification using the selected method.
    Notification(NotificationMethod),
    /// Caller-provided validated control sequence.
    RawControl,
    /// Cursor visibility mode change.
    CursorVisibility(CursorVisibility),
}

/// Cursor visibility state for [`TerminalOutput::set_cursor_visibility`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorVisibility {
    /// Show the cursor (`CSI ? 25 h`).
    Show,
    /// Hide the cursor (`CSI ? 25 l`).
    Hide,
}

/// Why a control operation was rejected without writing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// Sequence bytes were not a complete, safe control sequence.
    InvalidSequence,
    /// Sequence attempted to open or close synchronized output.
    FrameMarker,
    /// Payload exceeded the operation limit.
    TooLarge { limit: usize, size: usize },
    /// Operation had nothing to emit after sanitization.
    Empty,
    /// Control writes cannot run while a frame is in progress.
    InsideFrame,
    /// The session was restored or otherwise inactive.
    Inactive,
}

/// Deterministic result of a control operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlOutcome {
    /// The control sequence was written.
    Emitted(EmittedControl),
    /// The profile does not claim the needed capability; nothing was written.
    Unsupported(Capability),
    /// The request was invalid; nothing was written.
    Rejected(RejectReason),
}

struct FrameGuard<'a, W: Write> {
    writer: &'a mut W,
    sync: bool,
    in_frame: &'a mut bool,
}

impl<W: Write> Drop for FrameGuard<'_, W> {
    fn drop(&mut self) {
        if self.sync {
            let _ = self.writer.write_all(SYNC_END);
        }
        let _ = self.writer.flush();
        *self.in_frame = false;
    }
}

/// Serialized writer for synchronized frames and control sequences.
///
/// The writer is owned by the arbiter and frame callbacks only receive the
/// writer, so safe code cannot interleave a control write inside a frame.
pub struct TerminalOutput<W: Write> {
    writer: W,
    profile: CapabilityProfile,
    in_frame: bool,
}

impl<W: Write> TerminalOutput<W> {
    /// Create an output arbiter using `profile` for capability gating.
    pub fn new(writer: W, profile: CapabilityProfile) -> Self {
        Self {
            writer,
            profile,
            in_frame: false,
        }
    }

    /// Capability profile currently used for gating.
    pub fn profile(&self) -> &CapabilityProfile {
        &self.profile
    }

    /// Replace the capability profile, for example after a re-detect.
    pub fn set_profile(&mut self, profile: CapabilityProfile) {
        self.profile = profile;
    }

    /// Consume the arbiter and return the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }

    /// Write one frame, wrapped in synchronized-output markers when supported.
    ///
    /// When the profile claims synchronized output, the end marker is written
    /// even if `draw` fails or panics so the terminal cannot stay in
    /// synchronized-update mode. When the profile does not claim the
    /// capability, the markers are skipped.
    pub fn frame<F, E>(&mut self, draw: F) -> Result<(), E>
    where
        F: FnOnce(&mut W) -> Result<(), E>,
    {
        let sync = self.profile.synchronized_output;
        if sync {
            let _ = self.writer.write_all(SYNC_BEGIN);
            let _ = self.writer.flush();
        }
        self.in_frame = true;
        let guard = FrameGuard {
            writer: &mut self.writer,
            sync,
            in_frame: &mut self.in_frame,
        };
        let result = draw(&mut *guard.writer);
        drop(guard);
        result
    }

    /// Copy `text` to the clipboard through a write-only OSC 52 sequence.
    ///
    /// The text is base64-encoded and bounded to [`MAX_CLIPBOARD_BYTES`]. It is
    /// never queried back from the terminal.
    pub fn copy_to_clipboard(&mut self, text: &str) -> std::io::Result<ControlOutcome> {
        if self.in_frame {
            return Ok(ControlOutcome::Rejected(RejectReason::InsideFrame));
        }
        let size = text.len();
        if size > MAX_CLIPBOARD_BYTES {
            return Ok(ControlOutcome::Rejected(RejectReason::TooLarge {
                limit: MAX_CLIPBOARD_BYTES,
                size,
            }));
        }
        // Inside tmux, send the standard OSC 52 to tmux itself even without
        // confirmed DCS passthrough; tmux can forward it when `set-clipboard`
        // is enabled, and silently ignoring it is the expected fallback.
        if self.profile.multiplexer == Some(Multiplexer::Tmux) && !self.profile.passthrough {
            let payload = encode_osc52(text);
            self.writer.write_all(&payload)?;
            self.writer.flush()?;
            return Ok(ControlOutcome::Emitted(EmittedControl::ClipboardOsc52));
        }
        if !self.profile.clipboard_osc52 {
            return Ok(ControlOutcome::Unsupported(Capability::ClipboardOsc52));
        }
        let payload = encode_osc52(text);
        self.emit_passthrough(&payload, EmittedControl::ClipboardOsc52)
    }

    /// Emit a desktop notification with the best method the profile supports.
    ///
    /// Title and body are sanitized (control/ESC and bidi controls removed,
    /// line breaks flattened, length bounded) before encoding. An unsupported
    /// profile writes nothing.
    pub fn notify(&mut self, title: &str, body: &str) -> std::io::Result<ControlOutcome> {
        if self.in_frame {
            return Ok(ControlOutcome::Rejected(RejectReason::InsideFrame));
        }
        let Some(method) = self.profile.notification_method() else {
            return Ok(ControlOutcome::Unsupported(Capability::Notifications));
        };
        let title = sanitize_notification_text(title, MAX_NOTIFICATION_TITLE_CHARS);
        let body = sanitize_notification_text(body, MAX_NOTIFICATION_BODY_CHARS);
        if title.is_empty() && body.is_empty() {
            return Ok(ControlOutcome::Rejected(RejectReason::Empty));
        }
        let payload = encode_notification(method, &title, &body);
        self.emit_passthrough(&payload, EmittedControl::Notification(method))
    }

    /// Emit a caller-provided raw control sequence between frames.
    ///
    /// The sequence must consist of complete CSI, OSC, or two-byte ESC
    /// sequences, must not contain synchronized-output markers, and is bounded
    /// to [`MAX_RAW_CONTROL_BYTES`]. Raw sequences are not multiplexer-wrapped.
    pub fn write_control(&mut self, sequence: &[u8]) -> std::io::Result<ControlOutcome> {
        if self.in_frame {
            return Ok(ControlOutcome::Rejected(RejectReason::InsideFrame));
        }
        if sequence.is_empty() {
            return Ok(ControlOutcome::Rejected(RejectReason::Empty));
        }
        if sequence.len() > MAX_RAW_CONTROL_BYTES {
            return Ok(ControlOutcome::Rejected(RejectReason::TooLarge {
                limit: MAX_RAW_CONTROL_BYTES,
                size: sequence.len(),
            }));
        }
        if let Err(reason) = validate_raw_sequence(sequence) {
            return Ok(ControlOutcome::Rejected(reason));
        }
        self.writer.write_all(sequence)?;
        self.writer.flush()?;
        Ok(ControlOutcome::Emitted(EmittedControl::RawControl))
    }

    /// Show or hide the terminal cursor with a validated CSI sequence.
    pub fn set_cursor_visibility(
        &mut self,
        visibility: CursorVisibility,
    ) -> std::io::Result<ControlOutcome> {
        if self.in_frame {
            return Ok(ControlOutcome::Rejected(RejectReason::InsideFrame));
        }
        let sequence: &[u8] = match visibility {
            CursorVisibility::Show => b"\x1b[?25h",
            CursorVisibility::Hide => b"\x1b[?25l",
        };
        self.writer.write_all(sequence)?;
        self.writer.flush()?;
        Ok(ControlOutcome::Emitted(EmittedControl::CursorVisibility(
            visibility,
        )))
    }

    fn emit_passthrough(
        &mut self,
        payload: &[u8],
        emitted: EmittedControl,
    ) -> std::io::Result<ControlOutcome> {
        let wrapped;
        let bytes: &[u8] = match self.profile.multiplexer {
            Some(mux) => {
                if !self.profile.passthrough {
                    return Ok(ControlOutcome::Unsupported(
                        Capability::MultiplexerPassthrough,
                    ));
                }
                wrapped = match mux {
                    Multiplexer::Tmux => wrap_tmux(payload),
                    Multiplexer::Screen => wrap_screen(payload),
                    Multiplexer::Zellij => {
                        return Ok(ControlOutcome::Unsupported(
                            Capability::MultiplexerPassthrough,
                        ));
                    }
                };
                &wrapped
            }
            None => payload,
        };
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(ControlOutcome::Emitted(emitted))
    }
}

/// Encode bytes with the standard base64 alphabet and `=` padding.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(first >> 2) as usize] as char);
        out.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(third & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Encode an OSC 52 clipboard write (`selection c`).
pub fn encode_osc52(text: &str) -> Vec<u8> {
    let encoded = encode_base64(text.as_bytes());
    let mut out = Vec::with_capacity(encoded.len() + 8);
    out.extend_from_slice(b"\x1b]52;c;");
    out.extend_from_slice(encoded.as_bytes());
    out.push(0x07);
    out
}

/// Sanitize untrusted notification text and bound it to `max_chars` characters.
///
/// Control characters (including ESC) and bidi controls are removed, line
/// breaks and tabs become spaces, and truncation is marked with an ellipsis.
pub fn sanitize_notification_text(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in text.chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' => Some(' '),
            ch if ch.is_control() => None,
            ch if is_bidi_control(ch) => None,
            ch => Some(ch),
        };
        let Some(ch) = mapped else {
            continue;
        };
        if count == max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        out.pop();
        out.push('…');
    }
    out
}

pub(super) fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch as u32,
        0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}

fn encode_notification(method: NotificationMethod, title: &str, body: &str) -> Vec<u8> {
    match method {
        NotificationMethod::Osc777 => {
            let title = title.replace(';', ",");
            let body = body.replace(';', ",");
            let mut out = Vec::new();
            out.extend_from_slice(b"\x1b]777;notify;");
            out.extend_from_slice(title.as_bytes());
            out.push(b';');
            out.extend_from_slice(body.as_bytes());
            out.push(0x07);
            out
        }
        NotificationMethod::Osc9 => {
            let mut text = match (title.is_empty(), body.is_empty()) {
                (true, _) => body.to_string(),
                (false, true) => title.to_string(),
                (false, false) => format!("{title}: {body}"),
            };
            // Neutralize OSC 9;4 (progress) and OSC 9;9 (CWD) subcommand prefixes
            // so untrusted notification text cannot smuggle control actions.
            if text.starts_with("4;") || text.starts_with("9;") {
                text.insert(0, ' ');
            }
            let mut out = Vec::new();
            out.extend_from_slice(b"\x1b]9;");
            out.extend_from_slice(text.as_bytes());
            out.push(0x07);
            out
        }
        NotificationMethod::Bel => vec![0x07],
    }
}

fn wrap_tmux(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 12);
    out.extend_from_slice(b"\x1bPtmux;");
    for &byte in payload {
        if byte == 0x1b {
            out.push(0x1b);
        }
        out.push(byte);
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

fn wrap_screen(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(b"\x1bP");
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Detect DEC synchronized-output private mode CSIs (`CSI ? 2026 h/l`),
/// including multi-parameter forms such as `CSI ? 25 ; 2026 h` and leading zeros.
fn is_sync_mode_csi(params: &[u8], final_byte: u8) -> bool {
    if final_byte != b'h' && final_byte != b'l' {
        return false;
    }
    let Some(rest) = params.strip_prefix(b"?") else {
        return false;
    };
    if !rest.iter().all(|b| b.is_ascii_digit() || *b == b';') {
        return false;
    }
    rest.split(|&b| b == b';').any(|part| {
        let trimmed = part.iter().position(|&b| b != b'0').map(|i| &part[i..]);
        trimmed == Some(b"2026")
    })
}

fn validate_raw_sequence(bytes: &[u8]) -> Result<(), RejectReason> {
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            return Err(RejectReason::InvalidSequence);
        }
        let Some(&kind) = bytes.get(index + 1) else {
            return Err(RejectReason::InvalidSequence);
        };
        match kind {
            b'[' => {
                index += 2;
                let params_start = index;
                while index < bytes.len() && (0x20..=0x3f).contains(&bytes[index]) {
                    index += 1;
                }
                if index >= bytes.len() || !(0x40..=0x7e).contains(&bytes[index]) {
                    return Err(RejectReason::InvalidSequence);
                }
                if is_sync_mode_csi(&bytes[params_start..index], bytes[index]) {
                    return Err(RejectReason::FrameMarker);
                }
                index += 1;
            }
            b']' => {
                index += 2;
                loop {
                    if index >= bytes.len() {
                        return Err(RejectReason::InvalidSequence);
                    }
                    match bytes[index] {
                        0x07 => {
                            index += 1;
                            break;
                        }
                        0x1b => {
                            if bytes.get(index + 1) == Some(&b'\\') {
                                index += 2;
                                break;
                            }
                            return Err(RejectReason::InvalidSequence);
                        }
                        byte if (0x20..=0x7e).contains(&byte) => index += 1,
                        _ => return Err(RejectReason::InvalidSequence),
                    }
                }
            }
            other if (0x30..=0x7e).contains(&other) => index += 2,
            _ => return Err(RejectReason::InvalidSequence),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl SharedBuffer {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().expect("buffer poisoned").clone()
        }
    }

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("buffer poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn full_profile() -> CapabilityProfile {
        CapabilityProfile {
            is_tty: true,
            synchronized_output: true,
            alternate_screen: true,
            clipboard_osc52: true,
            notify_osc9: true,
            notify_osc777: true,
            notify_bel: true,
            mouse_reporting: true,
            focus_reporting: true,
            ..CapabilityProfile::default()
        }
    }

    fn output() -> (TerminalOutput<SharedBuffer>, SharedBuffer) {
        let buffer = SharedBuffer::default();
        let output = TerminalOutput::new(buffer.clone(), full_profile());
        (output, buffer)
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_base64(&[0xff, 0x00, 0x80]), "/wCA");
    }

    #[test]
    fn osc52_encoding_limit_and_gating() {
        let (mut out, buffer) = output();
        let outcome = out.copy_to_clipboard("hello").expect("copy");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::ClipboardOsc52)
        );
        assert_eq!(buffer.bytes(), b"\x1b]52;c;aGVsbG8=\x07");

        let limit = "a".repeat(MAX_CLIPBOARD_BYTES);
        let outcome = out.copy_to_clipboard(&limit).expect("copy at limit");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::ClipboardOsc52)
        );
        let before = buffer.bytes();
        let too_large = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
        let outcome = out.copy_to_clipboard(&too_large).expect("copy over limit");
        assert_eq!(
            outcome,
            ControlOutcome::Rejected(RejectReason::TooLarge {
                limit: MAX_CLIPBOARD_BYTES,
                size: MAX_CLIPBOARD_BYTES + 1,
            })
        );
        assert_eq!(buffer.bytes(), before);

        let unsupported_profile = CapabilityProfile {
            is_tty: true,
            ..CapabilityProfile::default()
        };
        let mut gated = TerminalOutput::new(SharedBuffer::default(), unsupported_profile);
        let outcome = gated.copy_to_clipboard("hello").expect("gated copy");
        assert_eq!(
            outcome,
            ControlOutcome::Unsupported(Capability::ClipboardOsc52)
        );
        assert!(gated.into_inner().bytes().is_empty());
    }

    #[test]
    fn notification_method_selection() {
        let (mut out, buffer) = output();
        let outcome = out.notify("Title", "Body").expect("notify");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc777))
        );
        assert_eq!(buffer.bytes(), b"\x1b]777;notify;Title;Body\x07");

        let osc9_profile = CapabilityProfile {
            is_tty: true,
            notify_osc9: true,
            ..CapabilityProfile::default()
        };
        let buffer = SharedBuffer::default();
        let mut osc9 = TerminalOutput::new(buffer.clone(), osc9_profile.clone());
        let outcome = osc9.notify("Title", "Body").expect("osc9 notify");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc9))
        );
        assert_eq!(buffer.bytes(), b"\x1b]9;Title: Body\x07");

        // Subcommand prefixes `4;` (progress) and `9;` (CWD) are neutralized.
        let buffer = SharedBuffer::default();
        let mut osc9_sub = TerminalOutput::new(buffer.clone(), osc9_profile);
        assert_eq!(
            osc9_sub.notify("", "4;2;50").expect("osc9 4;"),
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc9))
        );
        assert_eq!(
            osc9_sub.notify("9;file:///tmp", "body").expect("osc9 9;"),
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc9))
        );
        assert_eq!(
            buffer.bytes(),
            b"\x1b]9; 4;2;50\x07\x1b]9; 9;file:///tmp: body\x07"
        );

        let bel_profile = CapabilityProfile {
            is_tty: true,
            notify_bel: true,
            ..CapabilityProfile::default()
        };
        let buffer = SharedBuffer::default();
        let mut bel = TerminalOutput::new(buffer.clone(), bel_profile);
        let outcome = bel.notify("Title", "Body").expect("bel notify");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Bel))
        );
        assert_eq!(buffer.bytes(), b"\x07");

        let mut unsupported =
            TerminalOutput::new(SharedBuffer::default(), CapabilityProfile::default());
        let outcome = unsupported.notify("Title", "Body").expect("gated notify");
        assert_eq!(
            outcome,
            ControlOutcome::Unsupported(Capability::Notifications)
        );
        assert!(unsupported.into_inner().bytes().is_empty());
    }

    #[test]
    fn notification_text_is_sanitized_and_bounded() {
        let sanitized = sanitize_notification_text("a\x1b[31mb\x07c\nd\u{202e}e;f", 128);
        assert_eq!(sanitized, "a[31mbc de;f");

        let (mut out, buffer) = output();
        let outcome = out
            .notify("ti\x1btle\n", "bo\x07dy\u{2066}")
            .expect("sanitized notify");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc777))
        );
        assert_eq!(buffer.bytes(), b"\x1b]777;notify;title ;body\x07");

        let long_title = "t".repeat(MAX_NOTIFICATION_TITLE_CHARS + 10);
        let long_body = "b".repeat(MAX_NOTIFICATION_BODY_CHARS + 10);
        let title = sanitize_notification_text(&long_title, MAX_NOTIFICATION_TITLE_CHARS);
        let body = sanitize_notification_text(&long_body, MAX_NOTIFICATION_BODY_CHARS);
        assert_eq!(title.chars().count(), MAX_NOTIFICATION_TITLE_CHARS);
        assert!(title.ends_with('…'));
        assert_eq!(body.chars().count(), MAX_NOTIFICATION_BODY_CHARS);
        assert!(body.ends_with('…'));

        let empty = out.notify("\x1b\x07\u{202e}", "").expect("empty notify");
        assert_eq!(empty, ControlOutcome::Rejected(RejectReason::Empty));

        // Multi-byte characters truncate on a char boundary.
        let emoji = sanitize_notification_text("ééééé", 3);
        assert_eq!(emoji, "éé…");
    }

    #[test]
    fn tmux_and_screen_wrapping_follow_passthrough() {
        let mut tmux_profile = full_profile();
        tmux_profile.multiplexer = Some(Multiplexer::Tmux);
        tmux_profile.passthrough = true;
        let buffer = SharedBuffer::default();
        let mut tmux = TerminalOutput::new(buffer.clone(), tmux_profile);
        let outcome = tmux.copy_to_clipboard("hi").expect("tmux copy");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::ClipboardOsc52)
        );
        assert_eq!(buffer.bytes(), b"\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\");

        let buffer = SharedBuffer::default();
        let mut screen = TerminalOutput::new(
            buffer.clone(),
            CapabilityProfile {
                multiplexer: Some(Multiplexer::Screen),
                passthrough: true,
                ..full_profile()
            },
        );
        let outcome = screen.notify("T", "B").expect("screen notify");
        assert_eq!(
            outcome,
            ControlOutcome::Emitted(EmittedControl::Notification(NotificationMethod::Osc777))
        );
        assert_eq!(buffer.bytes(), b"\x1bP\x1b]777;notify;T;B\x07\x1b\\");

        let mut no_passthrough = full_profile();
        no_passthrough.multiplexer = Some(Multiplexer::Tmux);
        let buffer = SharedBuffer::default();
        let mut gated = TerminalOutput::new(buffer.clone(), no_passthrough);
        assert_eq!(
            gated.copy_to_clipboard("hi").expect("gated"),
            ControlOutcome::Emitted(EmittedControl::ClipboardOsc52)
        );
        assert_eq!(buffer.bytes(), b"\x1b]52;c;aGk=\x07");
        assert_eq!(
            gated.notify("T", "B").expect("gated"),
            ControlOutcome::Unsupported(Capability::MultiplexerPassthrough)
        );
        assert_eq!(buffer.bytes(), b"\x1b]52;c;aGk=\x07");

        let mut zellij = full_profile();
        zellij.multiplexer = Some(Multiplexer::Zellij);
        zellij.passthrough = true;
        let mut zellij_out = TerminalOutput::new(SharedBuffer::default(), zellij);
        assert_eq!(
            zellij_out.copy_to_clipboard("hi").expect("zellij"),
            ControlOutcome::Unsupported(Capability::MultiplexerPassthrough)
        );

        // Unconfirmed tmux passthrough still tries the standard OSC 52 so a
        // tmux clipboard configuration can forward it.
        let mut unconfirmed_tmux = CapabilityProfile {
            is_tty: true,
            multiplexer: Some(Multiplexer::Tmux),
            ..CapabilityProfile::default()
        };
        unconfirmed_tmux.passthrough = false;
        let buffer = SharedBuffer::default();
        let mut tmux_out = TerminalOutput::new(buffer.clone(), unconfirmed_tmux);
        assert_eq!(
            tmux_out.copy_to_clipboard("hi").expect("tmux raw copy"),
            ControlOutcome::Emitted(EmittedControl::ClipboardOsc52)
        );
        assert_eq!(buffer.bytes(), b"\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn controls_emit_between_complete_sync_frames() {
        let (mut out, buffer) = output();
        out.frame(|writer| writer.write_all(b"FRAME1"))
            .expect("frame 1");
        out.copy_to_clipboard("hi").expect("copy");
        out.notify("T", "B").expect("notify");
        out.frame(|writer| writer.write_all(b"FRAME2"))
            .expect("frame 2");

        let mut expected = Vec::new();
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(b"FRAME1");
        expected.extend_from_slice(SYNC_END);
        expected.extend_from_slice(b"\x1b]52;c;aGk=\x07");
        expected.extend_from_slice(b"\x1b]777;notify;T;B\x07");
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(b"FRAME2");
        expected.extend_from_slice(SYNC_END);
        assert_eq!(buffer.bytes(), expected);
    }

    #[test]
    fn frames_skip_sync_markers_when_unsupported_and_keep_end_on_error() {
        let buffer = SharedBuffer::default();
        let unsupported = CapabilityProfile {
            is_tty: true,
            ..CapabilityProfile::default()
        };
        let mut out = TerminalOutput::new(buffer.clone(), unsupported);
        out.frame(|writer| writer.write_all(b"plain"))
            .expect("plain frame");
        assert_eq!(buffer.bytes(), b"plain");

        let (mut out, buffer) = output();
        let result: Result<(), &str> = out.frame(|writer| {
            writer.write_all(b"partial").expect("write");
            Err("draw failed")
        });
        assert_eq!(result, Err("draw failed"));
        let mut expected = Vec::new();
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(b"partial");
        expected.extend_from_slice(SYNC_END);
        assert_eq!(buffer.bytes(), expected);
    }

    #[test]
    fn control_inside_frame_is_rejected_without_writing() {
        let (mut out, buffer) = output();
        out.in_frame = true;
        assert_eq!(
            out.copy_to_clipboard("hi").expect("in frame"),
            ControlOutcome::Rejected(RejectReason::InsideFrame)
        );
        assert_eq!(
            out.notify("T", "B").expect("in frame"),
            ControlOutcome::Rejected(RejectReason::InsideFrame)
        );
        assert_eq!(
            out.write_control(b"\x1b[?25l").expect("in frame"),
            ControlOutcome::Rejected(RejectReason::InsideFrame)
        );
        assert_eq!(
            out.set_cursor_visibility(CursorVisibility::Hide)
                .expect("in frame"),
            ControlOutcome::Rejected(RejectReason::InsideFrame)
        );
        assert!(buffer.bytes().is_empty());
    }

    #[test]
    fn raw_control_sequences_are_validated() {
        let (mut out, buffer) = output();
        assert_eq!(
            out.write_control(b"\x1b[?25l").expect("raw"),
            ControlOutcome::Emitted(EmittedControl::RawControl)
        );
        assert_eq!(
            out.set_cursor_visibility(CursorVisibility::Show)
                .expect("cursor"),
            ControlOutcome::Emitted(EmittedControl::CursorVisibility(CursorVisibility::Show))
        );
        assert_eq!(buffer.bytes(), b"\x1b[?25l\x1b[?25h");

        let before = buffer.bytes();
        assert_eq!(
            out.write_control(b"\x1b[?2026h").expect("marker"),
            ControlOutcome::Rejected(RejectReason::FrameMarker)
        );
        assert_eq!(
            out.write_control(b"\x1b[?2026l").expect("end marker"),
            ControlOutcome::Rejected(RejectReason::FrameMarker)
        );
        assert_eq!(
            out.write_control(b"\x1b[?25;2026h")
                .expect("multi-param marker"),
            ControlOutcome::Rejected(RejectReason::FrameMarker)
        );
        assert_eq!(
            out.write_control(b"\x1b[?02026l")
                .expect("leading-zero marker"),
            ControlOutcome::Rejected(RejectReason::FrameMarker)
        );
        assert_eq!(
            out.write_control(b"hello").expect("plain"),
            ControlOutcome::Rejected(RejectReason::InvalidSequence)
        );
        assert_eq!(
            out.write_control(b"\x1b]0;unterminated")
                .expect("unterminated"),
            ControlOutcome::Rejected(RejectReason::InvalidSequence)
        );
        assert_eq!(
            out.write_control(b"").expect("empty"),
            ControlOutcome::Rejected(RejectReason::Empty)
        );
        assert_eq!(
            out.write_control(b"\x1b[?25l\x1b[?25h").expect("mixed"),
            ControlOutcome::Emitted(EmittedControl::RawControl)
        );
        let osc8_url = b"\x1b]8;;https://example.com/?2026h=1&b=?2026l\x07\x1b]8;;\x07";
        assert_eq!(
            out.write_control(osc8_url)
                .expect("osc8 url containing ?2026h is not a frame marker"),
            ControlOutcome::Emitted(EmittedControl::RawControl)
        );
        let oversize = vec![0x1b; MAX_RAW_CONTROL_BYTES + 1];
        assert_eq!(
            out.write_control(&oversize).expect("oversize"),
            ControlOutcome::Rejected(RejectReason::TooLarge {
                limit: MAX_RAW_CONTROL_BYTES,
                size: MAX_RAW_CONTROL_BYTES + 1,
            })
        );
        // The rejected requests above did not change the buffer; the valid
        // mixed sequence and OSC 8 sequence did.
        let mut expected = before;
        expected.extend_from_slice(b"\x1b[?25l\x1b[?25h");
        expected.extend_from_slice(osc8_url);
        assert_eq!(buffer.bytes(), expected);
    }
}
