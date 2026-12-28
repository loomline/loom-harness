//! Theme mode resolution and dark/light color palettes.

use std::time::Duration;

use loom_app_client::ThemeDescriptor;
use ratatui::style::{Color, Modifier, Style};
use serde_json::Value;

/// How the theme should be chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    /// Always use the dark palette.
    Dark,
    /// Always use the light palette.
    Light,
    /// Detect the terminal background, falling back to dark.
    #[default]
    Auto,
}

impl ThemeMode {
    /// Parse a mode name, case-insensitively, ignoring surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Auto => "auto",
        }
    }
}

/// Detected terminal background brightness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Background {
    /// Dark terminal background.
    Dark,
    /// Light terminal background.
    Light,
}

use crate::term::ColorDepth;

/// Semantic styles used by the TUI widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Active color depth for this palette; controls degradation in syntax
    /// highlighting, welcome logos, and custom server theme overlays.
    pub color_depth: ColorDepth,
    /// Default text and surface style.
    pub base: Style,
    /// Secondary or de-emphasized text.
    pub dim: Style,
    /// Accent color for headings and focused elements.
    pub accent: Style,
    /// User message text.
    pub user: Style,
    /// Assistant message text.
    pub assistant: Style,
    /// Model thinking text.
    pub thinking: Style,
    /// Tool name and tool metadata.
    pub tool: Style,
    /// Success indicators.
    pub success: Style,
    /// Warning indicators.
    pub warning: Style,
    /// Error indicators.
    pub error: Style,
    /// Panel and input borders.
    pub border: Style,
    /// Selected list item.
    pub selection: Style,
    /// Footer hints and secondary chrome.
    pub footer: Style,
    /// Status line text.
    pub status: Style,
    /// Fenced code blocks.
    pub code_block: Style,
    /// Inline code spans.
    pub code_inline: Style,
    /// Hyperlinks.
    pub link: Style,
    /// Added lines in tool diffs.
    pub tool_diff_add: Style,
    /// Removed lines in tool diffs.
    pub tool_diff_del: Style,
}

impl Theme {
    /// Dark palette with light text and saturated semantic colors.
    pub fn dark() -> Self {
        let fg = Color::Rgb(226, 230, 236);
        let bg = Color::Rgb(18, 20, 26);
        Self {
            color_depth: ColorDepth::TrueColor,
            base: Style::default().fg(fg).bg(bg),
            dim: Style::default().fg(Color::Rgb(132, 140, 158)),
            accent: Style::default()
                .fg(Color::Rgb(122, 162, 247))
                .add_modifier(Modifier::BOLD),
            user: Style::default()
                .fg(Color::Rgb(158, 206, 106))
                .add_modifier(Modifier::BOLD),
            assistant: Style::default().fg(Color::Rgb(214, 222, 240)),
            thinking: Style::default()
                .fg(Color::Rgb(120, 126, 146))
                .add_modifier(Modifier::ITALIC),
            tool: Style::default().fg(Color::Rgb(187, 154, 247)),
            success: Style::default().fg(Color::Rgb(115, 218, 138)),
            warning: Style::default().fg(Color::Rgb(224, 175, 104)),
            error: Style::default()
                .fg(Color::Rgb(247, 118, 142))
                .add_modifier(Modifier::BOLD),
            border: Style::default().fg(Color::Rgb(68, 76, 96)),
            selection: Style::default()
                .fg(Color::Rgb(240, 244, 255))
                .bg(Color::Rgb(52, 66, 102)),
            footer: Style::default().fg(Color::Rgb(140, 148, 166)),
            status: Style::default().fg(Color::Rgb(125, 207, 255)),
            code_block: Style::default()
                .fg(Color::Rgb(202, 212, 228))
                .bg(Color::Rgb(26, 30, 40)),
            code_inline: Style::default()
                .fg(Color::Rgb(224, 175, 104))
                .bg(Color::Rgb(34, 38, 48)),
            link: Style::default()
                .fg(Color::Rgb(125, 190, 255))
                .add_modifier(Modifier::UNDERLINED),
            tool_diff_add: Style::default()
                .fg(Color::Rgb(115, 218, 138))
                .bg(Color::Rgb(22, 48, 32)),
            tool_diff_del: Style::default()
                .fg(Color::Rgb(247, 118, 142))
                .bg(Color::Rgb(56, 24, 32)),
        }
    }

