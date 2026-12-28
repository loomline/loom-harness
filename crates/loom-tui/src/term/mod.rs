//! Terminal lifecycle management built on ratatui and crossterm.

mod capability;
mod image;
mod inline;
mod osc;
mod output;

pub use capability::{
    CapabilityProfile, ColorDepth, InlineImageProtocol, InlineReflowMode, Multiplexer,
    NotificationMethod, TerminalMode, preferred_mode,
};
pub use image::{encode_delete_image, encode_inline_image, format_image_placement};
pub use osc::{
    Osc11ProbeOutcome, Osc133Marker, ProgramStatus, contains_da1_response, encode_osc7501,
    format_osc8_hyperlink, osc133_marker, parse_osc11_probe_buffer, program_status_for_state,
};
pub use output::{
    Capability, ControlOutcome, CursorVisibility, EmittedControl, MAX_CLIPBOARD_BYTES,
    MAX_NOTIFICATION_BODY_CHARS, MAX_NOTIFICATION_TITLE_CHARS, MAX_RAW_CONTROL_BYTES, RejectReason,
    TerminalOutput, encode_base64, encode_osc52, sanitize_notification_text,
};

use std::io::Write;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crossterm::cursor;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;

use crate::app::AppState;
use crate::error::TuiError;
use crate::theme::Theme;
use crate::view::render_frame;

use inline::InlineRenderer;

/// Begin synchronized output sequence (DEC mode 2026).
pub const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
/// End synchronized output sequence (DEC mode 2026).
pub const SYNC_END: &[u8] = b"\x1b[?2026l";

const ACTIVE_INACTIVE: u8 = 0;
const ACTIVE_FULLSCREEN: u8 = 1;
const ACTIVE_INLINE: u8 = 2;

static PANIC_HOOK: Once = Once::new();
static TERMINAL_ACTIVE: AtomicU8 = AtomicU8::new(ACTIVE_INACTIVE);
static FOCUS_REPORTING_ENABLED: AtomicBool = AtomicBool::new(false);
static MOUSE_REPORTING_ENABLED: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCEMENT_ENABLED: AtomicBool = AtomicBool::new(false);

fn should_enable_mouse(mode: TerminalMode, profile: &CapabilityProfile) -> bool {
    mode == TerminalMode::Fullscreen && profile.mouse_reporting
}

fn should_enable_kitty_keyboard(profile: &CapabilityProfile) -> bool {
    profile.is_tty && !profile.ssh && profile.multiplexer.is_none() && profile.kitty_keyboard
}

fn mouse_capture_bytes(enable: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if enable {
        let _ = crossterm::queue!(&mut bytes, EnableMouseCapture);
    } else {
        let _ = crossterm::queue!(&mut bytes, DisableMouseCapture);
    }
    bytes
}

