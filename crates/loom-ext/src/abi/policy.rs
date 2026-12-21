//! Generic host-owned built-in replacement and disable policy.
//!
//! Contains no application-specific resource names. Hosts populate a
//! [`BuiltinPolicy`] describing which of their built-in contributions are
//! replaceable or disableable, then validate user-supplied selectors against
//! that policy via [`BuiltinDisableSet`].

use std::collections::BTreeSet;

use loom_core::LoomError;
use serde::{Deserialize, Serialize};

const WILDCARD: &str = "*";

/// Category of a built-in contribution selector.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinKind {
    Tool,
    Command,
    Provider,
    Hook,
    Middleware,
    Skill,
    Template,
    Subagent,
    Custom(String),
}

impl BuiltinKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Tool => "tool",
            Self::Command => "command",
            Self::Provider => "provider",
            Self::Hook => "hook",
            Self::Middleware => "middleware",
            Self::Skill => "skill",
            Self::Template => "template",
            Self::Subagent => "subagent",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Parses standard category names (singular or plural). Unknown names
    /// return `None` so hosts fail closed unless a custom kind is matched
    /// explicitly against a [`BuiltinPolicy`].
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tool" | "tools" => Some(Self::Tool),
            "command" | "commands" => Some(Self::Command),
            "provider" | "providers" => Some(Self::Provider),
            "hook" | "hooks" => Some(Self::Hook),
            "middleware" => Some(Self::Middleware),
            "skill" | "skills" => Some(Self::Skill),
            "template" | "templates" => Some(Self::Template),
            "subagent" | "subagents" => Some(Self::Subagent),
            _ => None,
        }
    }

    pub fn custom(name: impl Into<String>) -> Self {
        Self::Custom(name.into())
    }
}

/// One declarative policy entry. `name = "*"` acts as a wildcard for its kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinPolicyEntry {
    pub kind: BuiltinKind,
    pub name: String,
    pub replaceable: bool,
    pub disableable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl BuiltinPolicyEntry {
    pub fn new(
        kind: BuiltinKind,
        name: impl Into<String>,
        replaceable: bool,
        disableable: bool,
    ) -> Self {
        Self {
            kind,
            name: name.into(),
            replaceable,
            disableable,
            note: None,
        }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

/// Splits a canonical selector (`<kind>:<name>`) into raw kind and name parts.
pub fn parse_builtin_selector(selector: &str) -> Result<(&str, &str), LoomError> {
    let trimmed = selector.trim();
    let Some((raw_kind, raw_name)) = trimmed.split_once(':') else {
        return Err(LoomError::config(format!(
            "invalid builtin selector `{trimmed}`: expected `<kind>:<name>`"
        )));
    };
    let kind = raw_kind.trim();
    let name = raw_name.trim();
    if kind.is_empty() {
        return Err(LoomError::config(format!(
            "builtin selector `{trimmed}` has an empty kind"
        )));
    }
    if name.is_empty() {
        return Err(LoomError::config(format!(
            "builtin selector `{trimmed}` has an empty name"
        )));
    }
    Ok((kind, name))
}

/// Host-supplied policy governing replacement and disabling of built-ins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltinPolicy {
    entries: Vec<BuiltinPolicyEntry>,
}

impl BuiltinPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_entries(entries: impl IntoIterator<Item = BuiltinPolicyEntry>) -> Self {
        Self {
            entries: entries.into_iter().collect(),
        }
    }

    pub fn with_entry(mut self, entry: BuiltinPolicyEntry) -> Self {
        self.entries.push(entry);
        self
    }

    pub fn entries(&self) -> &[BuiltinPolicyEntry] {
        &self.entries
    }

    /// Looks up the exact entry for `(kind, name)`, falling back to wildcard `*`.
    pub fn entry(&self, kind: &BuiltinKind, name: &str) -> Option<&BuiltinPolicyEntry> {
        self.entries
            .iter()
            .find(|entry| &entry.kind == kind && entry.name == name)
            .or_else(|| {
                self.entries
                    .iter()
                    .find(|entry| &entry.kind == kind && entry.name == WILDCARD)
            })
    }

    pub fn is_builtin(&self, kind: &BuiltinKind, name: &str) -> bool {
        self.entry(kind, name).is_some()
    }

    pub fn is_replaceable(&self, kind: &BuiltinKind, name: &str) -> bool {
        self.entry(kind, name)
            .is_some_and(|entry| entry.replaceable)
    }

    pub fn is_disableable(&self, kind: &BuiltinKind, name: &str) -> bool {
        self.entry(kind, name)
            .is_some_and(|entry| entry.disableable)
    }

    /// Names outside the policy are unrestricted; known built-ins honor `replaceable`.
    pub fn allows_external_registration(&self, kind: &BuiltinKind, name: &str) -> bool {
        self.entry(kind, name).is_none_or(|entry| entry.replaceable)
    }

    /// Resolves a raw selector kind against standard kinds or custom kinds
    /// registered in this policy.
    fn resolve_kind(&self, raw_kind: &str) -> Option<BuiltinKind> {
        if let Some(kind) = BuiltinKind::parse(raw_kind) {
            return Some(kind);
        }
        let normalized = raw_kind.to_ascii_lowercase();
        self.entries
            .iter()
            .find(|entry| {
                matches!(&entry.kind, BuiltinKind::Custom(k) if k.eq_ignore_ascii_case(&normalized))
            })
            .map(|entry| entry.kind.clone())
    }

    /// Parses and validates disable selectors against this policy.
    pub fn parse_disable_set<I, S>(&self, selectors: I) -> Result<BuiltinDisableSet, LoomError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        BuiltinDisableSet::from_ids(self, selectors)
    }
}

