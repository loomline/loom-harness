//! Command-line argument parsing and help text for the `loom` binary.

use std::path::PathBuf;

use loom_core::PermissionMode;

use crate::frontend::headless::OutputFormat;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub resume: Option<String>,
    pub app_server: bool,
    pub repl: bool,
    pub workspaces: Vec<PathBuf>,
    pub connects: Vec<String>,
    pub help: bool,
    pub version: bool,
    pub print: Option<String>,
    pub output_format: OutputFormat,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub ui_mode: Option<String>,
    pub session: Option<String>,
}

const USAGE_LINE: &str = "usage: loom [--resume <id>] [--repl] [--workspace <dir>]... [--connect <command>]... [--model <id>] [--permission-mode <mode>] [--ui-mode <fullscreen|inline|auto>]\n       loom --print <prompt> [--output-format text|json] [--session <id>] [--workspace <dir>] [--model <id>] [--permission-mode <mode>]\n       loom --app-server [--workspace <dir>]";
const MISSING_RESUME_VALUE: &str = "--resume requires a session id";
const MISSING_WORKSPACE_VALUE: &str = "--workspace requires a directory";
const MISSING_CONNECT_VALUE: &str = "--connect requires a shell command";
const MISSING_PRINT_VALUE: &str = "-p/--print requires a prompt";
const MISSING_OUTPUT_FORMAT_VALUE: &str = "--output-format requires a value (text or json)";
const MISSING_MODEL_VALUE: &str = "--model requires a model id";
const MISSING_PERMISSION_MODE_VALUE: &str = "--permission-mode requires a mode";
const MISSING_UI_MODE_VALUE: &str = "--ui-mode requires a mode (fullscreen, inline, or auto)";
const MISSING_SESSION_VALUE: &str = "--session requires a session id";
const RESUME_WITH_APP_SERVER: &str = "--resume cannot be combined with --app-server";
const PRINT_WITH_APP_SERVER: &str = "--print cannot be combined with --app-server";
const PRINT_WITH_RESUME: &str = "--print cannot be combined with --resume";
const REPL_WITH_APP_SERVER: &str = "--repl cannot be combined with --app-server";
const REPL_WITH_PRINT: &str = "--repl cannot be combined with --print";
const OUTPUT_FORMAT_NEEDS_PRINT: &str = "--output-format requires --print";
const SESSION_NEEDS_PRINT: &str = "--session requires --print";
const MODEL_WITH_APP_SERVER: &str = "--model cannot be combined with --app-server";
const PERMISSION_MODE_WITH_APP_SERVER: &str =
    "--permission-mode cannot be combined with --app-server";
pub const CONNECT_NEEDS_TUI: &str = "--connect requires the terminal UI";
pub const MULTIPLE_WORKSPACES_NEED_TUI: &str =
    "multiple --workspace options require the terminal UI";

fn usage_error(message: &str) -> String {
    format!("{message}\n{USAGE_LINE}")
}

fn option_value(value: &str, missing: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.starts_with('-') {
        return Err(usage_error(missing));
    }
    Ok(value.to_string())
}

fn parse_output_format(value: &str) -> Result<OutputFormat, String> {
    OutputFormat::parse(value).map_err(|message| usage_error(&message))
}

fn parse_ui_mode(value: &str) -> Result<String, String> {
    let trimmed = value.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "fullscreen" | "inline" | "auto" => Ok(trimmed),
        _ => Err(usage_error(&format!(
            "unknown ui mode `{trimmed}`; expected one of: fullscreen, inline, auto"
        ))),
    }
}

fn parse_permission_mode(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if PermissionMode::BUILTIN_MODES.contains(&trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(usage_error(&format!(
            "unknown permission mode `{trimmed}`; expected one of: {}",
            PermissionMode::BUILTIN_MODES.join(", ")
        )))
    }
}

