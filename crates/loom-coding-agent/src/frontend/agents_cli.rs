//! Non-interactive `loom agents` subcommand for inspecting, validating, and
//! toggling subagent definitions and overrides.

use std::path::{Path, PathBuf};

use loom_subagent::{
    DefinitionDiagnostic, DefinitionSource, DiagnosticSeverity, DiscoveryReport, LoadedDefinition,
    validate_definition_name,
};

use crate::config::{self, Config};
use crate::frontend::cli_args::{CONNECT_NEEDS_TUI, MULTIPLE_WORKSPACES_NEED_TUI};

#[derive(Debug)]
pub enum AgentsCliError {
    Usage(String),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentScope {
    User,
    Project,
}

pub fn usage() -> String {
    let mut text = String::new();
    text.push_str("loom agents — inspect and manage subagent definitions\n\n");
    text.push_str("USAGE:\n");
    text.push_str("    loom agents list [--workspace <dir>]\n");
    text.push_str("    loom agents show <name> [--workspace <dir>]\n");
    text.push_str("    loom agents validate [--workspace <dir>]\n");
    text.push_str("    loom agents enable <name> [--scope user|project] [--workspace <dir>]\n");
    text.push_str("    loom agents disable <name> [--scope user|project] [--workspace <dir>]\n");
    text.push_str("    loom agents -h | --help\n\n");
    text.push_str("OPTIONS:\n");
    text.push_str(
        "    --scope <user|project>   Target config scope for enable/disable (default: user)\n",
    );
    text.push_str(
        "    --workspace <dir>        Workspace root (defaults to the current directory)\n",
    );
    text.push_str("    -h, --help               Show this help\n");
    text
}

enum AgentsRequest {
    List,
    Show {
        name: String,
    },
    Validate,
    SetEnabled {
        name: String,
        enabled: bool,
        scope: AgentScope,
    },
}

struct Parsed {
    request: AgentsRequest,
    workspace: Option<PathBuf>,
}

fn parse_scope(value: &str) -> Result<AgentScope, AgentsCliError> {
    match value.trim() {
        "user" => Ok(AgentScope::User),
        "project" => Ok(AgentScope::Project),
        other => Err(AgentsCliError::Usage(format!(
            "invalid --scope `{other}`; expected `user` or `project`"
        ))),
    }
}

fn parse_agents_args(args: &[String]) -> Result<Option<Parsed>, AgentsCliError> {
    if args.is_empty() {
        return Err(AgentsCliError::Usage(
            "missing agents subcommand".to_string(),
        ));
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(None);
    }
    let command = args[0].as_str();
    if command.starts_with('-') {
        return Err(AgentsCliError::Usage(format!("unknown option `{command}`")));
    }
    if !matches!(command, "list" | "show" | "validate" | "enable" | "disable") {
        return Err(AgentsCliError::Usage(format!(
            "unknown agents subcommand `{command}`"
        )));
    }
    let mut scope: Option<AgentScope> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut workspace_seen = false;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--scope" => {
                if !matches!(command, "enable" | "disable") {
                    return Err(AgentsCliError::Usage(
                        "--scope is only valid with `enable` or `disable`".to_string(),
                    ));
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(AgentsCliError::Usage(
                        "--scope requires `user` or `project`".to_string(),
                    ));
                };
                scope = Some(parse_scope(value)?);
                index += 1;
            }
            other if other.starts_with("--scope=") => {
                if !matches!(command, "enable" | "disable") {
                    return Err(AgentsCliError::Usage(
                        "--scope is only valid with `enable` or `disable`".to_string(),
                    ));
                }
                scope = Some(parse_scope(&other["--scope=".len()..])?);
            }
            "--workspace" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(AgentsCliError::Usage(
                        "--workspace requires a directory".to_string(),
                    ));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(AgentsCliError::Usage(
                        "--workspace requires a directory".to_string(),
                    ));
                }
                if workspace_seen {
                    return Err(AgentsCliError::Usage(
                        MULTIPLE_WORKSPACES_NEED_TUI.to_string(),
                    ));
                }
                workspace_seen = true;
                workspace = Some(PathBuf::from(value));
                index += 1;
            }
            other if other.starts_with("--workspace=") => {
                let value = &other["--workspace=".len()..];
                if value.trim().is_empty() {
                    return Err(AgentsCliError::Usage(
                        "--workspace requires a directory".to_string(),
                    ));
                }
                if workspace_seen {
                    return Err(AgentsCliError::Usage(
                        MULTIPLE_WORKSPACES_NEED_TUI.to_string(),
                    ));
                }
                workspace_seen = true;
                workspace = Some(PathBuf::from(value));
            }
            "--connect" => {
                return Err(AgentsCliError::Usage(CONNECT_NEEDS_TUI.to_string()));
            }
            other if other.starts_with("--connect=") => {
                return Err(AgentsCliError::Usage(CONNECT_NEEDS_TUI.to_string()));
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(AgentsCliError::Usage(format!("unknown option `{other}`")));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }

    let request = match command {
        "list" => {
            if !positional.is_empty() {
                return Err(AgentsCliError::Usage(
                    "`agents list` takes no arguments".to_string(),
                ));
            }
            AgentsRequest::List
        }
        "validate" => {
            if !positional.is_empty() {
                return Err(AgentsCliError::Usage(
                    "`agents validate` takes no arguments".to_string(),
                ));
            }
            AgentsRequest::Validate
        }
        "show" => {
            if positional.len() != 1 {
                return Err(AgentsCliError::Usage(
                    "`agents show` requires one agent name".to_string(),
                ));
            }
            AgentsRequest::Show {
                name: positional[0].clone(),
            }
        }
        "enable" | "disable" => {
            if positional.len() != 1 {
                return Err(AgentsCliError::Usage(format!(
                    "`agents {command}` requires one agent name"
                )));
            }
            AgentsRequest::SetEnabled {
                name: positional[0].clone(),
                enabled: command == "enable",
                scope: scope.unwrap_or(AgentScope::User),
            }
        }
        _ => unreachable!("subcommand checked above"),
    };
    Ok(Some(Parsed { request, workspace }))
}