    /// Light palette with dark text and higher-contrast semantic colors.
    pub fn light() -> Self {
        let fg = Color::Rgb(34, 39, 46);
        let bg = Color::Rgb(250, 250, 248);
        Self {
            color_depth: ColorDepth::TrueColor,
            base: Style::default().fg(fg).bg(bg),
            dim: Style::default().fg(Color::Rgb(104, 112, 126)),
            accent: Style::default()
                .fg(Color::Rgb(38, 84, 196))
                .add_modifier(Modifier::BOLD),
            user: Style::default()
                .fg(Color::Rgb(33, 116, 58))
                .add_modifier(Modifier::BOLD),
            assistant: Style::default().fg(Color::Rgb(30, 35, 45)),
            thinking: Style::default()
                .fg(Color::Rgb(120, 122, 132))
                .add_modifier(Modifier::ITALIC),
            tool: Style::default().fg(Color::Rgb(112, 58, 178)),
            success: Style::default().fg(Color::Rgb(28, 132, 56)),
            warning: Style::default().fg(Color::Rgb(156, 92, 0)),
            error: Style::default()
                .fg(Color::Rgb(190, 32, 48))
                .add_modifier(Modifier::BOLD),
            border: Style::default().fg(Color::Rgb(176, 182, 192)),
            selection: Style::default()
                .fg(Color::Rgb(20, 30, 50))
                .bg(Color::Rgb(208, 224, 250)),
            footer: Style::default().fg(Color::Rgb(100, 108, 120)),
            status: Style::default().fg(Color::Rgb(14, 110, 160)),
            code_block: Style::default()
                .fg(Color::Rgb(40, 46, 56))
                .bg(Color::Rgb(238, 240, 244)),
            code_inline: Style::default()
                .fg(Color::Rgb(140, 70, 20))
                .bg(Color::Rgb(242, 236, 226)),
            link: Style::default()
                .fg(Color::Rgb(24, 100, 200))
                .add_modifier(Modifier::UNDERLINED),
            tool_diff_add: Style::default()
                .fg(Color::Rgb(20, 110, 40))
                .bg(Color::Rgb(222, 242, 226)),
            tool_diff_del: Style::default()
                .fg(Color::Rgb(170, 30, 45))
                .bg(Color::Rgb(250, 226, 228)),
        }
    }

    /// Monochrome palette with all foreground and background colors stripped
    /// for `NO_COLOR` terminals, retaining non-color modifiers for hierarchy.
    pub fn plain() -> Self {
        Self::dark().adapt_for_color_depth(ColorDepth::None)
    }

    /// Adapt every semantic style in this theme down to `depth`.
    ///
    /// For [`ColorDepth::None`], all foreground, background, and underline
    /// colors are removed while non-color modifiers are retained (and
    /// `selection` gains `REVERSED` so selected rows remain distinguishable).
    pub fn adapt_for_color_depth(self, depth: ColorDepth) -> Self {
        let adapt = |style: Style| adapt_style(style, depth);
        let mut selection = adapt(self.selection);
        if depth == ColorDepth::None {
            selection = selection.add_modifier(Modifier::REVERSED);
        }
        Self {
            color_depth: depth,
            base: adapt(self.base),
            dim: adapt(self.dim),
            accent: adapt(self.accent),
            user: adapt(self.user),
            assistant: adapt(self.assistant),
            thinking: adapt(self.thinking),
            tool: adapt(self.tool),
            success: adapt(self.success),
            warning: adapt(self.warning),
            error: adapt(self.error),
            border: adapt(self.border),
            selection,
            footer: adapt(self.footer),
            status: adapt(self.status),
            code_block: adapt(self.code_block),
            code_inline: adapt(self.code_inline),
            link: adapt(self.link),
            tool_diff_add: adapt(self.tool_diff_add),
            tool_diff_del: adapt(self.tool_diff_del),
        }
    }

    /// Whether the palette background is light.
    ///
    /// Uses the same channel-weighted luminance threshold as OSC 11 parsing
    /// (0.299 R + 0.587 G + 0.114 B >= 0.5). Missing backgrounds fall back to
    /// dark, which matches the default theme mode.
    pub fn is_light(&self) -> bool {
        let Some((red, green, blue)) = self.base.bg.and_then(color_to_rgb) else {
            return false;
        };
        let luminance =
            (0.299 * f64::from(red) + 0.587 * f64::from(green) + 0.114 * f64::from(blue)) / 255.0;
        luminance >= 0.5
    }

