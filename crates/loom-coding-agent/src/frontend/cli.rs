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
use crate::frontend::app_server::run_app_server_with_options;
use crate::frontend::cli_args::{CONNECT_NEEDS_TUI, MULTIPLE_WORKSPACES_NEED_TUI};
use crate::frontend::connections::{LocalWorkspace, TuiLaunch, resolve_tui_settings};
use crate::frontend::ext_cli;
use crate::frontend::headless;
use crate::frontend::repl::{self, CliArgs};
use crate::frontend::setup_cli;
use crate::frontend::trust_cli;
use crate::frontend::tui;
use crate::session::{CodingSession, SessionOptions};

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliSubcommandError {
    Usage(String),
    Failed(String),
}

impl From<ext_cli::ExtCliError> for CliSubcommandError {
    fn from(error: ext_cli::ExtCliError) -> Self {
        match error {
            ext_cli::ExtCliError::Usage(message) => Self::Usage(message),
            ext_cli::ExtCliError::Failed(message) => Self::Failed(message),
        }
    }
}

impl From<agents_cli::AgentsCliError> for CliSubcommandError {
    fn from(error: agents_cli::AgentsCliError) -> Self {
        match error {
            agents_cli::AgentsCliError::Usage(message) => Self::Usage(message),
            agents_cli::AgentsCliError::Failed(message) => Self::Failed(message),
        }
    }
}

impl From<setup_cli::SetupCliError> for CliSubcommandError {
    fn from(error: setup_cli::SetupCliError) -> Self {
        match error {
            setup_cli::SetupCliError::Usage(message) => Self::Usage(message),
            setup_cli::SetupCliError::Failed(message) => Self::Failed(message),
        }
    }
}

impl From<trust_cli::TrustCliError> for CliSubcommandError {
    fn from(error: trust_cli::TrustCliError) -> Self {
        match error {
            trust_cli::TrustCliError::Usage(message) => Self::Usage(message),
            trust_cli::TrustCliError::Failed(message) => Self::Failed(message),
        }
    }
}

fn format_subcommand_error(error: &CliSubcommandError, usage: &str) -> (String, i32) {
    match error {
        CliSubcommandError::Usage(message) => (format!("error: {message}\n\n{usage}"), 2),
        CliSubcommandError::Failed(message) => (format!("error: {message}"), 1),
    }
}

fn report_subcommand_error(error: impl Into<CliSubcommandError>, usage: &str) -> i32 {
    let error = error.into();
    let (formatted, code) = format_subcommand_error(&error, usage);
    eprintln!("{formatted}");
    code
}

fn finish_subcommand<E: Into<CliSubcommandError>>(
    result: Result<(), E>,
    usage: impl FnOnce() -> String,
) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => report_subcommand_error(error, &usage()),
    }
}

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
    run_with(args, SessionOptions::default()).await
}