fn format_source(source: &DefinitionSource) -> String {
    match source {
        DefinitionSource::BuiltIn => "built-in".to_string(),
        DefinitionSource::Plugin { package_id } => format!("plugin:{package_id}"),
        DefinitionSource::Global => "global".to_string(),
        DefinitionSource::Workspace => "workspace".to_string(),
        DefinitionSource::PersonalCustomization => "personal".to_string(),
        DefinitionSource::SessionTemporary => "session-temporary".to_string(),
    }
}

fn format_roles(loaded: &LoadedDefinition) -> String {
    match (loaded.definition.main_agent, loaded.definition.subagent) {
        (true, true) => "main+subagent".to_string(),
        (true, false) => "main".to_string(),
        (false, true) => "subagent".to_string(),
        (false, false) => "none".to_string(),
    }
}

fn format_severity(severity: &DiagnosticSeverity) -> &'static str {
    match severity {
        DiagnosticSeverity::Info => "info",
        DiagnosticSeverity::Error => "error",
        DiagnosticSeverity::Warning => "warning",
        DiagnosticSeverity::Ignored => "ignored",
    }
}

fn format_diagnostic(diag: &DefinitionDiagnostic) -> String {
    let mut parts = vec![format!("[{}]", format_severity(&diag.severity))];
    if let Some(name) = &diag.definition {
        parts.push(name.clone());
    }
    if let Some(field) = &diag.field {
        parts.push(format!("field={field}"));
    }
    if let Some(path) = &diag.path {
        parts.push(format!("({})", path.display()));
    }
    parts.push(diag.message.clone());
    parts.join(" ")
}