    /// Resolve a mode to a concrete palette.
    ///
    /// `Auto` uses `background` when provided and otherwise falls back to the
    /// dark palette.
    pub fn resolve(mode: ThemeMode, background: Option<Background>) -> Self {
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
            ThemeMode::Auto => match background.unwrap_or(Background::Dark) {
                Background::Dark => Self::dark(),
                Background::Light => Self::light(),
            },
        }
    }

    /// Overlay semantic colors from a theme descriptor's JSON payload onto
    /// `fallback` (or `base`: `"dark"`/`"light"` when specified), ignoring
    /// missing or malformed fields gracefully.
    pub fn from_descriptor_data(data: &Value, fallback: Self) -> Self {
        let mut theme = match data
            .get("base")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("dark") => Self::dark(),
            Some("light") => Self::light(),
            _ => fallback,
        };
        let Some(obj) = data.as_object() else {
            return theme;
        };
        let nested = obj.get("colors").and_then(Value::as_object);
        let lookup = |keys: &[&str]| -> Option<Color> {
            for key in keys {
                if let Some(color) = obj.get(*key).and_then(Value::as_str).and_then(parse_color) {
                    return Some(color);
                }
                if let Some(color) = nested
                    .and_then(|map| map.get(*key))
                    .and_then(Value::as_str)
                    .and_then(parse_color)
                {
                    return Some(color);
                }
            }
            None
        };

        if let Some(c) = lookup(&["fg", "foreground"]) {
            theme.base = theme.base.fg(c);
        }
        if let Some(c) = lookup(&["bg", "background"]) {
            theme.base = theme.base.bg(c);
        }
        if let Some(c) = lookup(&["surface"]) {
            theme.code_block = theme.code_block.bg(c);
            theme.code_inline = theme.code_inline.bg(c);
            theme.selection = theme.selection.bg(c);
        }
        if let Some(c) = lookup(&["muted", "dim"]) {
            theme.dim = theme.dim.fg(c);
        }
        if let Some(c) = lookup(&["accent"]) {
            theme.accent = theme.accent.fg(c);
        }
        if let Some(c) = lookup(&["user"]) {
            theme.user = theme.user.fg(c);
        }
        if let Some(c) = lookup(&["assistant"]) {
            theme.assistant = theme.assistant.fg(c);
        }
        if let Some(c) = lookup(&["thinking"]) {
            theme.thinking = theme.thinking.fg(c);
        }
        if let Some(c) = lookup(&["tool"]) {
            theme.tool = theme.tool.fg(c);
        }
        if let Some(c) = lookup(&["success"]) {
            theme.success = theme.success.fg(c);
            theme.tool_diff_add = theme.tool_diff_add.fg(c);
        }
        if let Some(c) = lookup(&["warning"]) {
            theme.warning = theme.warning.fg(c);
        }
        if let Some(c) = lookup(&["error"]) {
            theme.error = theme.error.fg(c);
            theme.tool_diff_del = theme.tool_diff_del.fg(c);
        }
        if let Some(c) = lookup(&["border"]) {
            theme.border = theme.border.fg(c);
        }
        if let Some(c) = lookup(&["selection"]) {
            theme.selection = theme.selection.fg(c);
        }
        if let Some(c) = lookup(&["selection_bg"]) {
            theme.selection = theme.selection.bg(c);
        }
        if let Some(c) = lookup(&["footer"]) {
            theme.footer = theme.footer.fg(c);
        }
        if let Some(c) = lookup(&["status"]) {
            theme.status = theme.status.fg(c);
        }
        if let Some(c) = lookup(&["code_block"]) {
            theme.code_block = theme.code_block.fg(c);
        }
        if let Some(c) = lookup(&["code_block_bg"]) {
            theme.code_block = theme.code_block.bg(c);
        }
        if let Some(c) = lookup(&["code_inline"]) {
            theme.code_inline = theme.code_inline.fg(c);
        }
        if let Some(c) = lookup(&["code_inline_bg"]) {
            theme.code_inline = theme.code_inline.bg(c);
        }
        if let Some(c) = lookup(&["link"]) {
            theme.link = theme.link.fg(c);
        }
        if let Some(c) = lookup(&["tool_diff_add"]) {
            theme.tool_diff_add = theme.tool_diff_add.fg(c);
        }
        if let Some(c) = lookup(&["tool_diff_add_bg"]) {
            theme.tool_diff_add = theme.tool_diff_add.bg(c);
        }
        if let Some(c) = lookup(&["tool_diff_del"]) {
            theme.tool_diff_del = theme.tool_diff_del.fg(c);
        }
        if let Some(c) = lookup(&["tool_diff_del_bg"]) {
            theme.tool_diff_del = theme.tool_diff_del.bg(c);
        }
        theme
    }
}

