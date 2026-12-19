//! Non-interactive `loom ext` subcommand for managing extension packages.

use std::collections::BTreeSet;
use std::path::PathBuf;

use loom_packages::{Consent, PackageManager};

use crate::config::Config;
use crate::frontend::cli_args::{CONNECT_NEEDS_TUI, MULTIPLE_WORKSPACES_NEED_TUI};
use crate::frontend::ext_commands::{self, ExtRequest, OpOutcome};
use crate::packages;

pub enum ExtCliError {
    Usage(String),
    Failed(String),
}

pub fn usage() -> String {
    let mut text = String::new();
    text.push_str("loom ext — manage extension packages\n\n");
    text.push_str("USAGE:\n");
    text.push_str("    loom ext list [--project] [--workspace <dir>]\n");
    text.push_str("    loom ext search <query> [--project] [--workspace <dir>]\n");
    text.push_str("    loom ext install <source|name[@version]> [--project] [--approve-added-capabilities <tok,tok,...>] [--workspace <dir>]\n");
    text.push_str("    loom ext remove <name> [--project] [--workspace <dir>]\n");
    text.push_str("    loom ext update [name] [--project] [--approve-added-capabilities <tok,tok,...>] [--workspace <dir>]\n");
    text.push_str("    loom ext create <name> [--dir <dir>]\n");
    text.push_str("    loom ext test <path>\n");
    text.push_str("    loom ext inspect <path|name> [--project]\n");
    text.push_str("    loom ext link <path> --developer-mode [--project|--user]\n");
    text.push_str("    loom ext unlink <name> [--project|--user]\n");
    text.push_str("    loom ext rollback <name> [--project|--user]\n");
    text.push_str("    loom ext -h | --help\n\n");
    text.push_str("OPTIONS:\n");
    text.push_str("    --project                     Use the project package scope (<workspace>/.loom/packages); requires trust_project\n");
    text.push_str("    --user                        Use the user package scope (default)\n");
    text.push_str("    --developer-mode              Required explicit trust opt-in for `ext link` local packages\n");
    text.push_str("    --dir <dir>                   Destination directory for `ext create`\n");
    text.push_str("    --approve-added-capabilities  Comma-separated capability tokens approved for an install/update/link that adds capabilities\n");
    text.push_str(
        "    --workspace <dir>             Workspace root (defaults to the current directory)\n",
    );
    text.push_str("    -h, --help                    Show this help\n");
    text
}

struct Parsed {
    request: ExtRequest,
    approvals: Option<Vec<String>>,
    workspace: Option<PathBuf>,
}

fn parse_approvals(value: &str) -> Result<Vec<String>, ExtCliError> {
    let tokens: Vec<String> = value
        .split(',')
        .map(str::trim)
        .map(str::to_string)
        .collect();
    if tokens.is_empty() || tokens.iter().any(String::is_empty) {
        return Err(ExtCliError::Usage(
            "--approve-added-capabilities requires comma-separated non-empty tokens".to_string(),
        ));
    }
    Ok(tokens)
}