#[cfg(test)]
fn keyboard_enhancement_bytes(enable: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if enable {
        let _ = crossterm::queue!(
            &mut bytes,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    } else {
        let _ = crossterm::queue!(&mut bytes, PopKeyboardEnhancementFlags);
    }
    bytes
}

fn enable_input_modes(
    stdout: &mut std::io::Stdout,
    mode: TerminalMode,
    profile: &CapabilityProfile,
) -> std::io::Result<()> {
    if profile.focus_reporting {
        execute!(stdout, EnableFocusChange)?;
        FOCUS_REPORTING_ENABLED.store(true, Ordering::SeqCst);
    }
    if should_enable_mouse(mode, profile) {
        execute!(stdout, EnableMouseCapture)?;
        MOUSE_REPORTING_ENABLED.store(true, Ordering::SeqCst);
    }
    if should_enable_kitty_keyboard(profile) {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        KEYBOARD_ENHANCEMENT_ENABLED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn active_code(mode: TerminalMode) -> u8 {
    match mode {
        TerminalMode::Fullscreen => ACTIVE_FULLSCREEN,
        TerminalMode::Inline => ACTIVE_INLINE,
    }
}

/// Run `draw` between synchronized-output markers on `writer`.
///
/// The end marker is always written, even when `draw` returns an error, so a
/// failed frame cannot leave the terminal in synchronized-update mode. Errors
/// writing the markers themselves are ignored because the framed draw reports
/// its own output failures.
pub fn synchronized_frame<W: Write, E>(
    writer: &mut W,
    draw: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    struct SyncEnd<'a, W: Write> {
        writer: &'a mut W,
    }

    impl<W: Write> Drop for SyncEnd<'_, W> {
        fn drop(&mut self) {
            let _ = self.writer.write_all(SYNC_END);
            let _ = self.writer.flush();
        }
    }

    let _ = writer.write_all(SYNC_BEGIN);
    let _ = writer.flush();
    let guard = SyncEnd { writer };
    let result = draw();
    drop(guard);
    result
}

/// Tracks whether the terminal session (raw mode and screen mode) is active.
#[derive(Debug, Default)]
struct ActiveFlag {
    active: bool,
}

impl ActiveFlag {
    fn is_active(&self) -> bool {
        self.active
    }

    fn activate(&mut self) -> bool {
        let changed = !self.active;
        self.active = true;
        changed
    }

    fn deactivate(&mut self) -> bool {
        let changed = self.active;
        self.active = false;
        changed
    }
}

fn restore_terminal_io(leave_alternate_screen: bool) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    let mut first_error: Option<std::io::Error> = None;
    let mut record = |result: std::io::Result<()>| {
        if let Err(error) = result
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    };
    if KEYBOARD_ENHANCEMENT_ENABLED.swap(false, Ordering::SeqCst) {
        record(execute!(stdout, PopKeyboardEnhancementFlags));
    }
    if FOCUS_REPORTING_ENABLED.swap(false, Ordering::SeqCst) {
        record(execute!(stdout, DisableFocusChange));
    }
    if MOUSE_REPORTING_ENABLED.swap(false, Ordering::SeqCst) {
        record(execute!(stdout, DisableMouseCapture));
    }
    record(execute!(stdout, DisableBracketedPaste));
    if leave_alternate_screen {
        record(execute!(stdout, LeaveAlternateScreen));
    }
    record(disable_raw_mode());
    record(execute!(stdout, ResetColor, cursor::Show));
    record(stdout.flush());
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let active = TERMINAL_ACTIVE.swap(ACTIVE_INACTIVE, Ordering::SeqCst);
            if active != ACTIVE_INACTIVE {
                let _ = restore_terminal_io(active == ACTIVE_FULLSCREEN);
            }
            previous(info);
        }));
    });
}