/// Parse a hex (`#rgb`, `#rrggbb`) or named ANSI color string.
pub fn parse_color(value: &str) -> Option<Color> {
    let trimmed = value.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        return match hex.len() {
            3 => {
                let mut digits = hex.bytes();
                let expand = |b: u8| -> Option<u8> {
                    let nibble = char::from(b).to_digit(16)? as u8;
                    Some(nibble * 17)
                };
                let r = expand(digits.next()?)?;
                let g = expand(digits.next()?)?;
                let b = expand(digits.next()?)?;
                Some(Color::Rgb(r, g, b))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Color::Rgb(r, g, b))
            }
            _ => None,
        };
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" | "purple" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "darkgray" | "dark_grey" | "darkgrey" => Some(Color::DarkGray),
        "light_red" | "lightred" => Some(Color::LightRed),
        "light_green" | "lightgreen" => Some(Color::LightGreen),
        "light_yellow" | "lightyellow" => Some(Color::LightYellow),
        "light_blue" | "lightblue" => Some(Color::LightBlue),
        "light_magenta" | "lightmagenta" => Some(Color::LightMagenta),
        "light_cyan" | "lightcyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        "reset" => Some(Color::Reset),
        other => other
            .strip_prefix("ansi:")
            .and_then(|num| num.parse::<u8>().ok())
            .map(Color::Indexed),
    }
}

/// Resolve a configured theme name against advertised [`ThemeDescriptor`]
/// entries, preferring an exact match before falling back to an ASCII
/// case-insensitive match, or returning `fallback` when absent or unmatched.
pub fn resolve_theme_descriptor(
    name: Option<&str>,
    descriptors: &[ThemeDescriptor],
    fallback: Theme,
) -> Theme {
    let Some(target) = name.map(str::trim).filter(|value| !value.is_empty()) else {
        return fallback;
    };
    let Some(descriptor) = descriptors
        .iter()
        .find(|candidate| candidate.name == target)
        .or_else(|| {
            descriptors
                .iter()
                .find(|candidate| candidate.name.eq_ignore_ascii_case(target))
        })
    else {
        return fallback;
    };
    Theme::from_descriptor_data(&descriptor.data, fallback)
}

/// Detect the terminal background from environment variables.
///
/// `COLORFGBG` is `fg;bg` with ANSI indices; background indices 0-6 are dark
/// and 7-15 are light. `TERM_BACKGROUND` accepts `dark` or `light`.
pub fn detect_background_from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<Background> {
    if let Some(value) = env("COLORFGBG")
        && let Some(background) = parse_colorfgbg(&value)
    {
        return Some(background);
    }
    if let Some(value) = env("TERM_BACKGROUND") {
        return match value.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Background::Dark),
            "light" => Some(Background::Light),
            _ => None,
        };
    }
    None
}

fn parse_colorfgbg(value: &str) -> Option<Background> {
    let background = value.rsplit(';').next()?.trim();
    let index: u32 = background.parse().ok()?;
    match index {
        0..=6 => Some(Background::Dark),
        7..=15 => Some(Background::Light),
        _ => None,
    }
}

/// Parse an OSC 11 background color reply such as
/// `ESC ] 11;rgb:ffff/ffff/ffff ST`.
///
/// Each channel accepts two or four hex digits. Returns `None` for malformed
/// or truncated replies. Luminance at or above 0.5 is treated as light.
pub fn parse_osc11_background(reply: &str) -> Option<Background> {
    let lower = reply.to_ascii_lowercase();
    let start = lower.find("rgb:")?;
    let rest = &lower[start + 4..];
    let end = rest
        .find(|ch: char| !(ch.is_ascii_hexdigit() || ch == '/'))
        .unwrap_or(rest.len());
    let mut parts = rest[..end].split('/');
    let red = parts.next()?;
    let green = parts.next()?;
    let blue = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let encode = |part: &str| -> Option<u32> {
        match part.len() {
            2 => Some(u32::from_str_radix(part, 16).ok()? * 0x101),
            4 => u32::from_str_radix(part, 16).ok(),
            _ => None,
        }
    };
    let luminance = |part: &str| -> Option<f64> { Some(f64::from(encode(part)?) / 65535.0) };
    let (red, green, blue) = (luminance(red)?, luminance(green)?, luminance(blue)?);
    let brightness = 0.299 * red + 0.587 * green + 0.114 * blue;
    Some(if brightness >= 0.5 {
        Background::Light
    } else {
        Background::Dark
    })
}

