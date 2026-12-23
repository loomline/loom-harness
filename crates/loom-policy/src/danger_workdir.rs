use std::path::Path;

use crate::danger::{
    basename, chmod_arguments, command_segments, is_recursive_flag, is_shell_name,
    normalize_target, rm_arguments, shell_c_payload, shell_items, skip_command_prefix,
    strip_quotes,
};

const EXTRA_SYSTEM_DIR_PREFIXES: [&str; 6] = [
    "/system",
    "/library",
    "c:/windows",
    "c:/program files",
    "c:/program files (x86)",
    "c:/programdata",
];

fn normalize_workdir_for_check(raw: &str, workspace_root: Option<&Path>) -> String {
    let cleaned = strip_quotes(&raw.to_lowercase()).replace('\\', "/");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('~') || trimmed.starts_with("$home") || trimmed.starts_with("${home}") {
        return normalize_target(trimmed);
    }
    if let Some(root) = workspace_root
        && !Path::new(trimmed).is_absolute()
    {
        let root_str = root.to_string_lossy().to_lowercase().replace('\\', "/");
        let joined = format!("{}/{}", root_str.trim_end_matches('/'), trimmed);
        return normalize_target(&joined);
    }
    normalize_target(trimmed)
}

pub(crate) fn is_sensitive_workdir(workdir: &str, workspace_root: Option<&Path>) -> bool {
    let normalized = normalize_workdir_for_check(workdir, workspace_root);
    if normalized.is_empty() {
        return false;
    }
    if crate::danger::is_root_or_home_target(&normalized)
        || crate::danger::is_system_dir_target(&normalized)
    {
        return true;
    }
    EXTRA_SYSTEM_DIR_PREFIXES.iter().any(|prefix| {
        normalized == *prefix
            || normalized
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn is_relative_target(token: &str) -> bool {
    !token.starts_with('/')
        && !token.starts_with('~')
        && !token.starts_with("$home")
        && !token.starts_with("${home}")
        && !(token.len() >= 2
            && token.as_bytes()[0].is_ascii_alphabetic()
            && token.as_bytes()[1] == b':')
}

fn chown_arguments<'a>(segment: &'a [&'a str], depth: usize) -> Option<&'a [&'a str]> {
    if depth == 0 {
        return None;
    }
    let resolved = skip_command_prefix(segment);
    let (first, rest) = resolved.split_first()?;
    let name = basename(first);
    if name == "chown" {
        return Some(rest);
    }
    if is_shell_name(name)
        && let Some(payload) = shell_c_payload(rest)
    {
        return chown_arguments(payload, depth - 1);
    }
    None
}

fn has_recursive_relative_target(args: &[&str], skip_operand: bool) -> bool {
    let mut recursive = false;
    let mut saw_operand = !skip_operand;
    let mut has_relative_target = false;
    for arg in args {
        if *arg == "--" {
            continue;
        }
        if arg.starts_with('-') {
            if is_recursive_flag(arg) {
                recursive = true;
            }
            continue;
        }
        if !saw_operand {
            saw_operand = true;
            continue;
        }
        if is_relative_target(arg) {
            has_relative_target = true;
        }
    }
    recursive && has_relative_target
}

/// Classify destructive relative shell operations executed inside a sensitive
/// working directory (`/`, home, or a system directory).
pub(crate) fn dangerous_workdir_reason(
    command: &str,
    workdir: &str,
    workspace_root: Option<&Path>,
) -> Option<String> {
    if !is_sensitive_workdir(workdir, workspace_root) {
        return None;
    }
    let lower = command.to_lowercase();
    let cleaned = strip_quotes(&lower);
    let items = shell_items(&cleaned);
    let segments = command_segments(&items);
    for segment in &segments {
        if let Some(args) = rm_arguments(segment, 4)
            && has_recursive_relative_target(args, false)
        {
            return Some("recursive removal in sensitive working directory".to_string());
        }
        if let Some(args) = chmod_arguments(segment, 4)
            && has_recursive_relative_target(args, true)
        {
            return Some("recursive permission change in sensitive working directory".to_string());
        }
        if let Some(args) = chown_arguments(segment, 4)
            && has_recursive_relative_target(args, true)
        {
            return Some("recursive ownership change in sensitive working directory".to_string());
        }
    }
    None
}