fn parse_ext_args(args: &[String]) -> Result<Option<Parsed>, ExtCliError> {
    if args.is_empty() {
        return Err(ExtCliError::Usage("missing ext subcommand".to_string()));
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(None);
    }
    let command = args[0].as_str();
    if command.starts_with('-') {
        return Err(ExtCliError::Usage(format!("unknown option `{command}`")));
    }
    if !matches!(
        command,
        "list"
            | "search"
            | "install"
            | "remove"
            | "update"
            | "create"
            | "test"
            | "inspect"
            | "link"
            | "unlink"
            | "rollback"
    ) {
        return Err(ExtCliError::Usage(format!(
            "unknown ext subcommand `{command}`"
        )));
    }
    let mut project = false;
    let mut user = false;
    let mut developer_mode = false;
    let mut dir: Option<String> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut workspace_seen = false;
    let mut approvals: Option<Vec<String>> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--project" => project = true,
            "--user" => user = true,
            "--developer-mode" => {
                if command != "link" {
                    return Err(ExtCliError::Usage(
                        "--developer-mode is only valid with `link`".to_string(),
                    ));
                }
                developer_mode = true;
            }
            "--dir" | "--path" => {
                if command != "create" {
                    return Err(ExtCliError::Usage(
                        "--dir is only valid with `create`".to_string(),
                    ));
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(ExtCliError::Usage(format!(
                        "{arg} requires a directory path"
                    )));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(ExtCliError::Usage(format!(
                        "{arg} requires a directory path"
                    )));
                }
                dir = Some(value.clone());
                index += 1;
            }
            "--workspace" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(ExtCliError::Usage(
                        "--workspace requires a directory".to_string(),
                    ));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(ExtCliError::Usage(
                        "--workspace requires a directory".to_string(),
                    ));
                }
                if workspace_seen {
                    return Err(ExtCliError::Usage(MULTIPLE_WORKSPACES_NEED_TUI.to_string()));
                }
                workspace_seen = true;
                workspace = Some(PathBuf::from(value));
                index += 1;
            }
            "--approve-added-capabilities" => {
                if !matches!(command, "install" | "update" | "link") {
                    return Err(ExtCliError::Usage(format!(
                        "--approve-added-capabilities is not valid with `{command}`"
                    )));
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(ExtCliError::Usage(
                        "--approve-added-capabilities requires a comma-separated token list"
                            .to_string(),
                    ));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(ExtCliError::Usage(
                        "--approve-added-capabilities requires a comma-separated token list"
                            .to_string(),
                    ));
                }
                approvals = Some(parse_approvals(value)?);
                index += 1;
            }
            "--connect" => {
                return Err(ExtCliError::Usage(CONNECT_NEEDS_TUI.to_string()));
            }
            other if other.starts_with("--connect=") => {
                return Err(ExtCliError::Usage(CONNECT_NEEDS_TUI.to_string()));
            }
            other if other.starts_with("--workspace=") => {
                let value = &other["--workspace=".len()..];
                if value.trim().is_empty() {
                    return Err(ExtCliError::Usage(
                        "--workspace requires a directory".to_string(),
                    ));
                }
                if workspace_seen {
                    return Err(ExtCliError::Usage(MULTIPLE_WORKSPACES_NEED_TUI.to_string()));
                }
                workspace_seen = true;
                workspace = Some(PathBuf::from(value));
            }
            other if other.starts_with("--dir=") || other.starts_with("--path=") => {
                if command != "create" {
                    return Err(ExtCliError::Usage(
                        "--dir is only valid with `create`".to_string(),
                    ));
                }
                let value = other.split_once('=').map(|(_, value)| value).unwrap_or("");
                if value.trim().is_empty() {
                    return Err(ExtCliError::Usage(
                        "--dir requires a directory path".to_string(),
                    ));
                }
                dir = Some(value.to_string());
            }
            other if other.starts_with("--approve-added-capabilities=") => {
                if !matches!(command, "install" | "update" | "link") {
                    return Err(ExtCliError::Usage(format!(
                        "--approve-added-capabilities is not valid with `{command}`"
                    )));
                }
                let value = &other["--approve-added-capabilities=".len()..];
                if value.starts_with('-') {
                    return Err(ExtCliError::Usage(
                        "--approve-added-capabilities requires a comma-separated token list"
                            .to_string(),
                    ));
                }
                approvals = Some(parse_approvals(value)?);
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(ExtCliError::Usage(format!("unknown option `{other}`")));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }
    if project && user {
        return Err(ExtCliError::Usage(
            "--project and --user are mutually exclusive".to_string(),
        ));
    }

    let request = match command {
        "list" => {
            if !positional.is_empty() {
                return Err(ExtCliError::Usage(
                    "`ext list` takes no arguments".to_string(),
                ));
            }
            ExtRequest::List { project }
        }
        "search" => {
            if positional.is_empty() {
                return Err(ExtCliError::Usage(
                    "`ext search` requires a query".to_string(),
                ));
            }
            ExtRequest::Search {
                query: positional.join(" "),
                project,
            }
        }
        "install" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext install` requires one source or name[@version] argument".to_string(),
                ));
            }
            ExtRequest::Install {
                source: positional[0].clone(),
                project,
            }
        }
        "remove" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext remove` requires one package name".to_string(),
                ));
            }
            ExtRequest::Remove {
                name: positional[0].clone(),
                project,
            }
        }
        "update" => {
            if positional.len() > 1 {
                return Err(ExtCliError::Usage(
                    "`ext update` accepts at most one package name".to_string(),
                ));
            }
            ExtRequest::Update {
                name: positional.first().cloned(),
                project,
            }
        }
        "create" => {
            if positional.is_empty() || positional.len() > 2 {
                return Err(ExtCliError::Usage(
                    "`ext create` requires a package name and optional destination".to_string(),
                ));
            }
            if dir.is_some() && positional.len() == 2 {
                return Err(ExtCliError::Usage(
                    "`ext create` destination given twice".to_string(),
                ));
            }
            ExtRequest::Create {
                name: positional[0].clone(),
                dir: dir.or_else(|| positional.get(1).cloned()),
            }
        }
        "test" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext test` requires one package directory".to_string(),
                ));
            }
            ExtRequest::Test {
                path: positional[0].clone(),
            }
        }
        "inspect" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext inspect` requires one package path or name".to_string(),
                ));
            }
            ExtRequest::Inspect {
                target: positional[0].clone(),
                project,
            }
        }
        "link" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext link` requires one package directory".to_string(),
                ));
            }
            ExtRequest::Link {
                path: positional[0].clone(),
                project,
                developer_mode,
            }
        }
        "unlink" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext unlink` requires one package name".to_string(),
                ));
            }
            ExtRequest::Unlink {
                name: positional[0].clone(),
                project,
            }
        }
        "rollback" => {
            if positional.len() != 1 {
                return Err(ExtCliError::Usage(
                    "`ext rollback` requires one package name".to_string(),
                ));
            }
            ExtRequest::Rollback {
                name: positional[0].clone(),
                project,
            }
        }
        _ => unreachable!("subcommand checked above"),
    };
    Ok(Some(Parsed {
        request,
        approvals,
        workspace,
    }))
}

