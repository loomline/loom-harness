//! Terminal lifecycle management built on ratatui and crossterm.

mod capability;
pub mod hyperlinks;
mod image;
mod inline;
mod osc;
mod output;
pub mod probe;
pub mod sixel;
pub mod stdin_buffer;

pub use capability::{
    CapabilityProfile, ColorDepth, InlineImageProtocol, InlineReflowMode, Multiplexer,
    NotificationMethod, TerminalMode, preferred_mode,
};
pub use hyperlinks::{
    HyperlinkOverlay, HyperlinkSpan, MAX_HYPERLINK_URL_BYTES, emit_hyperlink_row_overlay,
    open_external_url, render_buffer_with_hyperlinks, sanitize_hyperlink_url,
};
pub use image::{
    DEFAULT_MAX_KITTY_BYTES, DEFAULT_MAX_KITTY_IMAGES, FIRST_DYNAMIC_KITTY_IMAGE_ID, ImageCropRect,
    KittyCacheLookup, KittyImageCache, encode_delete_image, encode_inline_image,
    encode_kitty_delete_by_id, encode_kitty_delete_placement, encode_kitty_place,
    encode_kitty_upload, format_image_placement, format_tmux_unicode_placeholder_grid,
};
pub use inline::{
    ScrollbackStrategy, TerminalFamily, reflow_row_cap_for_family, scrollback_strategy_for_family,
};
pub use osc::{
    DEC_2031_DISABLE, DEC_2031_ENABLE, MODIFY_OTHER_KEYS_DISABLE, MODIFY_OTHER_KEYS_ENABLE,
    Osc11ProbeOutcome, Osc133Marker, OscColorReply, PointerShape, ProgramStatus,
    classify_background, contains_da1_response, encode_osc9_4_progress, encode_osc22_pointer,
    encode_osc7501, format_osc8_hyperlink, osc133_marker, parse_osc_color_reply,
    parse_osc_rgb_spec, parse_osc11_probe_buffer, program_status_for_state,
};
pub use output::{
    Capability, ControlOutcome, CursorVisibility, EmittedControl, MAX_CLIPBOARD_BYTES,
    MAX_NOTIFICATION_BODY_CHARS, MAX_NOTIFICATION_TITLE_CHARS, MAX_RAW_CONTROL_BYTES, RejectReason,
    TerminalOutput, encode_base64, encode_osc52, sanitize_notification_text,
};
pub use sixel::{
    MAX_IMAGE_INPUT_BYTES, MAX_SOURCE_DIMENSION, RgbaImageData, decode_image_bytes, encode_png,
    encode_sixel, format_sixel_placement,
};

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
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
// Kitty keyboard enhancement flag stacks are per screen buffer (main vs alt).
static KITTY_MAIN_ENABLED: AtomicBool = AtomicBool::new(false);
static KITTY_ALT_ENABLED: AtomicBool = AtomicBool::new(false);
static MODIFY_OTHER_KEYS_ENABLED: AtomicBool = AtomicBool::new(false);
static DEC_2031_ENABLED: AtomicBool = AtomicBool::new(false);
static OSC9_4_ACTIVE: AtomicBool = AtomicBool::new(false);

fn kitty_flag_for_screen(alt_screen: bool) -> &'static AtomicBool {
    if alt_screen {
        &KITTY_ALT_ENABLED
    } else {
        &KITTY_MAIN_ENABLED
    }
}

fn should_enable_mouse(mode: TerminalMode, profile: &CapabilityProfile) -> bool {
    mode == TerminalMode::Fullscreen && profile.mouse_reporting
}

fn should_enable_kitty_keyboard(profile: &CapabilityProfile) -> bool {
    profile.is_tty && !profile.ssh && profile.multiplexer.is_none() && profile.kitty_keyboard
}

fn should_enable_modify_other_keys(profile: &CapabilityProfile) -> bool {
    profile.is_tty && !profile.kitty_keyboard && profile.modify_other_keys
}

fn should_enable_dec2031(profile: &CapabilityProfile) -> bool {
    profile.is_tty && profile.dec2031_color_scheme
}

fn should_emit_osc133(profile: &CapabilityProfile) -> bool {
    // OSC 133;A terminates active OSC 7501 program status in supporting terminals.
    profile.osc133_prompt_zones && !profile.osc7501_status
}

