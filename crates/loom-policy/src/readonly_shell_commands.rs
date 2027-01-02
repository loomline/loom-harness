//! Per-command strict read-only flag allowlists used by
//! [`crate::readonly_shell::ReadOnlyShellPolicy`].

use std::path::Path;

use crate::readonly_shell::is_safe_workspace_dir;

pub(crate) fn is_safe_printf(args: &[&str]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            break;
        }
        if arg == "-v" || arg.starts_with("-v") {
            return false;
        }
        if !arg.starts_with('-') {
            break;
        }
        index += 1;
    }
    true
}

pub(crate) fn is_safe_date(args: &[&str]) -> bool {
    let mut saw_j = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            // Only `+FORMAT` operands are safe after `--`; reject bare timestamps.
            return args[index + 1..].iter().all(|rest| rest.starts_with('+'));
        }
        match arg {
            "-j" => {
                saw_j = true;
                index += 1;
            }
            "-u" | "--utc" | "--universal" | "-I" | "--iso-8601" | "-R" | "--rfc-email"
            | "--rfc-2822" => {
                index += 1;
            }
            "--rfc-3339" | "-r" | "--reference" | "-d" | "--date" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            "-f" if saw_j => {
                // On BSD `date`, `-f input_fmt new_date` sets the clock unless `-j` is present.
                if index + 2 >= args.len() {
                    return false;
                }
                index += 3;
            }
            _ if arg.starts_with("--iso-8601=")
                || arg.starts_with("--rfc-3339=")
                || arg.starts_with("--reference=")
                || arg.starts_with("--date=")
                || arg.strip_prefix("-I").is_some_and(|v| {
                    matches!(v, "date" | "hours" | "minutes" | "seconds" | "ns")
                }) =>
            {
                index += 1;
            }
            _ if arg.starts_with('+') => {
                index += 1;
            }
            _ => return false,
        }
    }
    true
}

pub(crate) fn is_safe_tree(args: &[&str]) -> bool {
    for arg in args {
        if *arg == "--" {
            break;
        }
        if *arg == "--output" || arg.starts_with("--output=") {
            return false;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('o') {
            return false;
        }
    }
    true
}

pub(crate) fn is_safe_rg(args: &[&str]) -> bool {
    for arg in args {
        if *arg == "--" {
            break;
        }
        if matches!(*arg, "--pre" | "--pre-glob" | "--hostname-bin")
            || arg.starts_with("--pre=")
            || arg.starts_with("--pre-glob=")
            || arg.starts_with("--hostname-bin=")
        {
            return false;
        }
    }
    true
}

pub(crate) fn is_safe_sort(args: &[&str]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            break;
        }
        if arg == "-" || !arg.starts_with('-') {
            index += 1;
            continue;
        }
        if arg.starts_with("--") {
            match arg {
                "--ignore-leading-blanks"
                | "--dictionary-order"
                | "--ignore-case"
                | "--general-numeric-sort"
                | "--ignore-nonprinting"
                | "--human-numeric-sort"
                | "--month-sort"
                | "--numeric-sort"
                | "--random-sort"
                | "--reverse"
                | "--version-sort"
                | "--check"
                | "--unique"
                | "--stable"
                | "--zero-terminated" => {
                    index += 1;
                }
                "--key" | "--field-separator" => {
                    if index + 1 >= args.len() {
                        return false;
                    }
                    index += 2;
                }
                _ if arg.starts_with("--key=") || arg.starts_with("--field-separator=") => {
                    index += 1;
                }
                _ => return false,
            }
            continue;
        }
        // Short option or short-option cluster.
        let mut chars = arg[1..].chars();
        let mut consumed_next = false;
        while let Some(ch) = chars.next() {
            match ch {
                'b' | 'd' | 'f' | 'g' | 'i' | 'M' | 'h' | 'n' | 'R' | 'r' | 'V' | 'c' | 'C'
                | 'u' | 'z' | 's' => {}
                'k' | 't' => {
                    if chars.as_str().is_empty() {
                        if index + 1 >= args.len() {
                            return false;
                        }
                        consumed_next = true;
                    }
                    break;
                }
                _ => return false,
            }
        }
        index += if consumed_next { 2 } else { 1 };
    }
    true
}

