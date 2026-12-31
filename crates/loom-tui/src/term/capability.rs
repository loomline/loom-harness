//! Pure terminal capability detection and fullscreen/inline mode policy.
//!
//! Detection is conservative: a terminal only claims a capability when its
//! identity is known and the capability is part of that terminal's documented
//! feature set. Unknown terminals, `TERM=dumb`, non-terminals, SSH sessions,
//! and sessions behind an unknown multiplexer outer terminal claim nothing.

/// A terminal multiplexer wrapping the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Multiplexer {
    /// tmux (`TMUX` or a `tmux-*` `TERM`).
    Tmux,
    /// GNU screen (`STY` or a `screen-*` `TERM`).
    Screen,
    /// Zellij (`ZELLIJ` or `ZELLIJ_SESSION_NAME`).
    Zellij,
}

impl Multiplexer {
    /// Short lowercase name for diagnostics and configuration.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmux => "tmux",
            Self::Screen => "screen",
            Self::Zellij => "zellij",
        }
    }
}

/// Rendering mode preference for the terminal frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMode {
    /// Alternate-screen fullscreen UI.
    Fullscreen,
    /// Inline (scrollback-preserving) UI.
    Inline,
}

impl TerminalMode {
    /// Parse a mode name, case-insensitively, ignoring surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fullscreen" | "full" => Some(Self::Fullscreen),
            "inline" => Some(Self::Inline),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Inline => "inline",
        }
    }
}

/// Opt-in policy for re-emitting inline scrollback when terminal width changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InlineReflowMode {
    /// Never clear and re-emit committed inline scrollback on resize.
    #[default]
    Off,
    /// Reflow on width changes only when not running inside a multiplexer.
    NonMux,
    /// Always reflow on width changes in inline mode.
    Always,
}

impl InlineReflowMode {
    /// Parse an inline reflow mode name case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" => Some(Self::Off),
            "nonmux" | "non-mux" | "non_mux" => Some(Self::NonMux),
            "always" | "on" | "true" | "1" => Some(Self::Always),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NonMux => "nonmux",
            Self::Always => "always",
        }
    }

    /// Whether inline reflow should run under `profile`.
    pub fn should_reflow(self, profile: &CapabilityProfile) -> bool {
        match self {
            Self::Off => false,
            Self::NonMux => profile.multiplexer.is_none(),
            Self::Always => true,
        }
    }
}

/// Notification escape sequence chosen for a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationMethod {
    /// OSC 777 (`notify` title and body), preferred when supported.
    Osc777,
    /// OSC 9 (single message, commonly supported by iTerm2/Windows Terminal).
    Osc9,
    /// BEL fallback.
    Bel,
}

/// Inline raster image protocol supported by a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InlineImageProtocol {
    /// No inline image protocol detected; fall back to half-block characters.
    #[default]
    None,
    /// iTerm2 OSC 1337 inline image protocol (iTerm2).
    Iterm2,
    /// Kitty graphics APC protocol (Kitty, Ghostty, WezTerm).
    Kitty,
}

/// Terminal color depth capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum ColorDepth {
    /// No color output (`NO_COLOR` set and non-empty).
    None,
    /// Basic 16-color ANSI palette.
    #[default]
    Ansi16,
    /// 256-color indexed ANSI palette.
    Ansi256,
    /// 24-bit RGB truecolor.
    TrueColor,
}

impl ColorDepth {
    /// Detect color depth from an environment lookup without reading the
    /// process environment directly.
    ///
    /// Precedence:
    /// 1. Non-empty `NO_COLOR` -> [`ColorDepth::None`]
    /// 2. `COLORTERM` equal to `truecolor` or `24bit` -> [`ColorDepth::TrueColor`]
    /// 3. `TERM` containing `256color` -> [`ColorDepth::Ansi256`]
    /// 4. Otherwise -> [`ColorDepth::Ansi16`]
    pub fn detect_from_env(env: &dyn Fn(&str) -> Option<String>) -> Self {
        if env("NO_COLOR").is_some_and(|value| !value.is_empty()) {
            return Self::None;
        }
        if let Some(colorterm) = env("COLORTERM") {
            let lower = colorterm.trim().to_ascii_lowercase();
            if lower == "truecolor" || lower == "24bit" {
                return Self::TrueColor;
            }
        }
        if let Some(term) = env("TERM")
            && term.to_ascii_lowercase().contains("256color")
        {
            return Self::Ansi256;
        }
        Self::Ansi16
    }
}

