//! Terminal UI frontend: runs an in-process app server over a duplex pipe and
//! drives `loom-tui` against it.
//!
//! The server is built from the same components as `--app-server`, so the TUI
//! shares the model catalog, file session store, durable journal, and blob
//! store without depending on the coding-agent runtime directly.

use std::path::PathBuf;

use loom_app_client::{AppClient, ClientConfig, EventStream};
use loom_core::{ErrorKind, LoomError};
use loom_tui::{RunOptions, SessionTarget, TuiError};
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::frontend::app_server::{build_app_server_parts_with_contributors, finish_async_store};
use crate::frontend::connections::{
    LocalWorkspace, TuiLaunch, open_connections, resolve_tui_settings,
};
use crate::frontend::repl::CliArgs;
use crate::session::SessionOptions;

const DUPLEX_BYTES: usize = 256 * 1024;

/// Decide whether an interactive invocation should open the terminal UI.
///
/// The TUI requires both ends of the standard streams to be terminals, and the
/// explicit line-REPL, app-server, headless, help, and version modes always
/// keep their own paths.
pub fn should_use_tui(parsed: &CliArgs, stdin_is_tty: bool, stdout_is_tty: bool) -> bool {
    !parsed.repl
        && !parsed.app_server
        && parsed.print.is_none()
        && !parsed.help
        && !parsed.version
        && stdin_is_tty
        && stdout_is_tty
}

/// Client handshake for the interactive TUI.
///
/// The TUI renders and resolves extension custom UI, so it advertises the
/// `extension_ui` capability to the server; headless and REPL connections keep
/// their own capability sets.
pub(crate) fn tui_client_config() -> ClientConfig {
    ClientConfig::new("loom", env!("CARGO_PKG_VERSION")).with_extension_ui(true)
}

/// Start the in-process app server and connect a typed client to it.
///
/// The returned server task completes when the client side is dropped and the
/// transport reaches EOF. Callers own shutting the task down on exit.
pub async fn connect_in_process(
    workspace: PathBuf,
    config: Config,
) -> Result<(AppClient, EventStream, JoinHandle<Result<(), LoomError>>), LoomError> {
    connect_in_process_with_options(workspace, config, SessionOptions::default()).await
}

/// Start the in-process app server with async session/execution contributors
/// and connect a typed client to it.
pub async fn connect_in_process_with_options(
    workspace: PathBuf,
    config: Config,
    options: SessionOptions,
) -> Result<(AppClient, EventStream, JoinHandle<Result<(), LoomError>>), LoomError> {
    let (server_config, factory, owned_async_store) =
        build_app_server_parts_with_contributors(workspace, config, options);
    let (server_io, client_io) = tokio::io::duplex(DUPLEX_BYTES);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        let result =
            loom_app_server::serve_async(server_read, server_write, server_config, factory).await;
        finish_async_store(owned_async_store, result).await
    });
    match loom_app_client::connect_stream(client_io, tui_client_config()).await {
        Ok((client, events)) => Ok((client, events, server)),
        Err(error) => {
            server.abort();
            let _ = server.await;
            Err(LoomError::new(
                ErrorKind::Internal,
                format!("failed to connect to in-process app server: {error}"),
            ))
        }
    }
}

/// Run the terminal UI for the `loom` binary in-process.
///
/// The theme is resolved from configuration before the terminal is entered,
/// and the in-process server is always awaited (or aborted after a bounded
/// timeout) so no background task outlives the frontend.
pub async fn run_tui_frontend(
    workspace: PathBuf,
    config: Config,
    resume: Option<String>,
    model_override: Option<String>,
) -> Result<(), LoomError> {
    let settings = resolve_tui_settings(&config)?;
    run_tui_frontend_with(TuiLaunch {
        local_workspaces: vec![LocalWorkspace::new(workspace, config)],
        connects: Vec::new(),
        resume,
        model_override,
        settings,
    })
    .await
}

