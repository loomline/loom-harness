use serde_json::Value;

/// Inspect a tool call's arguments for shell commands with high-risk shapes.
/// The heuristic is deliberately string/token based: it is a prompt for human
/// approval, not a security boundary, so it must stay dependency-free and
/// deterministic.
pub fn dangerous_command_reason(arguments: &Value) -> Option<String> {
    dangerous_command_reason_for(arguments, None)
}

/// Same heuristic as [`dangerous_command_reason`], reading the command from
/// `shell_command_arg` when the tool declared one and from `"command"`
/// otherwise.
pub(crate) fn dangerous_command_reason_for(
    arguments: &Value,
    shell_command_arg: Option<&str>,
) -> Option<String> {
    dangerous_command_reason_for_with_workdir(arguments, shell_command_arg, None, None)
}

/// Same heuristic as [`dangerous_command_reason_for`], additionally inspecting
/// `workdir_arg` when declared so destructive relative operations inside root,
/// home, or system directories escalate to `Ask`.
pub(crate) fn dangerous_command_reason_for_with_workdir(
    arguments: &Value,
    shell_command_arg: Option<&str>,
    workdir_arg: Option<&str>,
    workspace_root: Option<&std::path::Path>,
) -> Option<String> {
    let command = extract_command(arguments, shell_command_arg)?;
    if let Some(reason) = analyze_command(command, 4) {
        return Some(reason);
    }
    if let Some(workdir) = annotated_workdir(arguments, workdir_arg) {
        return crate::danger_workdir::dangerous_workdir_reason(command, workdir, workspace_root);
    }
    None
}

/// String command argument for rule matching: annotated key when present,
/// `"command"` otherwise.
pub(crate) fn annotated_command<'a>(
    arguments: &'a Value,
    shell_command_arg: Option<&str>,
) -> Option<&'a str> {
    arguments
        .get(shell_command_arg.unwrap_or("command"))
        .and_then(Value::as_str)
}

/// String working-directory argument for rule matching and danger analysis.
/// Only read when the tool explicitly declares `workdir_arg`.
pub(crate) fn annotated_workdir<'a>(
    arguments: &'a Value,
    workdir_arg: Option<&str>,
) -> Option<&'a str> {
    let key = workdir_arg?;
    arguments
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn analyze_command(command: &str, depth: usize) -> Option<String> {
    let lower = command.to_lowercase();
    let cleaned = strip_quotes(&lower);
    let tokens = shell_tokens(&cleaned);
    if tokens.is_empty() {
        return None;
    }
    let normalized = normalize_shell(&cleaned);
    let items = shell_items(&lower);
    let plain_items = shell_items(&cleaned);
    let segments = command_segments(&plain_items);
    if depth > 0 {
        for segment in command_segments(&shell_items(&lower)) {
            for payload in env_split_string_payloads(&segment) {
                if let Some(reason) = analyze_command(&payload, depth - 1) {
                    return Some(reason);
                }
            }
        }
    }

    if is_recursive_rm_matching(&segments, is_root_or_home_target) {
        return Some("recursive removal of root or home".to_string());
    }
    if is_recursive_rm_matching(&segments, is_system_dir_target) {
        return Some("recursive removal of system directory".to_string());
    }
    if pipes_download_into_shell(&items) || downloads_via_process_substitution(&cleaned, &tokens) {
        return Some("pipes downloaded content into a shell".to_string());
    }
    if is_sudo_command(&segments) {
        return Some("privilege escalation via sudo".to_string());
    }
    if segments
        .iter()
        .any(|segment| command_name(segment).is_some_and(is_mkfs_command))
    {
        return Some("filesystem formatting".to_string());
    }
    if segments.iter().any(|segment| {
        command_name(segment) == Some("dd")
            && segment.iter().any(|token| token.starts_with("if="))
            && segment.iter().any(|token| {
                token
                    .strip_prefix("of=")
                    .is_some_and(|target| raw_device_name(target).is_some())
            })
    }) {
        return Some("raw disk write with dd".to_string());
    }
    let compact: String = lower.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.contains(":(){") && compact.contains(":|:&") {
        return Some("fork bomb".to_string());
    }
    if writes_raw_block_device(&normalized) {
        return Some("write to raw block device".to_string());
    }
    if is_recursive_chmod_777_root(&segments) {
        return Some("recursive permission change on root".to_string());
    }
    if segments
        .iter()
        .any(|segment| is_destructive_git_segment(segment))
    {
        return Some("destructive git operation".to_string());
    }
    None
}

