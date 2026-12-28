//! CLI argument dispatch for the `loom` binary. Returns the process exit code
//! instead of exiting so `main` stays a thin entry point.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use loom_core::{
    AgentEndReason, ErrorKind, LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream,
};

use crate::config::{self, Config};
use crate::frontend::agents_cli;
use crate::frontend::app_server::run_app_server;
use crate::frontend::cli_args::{CONNECT_NEEDS_TUI, MULTIPLE_WORKSPACES_NEED_TUI};
use crate::frontend::connections::{LocalWorkspace, TuiLaunch, resolve_tui_settings};
use crate::frontend::ext_cli;
use crate::frontend::headless;
use crate::frontend::repl::{self, CliArgs};
use crate::frontend::setup_cli;
use crate::frontend::trust_cli;
use crate::frontend::tui;
use crate::session::CodingSession;

/// Provider used when a headless prompt is a slash command that never calls
/// the model; it avoids requiring provider credentials or network setup.
struct CommandOnlyProvider;

impl ModelProvider for CommandOnlyProvider {
    fn name(&self) -> &str {
        "command-only"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::iter(vec![ModelEvent::Error(
            LoomError::new(
                ErrorKind::InvalidRequest,
                "model calls are unavailable while running a slash command",
            ),
        )]))
    }
}

const MISSING_CREDENTIALS_HINT: &str =
    "Run `loom setup` or set ANTHROPIC_API_KEY / OPENAI_API_KEY.";

fn fail(error: impl std::fmt::Display) -> i32 {
    eprintln!("error: {error}");
    1
}

fn fail_loom(error: LoomError) -> i32 {
    if loom_runtime::is_missing_credentials_error(&error) {
        eprintln!("error: {error}\n{MISSING_CREDENTIALS_HINT}");
    } else {
        eprintln!("error: {error}");
    }
    1
}