fn format_list(report: &DiscoveryReport) -> String {
    let mut out = String::new();
    if report.entries.is_empty() {
        out.push_str("no subagent definitions discovered\n");
    } else {
        for loaded in &report.entries {
            let status = if loaded.disabled_by_user {
                "disabled(user)"
            } else if loaded.definition.enabled {
                "enabled"
            } else {
                "disabled"
            };
            let overrides = if loaded.overridden_fields.is_empty() {
                "-".to_string()
            } else {
                loaded.overridden_fields.join(",")
            };
            out.push_str(&format!(
                "{:<20} source={:<12} status={:<14} role={:<13} tokens={} overrides={}\n",
                loaded.definition.name,
                format_source(&loaded.source),
                status,
                format_roles(loaded),
                loaded.token_estimate,
                overrides,
            ));
        }
    }
    if !report.shadowed.is_empty() {
        out.push_str("\nshadowed:\n");
        for item in &report.shadowed {
            out.push_str(&format!(
                "  {} ({} shadowed by {})\n",
                item.name,
                format_source(&item.shadowed_source),
                format_source(&item.winner_source),
            ));
        }
    }
    if !report.diagnostics.is_empty() {
        out.push_str("\ndiagnostics:\n");
        for diag in &report.diagnostics {
            out.push_str(&format!("  {}\n", format_diagnostic(diag)));
        }
    }
    out.trim_end().to_string()
}

fn format_show(report: &DiscoveryReport, name: &str) -> Result<String, AgentsCliError> {
    let Some(loaded) = report.registry.get_loaded(name) else {
        return Err(AgentsCliError::Failed(format!(
            "unknown subagent definition `{name}`"
        )));
    };
    let def = &loaded.definition;
    let mut out = String::new();
    out.push_str(&format!("name: {}\n", def.name));
    out.push_str(&format!("source: {}\n", format_source(&loaded.source)));
    out.push_str(&format!(
        "enabled: {}{}\n",
        def.enabled,
        if loaded.disabled_by_user {
            " (disabled by user)"
        } else {
            ""
        }
    ));
    out.push_str(&format!("role: {}\n", format_roles(loaded)));
    if let Some(path) = &loaded.origin_path {
        out.push_str(&format!("origin: {}\n", path.display()));
    }
    if !def.description.is_empty() {
        out.push_str(&format!("description: {}\n", def.description));
    }
    out.push_str(&format!("tokens: {}\n", loaded.token_estimate));
    if let Some(model) = &def.model {
        out.push_str(&format!("model: {model}\n"));
    }
    if let Some(level) = &def.thought_level {
        out.push_str(&format!("thought_level: {level}\n"));
    }
    if let Some(tools) = &def.tools {
        out.push_str(&format!("tools: {}\n", tools.join(", ")));
    }
    if !def.disallowed_tools.is_empty() {
        out.push_str(&format!(
            "disallowed_tools: {}\n",
            def.disallowed_tools.join(", ")
        ));
    }
    if def.read_only {
        out.push_str("read_only: true\n");
    }
    if let Some(mode) = &def.permission_mode {
        out.push_str(&format!("permission_mode: {mode}\n"));
    }
    if let Some(max_turns) = def.max_turns {
        out.push_str(&format!("max_turns: {max_turns}\n"));
    }
    if let Some(timeout_ms) = def.timeout_ms {
        out.push_str(&format!("timeout_ms: {timeout_ms}\n"));
    }
    if let Some(background) = def.background {
        out.push_str(&format!("background: {background}\n"));
    }
    if let Some(inject) = def.inject_context_files {
        out.push_str(&format!("inject_context_files: {inject}\n"));
    }
    if def.exclude_default_components {
        out.push_str("exclude_default_components: true\n");
    }
    if !def.mcp_servers.is_empty() {
        let keys: Vec<&str> = def.mcp_servers.keys().map(String::as_str).collect();
        out.push_str(&format!("mcp_servers: {}\n", keys.join(", ")));
    }
    if !def.dependencies.is_empty() {
        out.push_str("dependencies:\n");
        if !def.dependencies.skills.is_empty() {
            out.push_str(&format!(
                "  skills: {}\n",
                def.dependencies.skills.join(", ")
            ));
        }
        if !def.dependencies.plugins.is_empty() {
            out.push_str(&format!(
                "  plugins: {}\n",
                def.dependencies.plugins.join(", ")
            ));
        }
        if !def.dependencies.rules.is_empty() {
            out.push_str(&format!("  rules: {}\n", def.dependencies.rules.join(", ")));
        }
        if !def.dependencies.agents.is_empty() {
            out.push_str(&format!(
                "  agents: {}\n",
                def.dependencies.agents.join(", ")
            ));
        }
        if !def.dependencies.hooks.is_empty() {
            out.push_str(&format!("  hooks: {}\n", def.dependencies.hooks.join(", ")));
        }
    }
    if !loaded.resolved_rules.is_empty() {
        out.push_str("resolved_rules:\n");
        for rule in &loaded.resolved_rules {
            out.push_str(&format!("  {}\n", rule.path.display()));
        }
    }
    if !loaded.overridden_fields.is_empty() {
        out.push_str(&format!(
            "overrides: {}\n",
            loaded.overridden_fields.join(", ")
        ));
    }
    if let Some(prompt) = &def.prompt {
        out.push_str(&format!("\nprompt:\n{prompt}\n"));
    }
    let relevant_diags: Vec<&DefinitionDiagnostic> = report
        .diagnostics
        .iter()
        .filter(|diag| diag.definition.as_deref() == Some(name))
        .collect();
    if !relevant_diags.is_empty() {
        out.push_str("\ndiagnostics:\n");
        for diag in relevant_diags {
            out.push_str(&format!("  {}\n", format_diagnostic(diag)));
        }
    }
    Ok(out.trim_end().to_string())
}