fn is_destructive_git_segment(segment: &[&str]) -> bool {
    let Some(git_index) = segment.iter().position(|token| basename(token) == "git") else {
        return false;
    };
    let mut index = git_index + 1;
    while index < segment.len() && segment[index].starts_with('-') {
        let flag = segment[index];
        index += 1;
        if matches!(
            flag,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
        ) {
            index += 1;
        }
    }
    let Some(subcommand) = segment.get(index).copied() else {
        return false;
    };
    let args = &segment[index + 1..];
    match subcommand {
        "push" => args.iter().any(|arg| {
            matches!(
                *arg,
                "-f" | "--force" | "--force-with-lease" | "--force-if-includes"
            ) || arg.starts_with("--force-with-lease=")
        }),
        "reset" => args.contains(&"--hard"),
        "clean" => args.iter().any(|arg| {
            *arg == "--force"
                || (!arg.starts_with("--") && arg.starts_with('-') && arg.contains('f'))
        }),
        _ => false,
    }
}

fn extract_command<'a>(arguments: &'a Value, shell_command_arg: Option<&str>) -> Option<&'a str> {
    if let Some(key) = shell_command_arg {
        return arguments.get(key).and_then(Value::as_str);
    }
    if let Some(s) = arguments.get("command").and_then(Value::as_str) {
        return Some(s);
    }
    arguments.as_str()
}

/// Quoted or wrapped arguments (`rm -rf "/"`, `sh -c 'rm -rf ~'`) must still
/// match. Quotes are removed before tokenization so partially quoted words such
/// as `"$HOME"/` or `"$HOME"/*` collapse to the same token as their unquoted
/// form.
pub(crate) fn strip_quotes(lower: &str) -> String {
    lower
        .chars()
        .filter(|ch| !matches!(ch, '"' | '\'' | '`'))
        .collect()
}

fn strip_token_punctuation(token: &str) -> &str {
    token.trim_matches(|c| matches!(c, '"' | '\'' | '`' | ';' | '(' | ')' | ','))
}

fn is_operator(ch: char) -> bool {
    matches!(ch, ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | ',')
}

/// Split the lowercase command into words, treating attached shell operators
/// (`ls;sudo id`, `rm -rf /&&echo hi`) as token boundaries so dangerous
/// commands after an operator are still analyzed individually.
fn shell_tokens(lower: &str) -> Vec<&str> {
    lower
        .split(|c: char| c.is_whitespace() || is_operator(c))
        .map(strip_token_punctuation)
        .filter(|token| !token.is_empty())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellItem {
    Word(String),
    Pipe,
    Sep,
}

/// Splits a lowercase command into quote-aware words while preserving pipe
/// separators (`|`) and command separators (`;`, `&&`, `||`, newlines). Quote
/// characters are removed from words but shell operators inside quotes stay
/// literal text.
pub(crate) fn shell_items(text: &str) -> Vec<ShellItem> {
    let mut items = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                word.push(ch);
            }
            continue;
        }
        if matches!(ch, '"' | '\'' | '`') {
            quote = Some(ch);
            continue;
        }
        let is_operator = matches!(ch, ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | ',');
        if !ch.is_whitespace() && !is_operator {
            word.push(ch);
            continue;
        }
        if !word.is_empty() {
            items.push(ShellItem::Word(std::mem::take(&mut word)));
        }
        match ch {
            '|' => match chars.peek().copied() {
                Some((_, '|')) => {
                    chars.next();
                    items.push(ShellItem::Sep);
                }
                Some((_, '&')) => {
                    chars.next();
                    items.push(ShellItem::Pipe);
                }
                _ => items.push(ShellItem::Pipe),
            },
            ';' | '&' | '\n' | '\r' | '(' | ')' | ',' => items.push(ShellItem::Sep),
            _ => {}
        }
    }
    if !word.is_empty() {
        items.push(ShellItem::Word(word));
    }
    items
}

