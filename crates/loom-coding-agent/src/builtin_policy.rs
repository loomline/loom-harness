//! Explicit replacement policy for coding-agent built-in resources.
//!
//! Built-in resources are the `builtin:*` extension layer plus the base
//! workspace tools, runtime middleware chain, built-in provider names, and the
//! built-in subagent definition. The policy states, per resource, whether a
//! later registration may replace it and whether `[builtins] disabled` may
//! remove the built-in contribution.
//!
//! Precedence is uniform across categories: built-ins load first, then package
//! resources, then external extensions/config, so a later same-name resource
//! replaces an earlier one. Disabling a built-in removes the built-in
//! contribution; an extension or package that registers the same name still
//! wins. Skills and templates are the exception: their wildcard policy hides
//! the merged resource by name, because resource sets carry no built-in
//! provenance to distinguish the layers.
//!
//! Documented limitations:
//! - Terminal-only UI controls (`/display`, `/keymap`, `/vim`, `/help`,
//!   `/quit`) and TUI rendering/theme palettes are compiled into the frontend
//!   and are not replaceable or disableable through this policy. Server-provided
//!   coding commands (`mcp`, `init`, `mode`, `plan`, `ext`, and the generic
//!   UI-action shortcuts such as `model`, `sessions`, `tree`, `thinking`) are
//!   covered by the command entries here; extension/package commands add new
//!   commands.
//! - Provider entries cover the built-in provider names (`anthropic`, `openai`,
//!   `openai-responses`). Custom `[providers.<name>]` entries are config data,
//!   not built-ins, and cannot be disabled here.
//! - Skill, template, and subagent names are dynamic. Skill and template
//!   policies use a wildcard entry so any named resource can be hidden; only
//!   the built-in `default` subagent definition is disableable.
//! - `send_message` is mandatory in children and cannot be replaced or
//!   disabled.

use std::sync::OnceLock;

use loom_core::LoomError;
use loom_ext::abi::policy::{
    BuiltinDisableSet as AbiBuiltinDisableSet, BuiltinKind as AbiBuiltinKind,
    BuiltinPolicyEntry as AbiBuiltinPolicyEntry,
};
pub use loom_ext::abi::policy::{BuiltinPolicy, parse_builtin_selector};
use loom_resources::ResourceSet;

use crate::config::Config;

/// Category of a built-in resource selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuiltinKind {
    Tool,
    Command,
    Provider,
    Hook,
    Middleware,
    Skill,
    Template,
    Subagent,
    Ui,
}

impl BuiltinKind {
    pub const ALL: [BuiltinKind; 9] = [
        BuiltinKind::Tool,
        BuiltinKind::Command,
        BuiltinKind::Provider,
        BuiltinKind::Hook,
        BuiltinKind::Middleware,
        BuiltinKind::Skill,
        BuiltinKind::Template,
        BuiltinKind::Subagent,
        BuiltinKind::Ui,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            BuiltinKind::Tool => "tool",
            BuiltinKind::Command => "command",
            BuiltinKind::Provider => "provider",
            BuiltinKind::Hook => "hook",
            BuiltinKind::Middleware => "middleware",
            BuiltinKind::Skill => "skill",
            BuiltinKind::Template => "template",
            BuiltinKind::Subagent => "subagent",
            BuiltinKind::Ui => "ui",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        if value.trim().eq_ignore_ascii_case("ui") {
            return Some(BuiltinKind::Ui);
        }
        AbiBuiltinKind::parse(value).and_then(|kind| Self::from_abi(&kind))
    }

    /// Converts this coding-agent built-in category into the shared ABI kind.
    pub fn to_abi(self) -> AbiBuiltinKind {
        match self {
            BuiltinKind::Tool => AbiBuiltinKind::Tool,
            BuiltinKind::Command => AbiBuiltinKind::Command,
            BuiltinKind::Provider => AbiBuiltinKind::Provider,
            BuiltinKind::Hook => AbiBuiltinKind::Hook,
            BuiltinKind::Middleware => AbiBuiltinKind::Middleware,
            BuiltinKind::Skill => AbiBuiltinKind::Skill,
            BuiltinKind::Template => AbiBuiltinKind::Template,
            BuiltinKind::Subagent => AbiBuiltinKind::Subagent,
            BuiltinKind::Ui => AbiBuiltinKind::custom("ui"),
        }
    }