/// Run the terminal UI over local workspaces and remote connect commands.
///
/// Every connection is opened before the terminal is entered. Local
/// workspaces come first in listed order, then remote commands. On exit (or a
/// startup failure) remote children are killed and in-process servers are
/// awaited with a bounded timeout.
pub async fn run_tui_frontend_with(launch: TuiLaunch) -> Result<(), LoomError> {
    let state_path = crate::config::OnboardingState::default_path();
    let mut onboarding_state = state_path
        .as_deref()
        .and_then(|path| crate::config::OnboardingState::load_from(path).ok())
        .unwrap_or_default();
    let initial_workspace = launch
        .local_workspaces
        .first()
        .map(|local| local.workspace.display().to_string())
        .unwrap_or_default();
    let settings = launch.settings.clone();
    let mut opened = open_connections(&launch).await?;
    let connections = opened.take_connections();
    let creds = crate::config::CredentialsFile::default_path()
        .and_then(|path| crate::config::CredentialsFile::load_from(&path).ok())
        .unwrap_or_default();
    let welcome_ctx = launch
        .local_workspaces
        .first()
        .map(|local| {
            let readiness = crate::config::detect_provider_readiness(
                &local.config,
                &|key| std::env::var(key).ok(),
                &creds,
            );
            crate::frontend::welcome::WelcomeContext::from_workspace(
                Some(local.workspace.as_path()),
                &local.config,
                readiness.is_ready(),
            )
        })
        .unwrap_or_else(|| {
            let default_cfg = Config::default();
            let readiness = crate::config::detect_provider_readiness(
                &default_cfg,
                &|key| std::env::var(key).ok(),
                &creds,
            );
            crate::frontend::welcome::WelcomeContext::from_workspace(
                None,
                &default_cfg,
                readiness.is_ready(),
            )
        });
    let welcome_ws = launch
        .local_workspaces
        .first()
        .map(|local| local.workspace.clone());
    let welcome_builder = loom_tui::WelcomeBuilder::new(move |info| {
        let ctx = crate::frontend::welcome::WelcomeContext::from_session_info(
            welcome_ws.as_deref(),
            info,
        );
        crate::frontend::welcome::build_welcome_spec(&ctx)
    });
    let mut options = RunOptions::new(SessionTarget::New { model: None })
        .with_theme_mode(settings.theme_mode)
        .with_notifications(settings.notifications)
        .with_keymap(settings.keymap)
        .with_vim(settings.vim)
        .with_mouse(settings.mouse)
        .with_show_session_id(false)
        .with_resume_hint_template("Resume with: loom --resume {id}")
        .with_welcome(crate::frontend::welcome::build_welcome_spec(&welcome_ctx))
        .with_welcome_builder(welcome_builder)
        .with_tool_renderers(crate::frontend::tool_renderers::coding_tool_renderers())
        .with_item_renderers(crate::frontend::tool_renderers::coding_transcript_item_renderers())
        .with_input_prefixes([
            loom_tui::InputPrefixSpec::new("!!", "shell-local", "local shell"),
            loom_tui::InputPrefixSpec::new("!", "shell", "shell"),
        ]);
    if let Some(history_path) = tui_history_path(launch.local_workspaces.first()) {
        options = options.with_history_store(std::sync::Arc::new(
            crate::frontend::tui_history::FilePromptHistoryStore::new(history_path),
        ));
    }
    if welcome_ctx.provider_configured && !onboarding_state.is_onboarding_complete() {
        onboarding_state.mark_onboarding_complete();
        if let Some(path) = state_path.as_deref() {
            let _ = onboarding_state.save_to(path);
        }
    }
    let primary_store_decision = launch.local_workspaces.first().and_then(|local| {
        crate::config::default_trust_store(None)
            .and_then(|store| store.get(&local.workspace).ok().flatten())
    });
    let initial_commands = build_initial_commands_for_launch(
        !launch.local_workspaces.is_empty(),
        welcome_ctx.provider_configured,
        onboarding_state.is_onboarding_complete(),
        welcome_ctx.project_trusted,
        primary_store_decision,
        welcome_ctx.untrusted_items.is_some(),
    );
    if !initial_commands.is_empty() {
        options = options.with_initial_commands(initial_commands);
    }
    if !initial_workspace.is_empty() {
        options = options.with_workspace(initial_workspace);
    }
    if let Some(theme_name) = settings.theme_name {
        options = options.with_theme_name(theme_name);
    }
    if let Some(mode) = settings.terminal_mode {
        options = options.with_terminal_mode(mode);
    }
    let tui_result = loom_tui::run_tui_shell(connections, options).await;
    let finish_result = opened.finish().await;
    match (tui_result, finish_result) {
        (Err(error), _) => Err(map_tui_error(error)),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Compute ordered slash commands queued when the TUI first opens.
///
/// Remote-only launches (`--connect` with no local workspaces) receive no
/// local onboarding or trust commands.
pub(crate) fn build_initial_commands_for_launch(
    has_local_workspace: bool,
    provider_configured: bool,
    onboarding_complete: bool,
    project_trusted: bool,
    store_decision: Option<bool>,
    has_untrusted_inventory: bool,
) -> Vec<String> {
    if !has_local_workspace {
        return Vec::new();
    }
    build_initial_commands(
        provider_configured,
        onboarding_complete,
        project_trusted,
        store_decision,
        has_untrusted_inventory,
    )
}

/// Compute ordered slash commands queued when the TUI first opens.
pub(crate) fn build_initial_commands(
    provider_configured: bool,
    onboarding_complete: bool,
    project_trusted: bool,
    store_decision: Option<bool>,
    has_untrusted_inventory: bool,
) -> Vec<String> {
    let mut commands = Vec::new();
    if !provider_configured && !onboarding_complete {
        commands.push("/setup".to_string());
    }
    if !project_trusted && store_decision.is_none() && has_untrusted_inventory {
        commands.push("/trust prompt".to_string());
    }
    commands
}

fn tui_history_path(local: Option<&LocalWorkspace>) -> Option<PathBuf> {
    let local = local?;
    if let Ok(dir) = std::env::var("LOOM_STATE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("tui_history.jsonl"));
        }
    }
    let config_dir = crate::config::default_config_dir()?;
    Some(crate::config::project_state_dir(&local.workspace, &config_dir).join("tui_history.jsonl"))
}

fn map_tui_error(error: TuiError) -> LoomError {
    LoomError::new(ErrorKind::Internal, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{should_use_tui, tui_client_config};
    use crate::frontend::headless::OutputFormat;
    use crate::frontend::repl::{CliArgs, parse_cli_args};

    fn args(parsed: &[&str]) -> CliArgs {
        let raw: Vec<String> = parsed.iter().map(|value| value.to_string()).collect();
        parse_cli_args(&raw).unwrap()
    }

    fn base() -> CliArgs {
        CliArgs {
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
        }
    }

    #[test]
    fn default_invocation_uses_tui_only_on_terminals() {
        assert!(should_use_tui(&base(), true, true));
        assert!(!should_use_tui(&base(), false, true));
        assert!(!should_use_tui(&base(), true, false));
        assert!(!should_use_tui(&base(), false, false));
    }

    #[test]
    fn tui_client_config_enables_extension_ui_capability() {
        let config = tui_client_config();
        assert!(config.extension_ui);
        assert_eq!(config.client_info.name, "loom");
        assert_eq!(config.client_info.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn interactive_options_keep_tui() {
        let parsed = args(&[
            "--resume",
            "abc",
            "--model",
            "alt",
            "--permission-mode",
            "accept-edits",
            "--workspace",
            "/tmp/ws",
        ]);
        assert!(should_use_tui(&parsed, true, true));
    }

    #[test]
    fn initial_commands_orders_setup_before_trust_prompt() {
        assert_eq!(
            super::build_initial_commands(false, false, false, None, true),
            vec!["/setup".to_string(), "/trust prompt".to_string()]
        );
        assert_eq!(
            super::build_initial_commands(true, true, false, None, true),
            vec!["/trust prompt".to_string()]
        );
        assert!(super::build_initial_commands(true, true, false, Some(false), true).is_empty());
        assert!(super::build_initial_commands(true, true, true, None, true).is_empty());
        assert!(super::build_initial_commands(true, true, false, None, false).is_empty());
        assert_eq!(
            super::build_initial_commands(false, false, false, Some(false), true),
            vec!["/setup".to_string()]
        );
    }

    #[test]
    fn remote_only_launch_skips_local_initial_commands() {
        assert!(
            super::build_initial_commands_for_launch(false, false, false, false, None, true)
                .is_empty()
        );
        assert_eq!(
            super::build_initial_commands_for_launch(true, false, false, false, None, true),
            vec!["/setup".to_string(), "/trust prompt".to_string()]
        );
    }

    #[test]
    fn explicit_modes_bypass_tui() {
        assert!(!should_use_tui(&args(&["--repl"]), true, true));
        assert!(!should_use_tui(&args(&["--app-server"]), true, true));
        assert!(!should_use_tui(&args(&["--print", "hi"]), true, true));

        let mut help = base();
        help.help = true;
        assert!(!should_use_tui(&help, true, true));

        let mut version = base();
        version.version = true;
        assert!(!should_use_tui(&version, true, true));
    }
}