/// Timeout for the passive OSC 11 background probe.
pub const OSC11_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

/// Query the terminal background with OSC 11 on Unix.
///
/// Returns `None` immediately when stdin is not a terminal or the timeout is
/// zero. The function temporarily disables canonical input and echo on stdin
/// to read the reply without waiting for a newline, always restores termios,
/// and never blocks longer than `timeout`.
#[cfg(unix)]
pub fn query_background_from_terminal(timeout: Duration) -> Option<Background> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::Instant;

    if timeout.is_zero() || unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return None;
    }
    let deadline = Instant::now() + timeout;

    unsafe {
        let mut original: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
            return None;
        }
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO);
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
            return None;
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
        let _guard = TermiosGuard {
            fd: libc::STDIN_FILENO,
            original,
        };

        // Append DA1 sentinel so terminals that ignore OSC 11 reply with DA1
        // immediately instead of blocking for the full probe timeout.
        let query = b"\x1b]11;?\x07\x1b[c";
        let wrote = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open("/dev/tty")
        {
            Ok(mut tty) => tty.write_all(query).and_then(|_| tty.flush()).is_ok(),
            Err(_) => false,
        };
        if !wrote {
            let mut stdout = std::io::stdout();
            if stdout
                .write_all(query)
                .and_then(|_| stdout.flush())
                .is_err()
            {
                return None;
            }
        }

        let mut buffer: Vec<u8> = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let mut poll_fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = libc::poll(&mut poll_fd, 1, timeout_ms);
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if ready == 0 {
                return None;
            }
            if poll_fd.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
                if poll_fd.revents & libc::POLLERR != 0 {
                    return None;
                }
                continue;
            }
            let mut chunk = [0u8; 256];
            let count = libc::read(
                libc::STDIN_FILENO,
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                chunk.len(),
            );
            if count < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if count == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..count as usize]);
            let outcome = crate::term::parse_osc11_probe_buffer(&buffer);
            match outcome {
                crate::term::Osc11ProbeOutcome::Background(_)
                | crate::term::Osc11ProbeOutcome::Done => {
                    // Drain any trailing DA1 sentinel reply briefly so it does
                    // not leak into the event loop.
                    if !crate::term::contains_da1_response(&buffer) {
                        let drain_deadline = Instant::now() + Duration::from_millis(15);
                        while Instant::now() < drain_deadline && buffer.len() < 4096 {
                            let rem = drain_deadline
                                .saturating_duration_since(Instant::now())
                                .as_millis()
                                .min(i32::MAX as u128) as i32;
                            let mut pfd = libc::pollfd {
                                fd: libc::STDIN_FILENO,
                                events: libc::POLLIN,
                                revents: 0,
                            };
                            if libc::poll(&mut pfd, 1, rem) <= 0 || pfd.revents & libc::POLLIN == 0
                            {
                                break;
                            }
                            let n = libc::read(
                                libc::STDIN_FILENO,
                                chunk.as_mut_ptr().cast::<libc::c_void>(),
                                chunk.len(),
                            );
                            if n <= 0 {
                                break;
                            }
                            buffer.extend_from_slice(&chunk[..n as usize]);
                            if crate::term::contains_da1_response(&buffer) {
                                break;
                            }
                        }
                    }
                    return match outcome {
                        crate::term::Osc11ProbeOutcome::Background(background) => Some(background),
                        _ => None,
                    };
                }
                crate::term::Osc11ProbeOutcome::Pending => {}
            }
            if buffer.len() > 4096 {
                return None;
            }
        }
    }
}

/// Non-Unix platforms have no OSC 11 stdin probe.
#[cfg(not(unix))]
pub fn query_background_from_terminal(_timeout: Duration) -> Option<Background> {
    None
}

/// Standard 16 ANSI palette approximation used for downsampling RGB colors and
/// evaluating luminance of named colors.
const ANSI16_PALETTE: [(Color, (u8, u8, u8)); 16] = [
    (Color::Black, (0, 0, 0)),
    (Color::Red, (128, 0, 0)),
    (Color::Green, (0, 128, 0)),
    (Color::Yellow, (128, 128, 0)),
    (Color::Blue, (0, 0, 128)),
    (Color::Magenta, (128, 0, 128)),
    (Color::Cyan, (0, 128, 128)),
    (Color::Gray, (192, 192, 192)),
    (Color::DarkGray, (128, 128, 128)),
    (Color::LightRed, (255, 0, 0)),
    (Color::LightGreen, (0, 255, 0)),
    (Color::LightYellow, (255, 255, 0)),
    (Color::LightBlue, (0, 0, 255)),
    (Color::LightMagenta, (255, 0, 255)),
    (Color::LightCyan, (0, 255, 255)),
    (Color::White, (255, 255, 255)),
];