pub(crate) fn command_segments<'a>(items: &'a [ShellItem]) -> Vec<Vec<&'a str>> {
    let mut segments = Vec::new();
    let mut current: Vec<&'a str> = Vec::new();
    for item in items {
        match item {
            ShellItem::Word(word) => current.push(word.as_str()),
            ShellItem::Pipe | ShellItem::Sep => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// Whitespace-normalized command with quotes/punctuation stripped and shell
/// separators spaced out (`|` stays visible so pipe-to-shell patterns match).
fn normalize_shell(lower: &str) -> String {
    let mut spaced = String::with_capacity(lower.len() + 8);
    for ch in lower.chars() {
        if is_operator(ch) {
            spaced.push(' ');
            if ch == '|' {
                spaced.push('|');
                spaced.push(' ');
            }
        } else {
            spaced.push(ch);
        }
    }
    spaced
        .split_whitespace()
        .map(strip_token_punctuation)
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

/// Lexically resolves `.`/`..` segments so traversal spellings such as
/// `/tmp/..` or `/etc/../usr` are compared by their resolved path. Home
/// anchors (`~`, `~root`, `$HOME`, `${HOME}`) that are popped by `..` resolve
/// to the filesystem root conservatively.
pub(crate) fn normalize_target(token: &str) -> String {
    let mut absolute = token.starts_with('/');
    let mut anchored = false;
    let mut stack: Vec<&str> = Vec::new();
    for (index, part) in token.split('/').enumerate() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            match stack.pop() {
                Some("..") => {
                    stack.push("..");
                    if !absolute {
                        stack.push("..");
                    }
                }
                Some(_) => {
                    if stack.is_empty() && anchored {
                        absolute = true;
                    }
                }
                None => {
                    if !absolute {
                        stack.push("..");
                    }
                }
            }
            continue;
        }
        if index == 0 && matches!(part, "~" | "~root" | "$home" | "${home}") {
            anchored = true;
        }
        stack.push(part);
    }
    let mut normalized = String::new();
    if absolute {
        normalized.push('/');
    }
    normalized.push_str(&stack.join("/"));
    if normalized.is_empty() && absolute {
        normalized.push('/');
    }
    normalized
}

pub(crate) fn is_root_or_home_target(token: &str) -> bool {
    let normalized = normalize_target(token);
    matches!(
        normalized.as_str(),
        "/" | "/*"
            | "~"
            | "~/*"
            | "~root"
            | "~root/*"
            | "$home"
            | "$home/*"
            | "${home}"
            | "${home}/*"
    )
}

const SYSTEM_DIR_PREFIXES: [&str; 13] = [
    "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/dev", "/proc", "/sys", "/var",
    "/opt", "/root",
];

pub(crate) fn is_system_dir_target(token: &str) -> bool {
    let normalized = normalize_target(token);
    SYSTEM_DIR_PREFIXES.iter().any(|root| {
        normalized == *root
            || normalized
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn command_name<'a>(segment: &'a [&'a str]) -> Option<&'a str> {
    skip_command_prefix(segment)
        .first()
        .map(|token| basename(token))
}

/// Arguments after a shell's `-c` flag when the segment invokes a shell with
/// an inline command string (quotes are already stripped by the caller).
pub(crate) fn shell_c_payload<'a>(rest: &'a [&'a str]) -> Option<&'a [&'a str]> {
    const VALUE_OPTIONS: [&str; 6] = ["-o", "+o", "-O", "+O", "--rcfile", "--init-file"];
    let mut index = 0;
    while index < rest.len() {
        let token = rest[index];
        if token == "--" {
            return None;
        }
        if VALUE_OPTIONS.contains(&token) {
            index += 2;
            continue;
        }
        if token.starts_with("--") {
            index += 1;
            continue;
        }
        if token.starts_with('-') || token.starts_with('+') {
            if token.len() > 1 && token[1..].contains('c') {
                return Some(&rest[index + 1..]);
            }
            index += 1;
            continue;
        }
        return None;
    }
    None
}

pub(crate) fn rm_arguments<'a>(segment: &'a [&'a str], depth: usize) -> Option<&'a [&'a str]> {
    if depth == 0 {
        return None;
    }
    let resolved = skip_command_prefix(segment);
    let (first, rest) = resolved.split_first()?;
    let name = basename(first);
    if name == "rm" {
        return Some(rest);
    }
    if is_shell_name(name)
        && let Some(payload) = shell_c_payload(rest)
    {
        return rm_arguments(payload, depth - 1);
    }
    None
}

fn is_recursive_rm_matching(segments: &[Vec<&str>], target_matches: impl Fn(&str) -> bool) -> bool {
    segments.iter().any(|segment| {
        let Some(args) = rm_arguments(segment, 4) else {
            return false;
        };
        let has_recursive_flag = args.iter().any(|t| is_recursive_flag(t));
        let has_target = args
            .iter()
            .any(|t| !t.starts_with('-') && target_matches(t));
        has_recursive_flag && has_target
    })
}

/// Short-option clusters are recursive when any flag is `r`/`R`; long options
/// only count when they are exactly `--recursive`, so `--force` is not treated
/// as recursive.
pub(crate) fn is_recursive_flag(token: &str) -> bool {
    if token == "--recursive" {
        return true;
    }
    if token.starts_with("--") {
        return false;
    }
    token
        .strip_prefix('-')
        .is_some_and(|shorts| shorts.chars().any(|ch| ch.eq_ignore_ascii_case(&'r')))
}

fn is_mkfs_command(name: &str) -> bool {
    name == "mkfs" || name.starts_with("mkfs.")
}

fn is_sudo_command(segments: &[Vec<&str>]) -> bool {
    fn segment_uses_sudo(segment: &[&str], depth: usize) -> bool {
        if depth == 0 {
            return false;
        }
        let resolved = skip_prefix(segment, false);
        let Some((first, rest)) = resolved.split_first() else {
            return false;
        };
        let name = basename(first);
        if name == "sudo" {
            return true;
        }
        is_shell_name(name)
            && shell_c_payload(rest).is_some_and(|payload| segment_uses_sudo(payload, depth - 1))
    }
    segments.iter().any(|segment| segment_uses_sudo(segment, 4))
}

fn raw_device_name(token: &str) -> Option<&str> {
    let rest = token.strip_prefix("/dev/")?;
    let name = rest.trim_start_matches('/');
    const PREFIXES: [&str; 10] = [
        "sd", "hd", "vd", "xvd", "nvme", "disk", "rdisk", "mmcblk", "loop", "sr",
    ];
    PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        .then_some(name)
}

fn writes_raw_block_device(normalized: &str) -> bool {
    let mut redirect = false;
    for token in normalized.split_whitespace() {
        if let Some(target) = token.strip_prefix("of=")
            && raw_device_name(target).is_some()
        {
            return true;
        }
        if let Some(index) = token.find('>') {
            let after = &token[index + 1..];
            if let Some(slash) = after.find('/')
                && raw_device_name(&after[slash..]).is_some()
            {
                return true;
            }
            redirect = true;
            continue;
        }
        if redirect && raw_device_name(token).is_some() {
            return true;
        }
        redirect = false;
    }
    false
}

fn downloads_via_process_substitution(cleaned: &str, tokens: &[&str]) -> bool {
    let resolved = skip_command_prefix(tokens);
    let invokes_shell = resolved.first().is_some_and(|token| {
        let name = basename(token);
        is_shell_name(name) || name == "source" || name == "."
    });
    if !invokes_shell {
        return false;
    }
    let mut rest = cleaned;
    while let Some(start) = rest.find("<(") {
        let after = &rest[start + 2..];
        let inner = after.split(')').next().unwrap_or("");
        let inner_tokens: Vec<&str> = inner.split_whitespace().collect();
        if is_download_command(&inner_tokens) {
            return true;
        }
        rest = &after[inner.len()..];
    }
    false
}

const SHELL_NAMES: [&str; 7] = ["sh", "bash", "zsh", "dash", "ksh", "fish", "ash"];

fn pipes_download_into_shell(items: &[ShellItem]) -> bool {
    let mut chain: Vec<Vec<&str>> = vec![Vec::new()];
    for item in items {
        match item {
            ShellItem::Word(word) => {
                if let Some(command) = chain.last_mut() {
                    command.push(word.as_str());
                }
            }
            ShellItem::Pipe => {
                if !chain.last().is_some_and(Vec::is_empty) {
                    chain.push(Vec::new());
                }
            }
            ShellItem::Sep => {
                if chain_downloads_into_shell(&chain) {
                    return true;
                }
                chain.clear();
                chain.push(Vec::new());
            }
        }
    }
    chain_downloads_into_shell(&chain)
}

fn chain_downloads_into_shell(chain: &[Vec<&str>]) -> bool {
    let mut seen_download = false;
    for command in chain {
        if command.is_empty() {
            continue;
        }
        if seen_download && is_shell_invocation(command) {
            return true;
        }
        if is_download_command(command) {
            seen_download = true;
        }
        if let Some(payload) = nested_shell_payload(command)
            && pipes_download_into_shell(&shell_items(payload))
        {
            return true;
        }
    }
    false
}

fn nested_shell_payload<'a>(command: &'a [&'a str]) -> Option<&'a str> {
    let resolved = skip_command_prefix(command);
    let (first, rest) = resolved.split_first()?;
    if !is_shell_name(basename(first)) {
        return None;
    }
    shell_c_payload(rest)?.first().copied()
}

fn is_download_command(command: &[&str]) -> bool {
    let Some(first) = skip_command_prefix(command).first() else {
        return false;
    };
    matches!(basename(first), "curl" | "wget")
}

fn is_shell_invocation(command: &[&str]) -> bool {
    let resolved = skip_command_prefix(command);
    let Some((first, rest)) = resolved.split_first() else {
        return false;
    };
    let name = basename(first);
    if name == "busybox" {
        let index = skip_wrapper_options(rest, 0, &[]);
        return rest
            .get(index)
            .is_some_and(|token| is_shell_name(basename(token)));
    }
    is_shell_name(name)
}

pub(crate) fn is_shell_name(name: &str) -> bool {
    SHELL_NAMES.contains(&name)
}

fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        None => false,
    }
}

/// Skips wrappers (`env`, `sudo`, `nice`, `xargs`, `nohup`, `exec`, `setsid`,
/// `time`, `timeout`, `eval`) and their options so the real command name is
/// inspected for download and shell detection.
pub(crate) fn skip_command_prefix<'s, 'a>(command: &'s [&'a str]) -> &'s [&'a str] {
    skip_prefix(command, true)
}

fn skip_prefix<'s, 'a>(command: &'s [&'a str], skip_sudo: bool) -> &'s [&'a str] {
    let mut index = 0;
    while index < command.len() {
        let token = command[index];
        if is_env_assignment(token) {
            index += 1;
            continue;
        }
        let name = basename(token);
        match name {
            "env" => {
                index = skip_wrapper_options(
                    command,
                    index + 1,
                    &["-u", "-c", "-s", "--unset", "--chdir", "--split-string"],
                );
            }
            "command" => {
                index = skip_wrapper_options(command, index + 1, &[]);
            }
            "busybox" => {
                index += 1;
            }
            "sudo" if skip_sudo => {
                index = skip_wrapper_options(
                    command,
                    index + 1,
                    &[
                        "-u",
                        "-g",
                        "-c",
                        "-d",
                        "-h",
                        "-p",
                        "-r",
                        "-t",
                        "-U",
                        "-C",
                        "-D",
                        "-T",
                        "--user",
                        "--group",
                        "--close-from",
                        "--chdir",
                        "--host",
                        "--prompt",
                        "--role",
                        "--type",
                        "--other-user",
                    ],
                );
            }
            "sudo" => return &command[index..],
            "nice" => {
                index = skip_wrapper_options(command, index + 1, &["-n", "--adjustment"]);
            }
            "nohup" | "setsid" => {
                index = skip_wrapper_options(command, index + 1, &[]);
            }
            "exec" => {
                index = skip_wrapper_options(command, index + 1, &["-a"]);
            }
            "time" => {
                index =
                    skip_wrapper_options(command, index + 1, &["-o", "-f", "--output", "--format"]);
            }
            "timeout" => {
                let mut next = skip_wrapper_options(
                    command,
                    index + 1,
                    &["-s", "--signal", "-k", "--kill-after"],
                );
                // Skip the duration operand; the wrapped command follows it.
                if next < command.len() {
                    next += 1;
                }
                index = next;
            }
            "eval" => {
                index += 1;
            }
            "xargs" => {
                index = skip_wrapper_options(
                    command,
                    index + 1,
                    &[
                        "-i",
                        "-l",
                        "-p",
                        "-n",
                        "-d",
                        "-e",
                        "-s",
                        "-a",
                        "-I",
                        "-L",
                        "-P",
                        "-E",
                        "-o",
                        "--replace",
                        "--max-lines",
                        "--max-args",
                        "--max-procs",
                        "--delimiter",
                        "--eof",
                        "--max-chars",
                        "--arg-file",
                    ],
                );
            }
            _ => return &command[index..],
        }
    }
    &[]
}

fn skip_wrapper_options(command: &[&str], mut index: usize, with_value: &[&str]) -> usize {
    while index < command.len() && command[index].starts_with('-') {
        let option = command[index];
        index += 1;
        if option == "--" {
            break;
        }
        if with_value.contains(&option) && index < command.len() {
            index += 1;
        }
    }
    index
}

pub(crate) fn chmod_arguments<'a>(segment: &'a [&'a str], depth: usize) -> Option<&'a [&'a str]> {
    if depth == 0 {
        return None;
    }
    let resolved = skip_command_prefix(segment);
    let (first, rest) = resolved.split_first()?;
    let name = basename(first);
    if name == "chmod" {
        return Some(rest);
    }
    if is_shell_name(name)
        && let Some(payload) = shell_c_payload(rest)
    {
        return chmod_arguments(payload, depth - 1);
    }
    None
}

fn is_recursive_chmod_777_root(segments: &[Vec<&str>]) -> bool {
    segments.iter().any(|segment| {
        let Some(args) = chmod_arguments(segment, 4) else {
            return false;
        };
        let mut recursive = false;
        let mut has_777_mode = false;
        let mut has_root = false;
        for arg in args {
            if arg.starts_with('-') {
                if is_recursive_flag(arg) {
                    recursive = true;
                }
                continue;
            }
            if is_mode_777(arg) {
                has_777_mode = true;
            }
            if is_chmod_root_target(arg) {
                has_root = true;
            }
        }
        recursive && has_777_mode && has_root
    })
}

/// `env -S`/`--split-string` values carry a nested shell command as one
/// quoted word. Quotes must still be intact when extracting the payload, so
/// this runs on quote-aware items before quote stripping merges the tokens.
fn env_split_string_payloads(segment: &[&str]) -> Vec<String> {
    let mut payloads = Vec::new();
    let mut index = 0;
    while index < segment.len() && is_env_assignment(segment[index]) {
        index += 1;
    }
    let Some(token) = segment.get(index) else {
        return payloads;
    };
    if basename(token) != "env" {
        return payloads;
    }
    index += 1;
    while index < segment.len() && segment[index].starts_with('-') {
        let option = segment[index];
        index += 1;
        if option == "--" {
            break;
        }
        if let Some(payload) = option.strip_prefix("--split-string=") {
            payloads.push(payload.to_string());
        } else if option == "-s" || option == "--split-string" {
            if let Some(payload) = segment.get(index) {
                payloads.push((*payload).to_string());
                index += 1;
            }
        } else if matches!(option, "-u" | "-c" | "--unset" | "--chdir") {
            index += 1;
        }
    }
    payloads
}

fn is_mode_777(token: &str) -> bool {
    token.len() >= 3
        && token.bytes().all(|byte| (b'0'..=b'7').contains(&byte))
        && token.ends_with("777")
}

fn is_chmod_root_target(token: &str) -> bool {
    is_root_or_home_target(token) || is_system_dir_target(token)
}