    /// Converts a shared ABI built-in category back into a coding-agent kind.
    pub fn from_abi(kind: &AbiBuiltinKind) -> Option<Self> {
        match kind {
            AbiBuiltinKind::Tool => Some(BuiltinKind::Tool),
            AbiBuiltinKind::Command => Some(BuiltinKind::Command),
            AbiBuiltinKind::Provider => Some(BuiltinKind::Provider),
            AbiBuiltinKind::Hook => Some(BuiltinKind::Hook),
            AbiBuiltinKind::Middleware => Some(BuiltinKind::Middleware),
            AbiBuiltinKind::Skill => Some(BuiltinKind::Skill),
            AbiBuiltinKind::Template => Some(BuiltinKind::Template),
            AbiBuiltinKind::Subagent => Some(BuiltinKind::Subagent),
            AbiBuiltinKind::Custom(name) if name.eq_ignore_ascii_case("ui") => {
                Some(BuiltinKind::Ui)
            }
            AbiBuiltinKind::Custom(_) => None,
        }
    }
}

/// One built-in resource policy entry. `name = "*"` is a dynamic wildcard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinPolicyEntry {
    pub kind: BuiltinKind,
    pub name: &'static str,
    pub replaceable: bool,
    pub disableable: bool,
    pub note: &'static str,
}

const fn entry(
    kind: BuiltinKind,
    name: &'static str,
    replaceable: bool,
    disableable: bool,
    note: &'static str,
) -> BuiltinPolicyEntry {
    BuiltinPolicyEntry {
        kind,
        name,
        replaceable,
        disableable,
        note,
    }
}

const WILDCARD: &str = "*";

