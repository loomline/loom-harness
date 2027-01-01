//! Key string parsing, canonical labels, and user keymap configuration.
//!
//! User config overrides default bindings per context and action. An override
//! replaces that action's default keys in the context, an empty array disables
//! the action and leaves explicit unbind tombstones on its default keys so
//! lower-precedence contexts do not fire them, and reserved keys (`Esc`,
//! `Ctrl+C`, `Ctrl+D`, `Ctrl+Z`) keep their default action because the TUI
//! depends on them for cancel, clear/quit, quit, and suspend.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crossterm::event::{KeyCode, KeyModifiers};
use serde::{Deserialize, Serialize};

use crate::action::Action;
use crate::input::KeyStroke;
use crate::keymap::{BindingTarget, Context, KeyBinding, KeyMap, default_bindings};

/// Parse failure for one configured key string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyParseError {
    /// Human-readable reason without a config path; callers prepend the path.
    pub message: String,
}

impl KeyParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for KeyParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KeyParseError {}

/// Failure resolving user keymap settings, with the config path when known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapConfigError {
    /// TOML path of the offending entry, such as `ui.keymap.composer.submit`.
    pub path: Option<String>,
    /// Human-readable error message.
    pub message: String,
}

impl fmt::Display for KeymapConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{path}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for KeymapConfigError {}

/// One configured action value: one key string or a list of key strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeymapValue {
    /// A single key combination.
    Single(String),
    /// Zero or more key combinations; an empty list disables the action.
    Multiple(Vec<String>),
}

impl KeymapValue {
    fn raw_keys(&self) -> (&[String], bool) {
        // The bool reports the disable form (`[]`), not a plain single key.
        static EMPTY: [String; 0] = [];
        match self {
            Self::Single(key) => (std::slice::from_ref(key), false),
            Self::Multiple(keys) => {
                if keys.is_empty() {
                    (&EMPTY, true)
                } else {
                    (keys.as_slice(), false)
                }
            }
        }
    }
}

/// Raw user-layer `[ui.keymap]` settings keyed by context then action id.
///
/// Unknown contexts and actions are rejected during [`KeymapSettings::resolve`]
/// so the error names the exact config path instead of failing TOML parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeymapSettings {
    /// `context id -> action id -> key or key list`.
    #[serde(flatten)]
    pub contexts: BTreeMap<String, BTreeMap<String, KeymapValue>>,
}

impl KeymapSettings {
    /// True when no keymap override is configured.
    pub fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }

    /// Merge these overrides over the built-in default keymap.
    pub fn resolve(&self) -> Result<KeyMap, KeymapConfigError> {
        resolve_keymap(self)
    }
}

/// Parse a single key combination from config text.
///
/// Modifiers (`ctrl`, `shift`, `alt`, `super`) and key names are
/// case-insensitive. Space-separated chords are rejected; one value is always
/// one key combination.
pub fn parse_key(input: &str) -> Result<KeyStroke, KeyParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(KeyParseError::new("empty key binding"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(chords_error(trimmed));
    }
    let mut modifiers = KeyModifiers::NONE;
    let mut rest = trimmed;
    loop {
        if rest == "+" {
            return Ok(KeyStroke::new(KeyCode::Char('+'), modifiers));
        }
        let Some(index) = rest.find('+') else {
            return parse_key_token(rest, modifiers);
        };
        let part = &rest[..index];
        if part.is_empty() {
            return Err(KeyParseError::new(format!(
                "malformed key binding `{trimmed}`: unexpected `+`"
            )));
        }
        let Some(bit) = modifier_bit(part) else {
            if parse_key_token(part, KeyModifiers::NONE).is_ok() {
                return Err(chords_error(trimmed));
            }
            return Err(KeyParseError::new(format!(
                "unknown modifier `{part}` in `{trimmed}`"
            )));
        };
        if modifiers.contains(bit) {
            return Err(KeyParseError::new(format!(
                "duplicate modifier `{}` in `{trimmed}`",
                part.to_ascii_lowercase()
            )));
        }
        modifiers.insert(bit);
        rest = &rest[index + 1..];
        if rest.is_empty() {
            return Err(KeyParseError::new(format!(
                "missing key after modifier in `{trimmed}`"
            )));
        }
    }
}

