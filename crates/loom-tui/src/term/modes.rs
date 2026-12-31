//! Pure terminal mode predicates and screen-transition byte builders.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};

use super::capability::{CapabilityProfile, InlineImageProtocol, TerminalMode};
use super::image;

pub(super) const ACTIVE_INACTIVE: u8 = 0;
pub(super) const ACTIVE_FULLSCREEN: u8 = 1;
pub(super) const ACTIVE_INLINE: u8 = 2;

/// CSI sequence enabling button press/release (1000), drag motion (1002),
/// and SGR extended coordinates (1006). Hover motion (1003) is omitted because
/// both `input.rs` and `stdin_buffer.rs` drop hover events.
#[cfg(not(windows))]
pub(super) const MOUSE_CAPTURE_ENABLE: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";
/// CSI sequence disabling all mouse tracking modes (including 1003 in case an
/// outer program left it enabled) in reverse order.
#[cfg(not(windows))]
pub(super) const MOUSE_CAPTURE_DISABLE: &[u8] = b"\x1b[?1003l\x1b[?1006l\x1b[?1002l\x1b[?1000l";

pub(super) fn uses_alt_screen(mode: TerminalMode, transcript_pager_active: bool) -> bool {
    mode == TerminalMode::Fullscreen || transcript_pager_active
}

pub(super) fn effective_screen_mode(
    mode: TerminalMode,
    transcript_pager_active: bool,
) -> TerminalMode {
    if uses_alt_screen(mode, transcript_pager_active) {
        TerminalMode::Fullscreen
    } else {
        TerminalMode::Inline
    }
}

pub(super) fn should_enable_mouse(mode: TerminalMode, profile: &CapabilityProfile) -> bool {
    mode == TerminalMode::Fullscreen && profile.mouse_reporting
}

pub(super) fn should_enable_kitty_keyboard(profile: &CapabilityProfile) -> bool {
    profile.is_tty && !profile.ssh && profile.multiplexer.is_none() && profile.kitty_keyboard
}

pub(super) fn should_enable_modify_other_keys(profile: &CapabilityProfile) -> bool {
    profile.is_tty && !profile.kitty_keyboard && profile.modify_other_keys
}

pub(super) fn should_enable_dec2031(profile: &CapabilityProfile) -> bool {
    profile.is_tty && profile.dec2031_color_scheme
}

pub(super) fn should_emit_osc133(profile: &CapabilityProfile) -> bool {
    // OSC 133;A terminates active OSC 7501 program status in supporting terminals.
    profile.osc133_prompt_zones && !profile.osc7501_status
}

pub(super) fn fullscreen_image_protocol(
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
pub(super) struct WelcomeImageKey {
    pub(super) protocol: InlineImageProtocol,
    placement: (u16, u16, u16, u16),
    content_hash: u64,
    content_len: usize,
}

pub(super) fn welcome_image_key(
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

pub(super) fn append_welcome_image_transition(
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

#[cfg(not(windows))]
pub(super) fn mouse_capture_bytes(enable: bool) -> Vec<u8> {
    if enable {
        MOUSE_CAPTURE_ENABLE.to_vec()
    } else {
        MOUSE_CAPTURE_DISABLE.to_vec()
    }
}

#[cfg(windows)]
pub(super) fn mouse_capture_bytes(_enable: bool) -> Vec<u8> {
    Vec::new()
}

pub(super) fn keyboard_enhancement_bytes(enable: bool) -> Vec<u8> {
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

pub(super) fn build_main_to_alt_bytes(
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

pub(super) fn build_main_to_alt_cleanup_bytes(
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

pub(super) fn build_alt_to_main_bytes(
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

pub(super) fn active_code(mode: TerminalMode) -> u8 {
    match mode {
        TerminalMode::Fullscreen => ACTIVE_FULLSCREEN,
        TerminalMode::Inline => ACTIVE_INLINE,
    }
}