/// Parse CLI args (without argv[0]): supports `--resume <id>`, `--resume=<id>`,
/// `--app-server`, `--repl`, repeatable `--workspace <dir>` / `--workspace=<dir>`,
/// repeatable `--connect <command>` / `--connect=<command>`, `-h`/`--help`,
/// `-V`/`--version`, `-p`/`--print <prompt>`, `--print=<prompt>`,
/// `--output-format <text|json>`, `--output-format=<format>`, `--model <id>`,
/// `--model=<id>`, `--permission-mode <mode>`, `--permission-mode=<mode>`,
/// `--ui-mode <mode>`, `--ui-mode=<mode>`, `--session <id>`, and
/// `--session=<id>`. Repeated workspaces and connects are preserved in order.
pub fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    let mut parsed = CliArgs {
        resume: None,
        app_server: false,
        repl: false,
        workspaces: Vec::new(),
        connects: Vec::new(),
        help: false,
        version: false,
        print: None,
        output_format: OutputFormat::Text,
        model: None,
        permission_mode: None,
        ui_mode: None,
        session: None,
    };
    let mut output_format_set = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => parsed.help = true,
            "-V" | "--version" => parsed.version = true,
            "--resume" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("{MISSING_RESUME_VALUE}\n{USAGE_LINE}"));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(format!("{MISSING_RESUME_VALUE}\n{USAGE_LINE}"));
                }
                parsed.resume = Some(value.clone());
                index += 1;
            }
            other if other.starts_with("--resume=") => {
                let value = &other["--resume=".len()..];
                if value.is_empty() {
                    return Err(format!("{MISSING_RESUME_VALUE}\n{USAGE_LINE}"));
                }
                parsed.resume = Some(value.to_string());
            }
            "-p" | "--print" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_PRINT_VALUE));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PRINT_VALUE));
                }
                parsed.print = Some(value.clone());
                index += 1;
            }
            other if other.starts_with("--print=") => {
                let value = &other["--print=".len()..];
                if value.is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PRINT_VALUE));
                }
                parsed.print = Some(value.to_string());
            }
            "--output-format" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_OUTPUT_FORMAT_VALUE));
                };
                let value = option_value(value, MISSING_OUTPUT_FORMAT_VALUE)?;
                parsed.output_format = parse_output_format(&value)?;
                output_format_set = true;
                index += 1;
            }
            other if other.starts_with("--output-format=") => {
                let value = &other["--output-format=".len()..];
                let value = option_value(value, MISSING_OUTPUT_FORMAT_VALUE)?;
                parsed.output_format = parse_output_format(&value)?;
                output_format_set = true;
            }
            "--model" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_MODEL_VALUE));
                };
                parsed.model = Some(option_value(value, MISSING_MODEL_VALUE)?);
                index += 1;
            }
            other if other.starts_with("--model=") => {
                let value = &other["--model=".len()..];
                parsed.model = Some(option_value(value, MISSING_MODEL_VALUE)?);
            }
            "--permission-mode" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_PERMISSION_MODE_VALUE));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PERMISSION_MODE_VALUE));
                }
                parsed.permission_mode = Some(parse_permission_mode(value)?);
                index += 1;
            }
            other if other.starts_with("--permission-mode=") => {
                let value = &other["--permission-mode=".len()..];
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_PERMISSION_MODE_VALUE));
                }
                parsed.permission_mode = Some(parse_permission_mode(value)?);
            }
            "--ui-mode" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_UI_MODE_VALUE));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_UI_MODE_VALUE));
                }
                parsed.ui_mode = Some(parse_ui_mode(value)?);
                index += 1;
            }
            other if other.starts_with("--ui-mode=") => {
                let value = &other["--ui-mode=".len()..];
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(usage_error(MISSING_UI_MODE_VALUE));
                }
                parsed.ui_mode = Some(parse_ui_mode(value)?);
            }
            "--session" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_SESSION_VALUE));
                };
                parsed.session = Some(option_value(value, MISSING_SESSION_VALUE)?);
                index += 1;
            }
            other if other.starts_with("--session=") => {
                let value = &other["--session=".len()..];
                parsed.session = Some(option_value(value, MISSING_SESSION_VALUE)?);
            }
            "--app-server" => parsed.app_server = true,
            "--repl" => parsed.repl = true,
            "--workspace" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("{MISSING_WORKSPACE_VALUE}\n{USAGE_LINE}"));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(format!("{MISSING_WORKSPACE_VALUE}\n{USAGE_LINE}"));
                }
                parsed.workspaces.push(PathBuf::from(value));
                index += 1;
            }
            other if other.starts_with("--workspace=") => {
                let value = &other["--workspace=".len()..];
                if value.is_empty() {
                    return Err(format!("{MISSING_WORKSPACE_VALUE}\n{USAGE_LINE}"));
                }
                parsed.workspaces.push(PathBuf::from(value));
            }
            "--connect" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(usage_error(MISSING_CONNECT_VALUE));
                };
                parsed
                    .connects
                    .push(option_value(value, MISSING_CONNECT_VALUE)?);
                index += 1;
            }
            other if other.starts_with("--connect=") => {
                let value = &other["--connect=".len()..];
                parsed
                    .connects
                    .push(option_value(value, MISSING_CONNECT_VALUE)?);
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option `{other}`\n{USAGE_LINE}"));
            }
            other => {
                return Err(format!("unexpected argument `{other}`\n{USAGE_LINE}"));
            }
        }
        index += 1;
    }
    if parsed.print.is_some() && parsed.app_server {
        return Err(usage_error(PRINT_WITH_APP_SERVER));
    }
    if parsed.print.is_some() && parsed.resume.is_some() {
        return Err(usage_error(PRINT_WITH_RESUME));
    }
    if parsed.repl && parsed.app_server {
        return Err(usage_error(REPL_WITH_APP_SERVER));
    }
    if parsed.repl && parsed.print.is_some() {
        return Err(usage_error(REPL_WITH_PRINT));
    }
    if output_format_set && parsed.print.is_none() {
        return Err(usage_error(OUTPUT_FORMAT_NEEDS_PRINT));
    }
    if parsed.session.is_some() && parsed.print.is_none() {
        return Err(usage_error(SESSION_NEEDS_PRINT));
    }
    if parsed.resume.is_some() && parsed.app_server {
        return Err(format!("{RESUME_WITH_APP_SERVER}\n{USAGE_LINE}"));
    }
    if parsed.app_server && parsed.model.is_some() {
        return Err(usage_error(MODEL_WITH_APP_SERVER));
    }
    if parsed.app_server && parsed.permission_mode.is_some() {
        return Err(usage_error(PERMISSION_MODE_WITH_APP_SERVER));
    }
    let non_tui = parsed.print.is_some() || parsed.app_server || parsed.repl;
    if non_tui && !parsed.connects.is_empty() {
        return Err(usage_error(CONNECT_NEEDS_TUI));
    }
    if non_tui && parsed.workspaces.len() > 1 {
        return Err(usage_error(MULTIPLE_WORKSPACES_NEED_TUI));
    }
    Ok(parsed)
}