/// Run the CLI with arguments after the program name and return the exit code.
pub async fn run(args: Vec<String>) -> i32 {
    if args.first().map(String::as_str) == Some("ext") {
        if let Err(error) = ext_cli::run_ext(&args[1..]).await {
            match error {
                ext_cli::ExtCliError::Usage(message) => {
                    eprintln!("error: {message}\n\n{}", ext_cli::usage());
                    return 2;
                }
                ext_cli::ExtCliError::Failed(message) => {
                    eprintln!("error: {message}");
                    return 1;
                }
            }
        }
        return 0;
    }
    if args.first().map(String::as_str) == Some("agents") {
        if let Err(error) = agents_cli::run_agents(&args[1..]).await {
            match error {
                agents_cli::AgentsCliError::Usage(message) => {
                    eprintln!("error: {message}\n\n{}", agents_cli::usage());
                    return 2;
                }
                agents_cli::AgentsCliError::Failed(message) => {
                    eprintln!("error: {message}");
                    return 1;
                }
            }
        }
        return 0;
    }
    if args.first().map(String::as_str) == Some("setup") {
        if let Err(error) = setup_cli::run_setup(&args[1..]).await {
            match error {
                setup_cli::SetupCliError::Usage(message) => {
                    eprintln!("error: {message}\n\n{}", setup_cli::usage());
                    return 2;
                }
                setup_cli::SetupCliError::Failed(message) => {
                    eprintln!("error: {message}");
                    return 1;
                }
            }
        }
        return 0;
    }
    if args.first().map(String::as_str) == Some("trust") {
        if let Err(error) = trust_cli::run_trust(&args[1..]) {
            match error {
                trust_cli::TrustCliError::Usage(message) => {
                    eprintln!("error: {message}\n\n{}", trust_cli::usage());
                    return 2;
                }
                trust_cli::TrustCliError::Failed(message) => {
                    eprintln!("error: {message}");
                    return 1;
                }
            }
        }
        return 0;
    }
    let parsed: CliArgs = match repl::parse_cli_args(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("error: {message}\n\n{}", repl::usage());
            return 2;
        }
    };

    if parsed.help {
        println!("{}", repl::usage());
        return 0;
    }
    if parsed.version {
        println!("loom {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }

    if tui::should_use_tui(
        &parsed,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
    ) {
        return run_tui_mode(parsed).await;
    }

    if !parsed.connects.is_empty() {
        eprintln!("error: {CONNECT_NEEDS_TUI}\n\n{}", repl::usage());
        return 2;
    }
    if parsed.workspaces.len() > 1 {
        eprintln!("error: {MULTIPLE_WORKSPACES_NEED_TUI}\n\n{}", repl::usage());
        return 2;
    }

    let workspace = match parsed.workspaces.first().cloned() {
        Some(workspace) => workspace,
        None => match std::env::current_dir() {
            Ok(workspace) => workspace,
            Err(error) => {
                eprintln!("error: failed to determine current directory: {error}");
                return 1;
            }
        },
    };

    if let Some(prompt) = parsed.print.clone() {
        return run_print(workspace, parsed, prompt).await;
    }

    if parsed.app_server {
        let config = match Config::load(&workspace) {
            Ok(config) => config,
            Err(error) => return fail(error),
        };
        warn_if_untrusted_project(&workspace, &config);
        return match run_app_server(workspace, config).await {
            Ok(()) => 0,
            Err(error) => fail(error),
        };
    }

    let mut config = match Config::load(&workspace) {
        Ok(config) => config,
        Err(error) => return fail(error),
    };
    warn_if_untrusted_project(&workspace, &config);
    apply_cli_overrides(&mut config, &parsed);
    let catalog = config::build_catalog(&config);
    let resolved = match crate::session::resolve_requested_model_with_env(
        &mut config,
        &catalog,
        parsed.model.as_deref(),
        &|key| std::env::var(key).ok(),
    ) {
        Ok(resolved) => resolved,
        Err(error) => return fail(error),
    };
    let session = match &parsed.resume {
        Some(id) if parsed.model.is_some() => {
            CodingSession::resume_with_config_and_resolved_explicit_model(
                &workspace, config, id, resolved,
            )
        }
        Some(id) => {
            CodingSession::resume_with_config_and_resolved(&workspace, config, id, resolved)
        }
        None => CodingSession::new_with_config_and_resolved(&workspace, config, resolved),
    };
    let session = match session {
        Ok(session) => session,
        Err(error) => return fail_loom(error),
    };

    match repl::run_repl(session).await {
        Ok(()) => 0,
        Err(error) => fail(error),
    }
}

fn warn_if_untrusted_project(workspace: &std::path::Path, config: &Config) {
    if config.trust_project {
        return;
    }
    let has_persisted_decision = config::default_trust_store(None)
        .and_then(|store| store.get(workspace).ok().flatten())
        .is_some();
    if has_persisted_decision {
        return;
    }
    let inventory = crate::frontend::project_onboarding::scan_project_trust_inventory(workspace);
    if inventory.has_any() {
        eprintln!(
            "note: untrusted project resources ({}); run `loom trust add` to trust",
            inventory.summary()
        );
    }
}

fn apply_cli_overrides(config: &mut Config, parsed: &CliArgs) {
    if let Some(model) = &parsed.model {
        config.model = Some(model.clone());
    }
    if let Some(mode) = &parsed.permission_mode {
        config.permission_mode = Some(mode.clone());
    }
    if let Some(mode) = &parsed.ui_mode {
        config.ui.mode = if mode == "auto" {
            None
        } else {
            Some(mode.clone())
        };
    }
}

async fn run_tui_mode(parsed: CliArgs) -> i32 {
    let workspace_paths: Vec<PathBuf> =
        if parsed.workspaces.is_empty() && parsed.connects.is_empty() {
            match std::env::current_dir() {
                Ok(workspace) => vec![workspace],
                Err(error) => {
                    eprintln!("error: failed to determine current directory: {error}");
                    return 1;
                }
            }
        } else {
            parsed.workspaces.clone()
        };
    let mut local_workspaces = Vec::with_capacity(workspace_paths.len());
    for workspace in workspace_paths {
        let mut config = match Config::load(&workspace) {
            Ok(config) => config,
            Err(error) => return fail(error),
        };
        apply_cli_overrides(&mut config, &parsed);
        local_workspaces.push(LocalWorkspace { workspace, config });
    }
    let primary_config = match local_workspaces.first() {
        Some(local) => local.config.clone(),
        None => match Config::load_paths(None, Config::user_config_path().as_deref()) {
            Ok(mut config) => {
                apply_cli_overrides(&mut config, &parsed);
                config
            }
            Err(error) => return fail(error),
        },
    };
    let settings = match resolve_tui_settings(&primary_config) {
        Ok(settings) => settings,
        Err(error) => return fail(error),
    };
    let launch = TuiLaunch {
        local_workspaces,
        connects: parsed.connects.clone(),
        resume: parsed.resume.clone(),
        model_override: parsed.model.clone(),
        settings,
    };
    match tui::run_tui_frontend_with(launch).await {
        Ok(()) => 0,
        Err(error) => fail(error),
    }
}

async fn run_print(workspace: PathBuf, parsed: CliArgs, prompt: String) -> i32 {
    let mut config = match Config::load(&workspace) {
        Ok(config) => config,
        Err(error) => return fail(error),
    };
    warn_if_untrusted_project(&workspace, &config);
    if let Some(model) = &parsed.model {
        config.model = Some(model.clone());
    }
    if let Some(mode) = &parsed.permission_mode {
        config.permission_mode = Some(mode.clone());
    }
    let slash_command = headless::parse_slash_command(&prompt);
    let catalog = config::build_catalog(&config);
    let build_real_session = |mut config: Config| -> Result<CodingSession, LoomError> {
        let resolved = crate::session::resolve_requested_model_with_env(
            &mut config,
            &catalog,
            parsed.model.as_deref(),
            &|key| std::env::var(key).ok(),
        )?;
        match parsed.session.as_deref() {
            Some(id) if parsed.model.is_some() => {
                CodingSession::resume_with_config_and_resolved_explicit_model(
                    &workspace, config, id, resolved,
                )
            }
            Some(id) => {
                CodingSession::resume_with_config_and_resolved(&workspace, config, id, resolved)
            }
            None => CodingSession::new_with_config_and_resolved(&workspace, config, resolved),
        }
    };
    let session = if let Some((name, _)) = slash_command {
        // Probe with a credential-free provider first so Display and unknown
        // slash commands stay offline and ignore invalid model/provider env
        // overrides. If the command submits to the model (skills, templates,
        // /init, or SubmitToModel extension commands), discard the probe and
        // initialize the real provider.
        let probe_config = config.clone();
        let resolved =
            match config::resolve_model_with_env(&probe_config, &catalog, &|key| match key {
                "LOOM_MODEL" | "LOOM_PROVIDER" | "LOOM_BASE_URL" => None,
                _ => std::env::var(key).ok(),
            }) {
                Ok(resolved) => resolved,
                Err(_) => {
                    match config::resolve_model_with_env(&Config::default(), &catalog, &|_| None) {
                        Ok(resolved) => resolved,
                        Err(error) => return fail(error),
                    }
                }
            };
        let provider: Arc<dyn ModelProvider> = Arc::new(CommandOnlyProvider);
        let probe = match parsed.session.as_deref() {
            Some(id) => CodingSession::resume_with_provider_and_resolved(
                &workspace,
                probe_config,
                id,
                resolved,
                provider,
                // Preserve the resumed session's model during probing so
                // `--model` never swaps the probe onto a placeholder model.
                true,
            ),
            None => CodingSession::new_with_provider_and_resolved(
                &workspace,
                probe_config,
                resolved,
                provider,
            ),
        };
        match probe {
            Ok(probe_session) => {
                let requires_model = probe_session
                    .resolve_command_info(name)
                    .is_some_and(|info| {
                        info.output_action
                            == loom_protocol::results::CommandOutputAction::SubmitToModel
                    });
                if requires_model {
                    if parsed.session.is_none() {
                        let _ = probe_session.store().delete(probe_session.session_id());
                    }
                    drop(probe_session);
                    build_real_session(config)
                } else {
                    Ok(probe_session)
                }
            }
            Err(error) => Err(error),
        }
    } else {
        build_real_session(config)
    };
    let mut session = match session {
        Ok(session) => session,
        Err(error) => return fail_loom(error),
    };
    let outcome = match headless::run_headless(
        &mut session,
        &prompt,
        parsed.output_format,
        &mut std::io::stdout(),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return fail_loom(error),
    };
    if outcome.end_reason == AgentEndReason::Completed {
        0
    } else {
        1
    }
}