/// Snapshot of terminal capabilities and environment facts.
///
/// The struct is plain data so it is cheap to copy into the output arbiter
/// and to build directly in tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityProfile {
    /// Whether the output stream is a terminal. A false value disables every
    /// advanced capability.
    pub is_tty: bool,
    /// Detected color depth (`NO_COLOR`, `COLORTERM`, `TERM`).
    pub color_depth: ColorDepth,
    /// DEC mode 2026 synchronized output.
    pub synchronized_output: bool,
    /// Alternate screen buffer.
    pub alternate_screen: bool,
    /// OSC 52 write-only clipboard access.
    pub clipboard_osc52: bool,
    /// OSC 9 desktop notifications.
    pub notify_osc9: bool,
    /// OSC 777 desktop notifications.
    pub notify_osc777: bool,
    /// BEL notification fallback.
    pub notify_bel: bool,
    /// Mouse reporting modes.
    pub mouse_reporting: bool,
    /// Focus event reporting mode.
    pub focus_reporting: bool,
    /// Kitty keyboard protocol (CSI u) disambiguation support.
    pub kitty_keyboard: bool,
    /// xterm `modifyOtherKeys` level 2 fallback support.
    pub modify_other_keys: bool,
    /// OSC 133 semantic prompt zone markers (`A`/`B`/`C`).
    pub osc133_prompt_zones: bool,
    /// OSC 8 terminal hyperlinks.
    pub osc8_hyperlinks: bool,
    /// OSC 7501 program status notifications (`working`/`blocked`/`done`/`error`).
    pub osc7501_status: bool,
    /// OSC 9;4 indeterminate progress bar reporting.
    pub osc9_4_progress: bool,
    /// DEC mode 2031 terminal color-scheme change reporting.
    pub dec2031_color_scheme: bool,
    /// OSC 22 mouse pointer cursor shape control.
    pub osc22_pointer: bool,
    /// Inline raster image protocol supported locally (never claimed over SSH
    /// or unconfirmed multiplexers).
    pub inline_images: InlineImageProtocol,
    /// Running inside an SSH session (`SSH_CONNECTION`, `SSH_CLIENT`, or
    /// `SSH_TTY`).
    pub ssh: bool,
    /// Detected multiplexer, if any.
    pub multiplexer: Option<Multiplexer>,
    /// Whether control sequences may be passed through the multiplexer to the
    /// outer terminal. Only set for tmux/screen when the outer terminal is
    /// recognized.
    pub passthrough: bool,
    /// Raw `TERM_PROGRAM` environment fact.
    pub term_program: Option<String>,
    /// Raw `TERM` environment fact.
    pub term: Option<String>,
}