/// The complete built-in replacement policy.
pub const BUILTIN_POLICY: &[BuiltinPolicyEntry] = &[
    entry(BuiltinKind::Tool, "read", true, true, "base workspace tool"),
    entry(
        BuiltinKind::Tool,
        "write",
        true,
        true,
        "base workspace tool",
    ),
    entry(BuiltinKind::Tool, "edit", true, true, "base workspace tool"),
    entry(BuiltinKind::Tool, "bash", true, true, "base workspace tool"),
    entry(BuiltinKind::Tool, "glob", true, true, "base workspace tool"),
    entry(BuiltinKind::Tool, "grep", true, true, "base workspace tool"),
    entry(
        BuiltinKind::Tool,
        "enter_plan_mode",
        true,
        true,
        "builtin plan extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "exit_plan_mode",
        true,
        true,
        "builtin plan extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "write_plan",
        true,
        true,
        "builtin plan extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "ask_user",
        true,
        true,
        "builtin ask_user extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "delegate",
        true,
        true,
        "builtin delegate extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "send_message",
        false,
        false,
        "mandatory messaging tool",
    ),
    entry(
        BuiltinKind::Tool,
        "stop_subagent",
        true,
        true,
        "builtin delegate extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "list_subagents",
        true,
        true,
        "builtin subagent listing tool",
    ),
    entry(
        BuiltinKind::Tool,
        "define_subagent",
        true,
        true,
        "builtin session-temporary subagent definition tool",
    ),
    entry(
        BuiltinKind::Tool,
        "skill",
        true,
        true,
        "builtin skill extension tool",
    ),
    entry(
        BuiltinKind::Tool,
        "tool_search",
        true,
        true,
        "host-injected deferred tool search",
    ),
    entry(
        BuiltinKind::Tool,
        "context_read",
        true,
        true,
        "runtime context handle reader tool",
    ),
    entry(
        BuiltinKind::Tool,
        "context_search",
        true,
        true,
        "runtime deferred session history search tool",
    ),
    entry(
        BuiltinKind::Tool,
        "task_output",
        true,
        true,
        "background task output reader tool",
    ),
    entry(
        BuiltinKind::Tool,
        "task_input",
        true,
        true,
        "background task input tool",
    ),
    entry(
        BuiltinKind::Tool,
        "task_stop",
        true,
        true,
        "background task stop tool",
    ),
    entry(
        BuiltinKind::Tool,
        "task_list",
        true,
        true,
        "background task listing tool",
    ),
    entry(
        BuiltinKind::Command,
        "mcp",
        true,
        true,
        "builtin mcp extension command",
    ),
    entry(
        BuiltinKind::Command,
        "init",
        true,
        true,
        "builtin AGENTS.md prompt command",
    ),
    entry(
        BuiltinKind::Command,
        "setup",
        true,
        true,
        "builtin provider onboarding and setup command",
    ),
    entry(
        BuiltinKind::Command,
        "trust",
        true,
        true,
        "builtin project trust command",
    ),
    entry(
        BuiltinKind::Command,
        "mode",
        true,
        true,
        "builtin permission mode command",
    ),
    entry(
        BuiltinKind::Command,
        "plan",
        true,
        true,
        "builtin plan command",
    ),
    entry(
        BuiltinKind::Command,
        "ext",
        true,
        true,
        "builtin extension package command",
    ),
    entry(
        BuiltinKind::Command,
        "extensions",
        true,
        true,
        "builtin extension list action descriptor",
    ),
    entry(
        BuiltinKind::Command,
        "reload-extensions",
        true,
        true,
        "builtin extension reload action descriptor",
    ),
    entry(
        BuiltinKind::Command,
        "reload-resources",
        true,
        true,
        "builtin resource reload action descriptor",
    ),
    entry(
        BuiltinKind::Command,
        "continue",
        true,
        true,
        "builtin session continuation action descriptor",
    ),
    entry(
        BuiltinKind::Command,
        "skills",
        true,
        true,
        "builtin skill inspection and reload command",
    ),
    entry(
        BuiltinKind::Command,
        "tasks",
        true,
        true,
        "builtin background task listing and stop command",
    ),
    entry(
        BuiltinKind::Command,
        "agents",
        true,
        true,
        "builtin subagent definitions and live subsessions command",
    ),
    entry(
        BuiltinKind::Command,
        "board",
        true,
        true,
        "builtin shared collaboration board command",
    ),
    entry(
        BuiltinKind::Command,
        "artifacts",
        true,
        true,
        "builtin milestone artifact index command",
    ),
    entry(
        BuiltinKind::Command,
        "model",
        true,
        true,
        "builtin UI action: pick or apply a model",
    ),
    entry(
        BuiltinKind::Command,
        "new",
        true,
        true,
        "builtin UI action: start a new session",
    ),
    entry(
        BuiltinKind::Command,
        "sessions",
        true,
        true,
        "builtin UI action: pick a session",
    ),
    entry(
        BuiltinKind::Command,
        "rename",
        true,
        true,
        "builtin UI action: rename the session",
    ),
    entry(
        BuiltinKind::Command,
        "fork",
        true,
        true,
        "builtin UI action: fork the session",
    ),
    entry(
        BuiltinKind::Command,
        "tree",
        true,
        true,
        "builtin UI action: browse the session tree",
    ),
    entry(
        BuiltinKind::Command,
        "compact",
        true,
        true,
        "builtin UI action: compact the session",
    ),
    entry(
        BuiltinKind::Command,
        "thinking",
        true,
        true,
        "builtin UI action: pick a thinking level",
    ),
    entry(
        BuiltinKind::Command,
        "cost",
        true,
        true,
        "builtin UI action: show a usage summary",
    ),
    entry(
        BuiltinKind::Command,
        "status",
        true,
        true,
        "builtin session status command",
    ),
    entry(
        BuiltinKind::Command,
        "attach",
        true,
        true,
        "builtin UI action: attach a file path",
    ),
    entry(
        BuiltinKind::Command,
        "shell",
        true,
        true,
        "builtin local shell command recorded in context",
    ),
    entry(
        BuiltinKind::Command,
        "shell-local",
        true,
        true,
        "builtin local shell command not recorded in context",
    ),
    entry(
        BuiltinKind::Provider,
        "anthropic",
        true,
        true,
        "builtin provider name unless an extension registers it",
    ),
    entry(
        BuiltinKind::Provider,
        "openai",
        true,
        true,
        "builtin provider name unless an extension registers it",
    ),
    entry(
        BuiltinKind::Provider,
        "openai-responses",
        true,
        true,
        "builtin provider name unless an extension registers it",
    ),
    entry(
        BuiltinKind::Hook,
        "context",
        true,
        true,
        "builtin instruction-file prompt hook",
    ),
    entry(
        BuiltinKind::Hook,
        "plan",
        true,
        true,
        "builtin plan prompt hook",
    ),
    entry(
        BuiltinKind::Middleware,
        "media",
        true,
        true,
        "runtime media resolution middleware",
    ),
    entry(
        BuiltinKind::Middleware,
        "retry",
        true,
        true,
        "runtime retry middleware",
    ),
    entry(
        BuiltinKind::Middleware,
        "compaction",
        true,
        true,
        "builtin compaction extension middleware",
    ),
    entry(
        BuiltinKind::Middleware,
        "budget",
        true,
        true,
        "runtime rollout budget middleware",
    ),
    entry(
        BuiltinKind::Middleware,
        "output_budget",
        true,
        true,
        "runtime output budget middleware",
    ),
    entry(
        BuiltinKind::Skill,
        WILDCARD,
        true,
        true,
        "dynamic skill resource; later layers replace earlier and disabled hides the name",
    ),
    entry(
        BuiltinKind::Template,
        WILDCARD,
        true,
        true,
        "dynamic prompt template resource; later layers replace earlier and disabled hides the name",
    ),
    entry(
        BuiltinKind::Subagent,
        "general-purpose",
        true,
        true,
        "builtin general-purpose subagent definition; extensions and config may replace or disable it",
    ),
    entry(
        BuiltinKind::Subagent,
        "research",
        true,
        true,
        "builtin read-only research subagent definition; extensions and config may replace or disable it",
    ),
    entry(
        BuiltinKind::Subagent,
        "self",
        true,
        true,
        "builtin caller-clone subagent definition; extensions and config may replace or disable it",
    ),
    entry(
        BuiltinKind::Ui,
        "theme",
        false,
        false,
        "dark/light palettes are compile-time TUI code; package theme resources are consumer data",
    ),
    entry(
        BuiltinKind::Ui,
        "slash-palette",
        false,
        false,
        "local UI slash commands are compiled-in; server commands take precedence",
    ),
    entry(
        BuiltinKind::Ui,
        "transcript",
        false,
        false,
        "terminal transcript renderer is compiled-in TUI code",
    ),
];