/// Run the CLI with host-supplied [`SessionOptions`] (including async session
/// and execution contributors) propagated across TUI, REPL, headless `-p`, and
/// `--app-server`.
pub async fn run_with(args: Vec<String>, options: SessionOptions) -> i32 {
    if let Some(subcommand) = args.first().map(String::as_str) {
        let rest = &args[1..];
        match subcommand {
            "ext" => {
                return finish_subcommand(ext_cli::run_ext(rest).await, ext_cli::usage);
            }
            "agents" => {
                return finish_subcommand(agents_cli::run_agents(rest).await, agents_cli::usage);
            }
            "setup" => {
                return finish_subcommand(setup_cli::run_setup(rest).await, || {
                    setup_cli::usage().to_string()
                });
            }
            "trust" => {
                return finish_subcommand(trust_cli::run_trust(rest), || {
                    trust_cli::usage().to_string()
                });
            }
            _ => {}
        }
    }
    let parsed: CliArgs = match repl::parse_cli_args(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            return report_subcommand_error(CliSubcommandError::Usage(message), &repl::usage());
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
        return Box::pin(run_tui_mode(parsed, options)).await;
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
        return Box::pin(run_print(workspace, parsed, prompt, options)).await;
    }

    if parsed.app_server {
        let config = match load_config_for_options(&workspace, &options) {
            Ok(config) => config,
            Err(error) => return fail(error),
        };
        warn_if_untrusted_project(&workspace, &config, options.config_dir.as_deref());
        return match run_app_server_with_options(workspace, config, options).await {
            Ok(()) => 0,
            Err(error) => fail(error),
        };
    }

    let mut config = match load_config_for_options(&workspace, &options) {
        Ok(config) => config,
        Err(error) => return fail(error),
    };
    warn_if_untrusted_project(&workspace, &config, options.config_dir.as_deref());
    apply_cli_overrides(&mut config, &parsed);
    let catalog = crate::session::services::catalog_for_options(&config, &options);
    let env_store = crate::session::services::options_api_key_store(&options);
    let resolved = match crate::session::resolve_requested_model_with_env(
        &mut config,
        &catalog,
        parsed.model.as_deref(),
        &|key| env_store.get(key),
    ) {
        Ok(resolved) => resolved,
        Err(error) => return fail(error),
    };
    let session = match &parsed.resume {
        Some(id) if parsed.model.is_some() => {
            CodingSession::resume_async_with_config_and_resolved_explicit_model_and_options(
                &workspace, config, id, resolved, options,
            )
            .await
        }
        Some(id) => {
            Box::pin(
                CodingSession::resume_async_with_config_and_resolved_and_options(
                    &workspace, config, id, resolved, options,
                ),
            )
            .await
        }
        None => {
            Box::pin(
                CodingSession::new_async_with_config_and_resolved_and_options(
                    &workspace, config, resolved, options,
                ),
            )
            .await
        }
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

fn load_config_for_options(
    workspace: &std::path::Path,
    options: &SessionOptions,
) -> Result<Config, LoomError> {
    match &options.config_dir {
        Some(dir) => Config::load_with_config_dir_and_trust(workspace, dir, None),
        None => Config::load(workspace),
    }
}

fn warn_if_untrusted_project(
    workspace: &std::path::Path,
    config: &Config,
    config_dir: Option<&std::path::Path>,
) {
    if config.trust_project {
        return;
    }
    let has_persisted_decision = config::default_trust_store(config_dir)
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

async fn run_tui_mode(parsed: CliArgs, options: SessionOptions) -> i32 {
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
        let mut config = match load_config_for_options(&workspace, &options) {
            Ok(config) => config,
            Err(error) => return fail(error),
        };
        apply_cli_overrides(&mut config, &parsed);
        local_workspaces.push(LocalWorkspace::new(workspace, config).with_options(options.clone()));
    }
    let primary_config = match local_workspaces.first() {
        Some(local) => local.config.clone(),
        None => match Config::load_paths(
            None,
            options
                .config_dir
                .as_deref()
                .map(|dir| dir.join("config.toml"))
                .or_else(Config::user_config_path)
                .as_deref(),
        ) {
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

async fn run_print(
    workspace: PathBuf,
    parsed: CliArgs,
    prompt: String,
    options: SessionOptions,
) -> i32 {
    let mut config = match load_config_for_options(&workspace, &options) {
        Ok(config) => config,
        Err(error) => return fail(error),
    };
    warn_if_untrusted_project(&workspace, &config, options.config_dir.as_deref());
    if let Some(model) = &parsed.model {
        config.model = Some(model.clone());
    }
    if let Some(mode) = &parsed.permission_mode {
        config.permission_mode = Some(mode.clone());
    }
    let slash_command = headless::parse_slash_command(&prompt);
    let catalog = crate::session::services::catalog_for_options(&config, &options);
    let env_store = crate::session::services::options_api_key_store(&options);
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
                _ => env_store.get(key),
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
            Some(id) => {
                Box::pin(
                    CodingSession::resume_async_with_provider_and_resolved_and_options(
                        &workspace,
                        probe_config,
                        id,
                        resolved,
                        provider,
                        // Preserve the resumed session's model during probing so
                        // `--model` never swaps the probe onto a placeholder model.
                        true,
                        options.clone(),
                    ),
                )
                .await
            }
            None => {
                Box::pin(
                    CodingSession::new_async_with_provider_and_resolved_and_options(
                        &workspace,
                        probe_config,
                        resolved,
                        provider,
                        options.clone(),
                    ),
                )
                .await
            }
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
                    probe_session.shutdown_async().await;
                    if parsed.session.is_none() {
                        let _ = probe_session.store().delete(probe_session.session_id());
                    }
                    drop(probe_session);
                    build_print_real_session(&workspace, config, &catalog, &parsed, options).await
                } else {
                    Ok(probe_session)
                }
            }
            Err(error) => Err(error),
        }
    } else {
        Box::pin(build_print_real_session(
            &workspace, config, &catalog, &parsed, options,
        ))
        .await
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
        Err(error) => {
            session.shutdown_async().await;
            return fail_loom(error);
        }
    };
    session.shutdown_async().await;
    if outcome.end_reason == AgentEndReason::Completed {
        0
    } else {
        1
    }
}

async fn build_print_real_session(
    workspace: &std::path::Path,
    mut config: Config,
    catalog: &loom_providers::ModelCatalog,
    parsed: &CliArgs,
    options: SessionOptions,
) -> Result<CodingSession, LoomError> {
    let env_store = crate::session::services::options_api_key_store(&options);
    let resolved = crate::session::resolve_requested_model_with_env(
        &mut config,
        catalog,
        parsed.model.as_deref(),
        &|key| env_store.get(key),
    )?;
    match parsed.session.as_deref() {
        Some(id) if parsed.model.is_some() => {
            CodingSession::resume_async_with_config_and_resolved_explicit_model_and_options(
                workspace, config, id, resolved, options,
            )
            .await
        }
        Some(id) => {
            CodingSession::resume_async_with_config_and_resolved_and_options(
                workspace, config, id, resolved, options,
            )
            .await
        }
        None => {
            CodingSession::new_async_with_config_and_resolved_and_options(
                workspace, config, resolved, options,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommand_errors_map_usage_to_exit_2_and_failed_to_exit_1() {
        let cases: Vec<(CliSubcommandError, &str, i32, &str)> = vec![
            (
                ext_cli::ExtCliError::Usage("bad ext".into()).into(),
                "ext usage",
                2,
                "error: bad ext\n\next usage",
            ),
            (
                ext_cli::ExtCliError::Failed("ext boom".into()).into(),
                "ext usage",
                1,
                "error: ext boom",
            ),
            (
                agents_cli::AgentsCliError::Usage("bad agents".into()).into(),
                "agents usage",
                2,
                "error: bad agents\n\nagents usage",
            ),
            (
                agents_cli::AgentsCliError::Failed("agents boom".into()).into(),
                "agents usage",
                1,
                "error: agents boom",
            ),
            (
                setup_cli::SetupCliError::Usage("bad setup".into()).into(),
                "setup usage",
                2,
                "error: bad setup\n\nsetup usage",
            ),
            (
                setup_cli::SetupCliError::Failed("setup boom".into()).into(),
                "setup usage",
                1,
                "error: setup boom",
            ),
            (
                trust_cli::TrustCliError::Usage("bad trust".into()).into(),
                "trust usage",
                2,
                "error: bad trust\n\ntrust usage",
            ),
            (
                trust_cli::TrustCliError::Failed("trust boom".into()).into(),
                "trust usage",
                1,
                "error: trust boom",
            ),
        ];

        for (error, usage, expected_code, expected_text) in cases {
            let (text, code) = format_subcommand_error(&error, usage);
            assert_eq!(code, expected_code, "{text}");
            assert_eq!(text, expected_text);
        }

        let mut called = false;
        assert_eq!(
            finish_subcommand::<ext_cli::ExtCliError>(Ok(()), || {
                called = true;
                "unused".to_string()
            }),
            0
        );
        assert!(!called);
    }
}