pub(crate) fn is_safe_uniq(args: &[&str]) -> bool {
    let mut positionals = 0usize;
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg != "-" {
            if matches!(
                arg,
                "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
            ) {
                index += 2;
                continue;
            }
            index += 1;
            continue;
        }
        positionals += 1;
        if positionals > 1 {
            return false;
        }
        index += 1;
    }
    true
}

pub(crate) fn is_safe_find(args: &[&str]) -> bool {
    let mut index = 0;
    // Consume starting-point paths before the first predicate/option.
    while index < args.len() {
        let arg = args[index];
        if arg.starts_with('-') || arg == "!" || arg == "(" || arg == ")" {
            break;
        }
        index += 1;
    }
    while index < args.len() {
        let arg = args[index];
        match arg {
            "-name" | "-iname" | "-path" | "-ipath" | "-regex" | "-iregex" | "-type"
            | "-maxdepth" | "-mindepth" | "-size" | "-mtime" | "-mmin" | "-ctime" | "-atime"
            | "-newer" | "-links" | "-perm" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            "-not" | "-a" | "-and" | "-o" | "-or" | "-print" | "-print0" | "-prune" | "-depth"
            | "-empty" | "-readable" | "-writable" | "-executable" | "-true" | "-false" => {
                index += 1;
            }
            _ => return false,
        }
    }
    true
}

pub(crate) fn is_safe_sed(args: &[&str]) -> bool {
    let mut quiet = false;
    let mut saw_double_dash = false;
    let mut exprs: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            saw_double_dash = true;
            index += 1;
            break;
        }
        if matches!(arg, "-n" | "--quiet" | "--silent") {
            quiet = true;
            index += 1;
        } else if matches!(arg, "-e" | "--expression") {
            let Some(expr) = args.get(index + 1) else {
                return false;
            };
            exprs.push(expr);
            index += 2;
        } else if let Some(expr) = arg.strip_prefix("--expression=") {
            exprs.push(expr);
            index += 1;
        } else if arg.starts_with('-') {
            // Reject -i, -f, and any unknown or combined mutating flag.
            return false;
        } else {
            break;
        }
    }
    if !quiet {
        return false;
    }
    if !saw_double_dash && args[index..].iter().any(|a| a.starts_with('-')) {
        return false;
    }
    if exprs.is_empty() {
        let Some(script) = args.get(index) else {
            return false;
        };
        exprs.push(script);
    }
    !exprs.is_empty() && exprs.iter().all(|expr| is_quiet_print_sed_expr(expr))
}

fn is_quiet_print_sed_expr(expr: &str) -> bool {
    let Some(addr) = expr.strip_suffix('p') else {
        return false;
    };
    if addr.is_empty() {
        return false;
    }
    if addr == "$" {
        return true;
    }
    if let Some((start, end)) = addr.split_once(',') {
        let start_ok = !start.is_empty() && start.chars().all(|c| c.is_ascii_digit());
        let end_ok = end == "$" || (!end.is_empty() && end.chars().all(|c| c.is_ascii_digit()));
        return start_ok && end_ok;
    }
    addr.chars().all(|c| c.is_ascii_digit())
}

pub(crate) fn is_safe_git(
    args: &[&str],
    workspace_root: Option<&Path>,
    allow_version: bool,
) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        match arg {
            "-c" | "--exec-path" | "--work-tree" | "--git-dir" | "--config-env" => return false,
            _ if arg.starts_with("--config-env=")
                || arg.starts_with("--exec-path=")
                || arg.starts_with("--work-tree=")
                || arg.starts_with("--git-dir=")
                || (arg.starts_with("-c") && arg.len() > 2) =>
            {
                return false;
            }
            "--no-pager" | "--literal-pathspecs" | "--no-optional-locks" => index += 1,
            "-C" => {
                let Some(dir) = args.get(index + 1) else {
                    return false;
                };
                let Some(ws_root) = workspace_root else {
                    return false;
                };
                if !is_safe_workspace_dir(dir, ws_root) {
                    return false;
                }
                index += 2;
            }
            "--version" | "-v" if allow_version && args.len() == index + 1 => return true,
            _ if arg.starts_with('-') => return false,
            _ => break,
        }
    }
    let Some(sub) = args.get(index).copied() else {
        return false;
    };
    let rest = &args[index + 1..];
    match sub {
        "version" => allow_version && rest.is_empty(),
        "status" | "rev-parse" | "ls-files" | "ls-tree" | "describe" | "blame" | "shortlog"
        | "name-rev" | "merge-base" | "rev-list" | "show-ref" | "check-ignore" => true,
        "cat-file" => !rest.iter().any(|a| {
            matches!(*a, "--filters" | "--textconv")
                || a.starts_with("--filters=")
                || a.starts_with("--textconv=")
        }),
        "diff" | "log" | "show" | "diff-tree" | "diff-index" | "diff-files" => {
            !rest.iter().any(|a| {
                matches!(*a, "--ext-diff" | "--output" | "-O" | "--textconv")
                    || a.starts_with("--output=")
                    || a.starts_with("--textconv=")
                    || a.starts_with("-O")
            })
        }
        "grep" => !rest.iter().any(|a| {
            (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('O'))
                || a.starts_with("--op")
        }),
        "branch" => is_safe_git_branch(rest),
        "tag" => is_safe_git_tag(rest),
        "remote" => is_safe_git_remote(rest),
        _ => false,
    }
}