fn chords_error(input: &str) -> KeyParseError {
    KeyParseError::new(format!(
        "expected a single key combination, got multiple keys or chords in `{input}`"
    ))
}

fn modifier_bit(token: &str) -> Option<KeyModifiers> {
    if token.eq_ignore_ascii_case("ctrl") {
        Some(KeyModifiers::CONTROL)
    } else if token.eq_ignore_ascii_case("shift") {
        Some(KeyModifiers::SHIFT)
    } else if token.eq_ignore_ascii_case("alt") {
        Some(KeyModifiers::ALT)
    } else if token.eq_ignore_ascii_case("super") {
        Some(KeyModifiers::SUPER)
    } else {
        None
    }
}

fn parse_key_token(token: &str, modifiers: KeyModifiers) -> Result<KeyStroke, KeyParseError> {
    let lower = token.to_ascii_lowercase();
    // Terminals encode Shift+Tab as the BackTab key (CSI Z) and crossterm
    // reports it with the SHIFT modifier. Canonicalize both spellings to
    // BackTab without SHIFT so defaults, config, and real input agree.
    if (lower == "tab" && modifiers.contains(KeyModifiers::SHIFT)) || lower == "backtab" {
        let mut canonical = modifiers;
        canonical.remove(KeyModifiers::SHIFT);
        return Ok(KeyStroke::new(KeyCode::BackTab, canonical));
    }
    let named = match lower.as_str() {
        "enter" => Some(KeyCode::Enter),
        "esc" | "escape" => Some(KeyCode::Esc),
        "tab" => Some(KeyCode::Tab),
        "backtab" => Some(KeyCode::BackTab),
        "space" => Some(KeyCode::Char(' ')),
        "up" => Some(KeyCode::Up),
        "down" => Some(KeyCode::Down),
        "left" => Some(KeyCode::Left),
        "right" => Some(KeyCode::Right),
        "home" => Some(KeyCode::Home),
        "end" => Some(KeyCode::End),
        "pageup" | "pgup" => Some(KeyCode::PageUp),
        "pagedown" | "pgdn" => Some(KeyCode::PageDown),
        "backspace" => Some(KeyCode::Backspace),
        "delete" | "del" => Some(KeyCode::Delete),
        "insert" | "ins" => Some(KeyCode::Insert),
        _ => None,
    };
    if let Some(code) = named {
        return Ok(KeyStroke::new(code, modifiers));
    }
    if let Ok(number) = lower.strip_prefix('f').unwrap_or("").parse::<u8>()
        && (1..=24).contains(&number)
    {
        return Ok(KeyStroke::new(KeyCode::F(number), modifiers));
    }
    let mut chars = token.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return Err(KeyParseError::new(format!("unknown key name `{token}`")));
    };
    if ch.is_ascii_alphabetic() {
        // Crossterm reports shifted letters as the uppercase character plus
        // the SHIFT modifier. A bare uppercase letter means Shift+letter;
        // with modifiers present the letter case is ignored unless Shift is
        // explicit, so `Ctrl+O` matches the same key as `ctrl+o`.
        if modifiers.is_empty() {
            if ch.is_ascii_uppercase() {
                return Ok(KeyStroke::new(KeyCode::Char(ch), KeyModifiers::SHIFT));
            }
            return Ok(KeyStroke::new(KeyCode::Char(ch), modifiers));
        }
        let code = if modifiers.contains(KeyModifiers::SHIFT) {
            ch.to_ascii_uppercase()
        } else {
            ch.to_ascii_lowercase()
        };
        return Ok(KeyStroke::new(KeyCode::Char(code), modifiers));
    }
    if ch.is_ascii_digit() || ch.is_ascii_punctuation() {
        return Ok(KeyStroke::new(KeyCode::Char(ch), modifiers));
    }
    Err(KeyParseError::new(format!(
        "unsupported key `{token}`; expected a letter, digit, punctuation character, f-key, or named key"
    )))
}