/// Buffer a ratatui frame's backend writes so they can be emitted through the
/// serialized output arbiter.
#[derive(Clone, Default)]
struct CaptureWriter {
    buffer: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl CaptureWriter {
    fn take(&self) -> std::io::Result<Vec<u8>> {
        let mut buffer = self
            .buffer
            .lock()
            .map_err(|_| std::io::Error::other("terminal capture buffer poisoned"))?;
        Ok(std::mem::take(&mut *buffer))
    }
}

impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buffer
            .lock()
            .map_err(|_| std::io::Error::other("terminal capture buffer poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An entered terminal session.
///
/// Enables raw mode and bracketed paste. Fullscreen mode also enters the
/// alternate screen and, when the capability profile supports mouse reporting,
/// enables mouse capture; inline mode keeps the normal screen and mouse capture
/// disabled so committed transcript rows and terminal-native selection stay
/// intact. Dropping the session restores the terminal best-effort. Panics
/// restore the terminal through a chained panic hook installed once.
///
/// Frames and control writes share [`TerminalOutput`], so they cannot
/// interleave; every session method that emits takes `&mut self`.
pub struct TerminalSession {
    terminal: ratatui::Terminal<CrosstermBackend<CaptureWriter>>,
    capture: CaptureWriter,
    output: TerminalOutput<std::io::Stdout>,
    state: ActiveFlag,
    mode: TerminalMode,
    transcript_pager_active: bool,
    last_program_status: Option<ProgramStatus>,
    inline: InlineRenderer,
    last_welcome_image: Option<(u16, u16, u16, u16)>,
    width: u16,
    height: u16,
}

impl TerminalSession {
    /// Enter the preferred terminal mode for the detected capability profile.
    pub fn enter() -> Result<Self, TuiError> {
        let profile = CapabilityProfile::detect();
        Self::enter_with_profile(profile.preferred_mode(None), profile)
    }

    /// Enter raw mode, bracketed paste, and the alternate screen for fullscreen
    /// mode or the normal screen for inline mode.
    pub fn enter_with_mode(mode: TerminalMode) -> Result<Self, TuiError> {
        Self::enter_with_profile(mode, CapabilityProfile::detect())
    }

    /// Enter with an already-resolved capability profile.
    ///
    /// Focus reporting is enabled only when `profile.focus_reporting` is set;
    /// restoration always disables it so a failed or absent enter cannot leave
    /// focus sequences enabled.
    pub fn enter_with_profile(
        mode: TerminalMode,
        profile: CapabilityProfile,
    ) -> Result<Self, TuiError> {
        let _span = tracing::debug_span!("tui.enter").entered();
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        let entered = match mode {
            TerminalMode::Fullscreen => {
                execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)
            }
            TerminalMode::Inline => execute!(stdout, EnableBracketedPaste),
        };
        if let Err(error) = entered {
            let _ = restore_terminal_io(mode == TerminalMode::Fullscreen);
            return Err(error.into());
        }
        if let Err(error) = enable_input_modes(&mut stdout, mode, &profile) {
            let _ = restore_terminal_io(mode == TerminalMode::Fullscreen);
            return Err(error.into());
        }
        let capture = CaptureWriter::default();
        let terminal = match new_terminal(&capture) {
            Ok(terminal) => terminal,
            Err(error) => {
                let _ = restore_terminal_io(mode == TerminalMode::Fullscreen);
                return Err(error);
            }
        };
        let size = match terminal.size() {
            Ok(size) => size,
            Err(error) => {
                let _ = restore_terminal_io(mode == TerminalMode::Fullscreen);
                return Err(error.into());
            }
        };
        TERMINAL_ACTIVE.store(active_code(mode), Ordering::SeqCst);
        Ok(Self {
            terminal,
            capture,
            output: TerminalOutput::new(std::io::stdout(), profile),
            state: ActiveFlag { active: true },
            mode,
            transcript_pager_active: false,
            last_program_status: None,
            inline: InlineRenderer::default(),
            last_welcome_image: None,
            width: size.width,
            height: size.height,
        })
    }

    /// Draw one frame through the serialized output arbiter.
    pub fn draw<F>(&mut self, draw: F) -> Result<(), TuiError>
    where
        F: FnOnce(&mut ratatui::Frame<'_>),
    {
        let _span = tracing::debug_span!("tui.draw").entered();
        let draw_result = self.terminal.draw(draw);
        let bytes = self.capture.take()?;
        if let Err(error) = draw_result {
            return Err(error.into());
        }
        let output = &mut self.output;
        output.frame(|writer| writer.write_all(&bytes).map_err(TuiError::from))
    }

    /// Draw the application state in the current terminal mode.
    pub fn draw_state(&mut self, state: &mut AppState, theme: &Theme) -> Result<(), TuiError> {
        let image_proto = self.output.profile().inline_images;
        if self.mode == TerminalMode::Fullscreen || self.transcript_pager_active {
            state.use_welcome_image =
                self.mode == TerminalMode::Fullscreen && image_proto != InlineImageProtocol::None;
            self.draw(|frame| render_frame(frame, state, theme))?;
            let next_placement = if state.use_welcome_image {
                state.welcome_image_placement
            } else {
                None
            };
            if next_placement != self.last_welcome_image {
                if let Some(delete_seq) = image::encode_delete_image(image_proto)
                    && self.last_welcome_image.is_some()
                {
                    let _ = self
                        .output
                        .frame(|w| w.write_all(delete_seq.as_bytes()).map_err(TuiError::from));
                }
                if let Some((x, y, cols, rows)) = next_placement
                    && let Some(img) = state.welcome.as_ref().and_then(|w| w.logo_image.as_ref())
                    && let Some(seq) =
                        image::format_image_placement(image_proto, &img.png, x, y, cols, rows)
                {
                    let _ = self
                        .output
                        .frame(|w| w.write_all(&seq).map_err(TuiError::from));
                }
                self.last_welcome_image = next_placement;
            }
            return Ok(());
        }
        state.use_welcome_image = false;
        state.welcome_image_placement = None;
        let (width, height) = self.size()?;
        self.width = width;
        self.height = height;
        let osc133 = self.output.profile().osc133_prompt_zones;
        let bytes = self
            .inline
            .build_frame_with_osc(state, width, height, theme, osc133);
        if bytes.is_empty() {
            return Ok(());
        }
        let output = &mut self.output;
        output.frame(|writer| writer.write_all(&bytes).map_err(TuiError::from))
    }

    /// Clear and re-emit inline scrollback at the current terminal width.
    pub fn reflow_inline(&mut self, state: &mut AppState, theme: &Theme) -> Result<(), TuiError> {
        if self.mode != TerminalMode::Inline || self.transcript_pager_active {
            return Ok(());
        }
        let (width, height) = self.size()?;
        self.width = width;
        self.height = height;
        let osc133 = self.output.profile().osc133_prompt_zones;
        let bytes = self.inline.reflow(state, width, height, theme, osc133);
        if bytes.is_empty() {
            return Ok(());
        }
        let output = &mut self.output;
        output.frame(|writer| writer.write_all(&bytes).map_err(TuiError::from))
    }

    /// Toggle temporary alternate-screen viewing while keeping inline mode as
    /// the session's primary display mode.
    pub fn set_transcript_pager(&mut self, active: bool) -> Result<(), TuiError> {
        if !self.state.is_active() {
            return Err(TuiError::terminal("terminal session is not active"));
        }
        if self.mode != TerminalMode::Inline || self.transcript_pager_active == active {
            return Ok(());
        }
        if active {
            let fresh = new_terminal(&self.capture)?;
            let mouse_enabled =
                should_enable_mouse(TerminalMode::Fullscreen, self.output.profile());
            let mut bytes = self.inline.leave_normal_screen();
            bytes.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[H");
            if mouse_enabled {
                bytes.extend_from_slice(&mouse_capture_bytes(true));
            }
            if let Err(error) = self.emit_bytes(&bytes) {
                let mut cleanup = Vec::new();
                if mouse_enabled {
                    cleanup.extend_from_slice(&mouse_capture_bytes(false));
                }
                cleanup.extend_from_slice(b"\x1b[?1049l\x1b[?25h");
                let _ = self.emit_bytes(&cleanup);
                self.inline.reset_anchor();
                return Err(error);
            }
            if mouse_enabled {
                MOUSE_REPORTING_ENABLED.store(true, Ordering::SeqCst);
            }
            self.terminal = fresh;
            self.transcript_pager_active = true;
            TERMINAL_ACTIVE.store(active_code(TerminalMode::Fullscreen), Ordering::SeqCst);
        } else {
            let mut bytes = Vec::new();
            if MOUSE_REPORTING_ENABLED.load(Ordering::SeqCst) {
                bytes.extend_from_slice(&mouse_capture_bytes(false));
            }
            bytes.extend_from_slice(b"\x1b[?1049l\x1b[?25h\x1b[0m");
            self.emit_bytes(&bytes)?;
            MOUSE_REPORTING_ENABLED.store(false, Ordering::SeqCst);
            self.transcript_pager_active = false;
            TERMINAL_ACTIVE.store(active_code(TerminalMode::Inline), Ordering::SeqCst);
            self.inline.reset_anchor();
        }
        Ok(())
    }

    /// Emit an OSC 7501 program status notification when supported by the
    /// capability profile and the derived status changed since the last call.
    pub fn emit_program_status(&mut self, state: &AppState) -> Result<(), TuiError> {
        if !self.state.is_active() || !self.output.profile().osc7501_status {
            return Ok(());
        }
        let next = program_status_for_state(state);
        if self.last_program_status == Some(next) {
            return Ok(());
        }
        let seq = encode_osc7501(next);
        let _ = self.output.write_control(&seq)?;
        self.last_program_status = Some(next);
        Ok(())
    }

    /// Current terminal mode.
    pub fn mode(&self) -> TerminalMode {
        self.mode
    }

    /// Switch between fullscreen and inline modes while keeping the session
    /// active and preserving the application state owned by the caller.
    ///
    /// Fullscreen-to-inline leaves the alternate screen and resets the inline
    /// anchor so the next inline frame commits finalized transcript rows to
    /// native scrollback once. Inline-to-fullscreen clears the live region
    /// first, enters the alternate screen, and starts a fresh fullscreen frame
    /// buffer. On failure the original mode remains active.
    pub fn set_mode(&mut self, mode: TerminalMode) -> Result<(), TuiError> {
        if !self.state.is_active() {
            return Err(TuiError::terminal("terminal session is not active"));
        }
        if self.mode == mode {
            return Ok(());
        }
        let _span = tracing::debug_span!("tui.set_mode").entered();
        match (self.mode, mode) {
            (TerminalMode::Fullscreen, TerminalMode::Inline) => {
                let mut bytes = Vec::new();
                if MOUSE_REPORTING_ENABLED.load(Ordering::SeqCst) {
                    bytes.extend_from_slice(&mouse_capture_bytes(false));
                }
                bytes.extend_from_slice(b"\x1b[?1049l\x1b[?25h\x1b[0m");
                self.emit_bytes(&bytes)?;
                MOUSE_REPORTING_ENABLED.store(false, Ordering::SeqCst);
                self.mode = TerminalMode::Inline;
                TERMINAL_ACTIVE.store(active_code(TerminalMode::Inline), Ordering::SeqCst);
                self.inline.reset_anchor();
                Ok(())
            }
            (TerminalMode::Inline, TerminalMode::Fullscreen) => {
                let fresh = new_terminal(&self.capture)?;
                let mouse_enabled =
                    should_enable_mouse(TerminalMode::Fullscreen, self.output.profile());
                let mut bytes = self.inline.leave_normal_screen();
                bytes.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[H");
                if mouse_enabled {
                    bytes.extend_from_slice(&mouse_capture_bytes(true));
                }
                if let Err(error) = self.emit_bytes(&bytes) {
                    let mut cleanup = Vec::new();
                    if mouse_enabled {
                        cleanup.extend_from_slice(&mouse_capture_bytes(false));
                    }
                    cleanup.extend_from_slice(b"\x1b[?1049l\x1b[?25h");
                    let _ = self.emit_bytes(&cleanup);
                    self.inline.reset_anchor();
                    return Err(error);
                }
                if mouse_enabled {
                    MOUSE_REPORTING_ENABLED.store(true, Ordering::SeqCst);
                }
                self.terminal = fresh;
                self.mode = TerminalMode::Fullscreen;
                self.transcript_pager_active = false;
                TERMINAL_ACTIVE.store(active_code(TerminalMode::Fullscreen), Ordering::SeqCst);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn emit_bytes(&mut self, bytes: &[u8]) -> Result<(), TuiError> {
        let output = &mut self.output;
        output.frame(|writer| writer.write_all(bytes).map_err(TuiError::from))
    }

    /// Capability profile used for frame synchronization and control gating.
    pub fn capability_profile(&self) -> &CapabilityProfile {
        self.output.profile()
    }

    /// Copy `text` to the terminal clipboard through the serialized path.
    pub fn copy_to_clipboard(&mut self, text: &str) -> Result<ControlOutcome, TuiError> {
        if !self.state.is_active() {
            return Ok(ControlOutcome::Rejected(RejectReason::Inactive));
        }
        Ok(self.output.copy_to_clipboard(text)?)
    }

    /// Emit a desktop notification through the serialized path.
    pub fn notify(&mut self, title: &str, body: &str) -> Result<ControlOutcome, TuiError> {
        if !self.state.is_active() {
            return Ok(ControlOutcome::Rejected(RejectReason::Inactive));
        }
        Ok(self.output.notify(title, body)?)
    }

    /// Emit a validated raw control sequence between frames.
    pub fn write_control(&mut self, sequence: &[u8]) -> Result<ControlOutcome, TuiError> {
        if !self.state.is_active() {
            return Ok(ControlOutcome::Rejected(RejectReason::Inactive));
        }
        Ok(self.output.write_control(sequence)?)
    }

    /// Show or hide the cursor between frames.
    pub fn set_cursor_visibility(
        &mut self,
        visibility: CursorVisibility,
    ) -> Result<ControlOutcome, TuiError> {
        if !self.state.is_active() {
            return Ok(ControlOutcome::Rejected(RejectReason::Inactive));
        }
        Ok(self.output.set_cursor_visibility(visibility)?)
    }

    /// Current terminal size in columns and rows.
    pub fn size(&self) -> Result<(u16, u16), TuiError> {
        let size = self.terminal.size()?;
        Ok((size.width, size.height))
    }

    /// Leave the active screen mode and raw mode.
    ///
    /// Only fullscreen mode leaves the alternate screen; inline restore leaves
    /// native scrollback intact. Idempotent: restoring an already-restored
    /// session is a no-op.
    pub fn restore(&mut self) -> Result<(), TuiError> {
        if !self.state.is_active() {
            return Ok(());
        }
        let _span = tracing::debug_span!("tui.restore").entered();
        let leave_alt = self.mode == TerminalMode::Fullscreen || self.transcript_pager_active;
        if !leave_alt {
            // Clear only the live region; committed transcript rows stay in
            // native scrollback.
            let bytes = self.inline.leave_normal_screen();
            if !bytes.is_empty() {
                let _ = self.emit_bytes(&bytes);
            }
        }
        restore_terminal_io(leave_alt)?;
        self.transcript_pager_active = false;
        self.state.deactivate();
        TERMINAL_ACTIVE.store(ACTIVE_INACTIVE, Ordering::SeqCst);
        Ok(())
    }

    /// Re-enter raw mode and the active screen mode after a restore.
    ///
    /// Idempotent: re-entering an active session is a no-op. Fullscreen resets
    /// the ratatui buffer so stale cells from before the handoff are redrawn;
    /// inline starts a new segment without clearing scrollback.
    pub fn reenter(&mut self) -> Result<(), TuiError> {
        if self.state.is_active() {
            return Ok(());
        }
        let _span = tracing::debug_span!("tui.reenter").entered();
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        let entered = match self.mode {
            TerminalMode::Fullscreen => {
                execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)
            }
            TerminalMode::Inline => execute!(stdout, EnableBracketedPaste),
        };
        if let Err(error) = entered {
            let _ = restore_terminal_io(self.mode == TerminalMode::Fullscreen);
            return Err(error.into());
        }
        if let Err(error) = enable_input_modes(&mut stdout, self.mode, self.output.profile()) {
            let _ = restore_terminal_io(self.mode == TerminalMode::Fullscreen);
            return Err(error.into());
        }
        match self.mode {
            TerminalMode::Fullscreen => {
                let fresh = match new_terminal(&self.capture) {
                    Ok(terminal) => terminal,
                    Err(error) => {
                        let _ = restore_terminal_io(true);
                        return Err(error);
                    }
                };
                if let Err(error) = self.emit_bytes(b"\x1b[2J\x1b[H") {
                    let _ = restore_terminal_io(true);
                    return Err(error);
                }
                self.terminal = fresh;
            }
            TerminalMode::Inline => {
                self.inline.reset_anchor();
            }
        }
        self.state.activate();
        TERMINAL_ACTIVE.store(active_code(self.mode), Ordering::SeqCst);
        Ok(())
    }

    /// Suspend the process with `SIGTSTP`, restoring the terminal first.
    ///
    /// After the process resumes, the terminal is re-entered in the same mode.
    #[cfg(unix)]
    pub fn suspend(&mut self) -> Result<(), TuiError> {
        let _span = tracing::debug_span!("tui.suspend").entered();
        self.restore()?;
        let raised = unsafe { libc::raise(libc::SIGTSTP) };
        let reentered = self.reenter();
        if raised != 0 {
            let error = std::io::Error::last_os_error();
            reentered?;
            return Err(TuiError::terminal(format!(
                "failed to raise SIGTSTP: {error}"
            )));
        }
        reentered
    }

    /// Suspend is a no-op on non-Unix platforms.
    #[cfg(not(unix))]
    pub fn suspend(&mut self) -> Result<(), TuiError> {
        Ok(())
    }
}

fn new_terminal(
    capture: &CaptureWriter,
) -> Result<ratatui::Terminal<CrosstermBackend<CaptureWriter>>, TuiError> {
    ratatui::Terminal::new(CrosstermBackend::new(capture.clone())).map_err(TuiError::from)
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if self.state.is_active() {
            let _ = self.restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synchronized_frame_writes_markers_on_success() {
        let mut writer = Vec::new();
        let result: Result<(), &str> = synchronized_frame(&mut writer, || Ok(()));
        assert_eq!(result, Ok(()));
        let mut expected = Vec::new();
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(SYNC_END);
        assert_eq!(writer, expected);
    }

    #[test]
    fn synchronized_frame_writes_end_marker_on_error() {
        let mut writer = Vec::new();
        let result: Result<(), &str> = synchronized_frame(&mut writer, || Err("draw failed"));
        assert_eq!(result, Err("draw failed"));
        let mut expected = Vec::new();
        expected.extend_from_slice(SYNC_BEGIN);
        expected.extend_from_slice(SYNC_END);
        assert_eq!(writer, expected);
    }

    #[test]
    fn mouse_capture_only_enabled_for_fullscreen_capable_profile() {
        let mut profile = CapabilityProfile {
            mouse_reporting: true,
            ..CapabilityProfile::default()
        };
        assert!(should_enable_mouse(TerminalMode::Fullscreen, &profile));
        assert!(!should_enable_mouse(TerminalMode::Inline, &profile));
        profile.mouse_reporting = false;
        assert!(!should_enable_mouse(TerminalMode::Fullscreen, &profile));
        // crossterm routes mouse capture through the WinAPI console mode on
        // Windows instead of emitting escape sequences, so queueing the
        // command there produces no bytes.
        #[cfg(not(windows))]
        {
            let enable = mouse_capture_bytes(true);
            let disable = mouse_capture_bytes(false);
            assert!(!enable.is_empty());
            assert!(!disable.is_empty());
            assert_ne!(enable, disable);
        }
        #[cfg(windows)]
        {
            assert!(mouse_capture_bytes(true).is_empty());
            assert!(mouse_capture_bytes(false).is_empty());
        }
    }

    #[test]
    fn kitty_keyboard_requires_local_tty_without_mux_or_ssh() {
        let mut profile = CapabilityProfile {
            is_tty: true,
            kitty_keyboard: true,
            ..CapabilityProfile::default()
        };
        assert!(should_enable_kitty_keyboard(&profile));

        profile.ssh = true;
        assert!(!should_enable_kitty_keyboard(&profile));
        profile.ssh = false;

        profile.multiplexer = Some(Multiplexer::Tmux);
        assert!(!should_enable_kitty_keyboard(&profile));
        profile.multiplexer = None;

        profile.is_tty = false;
        assert!(!should_enable_kitty_keyboard(&profile));
        profile.is_tty = true;

        profile.kitty_keyboard = false;
        assert!(!should_enable_kitty_keyboard(&profile));

        #[cfg(not(windows))]
        {
            let push = keyboard_enhancement_bytes(true);
            let pop = keyboard_enhancement_bytes(false);
            assert!(!push.is_empty());
            assert!(!pop.is_empty());
            assert_ne!(push, pop);
        }
        #[cfg(windows)]
        {
            assert!(keyboard_enhancement_bytes(true).is_empty());
            assert!(keyboard_enhancement_bytes(false).is_empty());
        }
    }

    #[test]
    fn active_flag_transitions_are_idempotent() {
        let mut flag = ActiveFlag::default();
        assert!(!flag.is_active());
        assert!(!flag.deactivate());
        assert!(flag.activate());
        assert!(!flag.activate());
        assert!(flag.is_active());
        assert!(flag.deactivate());
        assert!(!flag.deactivate());
        assert!(!flag.is_active());
    }
}