fn is_safe_git_branch(args: &[&str]) -> bool {
    let mut list_mode = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        match arg {
            "-l" | "--list" | "--contains" | "--no-contains" | "--merged" | "--no-merged"
            | "--points-at" => {
                list_mode = true;
                if matches!(
                    arg,
                    "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
                ) {
                    index += 2;
                    continue;
                }
                index += 1;
            }
            "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--show-current"
            | "--color" | "--no-color" | "--abbrev" | "--no-abbrev" | "--column"
            | "--no-column" | "-q" | "--quiet" => {
                index += 1;
            }
            _ if arg.starts_with("--sort=")
                || arg.starts_with("--format=")
                || arg.starts_with("--color=")
                || arg.starts_with("--abbrev=")
                || arg.starts_with("--contains=")
                || arg.starts_with("--merged=")
                || arg.starts_with("--no-merged=")
                || arg.starts_with("--points-at=") =>
            {
                if arg.starts_with("--contains=")
                    || arg.starts_with("--merged=")
                    || arg.starts_with("--no-merged=")
                    || arg.starts_with("--points-at=")
                {
                    list_mode = true;
                }
                index += 1;
            }
            _ if arg.starts_with('-') => return false,
            _ => {
                if !list_mode {
                    return false;
                }
                index += 1;
            }
        }
    }
    true
}

fn is_safe_git_tag(args: &[&str]) -> bool {
    if args.is_empty() {
        return true;
    }
    let mut list_or_verify = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            if !list_or_verify {
                return false;
            }
            break;
        }
        match arg {
            "-l" | "--list" | "-v" | "--verify" | "--contains" | "--no-contains" | "--merged"
            | "--no-merged" | "--points-at" | "-n" => {
                list_or_verify = true;
                index += 1;
            }
            "-i" | "--ignore-case" | "--column" | "--no-column" | "--color" | "--no-color" => {
                index += 1;
            }
            "--sort" | "--format" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            _ if arg.strip_prefix("-n").is_some_and(|rest| {
                !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
            }) =>
            {
                list_or_verify = true;
                index += 1;
            }
            _ if arg.starts_with("--contains=")
                || arg.starts_with("--no-contains=")
                || arg.starts_with("--merged=")
                || arg.starts_with("--no-merged=")
                || arg.starts_with("--points-at=") =>
            {
                list_or_verify = true;
                index += 1;
            }
            _ if arg.starts_with("--sort=")
                || arg.starts_with("--format=")
                || arg.starts_with("--column=")
                || arg.starts_with("--color=") =>
            {
                index += 1;
            }
            _ if arg.starts_with('-') => return false,
            _ => {
                if !list_or_verify {
                    return false;
                }
                index += 1;
            }
        }
    }
    list_or_verify
}

fn is_safe_git_remote(args: &[&str]) -> bool {
    matches!(
        args,
        [] | ["-v"] | ["--verbose"] | ["show", ..] | ["get-url", ..]
    )
}

pub(crate) fn is_safe_cargo(args: &[&str]) -> bool {
    if args.len() == 1 && matches!(args[0], "--version" | "-V") {
        return true;
    }
    let Some(sub) = args.first().copied() else {
        return false;
    };
    let rest = &args[1..];
    if rest
        .iter()
        .any(|a| *a == "--config" || a.starts_with("--config="))
    {
        return false;
    }
    matches!(sub, "check" | "metadata" | "tree")
}
