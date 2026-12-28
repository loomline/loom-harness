//! Host-injected empty-state welcome specification and subtle brand label.
//!
//! `loom-tui` stays domain-agnostic: hosts supply any logo art, copy, status
//! card rows, shortcuts, and example hints via [`RunOptions::with_welcome`].
//! Leaving welcome unset preserves an empty transcript viewport and plain footer.

/// Semantic tone used to style a welcome card value or status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WelcomeTone {
    /// Default body text.
    #[default]
    Normal,
    /// Secondary or muted text.
    Dim,
    /// Highlighted accent text.
    Accent,
    /// Positive / ready indicator.
    Success,
    /// Warning / action-recommended indicator.
    Warning,
    /// Error / missing-requirement indicator.
    Error,
}

/// One styled text run inside a multi-row welcome logo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeLogoSpan {
    /// Text content for this run (typically block glyphs such as `▀`, `▄`, `█`).
    pub text: String,
    /// Optional 24-bit RGB foreground color.
    pub fg: Option<(u8, u8, u8)>,
    /// Optional 24-bit RGB background color.
    pub bg: Option<(u8, u8, u8)>,
    /// Render with bold modifier when supported.
    pub bold: bool,
}

impl WelcomeLogoSpan {
    /// Build a logo span with explicit optional foreground and background RGB.
    pub fn new(
        text: impl Into<String>,
        fg: Option<(u8, u8, u8)>,
        bg: Option<(u8, u8, u8)>,
    ) -> Self {
        Self {
            text: text.into(),
            fg,
            bg,
            bold: false,
        }
    }

    /// Mark this span as bold.
    pub fn with_bold(mut self, bold: bool) -> Self {
        self.bold = bold;
        self
    }
}

/// One labeled row inside the welcome status card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeCardLine {
    /// Optional short label rendered before `value` (e.g. `"Model"`).
    pub label: Option<String>,
    /// Row value text.
    pub value: String,
    /// Semantic tone applied to `value`.
    pub tone: WelcomeTone,
}

impl WelcomeCardLine {
    /// Create a plain value-only row.
    pub fn plain(value: impl Into<String>) -> Self {
        Self {
            label: None,
            value: value.into(),
            tone: WelcomeTone::Normal,
        }
    }

    /// Create a labeled row with a semantic tone.
    pub fn labeled(label: impl Into<String>, value: impl Into<String>, tone: WelcomeTone) -> Self {
        Self {
            label: Some(label.into()),
            value: value.into(),
            tone,
        }
    }
}

/// One read-only shortcut hint rendered below the welcome card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeShortcut {
    /// Command or key label (e.g. `"/init"`).
    pub key: String,
    /// Brief description of what the command does.
    pub description: String,
}

impl WelcomeShortcut {
    /// Create a shortcut hint entry.
    pub fn new(key: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            description: description.into(),
        }
    }
}

/// Host-supplied raster PNG logo rendered via Kitty/iTerm2 graphics protocols
/// when supported, falling back to half-block characters otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeImage {
    /// Raw RGBA/RGB PNG bytes.
    pub png: Vec<u8>,
    /// Target width in terminal columns.
    pub cols: u16,
    /// Target height in terminal rows.
    pub rows: u16,
}

impl WelcomeImage {
    /// Create a PNG logo descriptor sized to `cols × rows` terminal cells.
    pub fn new(png: Vec<u8>, cols: u16, rows: u16) -> Self {
        Self { png, cols, rows }
    }
}

/// Host-supplied empty-state welcome view and subtle brand mark.
///
/// The welcome view is displayed inside the transcript viewport only when the
/// session has no transcript rows, and disappears automatically once output
/// arrives. When [`Self::brand_label`] is set, it stays in the footer after
/// conversation starts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WelcomeSpec {
    /// Optional high-resolution PNG logo used on terminals supporting Kitty or
    /// iTerm2 inline graphics protocols.
    pub logo_image: Option<WelcomeImage>,
    /// Optional rich color logo rows (used when terminal color is enabled).
    pub logo_color: Vec<Vec<WelcomeLogoSpan>>,
    /// Optional plain-text fallback logo rows (used under `NO_COLOR`).
    pub logo_plain: Vec<String>,
    /// Optional subtle inline mark kept in the footer (e.g. `"◆ app"`).
    pub brand_label: Option<String>,
    /// Primary title rendered beside the logo.
    pub title: String,
    /// Optional one-line tagline rendered under `title`.
    pub tagline: Option<String>,
    /// Optional title for the status card box.
    pub card_title: Option<String>,
    /// Structured status rows rendered inside the card box.
    pub card_lines: Vec<WelcomeCardLine>,
    /// Optional heading above the examples and shortcuts section.
    pub shortcuts_title: Option<String>,
    /// Read-only example prompt hints.
    pub examples: Vec<String>,
    /// Read-only command or key shortcut hints.
    pub shortcuts: Vec<WelcomeShortcut>,
    /// Optional compact single-line hint for narrow or short terminals.
    pub compact_hint: Option<String>,
}

impl WelcomeSpec {
    /// Create a minimal welcome spec with the given title.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    /// Set the optional PNG logo rendered via Kitty/iTerm2 inline graphics.
    pub fn with_logo_image(mut self, image: WelcomeImage) -> Self {
        self.logo_image = Some(image);
        self
    }

    /// Set the rich color logo rows.
    pub fn with_logo_color(mut self, lines: Vec<Vec<WelcomeLogoSpan>>) -> Self {
        self.logo_color = lines;
        self
    }

    /// Set the plain fallback logo rows for monochrome/`NO_COLOR` terminals.
    pub fn with_logo_plain(mut self, lines: Vec<String>) -> Self {
        self.logo_plain = lines;
        self
    }

    /// Set the subtle brand label retained in the footer.
    pub fn with_brand_label(mut self, label: impl Into<String>) -> Self {
        self.brand_label = Some(label.into());
        self
    }

    /// Set the tagline shown under the title.
    pub fn with_tagline(mut self, tagline: impl Into<String>) -> Self {
        self.tagline = Some(tagline.into());
        self
    }

    /// Set the title of the status card.
    pub fn with_card_title(mut self, title: impl Into<String>) -> Self {
        self.card_title = Some(title.into());
        self
    }

    /// Set the status card rows.
    pub fn with_card_lines(mut self, lines: Vec<WelcomeCardLine>) -> Self {
        self.card_lines = lines;
        self
    }

    /// Set the heading above examples and shortcuts.
    pub fn with_shortcuts_title(mut self, title: impl Into<String>) -> Self {
        self.shortcuts_title = Some(title.into());
        self
    }

    /// Set read-only example prompt hints.
    pub fn with_examples(mut self, examples: Vec<String>) -> Self {
        self.examples = examples;
        self
    }

    /// Set read-only shortcut hints.
    pub fn with_shortcuts(mut self, shortcuts: Vec<WelcomeShortcut>) -> Self {
        self.shortcuts = shortcuts;
        self
    }

    /// Set the compact hint shown in narrow or short terminals.
    pub fn with_compact_hint(mut self, hint: impl Into<String>) -> Self {
        self.compact_hint = Some(hint.into());
        self
    }
}