/// Slash commands shown in usage text and the unknown-command hint, in
/// display order. Deriving both from one table keeps help in sync with the
/// command dispatcher.
const SLASH_COMMAND_HELP: &[(&str, &str)] = &[
    ("/model [id]", "Show or switch the model"),
    ("/new", "Start a new session"),
    ("/sessions", "List sessions"),
    ("/rename <name>", "Rename the current session"),
    ("/fork [entry-id]", "Fork the session at an entry"),
    ("/tree", "Browse session tree and switch branches"),
    ("/compact", "Compact the session history"),
    (
        "/continue [note]",
        "Continue a paused or interrupted session",
    ),
    (
        "/mode [default|auto|turbo|request-review|dont-ask]",
        "Show or set the permission mode",
    ),
    ("/thinking [level]", "Show or set the thinking level"),
    (
        "/attach <path>",
        "Attach a file or image to the next prompt",
    ),
    ("/cost", "Show token usage and estimated cost"),
    ("/plan", "Show the current plan"),
    (
        "/tasks [list|stop <id>]",
        "List or stop background bash tasks",
    ),
    ("/agents [list]", "Inspect or manage subsessions"),
    (
        "/board [board-id]",
        "Inspect or post to collaboration boards",
    ),
    ("/artifacts [scope-id]", "Inspect named milestone artifacts"),
    ("/mcp [list]", "Show MCP server status"),
    (
        "/mcp add|remove|enable|disable|reload ...",
        "Manage MCP servers",
    ),
    ("/init", "Ask the model to create or update AGENTS.md"),
    (
        "/ext list|search|install|remove|update ...",
        "Manage extension packages",
    ),
    ("/extensions", "List loaded extensions"),
    ("/reload-extensions", "Reload extensions"),
    ("/reload-resources", "Reload skills, prompts, and themes"),
    (
        "/skills list | show <name> | reload",
        "List, inspect, or reload skills",
    ),
    (
        "/setup [status]",
        "Configure provider credentials or inspect setup status",
    ),
    (
        "/trust [status|prompt|enable|disable]",
        "Inspect or change project trust",
    ),
    ("/quit", "Exit the REPL"),
];