/// Validated set of disabled built-in selectors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltinDisableSet {
    entries: BTreeSet<(BuiltinKind, String)>,
}

impl BuiltinDisableSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates every selector against `policy`, rejecting unknown or
    /// non-disableable resources.
    pub fn from_ids<I, S>(policy: &BuiltinPolicy, ids: I) -> Result<Self, LoomError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut entries = BTreeSet::new();
        for raw in ids {
            let (raw_kind, name) = parse_builtin_selector(raw.as_ref())?;
            let Some(kind) = policy.resolve_kind(raw_kind) else {
                return Err(LoomError::config(format!(
                    "unknown builtin kind `{raw_kind}` in selector `{}`",
                    raw.as_ref().trim()
                )));
            };
            let Some(entry) = policy.entry(&kind, name) else {
                return Err(LoomError::config(format!(
                    "unknown builtin resource `{}:{name}`",
                    kind.as_str()
                )));
            };
            if !entry.disableable {
                let reason = entry
                    .note
                    .as_deref()
                    .map(|n| format!(": {n}"))
                    .unwrap_or_default();
                return Err(LoomError::config(format!(
                    "builtin resource `{}:{name}` is not disableable{reason}",
                    kind.as_str()
                )));
            }
            entries.insert((kind, name.to_string()));
        }
        Ok(Self { entries })
    }

    pub fn merge(&mut self, other: &Self) {
        self.entries.extend(other.entries.iter().cloned());
    }

    pub fn contains(&self, kind: &BuiltinKind, name: &str) -> bool {
        self.entries.contains(&(kind.clone(), name.to_string()))
    }

    pub fn is_tool(&self, name: &str) -> bool {
        self.contains(&BuiltinKind::Tool, name)
    }

    pub fn is_command(&self, name: &str) -> bool {
        self.contains(&BuiltinKind::Command, name)
    }

    pub fn is_provider(&self, name: &str) -> bool {
        self.contains(&BuiltinKind::Provider, name)
    }

    pub fn is_hook(&self, name: &str) -> bool {
        self.contains(&BuiltinKind::Hook, name)
    }

    pub fn is_middleware(&self, name: &str) -> bool {
        self.contains(&BuiltinKind::Middleware, name)
    }

    pub fn is_subagent(&self, name: &str) -> bool {
        self.contains(&BuiltinKind::Subagent, name)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn selectors(&self) -> impl Iterator<Item = String> + '_ {
        self.entries
            .iter()
            .map(|(kind, name)| format!("{}:{name}", kind.as_str()))
    }
}
