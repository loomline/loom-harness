//! Generic host-registered input prefixes routed to server commands.
//!
//! `loom-tui` keeps no domain semantics for prefixes: hosts register a prefix
//! string, target command name, display label, and optional accent styling via
//! [`crate::RunOptions`]. Matching always selects the longest matching prefix.

/// Declarative mapping from a composer input prefix to a server command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputPrefixSpec {
    /// Leading string typed by the user in the composer.
    pub prefix: String,
    /// Server command name invoked with the trimmed suffix as arguments.
    pub command: String,
    /// Label rendered in the composer top border while the prefix is active.
    pub label: String,
    /// When true, tint the composer border and label with `theme.accent`.
    pub accent: bool,
}

impl InputPrefixSpec {
    /// Create an accented prefix specification.
    pub fn new(
        prefix: impl Into<String>,
        command: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            command: command.into(),
            label: label.into(),
            accent: true,
        }
    }

    /// Control whether the active prefix tints the composer border with accent color.
    pub fn with_accent(mut self, accent: bool) -> Self {
        self.accent = accent;
        self
    }
}

/// Match `text` against `specs` using longest-prefix matching.
///
/// Empty prefixes are ignored. Returns the winning specification and the
/// substring following its prefix.
pub fn match_input_prefix<'a>(
    specs: &'a [InputPrefixSpec],
    text: &'a str,
) -> Option<(&'a InputPrefixSpec, &'a str)> {
    specs
        .iter()
        .filter(|spec| !spec.prefix.is_empty() && text.starts_with(spec.prefix.as_str()))
        .max_by_key(|spec| spec.prefix.len())
        .map(|spec| (spec, &text[spec.prefix.len()..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_wins_regardless_of_registration_order() {
        let specs = vec![
            InputPrefixSpec::new("!", "first", "one"),
            InputPrefixSpec::new("!!", "second", "two"),
            InputPrefixSpec::new("", "empty", "ignored"),
        ];
        assert_eq!(
            match_input_prefix(&specs, "!!hello"),
            Some((&specs[1], "hello"))
        );
        assert_eq!(
            match_input_prefix(&specs, "!hello"),
            Some((&specs[0], "hello"))
        );
        assert_eq!(match_input_prefix(&specs, "hello"), None);
    }
}
