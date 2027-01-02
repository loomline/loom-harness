mod command_rules;
mod danger;
mod danger_workdir;
mod engine;
mod glob;
mod guard;
mod narrow;
mod path_match;
mod readonly_shell;
mod readonly_shell_commands;

pub use command_rules::{
    BANNED_LAUNCHER_PREFIXES, BANNED_PREFIX_ROOTS, MAX_PREFIX_SEGMENTS, MAX_SUGGESTED_SUBRULES,
    PrefixSuggestion, ScopedRuleRejectReason, is_banned_launcher, is_banned_prefix_root,
    simulate_allow_rules, split_compound_commands, suggest_prefix_rules_checked,
    suggest_prefix_rules_or_exact, suggest_scoped_rules, suggest_scoped_rules_checked,
    suggest_scoped_rules_with_protected,
};
pub use danger::dangerous_command_reason;
pub use engine::{PermissionRule, PolicyEngine, RuleSource};
pub use glob::escape_glob;
pub use guard::GuardedTool;
pub use narrow::{NarrowedPolicy, PolicySnapshot, intersect_decisions};
pub use path_match::{
    DEFAULT_PROTECTED_PATH_PATTERNS, is_protected_path, is_target_symlink,
    resolve_path_with_symlinks,
};
pub use readonly_shell::{DEFAULT_MAX_READONLY_COMMAND_LEN, ReadOnlyShellPolicy};