/// Canonical display label for a key stroke.
pub fn key_label(key: KeyStroke) -> String {
    let mut parts = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("Ctrl".to_string());
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        parts.push("Alt".to_string());
    }
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("Shift".to_string());
    }
    if key.modifiers.contains(KeyModifiers::SUPER) {
        parts.push("Super".to_string());
    }
    let key_part = match key.code {
        KeyCode::Char(' ') => "Space".to_string(),
        KeyCode::Char(ch) if ch.is_ascii_alphabetic() => {
            if key.modifiers.is_empty() {
                ch.to_ascii_lowercase().to_string()
            } else {
                ch.to_ascii_uppercase().to_string()
            }
        }
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Enter => "Enter".to_string(),
        KeyCode::Esc => "Esc".to_string(),
        KeyCode::Tab => "Tab".to_string(),
        KeyCode::BackTab => "BackTab".to_string(),
        KeyCode::Up => "Up".to_string(),
        KeyCode::Down => "Down".to_string(),
        KeyCode::Left => "Left".to_string(),
        KeyCode::Right => "Right".to_string(),
        KeyCode::Home => "Home".to_string(),
        KeyCode::End => "End".to_string(),
        KeyCode::PageUp => "PageUp".to_string(),
        KeyCode::PageDown => "PageDown".to_string(),
        KeyCode::Backspace => "Backspace".to_string(),
        KeyCode::Delete => "Delete".to_string(),
        KeyCode::Insert => "Insert".to_string(),
        KeyCode::F(number) => format!("F{number}"),
        other => format!("{other:?}"),
    };
    if parts.is_empty() {
        key_part
    } else {
        parts.push(key_part);
        parts.join("+")
    }
}

/// Reserved keys that user configuration may never repurpose or unbind.
pub fn is_reserved_key(key: KeyStroke) -> bool {
    match key.code {
        KeyCode::Esc => key.modifiers.is_empty(),
        KeyCode::Char(ch) if ch == 'c' || ch == 'd' || ch == 'z' => {
            key.modifiers == KeyModifiers::CONTROL
        }
        _ => false,
    }
}

struct OverrideEntry {
    context: Context,
    action: Action,
    path: String,
    keys: Vec<String>,
    disable: bool,
}

impl OverrideEntry {
    fn error(&self, message: impl Into<String>) -> KeymapConfigError {
        KeymapConfigError {
            path: Some(self.path.clone()),
            message: message.into(),
        }
    }
}

/// Resolve raw user keymap settings over the built-in default keymap.
pub fn resolve_keymap(settings: &KeymapSettings) -> Result<KeyMap, KeymapConfigError> {
    let mut entries = Vec::new();
    for (context_id, actions) in &settings.contexts {
        let path = format!("ui.keymap.{context_id}");
        if context_id.trim().is_empty() {
            return Err(KeymapConfigError {
                path: Some(path),
                message: "empty keymap context id".to_string(),
            });
        }
        let Some(context) = Context::from_id(context_id) else {
            return Err(KeymapConfigError {
                path: Some(path),
                message: format!("unknown keymap context `{context_id}`"),
            });
        };
        for (action_id, value) in actions {
            let path = format!("{path}.{action_id}");
            if action_id.trim().is_empty() {
                return Err(KeymapConfigError {
                    path: Some(path),
                    message: "empty keymap action id".to_string(),
                });
            }
            let Some(action) = Action::from_id(action_id) else {
                return Err(KeymapConfigError {
                    path: Some(path),
                    message: format!("unknown keymap action `{action_id}`"),
                });
            };
            let (keys, disable) = value.raw_keys();
            entries.push(OverrideEntry {
                context,
                action,
                path,
                keys: keys.to_vec(),
                disable,
            });
        }
    }
    entries.sort_by(|a, b| {
        a.context
            .precedence()
            .cmp(&b.context.precedence())
            .then_with(|| action_rank(&a.action).cmp(&action_rank(&b.action)))
    });

    let defaults = default_bindings();
    let mut removed: Vec<(Context, Action)> = Vec::new();
    let mut planned: Vec<(KeyBinding, String)> = Vec::new();
    for entry in &entries {
        let default_keys: Vec<KeyStroke> = defaults
            .iter()
            .filter(|binding| {
                binding.context == entry.context
                    && binding.target == BindingTarget::Action(entry.action.clone())
            })
            .map(|binding| binding.key)
            .collect();
        removed.push((entry.context, entry.action.clone()));
        if entry.disable {
            for key in &default_keys {
                if is_reserved_key(*key) {
                    return Err(entry.error(format!(
                        "reserved key `{}` cannot be unbound",
                        key_label(*key)
                    )));
                }
                planned.push((KeyBinding::unbind(entry.context, *key), entry.path.clone()));
            }
            continue;
        }
        let mut parsed: Vec<KeyStroke> = Vec::new();
        for raw in &entry.keys {
            let key = parse_key(raw).map_err(|error| entry.error(error.to_string()))?;
            if is_reserved_key(key)
                && default_action_for(&defaults, entry.context, key).as_ref() != Some(&entry.action)
            {
                return Err(entry.error(format!(
                    "reserved key `{}` cannot be rebound or unbound",
                    key_label(key)
                )));
            }
            if !parsed.contains(&key) {
                parsed.push(key);
            }
        }
        for key in &default_keys {
            if is_reserved_key(*key) && !parsed.contains(key) {
                return Err(entry.error(format!(
                    "reserved key `{}` cannot be unbound",
                    key_label(*key)
                )));
            }
        }
        for key in parsed {
            planned.push((
                KeyBinding::action(entry.context, key, entry.action.clone()),
                entry.path.clone(),
            ));
        }
    }

    let mut final_bindings: Vec<(KeyBinding, Option<String>)> = Vec::new();
    for binding in &defaults {
        let removed_here = matches!(
            &binding.target,
            BindingTarget::Action(action)
                if removed.iter().any(|(context, removed_action)| {
                    *context == binding.context && removed_action == action
                })
        );
        if !removed_here {
            final_bindings.push((binding.clone(), None));
        }
    }
    for (binding, path) in planned {
        final_bindings.push((binding, Some(path)));
    }

    validate_conflicts(&final_bindings)?;
    let bindings: Vec<KeyBinding> = final_bindings
        .into_iter()
        .map(|(binding, _)| binding)
        .collect();
    KeyMap::from_bindings(bindings).map_err(|error| KeymapConfigError {
        path: None,
        message: error.to_string(),
    })
}