/// Adapt a color down to `depth`.
pub fn adapt_color(color: Color, depth: ColorDepth) -> Color {
    match depth {
        ColorDepth::None => Color::Reset,
        ColorDepth::TrueColor => color,
        ColorDepth::Ansi256 => match color {
            Color::Rgb(r, g, b) => Color::Indexed(rgb_to_ansi256(r, g, b)),
            other => other,
        },
        ColorDepth::Ansi16 => match color {
            Color::Rgb(r, g, b) => rgb_to_ansi16(r, g, b),
            Color::Indexed(index) => {
                let (r, g, b) = ansi256_to_rgb(index);
                rgb_to_ansi16(r, g, b)
            }
            other => other,
        },
    }
}

fn adapt_style(mut style: Style, depth: ColorDepth) -> Style {
    match depth {
        ColorDepth::None => {
            style.fg = None;
            style.bg = None;
            style.underline_color = None;
        }
        ColorDepth::TrueColor => {}
        ColorDepth::Ansi256 | ColorDepth::Ansi16 => {
            style.fg = style.fg.map(|color| adapt_color(color, depth));
            style.bg = style.bg.map(|color| adapt_color(color, depth));
            style.underline_color = style.underline_color.map(|color| adapt_color(color, depth));
        }
    }
    style
}

fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        let step = ((u16::from(r) - 8) * 24) / 247;
        return 232 + step.min(23) as u8;
    }
    let cube = |value: u8| -> u8 {
        if value < 48 {
            0
        } else if value < 115 {
            1
        } else {
            (value - 35) / 40
        }
    };
    16 + 36 * cube(r) + 6 * cube(g) + cube(b)
}

fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> Color {
    let mut best = Color::White;
    let mut best_dist = u32::MAX;
    for (color, (pr, pg, pb)) in ANSI16_PALETTE {
        let dr = i32::from(r) - i32::from(pr);
        let dg = i32::from(g) - i32::from(pg);
        let db = i32::from(b) - i32::from(pb);
        let dist = (dr * dr + dg * dg + db * db) as u32;
        if dist < best_dist {
            best_dist = dist;
            best = color;
        }
    }
    best
}

fn ansi256_to_rgb(index: u8) -> (u8, u8, u8) {
    match index {
        0..=15 => ANSI16_PALETTE[index as usize].1,
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let idx = index - 16;
            let r = idx / 36;
            let g = (idx % 36) / 6;
            let b = idx % 6;
            (LEVELS[r as usize], LEVELS[g as usize], LEVELS[b as usize])
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            (level, level, level)
        }
    }
}

fn color_to_rgb(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Indexed(index) => Some(ansi256_to_rgb(index)),
        Color::Reset => None,
        other => ANSI16_PALETTE
            .iter()
            .find(|(candidate, _)| *candidate == other)
            .map(|(_, rgb)| *rgb),
    }
}

