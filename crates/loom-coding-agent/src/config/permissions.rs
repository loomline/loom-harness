//! Permission rule config validation and user-config editing helpers.

use std::path::Path;

use loom_core::{LoomError, PermissionDecision};
use loom_policy::PermissionRule;

use super::{BUILTIN_TOOL_GROUP_NAMES, Config};

/// Resolve configured permission rule entries into engine rules, validating the
/// action names and filling in default ask/deny reasons.
pub fn permission_rules(config: &Config) -> Result<Vec<PermissionRule>, LoomError> {
    let mut rules = Vec::with_capacity(config.permissions.rules.len());
    for entry in &config.permissions.rules {
        let action = entry.action.trim().to_ascii_lowercase();
        let decision = match action.as_str() {
            "allow" => PermissionDecision::allow(),
            "ask" => PermissionDecision::ask(
                entry
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("rule requires approval: {}", entry.tool)),
            ),
            "deny" => PermissionDecision::deny(
                entry
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("denied by rule: {}", entry.tool)),
            ),
            _ => {
                return Err(LoomError::config(format!(
                    "unknown permission rule action: {}",
                    entry.action
                )));
            }
        };
        let mut rule = PermissionRule::new(entry.tool.clone(), decision);
        if let Some(command) = &entry.command {
            rule = rule.with_command(command.clone());
        }
        if let Some(path) = &entry.path {
            rule = rule.with_path(path.clone());
        }
        if let Some(argument_contains) = &entry.argument_contains {
            rule = rule.with_argument_contains(argument_contains.clone());
        }
        rules.push(rule);
    }
    Ok(rules)
}

/// Reject unknown builtin tool group names before a session starts using the
/// toolkit, so a typo fails at construction rather than silently hiding tools.
pub fn validate_tool_groups(config: &Config) -> Result<(), LoomError> {
    if let Some(groups) = &config.tools.active_groups {
        for name in groups {
            if !BUILTIN_TOOL_GROUP_NAMES.contains(&name.as_str()) {
                return Err(LoomError::config(format!("unknown tool group: {name}")));
            }
        }
    }
    Ok(())
}

/// Render a permission rule as a TOML snippet appended to the user config.
fn permission_rule_toml(rule: &PermissionRule) -> String {
    let mut entry = toml::map::Map::new();
    let (action, reason) = match &rule.decision {
        PermissionDecision::Allow => ("allow", None),
        PermissionDecision::Ask { reason } => ("ask", Some(reason.as_str())),
        PermissionDecision::Deny { reason } => ("deny", Some(reason.as_str())),
    };
    entry.insert(
        "action".to_string(),
        toml::Value::String(action.to_string()),
    );
    entry.insert("tool".to_string(), toml::Value::String(rule.tool.clone()));
    if let Some(command) = &rule.command {
        entry.insert("command".to_string(), toml::Value::String(command.clone()));
    }
    if let Some(path) = &rule.path {
        entry.insert("path".to_string(), toml::Value::String(path.clone()));
    }
    if let Some(argument_contains) = &rule.argument_contains {
        entry.insert(
            "argument_contains".to_string(),
            toml::Value::String(argument_contains.clone()),
        );
    }
    if let Some(reason) = reason {
        entry.insert(
            "reason".to_string(),
            toml::Value::String(reason.to_string()),
        );
    }
    let mut permissions = toml::map::Map::new();
    permissions.insert(
        "rules".to_string(),
        toml::Value::Array(vec![toml::Value::Table(entry)]),
    );
    let mut root = toml::map::Map::new();
    root.insert("permissions".to_string(), toml::Value::Table(permissions));
    toml::to_string(&toml::Value::Table(root)).expect("permission rule serializes to TOML")
}

/// Append a `[[permissions.rules]]` entry to a user config file, creating
/// parent directories and separating it from an existing unterminated last line.
pub fn append_permission_rule(path: &Path, rule: &PermissionRule) -> Result<(), LoomError> {
    let snippet = permission_rule_toml(rule);
    let existing = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(LoomError::config(format!(
                "failed to read config file `{}`: {error}",
                path.display()
            )));
        }
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            LoomError::config(format!(
                "failed to create config directory `{}`: {error}",
                parent.display()
            ))
        })?;
    }
    let needs_newline = !existing.is_empty() && !existing.ends_with('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| {
            LoomError::config(format!(
                "failed to open config file `{}`: {error}",
                path.display()
            ))
        })?;
    use std::io::Write as _;
    if needs_newline {
        file.write_all(b"\n").map_err(|error| {
            LoomError::config(format!(
                "failed to write config file `{}`: {error}",
                path.display()
            ))
        })?;
    }
    file.write_all(snippet.as_bytes())
        .and_then(|()| {
            if snippet.ends_with('\n') {
                Ok(())
            } else {
                file.write_all(b"\n")
            }
        })
        .map_err(|error| {
            LoomError::config(format!(
                "failed to write config file `{}`: {error}",
                path.display()
            ))
        })?;
    Ok(())
}