pub(crate) fn command_names() -> String {
    let mut names: Vec<&str> = Vec::new();
    for (usage, _) in SLASH_COMMAND_HELP {
        let name = usage.split_whitespace().next().unwrap_or(usage);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(" ")
}

pub fn usage() -> String {
    let mut text = String::new();
    text.push_str("loom — coding agent (terminal UI, or line REPL)\n\n");
    text.push_str("USAGE:\n");
    text.push_str(
        "    loom [--resume <id>] [--repl] [--workspace <dir>]... [--connect <command>]... [--model <id>] [--permission-mode <mode>] [--ui-mode <fullscreen|inline|auto>]\n",
    );
    text.push_str(
        "    loom -p|--print <prompt> [--output-format text|json] [--session <id>] [--workspace <dir>] [--model <id>] [--permission-mode <mode>]\n",
    );
    text.push_str("    loom --app-server [--workspace <dir>]\n");
    text.push_str("    loom ext <list|search|install|remove|update> ... [--workspace <dir>]\n");
    text.push_str("    loom agents <list|show|validate|enable|disable> ... [--workspace <dir>]\n");
    text.push_str("    loom setup [--status]\n");
    text.push_str("    loom trust [status|add|revoke|list] [path]\n");
    text.push_str("    loom -h | --help\n");
    text.push_str("    loom -V | --version\n\n");
    text.push_str("OPTIONS:\n");
    text.push_str("    -p, --print <prompt>      Run one headless turn with the prompt and exit\n");
    text.push_str(
        "    --output-format <fmt>     Headless output: text (default) or json (with --print)\n",
    );
    text.push_str("    --session <id>            Resume an existing session id (with --print)\n");
    text.push_str("    --model <id>              Override the configured model for this process\n");
    text.push_str("    --permission-mode <mode>  Override the configured permission mode\n");
    text.push_str(
        "    --ui-mode <mode>          Terminal UI display: fullscreen, inline, or auto\n",
    );
    text.push_str("    --resume <id>             Resume an existing session by id\n");
    text.push_str(
        "    --repl                    Force the line-based REPL instead of the terminal UI\n",
    );
    text.push_str(
        "    --app-server              Serve the JSON-RPC app-server protocol over stdio\n",
    );
    text.push_str(
        "    --workspace <dir>         Workspace root; repeatable in the terminal UI (defaults to the current directory)\n",
    );
    text.push_str(
        "    --connect <command>       Run a remote app-server over stdio via the shell; repeatable in the terminal UI\n",
    );
    text.push_str("    -h, --help                Show this help\n");
    text.push_str("    -V, --version             Show version\n\n");
    text.push_str("INTERACTIVE:\n");
    text.push_str("    Without --print, --app-server, or `ext`, loom opens the terminal UI when\n");
    text.push_str("    stdin and stdout are terminals. --repl or redirected streams use the\n");
    text.push_str("    line-based REPL. In the terminal UI each --workspace opens an in-process\n");
    text.push_str(
        "    connection and each --connect opens a remote connection tab; with neither,\n",
    );
    text.push_str(
        "    one connection serves the current directory. --resume applies to the first\n",
    );
    text.push_str("    connection; --model and --permission-mode override configured values for\n");
    text.push_str(
        "    every connection; --ui-mode overrides the [ui] mode used by the terminal UI.\n\n",
    );
    text.push_str("HEADLESS:\n");
    text.push_str(
        "    --print runs one turn without interactive prompts. Approvals fail closed:\n",
    );
    text.push_str(
        "    without an interactive broker, tool calls that require approval (Ask) are\n",
    );
    text.push_str("    denied and returned as tool errors. Use --permission-mode bypass or\n");
    text.push_str("    --permission-mode accept-edits to run unattended. In json mode stdout\n");
    text.push_str("    emits one session event JSON object per line; diagnostics go to stderr.\n");
    text.push_str("    A prompt starting with `/` runs a session command (extension command,\n");
    text.push_str("    skill, or prompt template) without a model request; json mode emits\n");
    text.push_str("    one command_result line.\n\n");
    text.push_str("SLASH COMMANDS:\n");
    for (usage, description) in SLASH_COMMAND_HELP {
        text.push_str(&format!("    {usage:<44}{description}\n"));
    }
    text.push_str(
        "    /<name> [args]   Run a prompt template from prompts/ with positional args\n\n",
    );
    text.push_str("CONFIG:\n");
    text.push_str("    .loom/config.toml\n");
    text.push_str("    ~/.loom/config.toml\n");
    text
}