/// Shared [`BuiltinPolicy`] populated with coding-agent's built-in entries.
pub fn coding_builtin_policy() -> &'static BuiltinPolicy {
    static POLICY: OnceLock<BuiltinPolicy> = OnceLock::new();
    POLICY.get_or_init(|| {
        BuiltinPolicy::from_entries(BUILTIN_POLICY.iter().map(|entry| {
            AbiBuiltinPolicyEntry::new(
                entry.kind.to_abi(),
                entry.name,
                entry.replaceable,
                entry.disableable,
            )
            .with_note(entry.note)
        }))
    })
}

/// Look up the policy entry for a built-in resource, including wildcard rules.
pub fn policy_entry(kind: BuiltinKind, name: &str) -> Option<&'static BuiltinPolicyEntry> {
    BUILTIN_POLICY
        .iter()
        .find(|entry| entry.kind == kind && entry.name == name)
        .or_else(|| {
            BUILTIN_POLICY
                .iter()
                .find(|entry| entry.kind == kind && entry.name == WILDCARD)
        })
}

/// Whether a built-in resource name is known to the policy.
pub fn is_builtin(kind: BuiltinKind, name: &str) -> bool {
    coding_builtin_policy().is_builtin(&kind.to_abi(), name)
}

/// Whether a later registration may replace this built-in resource.
pub fn is_replaceable(kind: BuiltinKind, name: &str) -> bool {
    coding_builtin_policy().is_replaceable(&kind.to_abi(), name)
}