fn update_enabled_in_toml_file(
    path: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), AgentsCliError> {
    let mut doc: toml::Table = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|err| {
            AgentsCliError::Failed(format!("failed to read `{}`: {err}", path.display()))
        })?;
        toml::from_str(&text).map_err(|err| {
            AgentsCliError::Failed(format!("failed to parse `{}`: {err}", path.display()))
        })?
    } else {
        toml::Table::new()
    };
    let subagents_entry = doc
        .entry("subagents".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let subagents_table = subagents_entry.as_table_mut().ok_or_else(|| {
        AgentsCliError::Failed(format!(
            "`[subagents]` in `{}` must be a table",
            path.display()
        ))
    })?;
    let agent_entry = subagents_table
        .entry(name.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let agent_table = agent_entry.as_table_mut().ok_or_else(|| {
        AgentsCliError::Failed(format!(
            "`[subagents.{name}]` in `{}` must be a table",
            path.display()
        ))
    })?;
    agent_table.insert("enabled".to_string(), toml::Value::Boolean(enabled));
    let serialized = toml::to_string_pretty(&doc).map_err(|err| {
        AgentsCliError::Failed(format!("failed to serialize `{}`: {err}", path.display()))
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            AgentsCliError::Failed(format!(
                "failed to create directory `{}`: {err}",
                parent.display()
            ))
        })?;
    }
    std::fs::write(path, serialized).map_err(|err| {
        AgentsCliError::Failed(format!("failed to write `{}`: {err}", path.display()))
    })?;
    Ok(())
}

fn discover_for_cli(
    workspace: &Path,
    config_dir: &Path,
    config: &Config,
) -> Result<DiscoveryReport, AgentsCliError> {
    let catalog = config::build_catalog(config);
    let parent_provider = config.provider.as_deref().unwrap_or("openai");
    config::discover_coding_subagents(
        workspace,
        Some(config_dir),
        config,
        &catalog,
        parent_provider,
        &[],
    )
    .map_err(|err| AgentsCliError::Failed(err.to_string()))
}