impl CapabilityProfile {
    /// Detect capabilities from an environment lookup and terminal flag.
    ///
    /// This function never reads the process environment itself; callers pass
    /// an accessor so detection is deterministic and testable.
    pub fn detect_from(env: &dyn Fn(&str) -> Option<String>, is_tty: bool) -> Self {
        let term = non_empty(env, "TERM");
        let term_program = non_empty(env, "TERM_PROGRAM");
        let ssh = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|key| non_empty(env, key).is_some());
        let multiplexer = detect_multiplexer(env, term.as_deref());
        let color_depth = ColorDepth::detect_from_env(env);
        let mut profile = Self {
            is_tty,
            color_depth,
            ssh,
            multiplexer,
            term_program,
            term,
            ..Self::default()
        };
        if !is_tty {
            return profile;
        }
        let term_lower = profile
            .term
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        // Unknown or dumb terminals never claim advanced support.
        if term_lower.is_empty() || term_lower == "dumb" {
            return profile;
        }
        // SSH may forward a terminal name that does not match the real client;
        // stay conservative and claim nothing.
        if ssh {
            return profile;
        }
        let family = detect_family(profile.term_program.as_deref(), &term_lower, env);
        match multiplexer {
            Some(_) => {
                // Multiplexers need an explicit passthrough confirmation (for
                // example tmux `allow-passthrough on`); recognizing the outer
                // terminal is not proof. Keep capabilities conservative until
                // a caller confirms passthrough.
            }
            None => {
                if let Some(family) = family {
                    profile.apply_family(family);
                }
            }
        }
        profile
    }

    /// Detect capabilities from the current process environment and stdout.
    pub fn detect() -> Self {
        use std::io::IsTerminal;
        Self::detect_from(
            &|key| std::env::var(key).ok(),
            std::io::stdout().is_terminal(),
        )
    }

    /// Refine env-only capability guesses using active startup probe results.
    ///
    /// Non-TTY profiles are never upgraded. Definitive Kitty query responses
    /// (`Some(true)` / `Some(false)`) override env guesses; tmux options and
    /// `client_termfeatures` then enable confirmed passthrough, extended keys,
    /// hyperlinks, and synchronized output.
    pub fn apply_probe(&mut self, probe: &crate::term::probe::StartupProbeResult) {
        if !self.is_tty {
            return;
        }
        if let Some(kitty) = probe.kitty_keyboard {
            self.kitty_keyboard = kitty;
        }
        if let Some(tmux) = &probe.tmux {
            if tmux.allow_passthrough {
                self.passthrough = true;
            }
            if tmux.hyperlinks {
                self.osc8_hyperlinks = true;
            }
            if tmux.sync {
                self.synchronized_output = true;
            }
            if tmux.extended_keys || tmux.extkeys {
                if tmux.extended_keys_format.as_deref() == Some("csi-u") {
                    self.kitty_keyboard = true;
                } else {
                    self.modify_other_keys = true;
                }
            }
        }
    }

    fn apply_family(&mut self, family: TerminalFamily) {
        let caps = family.capabilities();
        self.synchronized_output = caps.synchronized_output;
        self.alternate_screen = caps.alternate_screen;
        self.clipboard_osc52 = caps.clipboard_osc52;
        self.notify_osc9 = caps.notify_osc9;
        self.notify_osc777 = caps.notify_osc777;
        self.notify_bel = caps.notify_bel;
        self.mouse_reporting = caps.mouse_reporting;
        self.focus_reporting = caps.focus_reporting;
        self.kitty_keyboard = caps.kitty_keyboard;
        self.modify_other_keys = caps.modify_other_keys;
        self.osc133_prompt_zones = caps.osc133_prompt_zones;
        self.osc8_hyperlinks = caps.osc8_hyperlinks;
        self.osc7501_status = caps.osc7501_status;
        self.osc9_4_progress = caps.osc9_4_progress;
        self.dec2031_color_scheme = caps.dec2031_color_scheme;
        self.osc22_pointer = caps.osc22_pointer;
        self.inline_images = caps.inline_images;
    }

    /// Whether the terminal is a known-good local fullscreen terminal.
    ///
    /// Requires a TTY, no SSH and no multiplexer, and at least synchronized
    /// output plus alternate screen support.
    pub fn is_known_good_local(&self) -> bool {
        self.is_tty
            && !self.ssh
            && self.multiplexer.is_none()
            && self.synchronized_output
            && self.alternate_screen
    }

    /// Preferred rendering mode, honoring an explicit override.
    pub fn preferred_mode(&self, explicit: Option<TerminalMode>) -> TerminalMode {
        preferred_mode(self, explicit)
    }

    /// Pick the best notification method this profile supports.
    ///
    /// Preference order: OSC 777 (title and body), OSC 9 (message), BEL.
    pub fn notification_method(&self) -> Option<NotificationMethod> {
        if self.notify_osc777 {
            Some(NotificationMethod::Osc777)
        } else if self.notify_osc9 {
            Some(NotificationMethod::Osc9)
        } else if self.notify_bel {
            Some(NotificationMethod::Bel)
        } else {
            None
        }
    }
}

/// Compatibility policy: an explicit override wins; otherwise known-good local
/// terminals use fullscreen and everything else (SSH, multiplexers, unknown or
/// limited terminals) uses inline rendering.
pub fn preferred_mode(profile: &CapabilityProfile, explicit: Option<TerminalMode>) -> TerminalMode {
    if let Some(mode) = explicit {
        return mode;
    }
    if profile.is_known_good_local() {
        TerminalMode::Fullscreen
    } else {
        TerminalMode::Inline
    }
}

fn non_empty(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|value| !value.trim().is_empty())
}