/// Whether `[builtins] disabled` may remove this built-in resource.
pub fn is_disableable(kind: BuiltinKind, name: &str) -> bool {
    coding_builtin_policy().is_disableable(&kind.to_abi(), name)
}

/// Whether a later extension, package, or MCP registration may supply a
/// resource with this name. Names outside the built-in policy are unrestricted;
/// known built-ins follow their `replaceable` flag, so a non-replaceable
/// built-in such as `tool:send_message` rejects external overrides.
pub fn allows_external_registration(kind: BuiltinKind, name: &str) -> bool {
    coding_builtin_policy().allows_external_registration(&kind.to_abi(), name)
}

/// Split a canonical selector such as `tool:bash` or `middleware:retry`.
pub fn parse_selector(selector: &str) -> Result<(BuiltinKind, &str), LoomError> {
    let (raw_kind, name) = parse_builtin_selector(selector)?;
    let Some(kind) = BuiltinKind::parse(raw_kind) else {
        return Err(LoomError::config(format!(
            "unknown builtin kind in selector `{}`",
            selector.trim()
        )));
    };
    Ok((kind, name))
}

/// Disabled built-in resources parsed from config selectors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltinDisableSet {
    inner: AbiBuiltinDisableSet,
}

impl BuiltinDisableSet {
    /// Parse and validate selectors against the explicit policy.
    pub fn from_ids<I, S>(ids: I) -> Result<Self, LoomError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let inner = AbiBuiltinDisableSet::from_ids(coding_builtin_policy(), ids)?;
        Ok(Self { inner })
    }

    /// Borrow the underlying shared ABI disable set.
    pub fn as_abi(&self) -> &AbiBuiltinDisableSet {
        &self.inner
    }

    pub fn contains(&self, kind: BuiltinKind, name: &str) -> bool {
        self.inner.contains(&kind.to_abi(), name)
    }

    pub fn is_tool(&self, name: &str) -> bool {
        self.inner.is_tool(name)
    }

    pub fn is_command(&self, name: &str) -> bool {
        self.inner.is_command(name)
    }

    pub fn is_provider(&self, name: &str) -> bool {
        self.inner.is_provider(name)
    }

    pub fn is_hook(&self, name: &str) -> bool {
        self.inner.is_hook(name)
    }

    pub fn is_middleware(&self, name: &str) -> bool {
        self.inner.is_middleware(name)
    }

    pub fn is_subagent(&self, name: &str) -> bool {
        self.inner.is_subagent(name)
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn selectors(&self) -> impl Iterator<Item = String> + '_ {
        self.inner.selectors()
    }
}

impl Config {
    /// Disabled built-in resource set; config validation rejects invalid ids
    /// before a session starts.
    pub fn disabled_builtins(&self) -> BuiltinDisableSet {
        BuiltinDisableSet::from_ids(self.builtins.disabled.iter().map(String::as_str))
            .unwrap_or_default()
    }
}

/// Validate `[builtins] disabled` against the explicit policy.
pub fn validate_builtin_policy(config: &Config) -> Result<(), LoomError> {
    BuiltinDisableSet::from_ids(config.builtins.disabled.iter().map(String::as_str))?;
    Ok(())
}

/// Remove disabled skills and templates from a merged resource set.
pub(crate) fn apply_resource_policy(resources: &mut ResourceSet, config: &Config) {
    let disabled = config.disabled_builtins();
    if disabled.is_empty() {
        return;
    }
    resources
        .skills
        .retain(|skill| !disabled.contains(BuiltinKind::Skill, &skill.name));
    resources
        .templates
        .retain(|template| !disabled.contains(BuiltinKind::Template, &template.name));
}