async fn run_parsed(parsed: Parsed) -> Result<(), ExtCliError> {
    let workspace = match parsed.workspace {
        Some(workspace) => workspace,
        None => std::env::current_dir().map_err(|error| {
            ExtCliError::Failed(format!("failed to determine current directory: {error}"))
        })?,
    };
    let config =
        Config::load(&workspace).map_err(|error| ExtCliError::Failed(error.to_string()))?;
    let manager: PackageManager =
        packages::build_package_manager_for_workspace(&workspace, &config)
            .map_err(|error| ExtCliError::Failed(error.to_string()))?;

    let approval_tokens = parsed.approvals;
    let outcome = ext_commands::execute_request(&manager, parsed.request, Consent::new())
        .await
        .map_err(|error| ExtCliError::Failed(error.to_string()))?;
    match outcome {
        OpOutcome::Done(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            Ok(())
        }
        OpOutcome::ConsentRequired { added, request } => {
            let required = added.join(",");
            let Some(approved) = approval_tokens else {
                return Err(ExtCliError::Failed(format!(
                    "new capabilities require consent: {}\nre-run with --approve-added-capabilities {required}",
                    added.join(", ")
                )));
            };
            let approved_set: BTreeSet<&str> = approved.iter().map(String::as_str).collect();
            let added_set: BTreeSet<&str> = added.iter().map(String::as_str).collect();
            if approved_set != added_set {
                return Err(ExtCliError::Failed(format!(
                    "--approve-added-capabilities must list exactly the added capabilities: {}\nprovided: {}",
                    added.join(", "),
                    approved.join(", ")
                )));
            }
            let retry = ext_commands::execute_request(
                &manager,
                request,
                Consent::new().approve(approved.iter().cloned()),
            )
            .await
            .map_err(|error| ExtCliError::Failed(error.to_string()))?;
            match retry {
                OpOutcome::Done(text) => {
                    if !text.is_empty() {
                        println!("{text}");
                    }
                    Ok(())
                }
                OpOutcome::ConsentRequired { added, .. } => Err(ExtCliError::Failed(format!(
                    "new capabilities still require consent: {}",
                    added.join(", ")
                ))),
            }
        }
    }
}

pub async fn run_ext(args: &[String]) -> Result<(), ExtCliError> {
    let parsed = parse_ext_args(args)?;
    let Some(parsed) = parsed else {
        println!("{}", usage());
        return Ok(());
    };
    run_parsed(parsed).await
}