fn detect_multiplexer(
    env: &dyn Fn(&str) -> Option<String>,
    term: Option<&str>,
) -> Option<Multiplexer> {
    if non_empty(env, "TMUX").is_some() {
        return Some(Multiplexer::Tmux);
    }
    if non_empty(env, "ZELLIJ").is_some() || non_empty(env, "ZELLIJ_SESSION_NAME").is_some() {
        return Some(Multiplexer::Zellij);
    }
    if non_empty(env, "STY").is_some() {
        return Some(Multiplexer::Screen);
    }
    let term = term?.trim().to_ascii_lowercase();
    if term.starts_with("tmux") {
        Some(Multiplexer::Tmux)
    } else if term.starts_with("screen") {
        Some(Multiplexer::Screen)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalFamily {
    Iterm2,
    Ghostty,
    Kitty,
    WezTerm,
    Alacritty,
    Foot,
    WindowsTerminal,
    VSCode,
    Xterm,
    AppleTerminal,
}

#[derive(Debug, Clone, Copy)]
struct FamilyCapabilities {
    synchronized_output: bool,
    alternate_screen: bool,
    clipboard_osc52: bool,
    notify_osc9: bool,
    notify_osc777: bool,
    notify_bel: bool,
    mouse_reporting: bool,
    focus_reporting: bool,
    kitty_keyboard: bool,
    modify_other_keys: bool,
    osc133_prompt_zones: bool,
    osc8_hyperlinks: bool,
    osc7501_status: bool,
    osc9_4_progress: bool,
    dec2031_color_scheme: bool,
    osc22_pointer: bool,
    inline_images: InlineImageProtocol,
}

impl TerminalFamily {
    fn capabilities(self) -> FamilyCapabilities {
        match self {
            Self::Iterm2 => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: true,
                notify_osc777: true,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: true,
                osc8_hyperlinks: true,
                osc7501_status: true,
                osc9_4_progress: false,
                dec2031_color_scheme: true,
                osc22_pointer: false,
                inline_images: InlineImageProtocol::Iterm2,
            },
            Self::Ghostty => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: true,
                notify_osc777: true,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: true,
                osc8_hyperlinks: true,
                osc7501_status: true,
                osc9_4_progress: true,
                dec2031_color_scheme: true,
                osc22_pointer: true,
                inline_images: InlineImageProtocol::Kitty,
            },
            Self::Kitty => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                // kitty uses OSC 99 for notifications; only BEL is modeled.
                notify_osc9: false,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: true,
                osc8_hyperlinks: true,
                osc7501_status: true,
                osc9_4_progress: false,
                dec2031_color_scheme: true,
                osc22_pointer: true,
                inline_images: InlineImageProtocol::Kitty,
            },
            Self::WezTerm => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: false,
                notify_osc777: true,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: true,
                osc8_hyperlinks: true,
                osc7501_status: true,
                osc9_4_progress: false,
                dec2031_color_scheme: true,
                osc22_pointer: true,
                inline_images: InlineImageProtocol::Kitty,
            },
            Self::Alacritty => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: false,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: false,
                osc8_hyperlinks: true,
                osc7501_status: false,
                osc9_4_progress: false,
                dec2031_color_scheme: true,
                osc22_pointer: true,
                inline_images: InlineImageProtocol::None,
            },
            Self::Foot => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: false,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: true,
                osc8_hyperlinks: true,
                osc7501_status: true,
                osc9_4_progress: false,
                dec2031_color_scheme: true,
                osc22_pointer: true,
                inline_images: InlineImageProtocol::None,
            },
            Self::WindowsTerminal => FamilyCapabilities {
                synchronized_output: true,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: true,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: true,
                modify_other_keys: true,
                osc133_prompt_zones: true,
                osc8_hyperlinks: true,
                osc7501_status: true,
                osc9_4_progress: true,
                dec2031_color_scheme: false,
                osc22_pointer: false,
                inline_images: InlineImageProtocol::None,
            },
            Self::VSCode => FamilyCapabilities {
                synchronized_output: false,
                alternate_screen: true,
                clipboard_osc52: false,
                notify_osc9: false,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: false,
                modify_other_keys: false,
                osc133_prompt_zones: false,
                osc8_hyperlinks: true,
                osc7501_status: false,
                osc9_4_progress: false,
                dec2031_color_scheme: false,
                osc22_pointer: false,
                inline_images: InlineImageProtocol::None,
            },
            Self::Xterm => FamilyCapabilities {
                synchronized_output: false,
                alternate_screen: true,
                clipboard_osc52: true,
                notify_osc9: false,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: true,
                kitty_keyboard: false,
                modify_other_keys: true,
                osc133_prompt_zones: false,
                osc8_hyperlinks: false,
                osc7501_status: false,
                osc9_4_progress: false,
                dec2031_color_scheme: false,
                osc22_pointer: false,
                inline_images: InlineImageProtocol::None,
            },
            Self::AppleTerminal => FamilyCapabilities {
                synchronized_output: false,
                alternate_screen: true,
                clipboard_osc52: false,
                notify_osc9: false,
                notify_osc777: false,
                notify_bel: true,
                mouse_reporting: true,
                focus_reporting: false,
                kitty_keyboard: false,
                modify_other_keys: false,
                osc133_prompt_zones: false,
                osc8_hyperlinks: false,
                osc7501_status: false,
                osc9_4_progress: false,
                dec2031_color_scheme: false,
                osc22_pointer: false,
                inline_images: InlineImageProtocol::None,
            },
        }
    }
}