impl BuiltinDisableSet {
    /// Whether a built-in provider selection must be rejected. An extension
    /// provider with the same name is checked before this gate by the caller.
    pub(crate) fn ensure_provider_enabled(&self, provider: &str) -> Result<(), LoomError> {
        if self.is_provider(provider) {
            return Err(LoomError::config(format!(
                "builtin provider `{provider}` is disabled by [builtins] disabled"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_covers_every_category_and_marks_limits() {
        for kind in BuiltinKind::ALL {
            assert!(
                BUILTIN_POLICY.iter().any(|entry| entry.kind == kind),
                "policy must map {kind:?}"
            );
        }
        assert!(is_replaceable(BuiltinKind::Tool, "bash"));
        assert!(is_disableable(BuiltinKind::Tool, "bash"));
        assert!(!is_replaceable(BuiltinKind::Tool, "send_message"));
        assert!(!is_disableable(BuiltinKind::Tool, "send_message"));
        assert!(is_disableable(BuiltinKind::Skill, "anything"));
        assert!(is_disableable(BuiltinKind::Template, "anything"));
        assert!(!is_disableable(BuiltinKind::Ui, "theme"));
        assert!(!is_builtin(BuiltinKind::Tool, "not_a_tool"));
        assert!(allows_external_registration(BuiltinKind::Tool, "bash"));
        assert!(allows_external_registration(BuiltinKind::Tool, "custom"));
        assert!(allows_external_registration(BuiltinKind::Ui, "custom"));
        assert!(!allows_external_registration(
            BuiltinKind::Tool,
            "send_message"
        ));
        assert!(!allows_external_registration(BuiltinKind::Ui, "theme"));
    }

    #[test]
    fn disabled_ids_parse_and_validate() {
        let set = BuiltinDisableSet::from_ids([
            "tool:bash",
            "tools:read",
            "command:mcp",
            "provider:anthropic",
            "hook:context",
            "middleware:retry",
            "skill:custom-skill",
            "template:custom-template",
            "subagent:general-purpose",
        ])
        .unwrap();
        assert!(set.is_tool("bash"));
        assert!(set.is_tool("read"));
        assert!(set.is_command("mcp"));
        assert!(set.is_provider("anthropic"));
        assert!(set.is_hook("context"));
        assert!(set.is_middleware("retry"));
        assert!(set.contains(BuiltinKind::Skill, "custom-skill"));
        assert!(set.is_subagent("general-purpose"));

        for invalid in [
            "tool",
            "tool:",
            "wat:bash",
            "tool:unknown",
            "ui:theme",
            "tool:send_message",
            "subagent:default",
            "subagent:other",
        ] {
            assert!(
                BuiltinDisableSet::from_ids([invalid]).is_err(),
                "selector {invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn config_merge_keeps_disabled_builtins_only_when_project_is_trusted() {
        let trusted_base: Config =
            toml::from_str("trust_project = true\n[builtins]\ndisabled = [\"tool:bash\"]\n")
                .unwrap();
        let overlay: Config = toml::from_str("[builtins]\ndisabled = [\"tool:grep\"]\n").unwrap();
        let merged = trusted_base.merged_with(&overlay);
        let disabled = merged.disabled_builtins();
        assert!(disabled.is_tool("bash"));
        assert!(disabled.is_tool("grep"));
        validate_builtin_policy(&merged).unwrap();

        let untrusted_base: Config =
            toml::from_str("[builtins]\ndisabled = [\"tool:bash\"]\n").unwrap();
        let invalid_overlay: Config =
            toml::from_str("[builtins]\ndisabled = [\"tool:grep\", \"ui:theme\"]\n").unwrap();
        let merged = untrusted_base.merged_with(&invalid_overlay);
        let disabled = merged.disabled_builtins();
        assert!(disabled.is_tool("bash"));
        assert!(!disabled.is_tool("grep"));
        validate_builtin_policy(&merged).unwrap();
    }
}