fn action_rank(action: &Action) -> usize {
    Action::ALL
        .iter()
        .position(|candidate| candidate == action)
        .unwrap_or(usize::MAX)
}

fn default_action_for(defaults: &[KeyBinding], context: Context, key: KeyStroke) -> Option<Action> {
    defaults.iter().find_map(|binding| {
        if binding.context != context || binding.key != key {
            return None;
        }
        match &binding.target {
            BindingTarget::Action(action) => Some(action.clone()),
            BindingTarget::Unbind => None,
        }
    })
}

fn validate_conflicts(bindings: &[(KeyBinding, Option<String>)]) -> Result<(), KeymapConfigError> {
    struct Group {
        context: Context,
        key: KeyStroke,
        targets: BTreeSet<BindingTarget>,
        paths: Vec<String>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (binding, path) in bindings {
        let group = if let Some(group) = groups
            .iter_mut()
            .find(|group| group.context == binding.context && group.key == binding.key)
        {
            group
        } else {
            groups.push(Group {
                context: binding.context,
                key: binding.key,
                targets: BTreeSet::new(),
                paths: Vec::new(),
            });
            groups.last_mut().expect("just pushed")
        };
        group.targets.insert(binding.target.clone());
        if let Some(path) = path
            && !group.paths.contains(path)
        {
            group.paths.push(path.clone());
        }
    }
    groups.sort_by(|a, b| {
        a.context
            .precedence()
            .cmp(&b.context.precedence())
            .then_with(|| key_label(a.key).cmp(&key_label(b.key)))
    });
    for group in groups {
        if group.targets.len() <= 1 {
            continue;
        }
        let targets = group
            .targets
            .iter()
            .map(|target| match target {
                BindingTarget::Action(action) => action.id().to_string(),
                BindingTarget::Unbind => "unbind".to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut paths = group.paths;
        paths.sort();
        let mut message = format!(
            "keymap conflict: {} `{}` is bound to multiple targets: {targets}",
            group.context,
            key_label(group.key)
        );
        let path = if paths.is_empty() {
            None
        } else {
            if paths.len() > 1 {
                message.push_str(&format!(" (also configured at {})", paths[1..].join(", ")));
            }
            Some(paths.remove(0))
        };
        return Err(KeymapConfigError { path, message });
    }
    Ok(())
}

const REPORT_CONTEXT_ORDER: [Context; 7] = [
    Context::Global,
    Context::Composer,
    Context::Transcript,
    Context::Search,
    Context::Modal,
    Context::Palette,
    Context::Vim,
];

/// Sanitize untrusted display text and flatten line breaks to single spaces.
pub(crate) fn sanitize_single_line(text: &str) -> String {
    crate::width::sanitize_text(text)
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

/// Render every effective binding grouped by context and action. Disabled
/// actions and explicit unbind tombstones stay visible for `/keymap`.
pub fn keymap_report(keymap: &KeyMap) -> String {
    let defaults = default_bindings();
    let mut lines = Vec::new();
    for context in REPORT_CONTEXT_ORDER {
        let mut section = Vec::new();
        let mut mapped_tombstones: Vec<KeyStroke> = Vec::new();
        let mut actions: Vec<Action> = Action::ALL.to_vec();
        let mut extra_actions: BTreeSet<Action> = BTreeSet::new();
        for binding in keymap
            .bindings_in_context(context)
            .chain(defaults.iter().filter(|b| b.context == context))
        {
            if let BindingTarget::Action(action) = &binding.target
                && !Action::ALL.contains(action)
            {
                extra_actions.insert(action.clone());
            }
        }
        actions.extend(extra_actions);
        for action in actions {
            let mut keys: Vec<KeyStroke> = keymap
                .bindings_for_action(action.clone())
                .filter(|binding| binding.context == context)
                .map(|binding| binding.key)
                .collect();
            keys.sort_by_key(|key| key_label(*key));
            let default_keys: Vec<KeyStroke> = defaults
                .iter()
                .filter(|binding| {
                    binding.context == context
                        && binding.target == BindingTarget::Action(action.clone())
                })
                .map(|binding| binding.key)
                .collect();
            let mut tombstones: Vec<KeyStroke> = default_keys
                .iter()
                .copied()
                .filter(|key| keymap.binding(context, *key) == Some(BindingTarget::Unbind))
                .collect();
            tombstones.sort_by_key(|key| key_label(*key));
            mapped_tombstones.extend(tombstones.iter().copied());
            if keys.is_empty() && tombstones.is_empty() {
                continue;
            }
            let action_label = match &action {
                Action::SelectTab(index) => format!("select_tab_{}", index + 1),
                Action::RunCommand(cmd) if !cmd.is_empty() => format!("run_command:{cmd}"),
                _ => action.id().to_string(),
            };
            let labels = keys
                .iter()
                .map(|key| key_label(*key))
                .collect::<Vec<_>>()
                .join(", ");
            let mut line = if keys.is_empty() {
                format!("  {action_label}: (disabled)")
            } else {
                format!("  {action_label}: {labels}")
            };
            if !tombstones.is_empty() {
                let unbound = tombstones
                    .iter()
                    .map(|key| key_label(*key))
                    .collect::<Vec<_>>()
                    .join(", ");
                line.push_str(&format!(" [unbound {unbound}]"));
            }
            section.push(line);
        }
        let mut orphans: Vec<KeyStroke> = keymap
            .bindings_in_context(context)
            .filter(|binding| binding.target == BindingTarget::Unbind)
            .map(|binding| binding.key)
            .filter(|key| !mapped_tombstones.contains(key))
            .collect();
        if !orphans.is_empty() {
            orphans.sort_by_key(|key| key_label(*key));
            let labels = orphans
                .iter()
                .map(|key| key_label(*key))
                .collect::<Vec<_>>()
                .join(", ");
            section.push(format!("  (unbound): {labels}"));
        }
        lines.push(format!("[{context}]"));
        if section.is_empty() {
            lines.push("  (no bindings)".to_string());
        } else {
            lines.extend(section);
        }
    }
    let hints = keymap.extension_hints();
    if !hints.is_empty() {
        lines.push("[extension hints]".to_string());
        for hint in hints {
            let chord = key_label(hint.key);
            let command = sanitize_single_line(&hint.command);
            match hint.description.as_deref() {
                Some(description) => {
                    let description = sanitize_single_line(description);
                    lines.push(format!("  {chord}: /{command} - {description}"));
                }
                None => lines.push(format!("  {chord}: /{command}")),
            }
        }
    }
    lines.join("\n")
}