fn detect_family(
    term_program: Option<&str>,
    term: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<TerminalFamily> {
    // Windows Terminal sets WT_SESSION even when TERM_PROGRAM is absent.
    if non_empty(env, "WT_SESSION").is_some() {
        return Some(TerminalFamily::WindowsTerminal);
    }
    if let Some(program) = term_program {
        match program.trim().to_ascii_lowercase().as_str() {
            "iterm.app" | "iterm2" => return Some(TerminalFamily::Iterm2),
            "ghostty" => return Some(TerminalFamily::Ghostty),
            "kitty" => return Some(TerminalFamily::Kitty),
            "wezterm" => return Some(TerminalFamily::WezTerm),
            "alacritty" => return Some(TerminalFamily::Alacritty),
            "vscode" => return Some(TerminalFamily::VSCode),
            "apple_terminal" => return Some(TerminalFamily::AppleTerminal),
            _ => {}
        }
    }
    if term.starts_with("xterm-kitty") || term == "kitty" {
        Some(TerminalFamily::Kitty)
    } else if term.starts_with("ghostty") {
        Some(TerminalFamily::Ghostty)
    } else if term.starts_with("wezterm") {
        Some(TerminalFamily::WezTerm)
    } else if term.starts_with("alacritty") {
        Some(TerminalFamily::Alacritty)
    } else if term.starts_with("foot") {
        Some(TerminalFamily::Foot)
    } else if term.starts_with("xterm") {
        Some(TerminalFamily::Xterm)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |key: &str| {
            pairs
                .iter()
                .find(|(candidate, _)| candidate == key)
                .map(|(_, value)| value.clone())
        }
    }

    fn detect(pairs: &[(&str, &str)]) -> CapabilityProfile {
        CapabilityProfile::detect_from(&env_with(pairs), true)
    }

    fn assert_no_advanced(profile: &CapabilityProfile) {
        assert!(!profile.synchronized_output);
        assert!(!profile.alternate_screen);
        assert!(!profile.clipboard_osc52);
        assert!(!profile.notify_osc9);
        assert!(!profile.notify_osc777);
        assert!(!profile.notify_bel);
        assert!(!profile.mouse_reporting);
        assert!(!profile.focus_reporting);
        assert!(!profile.kitty_keyboard);
    }

    #[test]
    fn color_depth_detection_precedence() {
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[
                ("NO_COLOR", "1"),
                ("COLORTERM", "truecolor"),
                ("TERM", "xterm-256color"),
            ])),
            ColorDepth::None
        );
        // Empty NO_COLOR does not disable color per no-color.org.
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(
                &[("NO_COLOR", ""), ("COLORTERM", "truecolor"),]
            )),
            ColorDepth::TrueColor
        );
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[("COLORTERM", "24bit")])),
            ColorDepth::TrueColor
        );
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[("COLORTERM", " TRUECOLOR ")])),
            ColorDepth::TrueColor
        );
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[("TERM", "xterm-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[("TERM", "tmux-256color")])),
            ColorDepth::Ansi256
        );
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[("TERM", "xterm")])),
            ColorDepth::Ansi16
        );
        assert_eq!(
            ColorDepth::detect_from_env(&env_with(&[])),
            ColorDepth::Ansi16
        );
        // NO_COLOR still yields None on non-TTY / SSH / multiplexer profiles.
        let ssh_no_color = detect(&[("SSH_TTY", "/dev/pts/1"), ("NO_COLOR", "1")]);
        assert_eq!(ssh_no_color.color_depth, ColorDepth::None);
    }

    #[test]
    fn kitty_keyboard_enabled_only_for_local_modern_terminals() {
        assert!(detect(&[("TERM", "xterm-kitty")]).kitty_keyboard);
        assert!(detect(&[("TERM_PROGRAM", "ghostty"), ("TERM", "xterm-ghostty")]).kitty_keyboard);
        assert!(detect(&[("TERM_PROGRAM", "wezterm"), ("TERM", "wezterm")]).kitty_keyboard);
        assert!(detect(&[("TERM", "foot")]).kitty_keyboard);
        assert!(detect(&[("TERM", "foot-extra")]).kitty_keyboard);
        assert!(
            detect(&[("TERM_PROGRAM", "iTerm.app"), ("TERM", "xterm-256color")]).kitty_keyboard
        );
        assert!(detect(&[("TERM_PROGRAM", "alacritty"), ("TERM", "alacritty")]).kitty_keyboard);
        assert!(!detect(&[("TERM", "xterm-256color")]).kitty_keyboard);
        assert!(
            !detect(&[
                ("TERM_PROGRAM", "Apple_Terminal"),
                ("TERM", "xterm-256color")
            ])
            .kitty_keyboard
        );
        assert!(!detect(&[("TERM", "dumb")]).kitty_keyboard);
        assert!(
            !detect(&[
                ("TMUX", "/tmp/tmux-501/default,1,0"),
                ("TERM", "tmux-256color"),
                ("TERM_PROGRAM", "kitty"),
            ])
            .kitty_keyboard
        );
        assert!(!detect(&[("SSH_TTY", "/dev/pts/0"), ("TERM", "xterm-kitty")]).kitty_keyboard);
        assert!(
            !CapabilityProfile::detect_from(&env_with(&[("TERM", "xterm-kitty")]), false)
                .kitty_keyboard
        );
    }

    #[test]
    fn local_iterm2_claims_full_capabilities() {
        let profile = detect(&[("TERM_PROGRAM", "iTerm.app"), ("TERM", "xterm-256color")]);
        assert!(profile.is_tty);
        assert!(profile.synchronized_output);
        assert!(profile.alternate_screen);
        assert!(profile.clipboard_osc52);
        assert!(profile.notify_osc9);
        assert!(profile.notify_osc777);
        assert!(profile.notify_bel);
        assert!(profile.mouse_reporting);
        assert!(profile.focus_reporting);
        assert!(!profile.ssh);
        assert_eq!(profile.multiplexer, None);
        assert_eq!(profile.term_program.as_deref(), Some("iTerm.app"));
        assert_eq!(profile.term.as_deref(), Some("xterm-256color"));
        assert_eq!(
            profile.notification_method(),
            Some(NotificationMethod::Osc777)
        );
        assert_eq!(profile.preferred_mode(None), TerminalMode::Fullscreen);
    }

    #[test]
    fn local_ghostty_and_kitty_profiles() {
        let ghostty = detect(&[("TERM_PROGRAM", "ghostty"), ("TERM", "xterm-ghostty")]);
        assert!(ghostty.synchronized_output);
        assert!(ghostty.clipboard_osc52);
        assert!(ghostty.notify_osc777);
        assert_eq!(ghostty.preferred_mode(None), TerminalMode::Fullscreen);

        let kitty = detect(&[("TERM", "xterm-kitty")]);
        assert!(kitty.synchronized_output);
        assert!(kitty.alternate_screen);
        assert!(kitty.clipboard_osc52);
        assert!(!kitty.notify_osc9);
        assert!(!kitty.notify_osc777);
        assert!(kitty.notify_bel);
        assert!(kitty.mouse_reporting);
        assert!(kitty.focus_reporting);
        assert_eq!(kitty.notification_method(), Some(NotificationMethod::Bel));
        assert_eq!(kitty.preferred_mode(None), TerminalMode::Fullscreen);
    }

    #[test]
    fn windows_terminal_marker_is_recognized() {
        let profile = detect(&[("WT_SESSION", "session"), ("TERM", "xterm-256color")]);
        assert!(profile.synchronized_output);
        assert!(profile.alternate_screen);
        assert!(profile.clipboard_osc52);
        assert!(profile.notify_osc9);
        assert!(!profile.notify_osc777);
        assert!(profile.notify_bel);
        assert_eq!(
            profile.notification_method(),
            Some(NotificationMethod::Osc9)
        );
        assert_eq!(profile.preferred_mode(None), TerminalMode::Fullscreen);
    }

    #[test]
    fn tmux_requires_known_outer_terminal_for_passthrough() {
        let known = detect(&[
            ("TMUX", "/tmp/tmux-501/default,1,0"),
            ("TERM", "tmux-256color"),
            ("TERM_PROGRAM", "ghostty"),
        ]);
        assert_eq!(known.multiplexer, Some(Multiplexer::Tmux));
        assert!(!known.passthrough);
        assert_no_advanced(&known);
        assert_eq!(known.preferred_mode(None), TerminalMode::Inline);
        assert_eq!(
            known.preferred_mode(Some(TerminalMode::Fullscreen)),
            TerminalMode::Fullscreen
        );

        let unknown = detect(&[
            ("TMUX", "/tmp/tmux-501/default,1,0"),
            ("TERM", "tmux-256color"),
        ]);
        assert_eq!(unknown.multiplexer, Some(Multiplexer::Tmux));
        assert!(!unknown.passthrough);
        assert_no_advanced(&unknown);
        assert_eq!(unknown.preferred_mode(None), TerminalMode::Inline);

        // TERM alone still identifies tmux even when TMUX was stripped.
        let term_only = detect(&[("TERM", "tmux-256color")]);
        assert_eq!(term_only.multiplexer, Some(Multiplexer::Tmux));
        assert!(!term_only.passthrough);
        assert_no_advanced(&term_only);
    }

    #[test]
    fn screen_and_zellij_profiles() {
        let screen = detect(&[
            ("STY", "1234.pts-0"),
            ("TERM", "screen-256color"),
            ("TERM_PROGRAM", "kitty"),
        ]);
        assert_eq!(screen.multiplexer, Some(Multiplexer::Screen));
        assert!(!screen.passthrough);
        assert_no_advanced(&screen);
        assert_eq!(screen.preferred_mode(None), TerminalMode::Inline);

        let screen_unknown = detect(&[("TERM", "screen-256color")]);
        assert_eq!(screen_unknown.multiplexer, Some(Multiplexer::Screen));
        assert!(!screen_unknown.passthrough);
        assert_no_advanced(&screen_unknown);

        let zellij = detect(&[
            ("ZELLIJ", "0"),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "ghostty"),
        ]);
        assert_eq!(zellij.multiplexer, Some(Multiplexer::Zellij));
        assert!(!zellij.passthrough);
        assert_no_advanced(&zellij);
        assert_eq!(zellij.preferred_mode(None), TerminalMode::Inline);

        let zellij_session = detect(&[("ZELLIJ_SESSION_NAME", "work"), ("TERM", "xterm-256color")]);
        assert_eq!(zellij_session.multiplexer, Some(Multiplexer::Zellij));
    }

    #[test]
    fn ssh_is_detected_and_claims_nothing() {
        let profile = detect(&[
            ("SSH_CONNECTION", "10.0.0.1 1234 10.0.0.2 22"),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "ghostty"),
        ]);
        assert!(profile.ssh);
        assert_no_advanced(&profile);
        assert_eq!(profile.preferred_mode(None), TerminalMode::Inline);
        // Explicit override still wins.
        assert_eq!(
            profile.preferred_mode(Some(TerminalMode::Fullscreen)),
            TerminalMode::Fullscreen
        );

        for key in ["SSH_CLIENT", "SSH_TTY"] {
            assert!(detect(&[(key, "value"), ("TERM", "xterm-256color")]).ssh);
        }
    }

    #[test]
    fn dumb_unknown_empty_and_non_tty_terminals_claim_nothing() {
        let dumb = detect(&[("TERM", "dumb")]);
        assert_no_advanced(&dumb);
        assert_eq!(dumb.preferred_mode(None), TerminalMode::Inline);

        let unknown = detect(&[("TERM", "mystery-terminal")]);
        assert_no_advanced(&unknown);
        assert_eq!(unknown.preferred_mode(None), TerminalMode::Inline);

        let empty = detect(&[]);
        assert_no_advanced(&empty);
        assert_eq!(empty.preferred_mode(None), TerminalMode::Inline);
        assert_eq!(empty.term, None);

        let blank = detect(&[("TERM", "  ")]);
        assert_no_advanced(&blank);

        let not_tty = CapabilityProfile::detect_from(
            &env_with(&[("TERM_PROGRAM", "ghostty"), ("TERM", "xterm-ghostty")]),
            false,
        );
        assert!(!not_tty.is_tty);
        assert_no_advanced(&not_tty);
        assert_eq!(not_tty.preferred_mode(None), TerminalMode::Inline);
    }

    #[test]
    fn limited_xterm_profile_is_recognized_but_inline() {
        let profile = detect(&[("TERM", "xterm-256color")]);
        assert!(!profile.synchronized_output);
        assert!(profile.alternate_screen);
        assert!(profile.clipboard_osc52);
        assert!(profile.notify_bel);
        assert_eq!(profile.notification_method(), Some(NotificationMethod::Bel));
        assert_eq!(profile.preferred_mode(None), TerminalMode::Inline);
    }

    #[test]
    fn preferred_mode_override_and_parse() {
        let good = detect(&[("TERM_PROGRAM", "ghostty"), ("TERM", "xterm-ghostty")]);
        assert_eq!(preferred_mode(&good, None), TerminalMode::Fullscreen);
        assert_eq!(
            preferred_mode(&good, Some(TerminalMode::Inline)),
            TerminalMode::Inline
        );
        assert_eq!(
            preferred_mode(
                &CapabilityProfile::default(),
                Some(TerminalMode::Fullscreen)
            ),
            TerminalMode::Fullscreen
        );
        assert_eq!(TerminalMode::parse("full"), Some(TerminalMode::Fullscreen));
        assert_eq!(TerminalMode::parse(" INLINE "), Some(TerminalMode::Inline));
        assert_eq!(TerminalMode::parse("split"), None);
        assert_eq!(TerminalMode::Fullscreen.as_str(), "fullscreen");
        assert_eq!(TerminalMode::Inline.as_str(), "inline");
        assert_eq!(Multiplexer::Tmux.as_str(), "tmux");
        assert_eq!(Multiplexer::Screen.as_str(), "screen");
        assert_eq!(Multiplexer::Zellij.as_str(), "zellij");
    }

    #[test]
    fn alacritty_and_windows_terminal_updated_capabilities() {
        let alacritty = detect(&[("TERM_PROGRAM", "alacritty"), ("TERM", "alacritty")]);
        assert!(alacritty.synchronized_output);
        assert!(alacritty.clipboard_osc52);
        assert!(alacritty.kitty_keyboard);
        assert!(alacritty.dec2031_color_scheme);
        assert!(alacritty.osc22_pointer);
        assert_eq!(alacritty.preferred_mode(None), TerminalMode::Fullscreen);

        let wt = detect(&[("WT_SESSION", "session"), ("TERM", "xterm-256color")]);
        assert!(wt.kitty_keyboard);
        assert!(wt.osc133_prompt_zones);
        assert!(wt.osc7501_status);
        assert!(wt.osc9_4_progress);
    }

    #[test]
    fn apply_probe_overrides_env_guesses_and_handles_tmux() {
        use crate::term::probe::{StartupProbeResult, TmuxProbeInfo};

        let mut profile = detect(&[("TERM", "xterm-256color")]);
        assert!(!profile.kitty_keyboard);
        let probe = StartupProbeResult {
            kitty_keyboard: Some(true),
            da1_received: true,
            ..StartupProbeResult::default()
        };
        profile.apply_probe(&probe);
        assert!(profile.kitty_keyboard);

        // Definitive false overrides an env-only positive guess.
        let mut kitty = detect(&[("TERM", "xterm-kitty")]);
        assert!(kitty.kitty_keyboard);
        kitty.apply_probe(&StartupProbeResult {
            kitty_keyboard: Some(false),
            da1_received: true,
            ..StartupProbeResult::default()
        });
        assert!(!kitty.kitty_keyboard);

        // Inconclusive probe leaves env guess intact.
        let mut ghostty = detect(&[("TERM_PROGRAM", "ghostty"), ("TERM", "xterm-ghostty")]);
        ghostty.apply_probe(&StartupProbeResult::default());
        assert!(ghostty.kitty_keyboard);

        // tmux with allow-passthrough, csi-u extended-keys, hyperlinks, sync.
        let mut tmux = detect(&[
            ("TMUX", "/tmp/tmux-501/default,1,0"),
            ("TERM", "tmux-256color"),
        ]);
        tmux.apply_probe(&StartupProbeResult {
            kitty_keyboard: Some(false),
            da1_received: true,
            tmux: Some(TmuxProbeInfo {
                allow_passthrough: true,
                extended_keys: true,
                extended_keys_format: Some("csi-u".into()),
                hyperlinks: true,
                sync: true,
                extkeys: true,
                rgb: true,
            }),
            ..StartupProbeResult::default()
        });
        assert!(tmux.passthrough);
        assert!(tmux.kitty_keyboard);
        assert!(tmux.osc8_hyperlinks);
        assert!(tmux.synchronized_output);

        // tmux with xterm extended-keys enables modifyOtherKeys fallback.
        let mut tmux_xterm = detect(&[
            ("TMUX", "/tmp/tmux-501/default,1,0"),
            ("TERM", "tmux-256color"),
        ]);
        tmux_xterm.apply_probe(&StartupProbeResult {
            tmux: Some(TmuxProbeInfo {
                extended_keys: true,
                extended_keys_format: Some("xterm".into()),
                ..TmuxProbeInfo::default()
            }),
            ..StartupProbeResult::default()
        });
        assert!(!tmux_xterm.kitty_keyboard);
        assert!(tmux_xterm.modify_other_keys);

        // Non-TTY profile is never upgraded by probe data.
        let mut non_tty = CapabilityProfile::detect_from(&env_with(&[]), false);
        non_tty.apply_probe(&probe);
        assert!(!non_tty.kitty_keyboard);
    }
}