fn fullscreen_image_protocol(
    mode: TerminalMode,
    protocol: InlineImageProtocol,
) -> InlineImageProtocol {
    // iTerm2 inline images cannot be deleted once drawn, leaving ghost pixels
    // over subsequent fullscreen frames.
    if mode == TerminalMode::Fullscreen && protocol != InlineImageProtocol::Iterm2 {
        protocol
    } else {
        InlineImageProtocol::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WelcomeImageKey {
    protocol: InlineImageProtocol,
    placement: (u16, u16, u16, u16),
    content_hash: u64,
    content_len: usize,
}

fn welcome_image_key(
    placement: (u16, u16, u16, u16),
    png: &[u8],
    protocol: InlineImageProtocol,
) -> WelcomeImageKey {
    let mut hasher = DefaultHasher::new();
    png.hash(&mut hasher);
    WelcomeImageKey {
        protocol,
        placement,
        content_hash: hasher.finish(),
        content_len: png.len(),
    }
}

fn append_welcome_image_transition(
    bytes: &mut Vec<u8>,
    previous: Option<WelcomeImageKey>,
    next: Option<(WelcomeImageKey, &[u8])>,
) -> bool {
    let next_key = next.map(|(key, _)| key);
    if next_key == previous {
        return false;
    }
    if let Some(prev) = previous
        && let Some(delete_seq) = image::encode_delete_image(prev.protocol)
    {
        bytes.extend_from_slice(delete_seq.as_bytes());
    }
    if let Some((key, png)) = next
        && let Some(seq) = image::format_image_placement(
            key.protocol,
            png,
            key.placement.0,
            key.placement.1,
            key.placement.2,
            key.placement.3,
        )
    {
        bytes.extend_from_slice(&seq);
    }
    true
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

fn build_main_to_alt_bytes(
    mut bytes: Vec<u8>,
    delete_image: Option<&'static str>,
    kitty_main: bool,
    mouse_enabled: bool,
    kitty_wanted: bool,
) -> Vec<u8> {
    if let Some(seq) = delete_image {
        bytes.extend_from_slice(seq.as_bytes());
    }
    if kitty_main {
        bytes.extend_from_slice(&keyboard_enhancement_bytes(false));
    }
    bytes.extend_from_slice(b"\x1b[?1049h\x1b[2J\x1b[H");
    if mouse_enabled {
        bytes.extend_from_slice(&mouse_capture_bytes(true));
    }
    if kitty_wanted {
        bytes.extend_from_slice(&keyboard_enhancement_bytes(true));
    }
    bytes
}

fn build_main_to_alt_cleanup_bytes(
    mouse_enabled: bool,
    kitty_wanted: bool,
    kitty_main: bool,
) -> Vec<u8> {
    let mut cleanup = Vec::new();
    if mouse_enabled {
        cleanup.extend_from_slice(&mouse_capture_bytes(false));
    }
    if kitty_wanted {
        cleanup.extend_from_slice(&keyboard_enhancement_bytes(false));
    }
    cleanup.extend_from_slice(b"\x1b[?1049l\x1b[?25h");
    if kitty_main {
        cleanup.extend_from_slice(&keyboard_enhancement_bytes(true));
    }
    cleanup
}

fn build_alt_to_main_bytes(
    delete_image: Option<&'static str>,
    mouse_enabled: bool,
    kitty_alt: bool,
    kitty_wanted: bool,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(seq) = delete_image {
        bytes.extend_from_slice(seq.as_bytes());
    }
    if mouse_enabled {
        bytes.extend_from_slice(&mouse_capture_bytes(false));
    }
    if kitty_alt {
        bytes.extend_from_slice(&keyboard_enhancement_bytes(false));
    }
    bytes.extend_from_slice(b"\x1b[?1049l\x1b[?25h\x1b[0m");
    if kitty_wanted {
        bytes.extend_from_slice(&keyboard_enhancement_bytes(true));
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
        kitty_flag_for_screen(mode == TerminalMode::Fullscreen).store(true, Ordering::SeqCst);
    }
    if should_enable_modify_other_keys(profile) {
        stdout.write_all(osc::MODIFY_OTHER_KEYS_ENABLE)?;
        MODIFY_OTHER_KEYS_ENABLED.store(true, Ordering::SeqCst);
    }
    if should_enable_dec2031(profile) {
        stdout.write_all(osc::DEC_2031_ENABLE)?;
        DEC_2031_ENABLED.store(true, Ordering::SeqCst);
    }
    stdout.flush()?;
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
    if leave_alternate_screen {
        if KITTY_ALT_ENABLED.swap(false, Ordering::SeqCst) {
            record(execute!(stdout, PopKeyboardEnhancementFlags));
        }
    } else if KITTY_MAIN_ENABLED.swap(false, Ordering::SeqCst) {
        record(execute!(stdout, PopKeyboardEnhancementFlags));
    }
    if OSC9_4_ACTIVE.swap(false, Ordering::SeqCst) {
        record(stdout.write_all(osc::encode_osc9_4_progress(false)));
    }
    if DEC_2031_ENABLED.swap(false, Ordering::SeqCst) {
        record(stdout.write_all(osc::DEC_2031_DISABLE));
    }
    if MODIFY_OTHER_KEYS_ENABLED.swap(false, Ordering::SeqCst) {
        record(stdout.write_all(osc::MODIFY_OTHER_KEYS_DISABLE));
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
        if KITTY_MAIN_ENABLED.swap(false, Ordering::SeqCst) {
            record(execute!(stdout, PopKeyboardEnhancementFlags));
        }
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
    last_progress: bool,
    inline: InlineRenderer,
    last_welcome_image: Option<WelcomeImageKey>,
    kitty_image_cache: image::KittyImageCache,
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
            last_progress: false,
            inline: InlineRenderer::default(),
            last_welcome_image: None,
            kitty_image_cache: image::KittyImageCache::with_defaults(),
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
        let image_proto = fullscreen_image_protocol(self.mode, self.output.profile().inline_images);
        if self.mode == TerminalMode::Fullscreen || self.transcript_pager_active {
            state.use_welcome_image = image_proto != InlineImageProtocol::None;
            let _span = tracing::debug_span!("tui.draw").entered();
            let draw_result = self
                .terminal
                .draw(|frame| render_frame(frame, state, theme));
            let mut bytes = self.capture.take()?;
            if let Err(error) = draw_result {
                return Err(error.into());
            }
            let next_image = if state.use_welcome_image {
                state.welcome_image_placement.and_then(|placement| {
                    let img = state.welcome.as_ref()?.logo_image.as_ref()?;
                    let key = welcome_image_key(placement, &img.png, image_proto);
                    Some((key, img.png.as_slice()))
                })
            } else {
                None
            };
            let next_key = next_image.as_ref().map(|(key, _)| *key);
            let image_changed =
                append_welcome_image_transition(&mut bytes, self.last_welcome_image, next_image);
            let result = self
                .output
                .frame(|writer| writer.write_all(&bytes).map_err(TuiError::from));
            if result.is_ok() && image_changed {
                self.last_welcome_image = next_key;
            }
            return result;
        }
        state.use_welcome_image = false;
        state.welcome_image_placement = None;
        let (width, height) = self.size()?;
        self.width = width;
        self.height = height;
        let osc133 = should_emit_osc133(self.output.profile());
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
        let osc133 = should_emit_osc133(self.output.profile());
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
        let kitty_wanted = should_enable_kitty_keyboard(self.output.profile());
        let delete_image = self
            .last_welcome_image
            .and_then(|key| image::encode_delete_image(key.protocol));
        if active {
            let fresh = new_terminal(&self.capture)?;
            let mouse_enabled =
                should_enable_mouse(TerminalMode::Fullscreen, self.output.profile());
            let kitty_main = KITTY_MAIN_ENABLED.load(Ordering::SeqCst);
            let bytes = build_main_to_alt_bytes(
                self.inline.leave_normal_screen(),
                delete_image,
                kitty_main,
                mouse_enabled,
                kitty_wanted,
            );
            if let Err(error) = self.emit_bytes(&bytes) {
                let cleanup =
                    build_main_to_alt_cleanup_bytes(mouse_enabled, kitty_wanted, kitty_main);
                let _ = self.emit_bytes(&cleanup);
                self.last_welcome_image = None;
                self.inline.reset_anchor();
                return Err(error);
            }
            if mouse_enabled {
                MOUSE_REPORTING_ENABLED.store(true, Ordering::SeqCst);
            }
            KITTY_MAIN_ENABLED.store(false, Ordering::SeqCst);
            KITTY_ALT_ENABLED.store(kitty_wanted, Ordering::SeqCst);
            self.last_welcome_image = None;
            self.terminal = fresh;
            self.transcript_pager_active = true;
            TERMINAL_ACTIVE.store(active_code(TerminalMode::Fullscreen), Ordering::SeqCst);
        } else {
            let mouse_enabled = MOUSE_REPORTING_ENABLED.load(Ordering::SeqCst);
            let kitty_alt = KITTY_ALT_ENABLED.load(Ordering::SeqCst);
            let bytes =
                build_alt_to_main_bytes(delete_image, mouse_enabled, kitty_alt, kitty_wanted);
            self.emit_bytes(&bytes)?;
            MOUSE_REPORTING_ENABLED.store(false, Ordering::SeqCst);
            KITTY_ALT_ENABLED.store(false, Ordering::SeqCst);
            KITTY_MAIN_ENABLED.store(kitty_wanted, Ordering::SeqCst);
            self.last_welcome_image = None;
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

    /// Emit an OSC 9;4 indeterminate progress indicator when supported and
    /// changed since the previous call.
    pub fn emit_progress(&mut self, active: bool) -> Result<(), TuiError> {
        if !self.state.is_active() || !self.output.profile().osc9_4_progress {
            return Ok(());
        }
        if self.last_progress == active {
            return Ok(());
        }
        let _ = self
            .output
            .write_control(osc::encode_osc9_4_progress(active))?;
        self.last_progress = active;
        OSC9_4_ACTIVE.store(active, Ordering::SeqCst);
        Ok(())
    }

    /// Enable or disable DEC mode 2031 color-scheme change reporting when
    /// supported by the capability profile.
    pub fn enable_color_scheme_reporting(&mut self, enable: bool) -> Result<(), TuiError> {
        if !self.state.is_active() || !self.output.profile().dec2031_color_scheme {
            return Ok(());
        }
        if DEC_2031_ENABLED.load(Ordering::SeqCst) == enable {
            return Ok(());
        }
        let seq = if enable {
            osc::DEC_2031_ENABLE
        } else {
            osc::DEC_2031_DISABLE
        };
        let _ = self.output.write_control(seq)?;
        DEC_2031_ENABLED.store(enable, Ordering::SeqCst);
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
        let kitty_wanted = should_enable_kitty_keyboard(self.output.profile());
        let delete_image = self
            .last_welcome_image
            .and_then(|key| image::encode_delete_image(key.protocol));
        match (self.mode, mode) {
            (TerminalMode::Fullscreen, TerminalMode::Inline) => {
                let mouse_enabled = MOUSE_REPORTING_ENABLED.load(Ordering::SeqCst);
                let kitty_alt = KITTY_ALT_ENABLED.load(Ordering::SeqCst);
                let bytes =
                    build_alt_to_main_bytes(delete_image, mouse_enabled, kitty_alt, kitty_wanted);
                self.emit_bytes(&bytes)?;
                MOUSE_REPORTING_ENABLED.store(false, Ordering::SeqCst);
                KITTY_ALT_ENABLED.store(false, Ordering::SeqCst);
                KITTY_MAIN_ENABLED.store(kitty_wanted, Ordering::SeqCst);
                self.last_welcome_image = None;
                self.mode = TerminalMode::Inline;
                TERMINAL_ACTIVE.store(active_code(TerminalMode::Inline), Ordering::SeqCst);
                self.inline.reset_anchor();
                Ok(())
            }
            (TerminalMode::Inline, TerminalMode::Fullscreen) => {
                if self.transcript_pager_active {
                    // Already on the alternate screen with mouse and alt Kitty
                    // flags active; promote mode without double-entering.
                    if let Some(seq) = delete_image {
                        let _ = self.emit_bytes(seq.as_bytes());
                    }
                    self.last_welcome_image = None;
                    self.mode = TerminalMode::Fullscreen;
                    self.transcript_pager_active = false;
                    TERMINAL_ACTIVE.store(active_code(TerminalMode::Fullscreen), Ordering::SeqCst);
                    return Ok(());
                }
                let fresh = new_terminal(&self.capture)?;
                let mouse_enabled =
                    should_enable_mouse(TerminalMode::Fullscreen, self.output.profile());
                let kitty_main = KITTY_MAIN_ENABLED.load(Ordering::SeqCst);
                let bytes = build_main_to_alt_bytes(
                    self.inline.leave_normal_screen(),
                    delete_image,
                    kitty_main,
                    mouse_enabled,
                    kitty_wanted,
                );
                if let Err(error) = self.emit_bytes(&bytes) {
                    let cleanup =
                        build_main_to_alt_cleanup_bytes(mouse_enabled, kitty_wanted, kitty_main);
                    let _ = self.emit_bytes(&cleanup);
                    self.last_welcome_image = None;
                    self.inline.reset_anchor();
                    return Err(error);
                }
                if mouse_enabled {
                    MOUSE_REPORTING_ENABLED.store(true, Ordering::SeqCst);
                }
                KITTY_MAIN_ENABLED.store(false, Ordering::SeqCst);
                KITTY_ALT_ENABLED.store(kitty_wanted, Ordering::SeqCst);
                self.last_welcome_image = None;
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

    /// Access the bounded Kitty dynamic image cache for tool-result media.
    pub fn kitty_image_cache_mut(&mut self) -> &mut image::KittyImageCache {
        &mut self.kitty_image_cache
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
        if let Some(prev) = self.last_welcome_image.take()
            && let Some(delete_seq) = image::encode_delete_image(prev.protocol)
        {
            let _ = self.emit_bytes(delete_seq.as_bytes());
        }
        let dynamic_ids = self.kitty_image_cache.drain_all();
        if !dynamic_ids.is_empty()
            && self.output.profile().inline_images == InlineImageProtocol::Kitty
        {
            let mut del = Vec::new();
            for id in dynamic_ids {
                del.extend_from_slice(image::encode_kitty_delete_by_id(id).as_bytes());
            }
            let _ = self.emit_bytes(&del);
        }
        if self.last_program_status.take().is_some() && self.output.profile().osc7501_status {
            let seq = encode_osc7501(ProgramStatus::Clear);
            let _ = self.output.write_control(&seq);
        }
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
        self.last_progress = false;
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
        self.last_welcome_image = None;
        self.last_program_status = None;
        self.last_progress = false;
        self.state.activate();
        TERMINAL_ACTIVE.store(active_code(self.mode), Ordering::SeqCst);
        Ok(())
    }

    /// Reapply terminal modes and clear cached image/status state after an
    /// external `SIGTSTP`/`SIGCONT` cycle.
    #[cfg(unix)]
    pub(crate) fn resume_after_sigcont(&mut self) -> Result<(), TuiError> {
        if !self.state.is_active() {
            return Ok(());
        }
        let _span = tracing::debug_span!("tui.sigcont").entered();
        let alt_screen = self.mode == TerminalMode::Fullscreen || self.transcript_pager_active;
        let effective_mode = if alt_screen {
            TerminalMode::Fullscreen
        } else {
            TerminalMode::Inline
        };
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        if alt_screen {
            execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        } else {
            execute!(stdout, EnableBracketedPaste)?;
        }
        let profile = self.output.profile().clone();
        if profile.focus_reporting {
            execute!(stdout, EnableFocusChange)?;
            FOCUS_REPORTING_ENABLED.store(true, Ordering::SeqCst);
        }
        if should_enable_mouse(effective_mode, &profile) {
            execute!(stdout, EnableMouseCapture)?;
            MOUSE_REPORTING_ENABLED.store(true, Ordering::SeqCst);
        }
        if should_enable_kitty_keyboard(&profile) {
            // Pop before re-pushing so depth stays 1 whether the terminal
            // preserved or cleared the stack while suspended.
            let flag = kitty_flag_for_screen(alt_screen);
            if flag.load(Ordering::SeqCst) {
                execute!(stdout, PopKeyboardEnhancementFlags)?;
            }
            execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
            flag.store(true, Ordering::SeqCst);
        }
        if should_enable_modify_other_keys(&profile) {
            stdout.write_all(osc::MODIFY_OTHER_KEYS_ENABLE)?;
            MODIFY_OTHER_KEYS_ENABLED.store(true, Ordering::SeqCst);
        }
        if should_enable_dec2031(&profile) {
            stdout.write_all(osc::DEC_2031_ENABLE)?;
            DEC_2031_ENABLED.store(true, Ordering::SeqCst);
        }
        stdout.flush()?;
        if alt_screen {
            let fresh = new_terminal(&self.capture)?;
            self.emit_bytes(b"\x1b[2J\x1b[H")?;
            self.terminal = fresh;
        } else {
            self.inline.reset_anchor();
        }
        let size = self.terminal.size()?;
        self.width = size.width;
        self.height = size.height;
        self.last_welcome_image = None;
        self.last_program_status = None;
        self.last_progress = false;
        OSC9_4_ACTIVE.store(false, Ordering::SeqCst);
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
#[path = "mod_tests.rs"]
mod tests;