/// Resolve a theme mode, probing the terminal and environment in `Auto`.
///
/// In `Auto` mode, `probe_enabled` gates the OSC 11 terminal probe (callers
/// pass `std::io::stdin().is_terminal()`). When the probe yields nothing, the
/// environment is consulted and dark is the final fallback. When `NO_COLOR` is
/// set and non-empty, returns [`Theme::plain`] without probing the terminal.
pub fn resolve_theme(
    mode: ThemeMode,
    env: &dyn Fn(&str) -> Option<String>,
    probe_enabled: bool,
) -> Theme {
    if ColorDepth::detect_from_env(env) == ColorDepth::None {
        return Theme::plain();
    }
    match mode {
        ThemeMode::Dark => Theme::dark(),
        ThemeMode::Light => Theme::light(),
        ThemeMode::Auto => {
            let background = if probe_enabled {
                match query_background_from_terminal(OSC11_PROBE_TIMEOUT) {
                    Some(background) => Some(background),
                    None => detect_background_from_env(env),
                }
            } else {
                detect_background_from_env(env)
            };
            Theme::resolve(mode, background)
        }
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

    #[test]
    fn mode_parse_is_case_insensitive_and_trimmed() {
        assert_eq!(ThemeMode::parse("dark"), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("LIGHT"), Some(ThemeMode::Light));
        assert_eq!(ThemeMode::parse(" Auto "), Some(ThemeMode::Auto));
        assert_eq!(ThemeMode::parse("midnight"), None);
        assert_eq!(ThemeMode::parse(""), None);
        assert_eq!(ThemeMode::default(), ThemeMode::Auto);
        assert_eq!(ThemeMode::Dark.as_str(), "dark");
        assert_eq!(ThemeMode::Light.as_str(), "light");
        assert_eq!(ThemeMode::Auto.as_str(), "auto");
    }

    #[test]
    fn palettes_are_distinct() {
        let dark = Theme::dark();
        let light = Theme::light();
        assert_ne!(dark, light);
        assert_ne!(dark.base, light.base);
        assert_ne!(dark.accent, light.accent);
        assert_ne!(dark.selection, light.selection);
        assert_ne!(dark.code_block, light.code_block);
    }

    #[test]
    fn resolve_precedence() {
        assert_eq!(
            Theme::resolve(ThemeMode::Dark, Some(Background::Light)),
            Theme::dark()
        );
        assert_eq!(
            Theme::resolve(ThemeMode::Light, Some(Background::Dark)),
            Theme::light()
        );
        assert_eq!(
            Theme::resolve(ThemeMode::Auto, Some(Background::Dark)),
            Theme::dark()
        );
        assert_eq!(
            Theme::resolve(ThemeMode::Auto, Some(Background::Light)),
            Theme::light()
        );
        assert_eq!(Theme::resolve(ThemeMode::Auto, None), Theme::dark());
    }

    #[test]
    fn colorfgbg_detection() {
        assert_eq!(
            detect_background_from_env(&env_with(&[("COLORFGBG", "15;0")])),
            Some(Background::Dark)
        );
        assert_eq!(
            detect_background_from_env(&env_with(&[("COLORFGBG", "0;7")])),
            Some(Background::Light)
        );
        assert_eq!(
            detect_background_from_env(&env_with(&[("COLORFGBG", "0;15")])),
            Some(Background::Light)
        );
        assert_eq!(
            detect_background_from_env(&env_with(&[("COLORFGBG", "0;99")])),
            None
        );
        assert_eq!(
            detect_background_from_env(&env_with(&[("COLORFGBG", "garbage")])),
            None
        );
    }

    #[test]
    fn term_background_detection_and_fallback() {
        assert_eq!(
            detect_background_from_env(&env_with(&[("TERM_BACKGROUND", "light")])),
            Some(Background::Light)
        );
        assert_eq!(
            detect_background_from_env(&env_with(&[("TERM_BACKGROUND", " DARK ")])),
            Some(Background::Dark)
        );
        assert_eq!(
            detect_background_from_env(&env_with(&[("TERM_BACKGROUND", "unknown")])),
            None
        );
        assert_eq!(detect_background_from_env(&env_with(&[])), None);
        // COLORFGBG wins over TERM_BACKGROUND when both are present.
        assert_eq!(
            detect_background_from_env(&env_with(&[
                ("COLORFGBG", "0;0"),
                ("TERM_BACKGROUND", "light")
            ])),
            Some(Background::Dark)
        );
        // Invalid COLORFGBG falls through to TERM_BACKGROUND.
        assert_eq!(
            detect_background_from_env(&env_with(&[
                ("COLORFGBG", "garbage"),
                ("TERM_BACKGROUND", "light")
            ])),
            Some(Background::Light)
        );
    }

    #[test]
    fn osc11_parser_handles_white_black_and_threshold() {
        assert_eq!(
            parse_osc11_background("\x1b]11;rgb:ffff/ffff/ffff\x07"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("\x1b]11;rgb:0000/0000/0000\x1b\\"),
            Some(Background::Dark)
        );
        assert_eq!(
            parse_osc11_background("rgb:ffff/ffff/ffff"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("rgb:00/00/00"),
            Some(Background::Dark)
        );
        assert_eq!(
            parse_osc11_background("rgb:ff/ff/ff"),
            Some(Background::Light)
        );
        // 0x3333 is well below the luminance threshold; 0xcccc is above.
        assert_eq!(
            parse_osc11_background("rgb:3333/3333/3333"),
            Some(Background::Dark)
        );
        assert_eq!(
            parse_osc11_background("rgb:cccc/cccc/cccc"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("rgb:8080/8080/8080"),
            Some(Background::Light)
        );
        assert_eq!(
            parse_osc11_background("rgb:7f7f/7f7f/7f7f"),
            Some(Background::Dark)
        );
    }

    #[test]
    fn osc11_parser_rejects_malformed_and_truncated_replies() {
        assert_eq!(parse_osc11_background(""), None);
        assert_eq!(parse_osc11_background("\x1b]11;rgb:ffff/ffff\x07"), None);
        assert_eq!(
            parse_osc11_background("\x1b]11;rgb:fff/ffff/ffff\x07"),
            None
        );
        assert_eq!(parse_osc11_background("rgb:ffff/ffff/ffff/ffff"), None);
        assert_eq!(parse_osc11_background("rgb:gggg/ffff/ffff"), None);
        assert_eq!(
            parse_osc11_background("\x1b]11;rgba:ffff/ffff/ffff\x07"),
            None
        );
        assert_eq!(parse_osc11_background("not a color"), None);
    }

    #[test]
    fn resolve_theme_auto_uses_env_without_probe() {
        let env = env_with(&[("TERM_BACKGROUND", "light")]);
        assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::light());
        let env = env_with(&[("COLORFGBG", "15;0")]);
        assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::dark());
        let env = env_with(&[]);
        assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::dark());
        let env = env_with(&[("TERM_BACKGROUND", "light")]);
        assert_eq!(resolve_theme(ThemeMode::Dark, &env, false), Theme::dark());
        assert_eq!(resolve_theme(ThemeMode::Light, &env, false), Theme::light());
    }

    #[test]
    fn is_light_matches_palette_background_luminance() {
        assert!(!Theme::dark().is_light());
        assert!(Theme::light().is_light());
        let mut theme = Theme::dark();
        theme.base.bg = Some(Color::Rgb(9, 9, 9));
        assert!(!theme.is_light());
        theme.base.bg = Some(Color::Rgb(250, 250, 250));
        assert!(theme.is_light());
        theme.base.bg = None;
        assert!(!theme.is_light());
        assert!(
            Theme::light()
                .adapt_for_color_depth(ColorDepth::Ansi256)
                .is_light()
        );
        assert!(
            !Theme::dark()
                .adapt_for_color_depth(ColorDepth::Ansi256)
                .is_light()
        );
        assert!(
            Theme::light()
                .adapt_for_color_depth(ColorDepth::Ansi16)
                .is_light()
        );
        assert!(
            !Theme::dark()
                .adapt_for_color_depth(ColorDepth::Ansi16)
                .is_light()
        );
    }

    #[test]
    fn adapt_for_color_depth_strips_or_downsamples_every_style() {
        let plain = Theme::dark().adapt_for_color_depth(ColorDepth::None);
        assert_eq!(plain, Theme::plain());
        assert_eq!(plain.color_depth, ColorDepth::None);
        for style in [
            plain.base,
            plain.dim,
            plain.accent,
            plain.user,
            plain.assistant,
            plain.thinking,
            plain.tool,
            plain.success,
            plain.warning,
            plain.error,
            plain.border,
            plain.selection,
            plain.footer,
            plain.status,
            plain.code_block,
            plain.code_inline,
            plain.link,
            plain.tool_diff_add,
            plain.tool_diff_del,
        ] {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, None);
            assert_eq!(style.underline_color, None);
        }
        assert!(plain.accent.add_modifier.contains(Modifier::BOLD));
        assert!(plain.selection.add_modifier.contains(Modifier::REVERSED));

        let c256 = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi256);
        assert_eq!(c256.color_depth, ColorDepth::Ansi256);
        assert!(matches!(c256.base.fg, Some(Color::Indexed(_))));
        assert!(matches!(c256.accent.fg, Some(Color::Indexed(_))));

        let c16 = Theme::dark().adapt_for_color_depth(ColorDepth::Ansi16);
        assert_eq!(c16.color_depth, ColorDepth::Ansi16);
        assert!(!matches!(
            c16.base.fg,
            Some(Color::Rgb(_, _, _) | Color::Indexed(_))
        ));
        assert!(!matches!(
            c16.tool_diff_add.fg,
            Some(Color::Rgb(_, _, _) | Color::Indexed(_))
        ));

        let env = env_with(&[("NO_COLOR", "1")]);
        assert_eq!(resolve_theme(ThemeMode::Dark, &env, false), Theme::plain());
        assert_eq!(resolve_theme(ThemeMode::Light, &env, false), Theme::plain());
        assert_eq!(resolve_theme(ThemeMode::Auto, &env, false), Theme::plain());
    }
}
