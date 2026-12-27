mod command_rules;
mod danger;
mod danger_workdir;
mod engine;
mod glob;
mod guard;
mod narrow;
mod path_match;

pub use command_rules::{
    BANNED_LAUNCHER_PREFIXES, MAX_SUGGESTED_SUBRULES, ScopedRuleRejectReason, is_banned_launcher,
    split_compound_commands, suggest_scoped_rules, suggest_scoped_rules_checked,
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