fn execute_with_paths(
    workspace: &Path,
    config_dir: &Path,
    request: AgentsRequest,
) -> Result<String, AgentsCliError> {
    let config = Config::load_with_config_dir(workspace, config_dir)
        .map_err(|err| AgentsCliError::Failed(err.to_string()))?;
    match request {
        AgentsRequest::List => {
            let report = discover_for_cli(workspace, config_dir, &config)?;
            Ok(format_list(&report))
        }
        AgentsRequest::Show { name } => {
            let report = discover_for_cli(workspace, config_dir, &config)?;
            format_show(&report, &name)
        }
        AgentsRequest::Validate => {
            let report = discover_for_cli(workspace, config_dir, &config)?;
            let has_error = report
                .diagnostics
                .iter()
                .any(|diag| diag.severity == DiagnosticSeverity::Error);
            let mut out = String::new();
            for diag in &report.diagnostics {
                out.push_str(&format!("{}\n", format_diagnostic(diag)));
            }
            if has_error {
                let message = out.trim_end().to_string();
                return Err(AgentsCliError::Failed(message));
            }
            if out.is_empty() {
                Ok("ok: no diagnostics".to_string())
            } else {
                Ok(out.trim_end().to_string())
            }
        }
        AgentsRequest::SetEnabled {
            name,
            enabled,
            scope,
        } => {
            validate_definition_name(&name).map_err(|err| AgentsCliError::Failed(err.message))?;
            let target_path = match scope {
                AgentScope::User => config_dir.join("config.toml"),
                AgentScope::Project => {
                    if !config.trust_project {
                        return Err(AgentsCliError::Failed(
                            "cannot update project subagent override because trust_project is false"
                                .to_string(),
                        ));
                    }
                    if enabled {
                        let user_disabled = if config.subagent_layers_tracked {
                            config.user_subagents.get(&name).and_then(|cfg| cfg.enabled)
                                == Some(false)
                        } else {
                            config.subagents.get(&name).and_then(|cfg| cfg.enabled) == Some(false)
                        };
                        if user_disabled {
                            return Err(AgentsCliError::Failed(format!(
                                "cannot enable subagent `{name}` in project scope because it is disabled at the user layer"
                            )));
                        }
                    }
                    Config::project_config_path(workspace)
                }
            };
            update_enabled_in_toml_file(&target_path, &name, enabled)?;
            let action = if enabled { "enabled" } else { "disabled" };
            let scope_label = match scope {
                AgentScope::User => "user",
                AgentScope::Project => "project",
            };
            Ok(format!(
                "{action} subagent `{name}` in {scope_label} scope ({})",
                target_path.display()
            ))
        }
    }
}

/// Run `loom agents ...` with explicit workspace and user config directories.
pub fn run_agents_with_paths(
    args: &[String],
    workspace: &Path,
    config_dir: &Path,
) -> Result<String, AgentsCliError> {
    let parsed = parse_agents_args(args)?;
    let Some(parsed) = parsed else {
        return Ok(usage());
    };
    let effective_workspace = parsed.workspace.as_deref().unwrap_or(workspace);
    execute_with_paths(effective_workspace, config_dir, parsed.request)
}

pub async fn run_agents(args: &[String]) -> Result<(), AgentsCliError> {
    let parsed = parse_agents_args(args)?;
    let Some(parsed) = parsed else {
        println!("{}", usage());
        return Ok(());
    };
    let workspace = match parsed.workspace {
        Some(workspace) => workspace,
        None => std::env::current_dir().map_err(|error| {
            AgentsCliError::Failed(format!("failed to determine current directory: {error}"))
        })?,
    };
    let config_dir = config::config_dir(&workspace);
    let output = execute_with_paths(&workspace, &config_dir, parsed.request)?;
    if !output.is_empty() {
        println!("{output}");
    }
    Ok(())
}
