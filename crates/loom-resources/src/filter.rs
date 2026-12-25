//! Declarative resource filter rules.
//!
//! Rule syntax:
//! - `!<pattern>` excludes matching resources in every scope.
//! - `+<scope>:<pattern>` or `+<scope>/<pattern>` is an allowlist entry for
//!   `scope` (or every scope for `all`).
//! - `-<scope>:<pattern>` or `-<scope>/<pattern>` excludes matching resources in
//!   `scope`.
//!
//! Scopes are `user`, `project`, `package`, `bundled`, `extension`, and `all`.
//! Patterns use `*` (any run of characters) and `?` (one character). A pattern
//! prefixed with `skills/`, `prompts/`, `themes/`, or `custom/` matches only
//! that resource kind; a bare pattern matches the resource name in any kind.

use std::fmt;

use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};

use crate::model::ResourceSource;
use crate::resources::ResourceSet;

/// Filter errors are surfaced as configuration errors so hosts can report a
/// malformed rule next to other config diagnostics.
pub type ResourceFilterError = LoomError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceScope {
    User,
    Project,
    Package,
    Bundled,
    Extension,
    All,
}

impl ResourceScope {
    pub fn parse(value: &str) -> Result<Self, ResourceFilterError> {
        match value {
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            "package" => Ok(Self::Package),
            "bundled" => Ok(Self::Bundled),
            "extension" => Ok(Self::Extension),
            "all" => Ok(Self::All),
            other => Err(filter_error(format!(
                "unknown resource scope `{other}`: expected user, project, package, bundled, extension, or all"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Package => "package",
            Self::Bundled => "bundled",
            Self::Extension => "extension",
            Self::All => "all",
        }
    }
}

impl fmt::Display for ResourceScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Skill,
    Prompt,
    Theme,
    Custom,
}

impl ResourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Prompt => "prompt",
            Self::Theme => "theme",
            Self::Custom => "custom",
        }
    }

    pub fn plural(&self) -> &'static str {
        match self {
            Self::Skill => "skills",
            Self::Prompt => "prompts",
            Self::Theme => "themes",
            Self::Custom => "custom",
        }
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Maps loaded resource sources to their filter scope. Package and bundled
/// resources are filtered by their loading layer via an explicit scope passed
/// to [`ResourceFilterSet::apply`].
pub fn scope_for_source(source: ResourceSource) -> ResourceScope {
    match source {
        ResourceSource::User => ResourceScope::User,
        ResourceSource::Project => ResourceScope::Project,
        ResourceSource::Extension => ResourceScope::Extension,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceFilterRule {
    Exclude {
        pattern: String,
    },
    Include {
        scope: ResourceScope,
        pattern: String,
    },
    ExcludeScoped {
        scope: ResourceScope,
        pattern: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceFilterSet {
    rules: Vec<ResourceFilterRule>,
}

impl ResourceFilterSet {
    /// Parses one rule per line. Blank lines, unknown leading characters,
    /// unknown scopes, and empty patterns are reported as configuration errors.
    pub fn parse<I, S>(lines: I) -> Result<Self, ResourceFilterError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules = Vec::new();
        for raw in lines {
            let line = raw.as_ref().trim();
            if line.is_empty() {
                return Err(filter_error("resource filter rule must not be empty"));
            }
            let mut chars = line.chars();
            let leader = chars.next();
            let rest = chars.as_str().trim();
            match leader {
                Some('!') => {
                    validate_pattern(rest)?;
                    rules.push(ResourceFilterRule::Exclude {
                        pattern: rest.to_string(),
                    });
                }
                Some(leader @ ('+' | '-')) => {
                    let Some((scope, pattern)) = split_scope(rest) else {
                        return Err(filter_error(format!(
                            "invalid resource filter rule `{line}`: expected `{leader}<scope>:<pattern>` or `{leader}<scope>/<pattern>`"
                        )));
                    };
                    let scope = ResourceScope::parse(scope.trim())?;
                    let pattern = pattern.trim();
                    validate_pattern(pattern)?;
                    rules.push(if leader == '+' {
                        ResourceFilterRule::Include {
                            scope,
                            pattern: pattern.to_string(),
                        }
                    } else {
                        ResourceFilterRule::ExcludeScoped {
                            scope,
                            pattern: pattern.to_string(),
                        }
                    });
                }
                _ => {
                    return Err(filter_error(format!(
                        "invalid resource filter rule `{line}`: rule must start with `!`, `+`, or `-`"
                    )));
                }
            }
        }
        Ok(Self { rules })
    }

    pub fn rules(&self) -> &[ResourceFilterRule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Combine rules from `self` and `other` into a new filter set.
    pub fn extended_with(&self, other: &Self) -> Self {
        let mut rules = self.rules.clone();
        rules.extend(other.rules.iter().cloned());
        Self { rules }
    }

    /// Decides whether a resource is visible in `scope`.
    ///
    /// Negative rules always win. If any include rule applies to the
    /// resource's `(scope, kind)` (including `all` scope or bare/wildcard-kind
    /// patterns), the resource must match at least one applicable include;
    /// otherwise it is included by default.
    pub fn allows(&self, kind: ResourceKind, name: &str, scope: ResourceScope) -> bool {
        let mut has_include = false;
        let mut include_matched = false;
        for rule in &self.rules {
            let applies =
                |rule_scope: ResourceScope| rule_scope == ResourceScope::All || rule_scope == scope;
            match rule {
                ResourceFilterRule::Exclude { pattern } => {
                    if pattern_matches(pattern, kind, name) {
                        return false;
                    }
                }
                ResourceFilterRule::ExcludeScoped {
                    scope: rule_scope,
                    pattern,
                } => {
                    if applies(*rule_scope) && pattern_matches(pattern, kind, name) {
                        return false;
                    }
                }
                ResourceFilterRule::Include {
                    scope: rule_scope,
                    pattern,
                } => {
                    if applies(*rule_scope) && pattern_applies_to_kind(pattern, kind) {
                        has_include = true;
                        if pattern_matches(pattern, kind, name) {
                            include_matched = true;
                        }
                    }
                }
            }
        }
        !has_include || include_matched
    }

    /// Retains only allowed skills, prompt templates, themes, and custom
    /// resources. When `scope` is [`ResourceScope::All`], each resource is
    /// checked against its own effective filter scope (preserving `Package`
    /// and `Bundled` scopes); otherwise `scope` is used for every resource in
    /// the set.
    pub fn apply(&self, resources: &mut ResourceSet, scope: ResourceScope) {
        resources.skills.retain(|skill| {
            let effective = if scope == ResourceScope::All {
                skill.origin.filter_scope()
            } else {
                scope
            };
            self.allows(ResourceKind::Skill, &skill.name, effective)
        });
        resources.templates.retain(|template| {
            let effective = if scope == ResourceScope::All {
                template.effective_filter_scope()
            } else {
                scope
            };
            self.allows(ResourceKind::Prompt, &template.name, effective)
        });
        resources.themes.retain(|theme| {
            let effective = if scope == ResourceScope::All {
                theme.effective_filter_scope()
            } else {
                scope
            };
            self.allows(ResourceKind::Theme, &theme.name, effective)
        });
        resources.custom.retain(|_kind, items| {
            items.retain(|item| {
                let effective = if scope == ResourceScope::All {
                    item.effective_filter_scope()
                } else {
                    scope
                };
                self.allows(ResourceKind::Custom, &item.name, effective)
            });
            !items.is_empty()
        });
    }
}

fn filter_error(message: impl Into<String>) -> ResourceFilterError {
    LoomError::new(ErrorKind::Config, message.into())
}

fn split_scope(rest: &str) -> Option<(&str, &str)> {
    let colon = rest.find(':');
    let slash = rest.find('/');
    match (colon, slash) {
        (Some(a), Some(b)) => {
            let at = a.min(b);
            Some((&rest[..at], &rest[at + 1..]))
        }
        (Some(at), None) | (None, Some(at)) => Some((&rest[..at], &rest[at + 1..])),
        (None, None) => None,
    }
}

fn validate_pattern(pattern: &str) -> Result<(), ResourceFilterError> {
    if pattern.is_empty() {
        return Err(filter_error("resource filter pattern must not be empty"));
    }
    if let Some((prefix, rest)) = pattern.split_once('/') {
        if prefix.is_empty() {
            return Err(filter_error(format!(
                "invalid resource filter pattern `{pattern}`: resource kind prefix must not be empty"
            )));
        }
        if !known_kind_prefix(prefix) {
            return Err(filter_error(format!(
                "invalid resource filter pattern `{pattern}`: unknown resource kind `{prefix}`"
            )));
        }
        if rest.is_empty() {
            return Err(filter_error(format!(
                "invalid resource filter pattern `{pattern}`: resource name pattern must not be empty"
            )));
        }
    }
    Ok(())
}

fn known_kind_prefix(prefix: &str) -> bool {
    matches!(
        prefix,
        "skills" | "prompts" | "themes" | "custom" | "skill" | "prompt" | "theme" | "*" | "**"
    )
}

fn pattern_applies_to_kind(pattern: &str, kind: ResourceKind) -> bool {
    if let Some((prefix, _)) = pattern.split_once('/') {
        prefix == "*" || prefix == "**" || prefix == kind.plural() || prefix == kind.as_str()
    } else {
        true
    }
}

fn pattern_matches(pattern: &str, kind: ResourceKind, name: &str) -> bool {
    if let Some((prefix, name_pattern)) = pattern.split_once('/') {
        let kind_matches =
            prefix == "*" || prefix == "**" || prefix == kind.plural() || prefix == kind.as_str();
        kind_matches && wildcard_match(name_pattern, name)
    } else {
        wildcard_match(pattern, name)
    }
}

/// Matches `text` against a simple glob where `*` matches any run of
/// characters (including none) and `?` matches exactly one character.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<usize> = None;
    let mut resume = 0;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            pi += 1;
            resume = ti;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            resume += 1;
            ti = resume;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}
