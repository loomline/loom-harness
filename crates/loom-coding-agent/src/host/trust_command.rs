//! In-TUI `/trust` command for inspecting, prompting, and live-toggling
//! project trust via [`loom_app_server::ExtensionUiBroker`].

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use loom_app_server::ExtensionUiRequest;
use loom_core::{ErrorKind, LoomError};
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, ProjectTrustStore, RuntimeCommandHandler, TrustEntry,
    TrustUpdate, parent_folder,
};
use loom_ui_contract::{ExtensionUiAction, UiDocument, UiNode};

use crate::config::{Config, DEFAULT_OUTPUT_BUDGET_CHARS, default_trust_store};
use crate::frontend::project_onboarding::scan_project_trust_inventory;

use super::state::{CodingHostState, disabled_runtime_names};

const TRUST_EXTENSION_ID: &str = "loom.trust";
const SELECT_ID: &str = "decision";

const OPT_TRUST_PROJECT: &str = "Trust this project";
const OPT_TRUST_SESSION: &str = "Trust for this session only";
const OPT_DENY_SESSION: &str = "Do not trust (this session only)";
const OPT_DENY_REMEMBER: &str = "Do not trust (remember)";

const TRUST_USAGE: &str = "usage: /trust [status|prompt|enable|disable]";

pub(crate) struct TrustCommandHandler {
    state: CodingHostState,
}

impl TrustCommandHandler {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }

    fn effective_config_dir(&self, ctx: &CommandContext<'_>) -> PathBuf {
        ctx.config_dir()
            .unwrap_or_else(|| self.state.config_dir())
            .to_path_buf()
    }

    fn trust_store(&self, config_dir: &Path) -> Option<ProjectTrustStore> {
        default_trust_store(Some(config_dir))
    }

    fn user_config_grants_trust(config_dir: &Path) -> bool {
        let user_path = config_dir.join("config.toml");
        Config::load_file(&user_path)
            .ok()
            .flatten()
            .is_some_and(|cfg| cfg.trust_project)
    }

    fn apply_live_trust(
        &self,
        ctx: &mut CommandContext<'_>,
        config_dir: &Path,
        trusted: bool,
    ) -> Result<String, LoomError> {
        let workspace = ctx.workspace().to_path_buf();
        let reloaded =
            Config::load_with_config_dir_and_trust(&workspace, config_dir, Some(trusted))?;
        let mut next_runtime = reloaded.runtime_config();
        next_runtime.output_budget_chars = Some(
            reloaded
                .output_budget_chars
                .unwrap_or(DEFAULT_OUTPUT_BUDGET_CHARS),
        );
        let (disabled_tools, disabled_middlewares) =
            disabled_runtime_names(&reloaded.disabled_builtins());
        next_runtime.disabled_tools = disabled_tools;
        next_runtime.disabled_middlewares = disabled_middlewares;

        let previous = self.state.swap_config(reloaded);
        if let Err(error) = ctx.session_mut().apply_runtime_config(next_runtime) {
            self.state.set_config(previous);
            return Err(error);
        }
        self.state.refresh_mcp_snapshot(ctx.session());
        self.state
            .refresh_subagent_context_from_session(ctx.session())?;

        let mut notes = Vec::new();
        match ctx.reload_resources() {
            Ok(report) => {
                if !report.added.is_empty()
                    || !report.updated.is_empty()
                    || !report.removed.is_empty()
                {
                    notes.push(format!(
                        "resources reloaded (added={}, updated={}, removed={})",
                        report.added.len(),
                        report.updated.len(),
                        report.removed.len()
                    ));
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "resource reload after trust change failed");
                notes.push(format!("resource reload warning: {error}"));
            }
        }
        match ctx.try_reload_extensions() {
            Ok(true) => notes.push("extensions reloaded".to_string()),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(error = %error, "extension reload after trust change failed");
                notes.push(format!("extension reload warning: {error}"));
            }
        }
        ctx.mark_commands_changed();
        if notes.is_empty() {
            Ok(String::new())
        } else {
            Ok(format!("\n{}", notes.join("\n")))
        }
    }

    async fn run_prompt(
        &self,
        ctx: &mut CommandContext<'_>,
        config_dir: &Path,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let workspace = ctx.workspace().to_path_buf();
        let canonical_ws = std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone());
        let broker = {
            let slot = ctx.session().extension_ui_slot();
            let guard = slot.lock().ok();
            guard.and_then(|g| g.clone())
        };
        let Some(broker) = broker else {
            let status = format_trust_status(&workspace, &self.state.config(), config_dir);
            return Ok(CommandExecutionOutcome::new(format!(
                "{status}\n\nNo interactive UI is attached. Run `/trust enable` or `loom trust add`."
            )));
        };

        let inventory = scan_project_trust_inventory(&workspace);
        let parent = parent_folder(&workspace);
        let parent_option = parent
            .as_ref()
            .map(|dir| format!("Trust parent folder ({})", dir.display()));
        let mut options = vec![OPT_TRUST_PROJECT.to_string()];
        if let Some(ref opt) = parent_option {
            options.push(opt.clone());
        }
        options.push(OPT_TRUST_SESSION.to_string());
        options.push(OPT_DENY_SESSION.to_string());
        options.push(OPT_DENY_REMEMBER.to_string());

        let detail = if inventory.has_any() {
            format!(
                "Workspace: {}\nDetected project-level resources: {}\n\nTrusted projects can load local config, MCP servers, extensions, packages, skills, prompts, agents, and themes.",
                canonical_ws.display(),
                inventory.summary()
            )
        } else {
            format!(
                "Workspace: {}\nNo project-level resources detected.",
                canonical_ws.display()
            )
        };
        let document = UiDocument {
            title: Some("Trust This Project?".to_string()),
            body: vec![
                UiNode::Text {
                    text: detail,
                    link: None,
                },
                UiNode::Select {
                    id: SELECT_ID.to_string(),
                    label: "Choose trust decision".to_string(),
                    options,
                    default: Some(OPT_DENY_SESSION.to_string()),
                },
            ],
            actions: Vec::new(),
        };
        let handle = broker
            .show(ExtensionUiRequest {
                session_id: ctx.session_id().to_string(),
                extension: TRUST_EXTENSION_ID.to_string(),
                generation: 1,
                document,
            })
            .await?;
        let response = broker.wait(&handle).await?;
        if response.action == ExtensionUiAction::Cancelled {
            return Ok(CommandExecutionOutcome::new(
                "trust prompt cancelled; trust unchanged",
            ));
        }

        let choice = response
            .values
            .get(SELECT_ID)
            .and_then(|v| v.as_str())
            .unwrap_or(OPT_DENY_SESSION);

        if choice == OPT_TRUST_PROJECT {
            let suffix = self.apply_live_trust(ctx, config_dir, true)?;
            if let Some(store) = self.trust_store(config_dir) {
                store.set(&canonical_ws, true)?;
            }
            return Ok(CommandExecutionOutcome::new(format!(
                "trusted {}{suffix}",
                canonical_ws.display()
            )));
        }
        if let Some(ref opt) = parent_option
            && choice == opt
            && let Some(parent_dir) = parent
        {
            let suffix = self.apply_live_trust(ctx, config_dir, true)?;
            if let Some(store) = self.trust_store(config_dir) {
                store.set_many(&[
                    TrustUpdate::set(&parent_dir, true),
                    TrustUpdate::remove(&canonical_ws),
                ])?;
            }
            return Ok(CommandExecutionOutcome::new(format!(
                "trusted parent folder {} (covers {}){suffix}",
                parent_dir.display(),
                canonical_ws.display()
            )));
        }
        if choice == OPT_TRUST_SESSION {
            let suffix = self.apply_live_trust(ctx, config_dir, true)?;
            return Ok(CommandExecutionOutcome::new(format!(
                "trusted {} for this session only{suffix}",
                canonical_ws.display()
            )));
        }
        if choice == OPT_DENY_REMEMBER {
            if let Some(store) = self.trust_store(config_dir) {
                store.set(&canonical_ws, false)?;
            }
            let suffix = if self.state.config().trust_project {
                self.apply_live_trust(ctx, config_dir, false)?
            } else {
                String::new()
            };
            let config_note = if Self::user_config_grants_trust(config_dir) {
                "\nnote: user config.toml sets trust_project = true, which overrides trust.json on next launch"
            } else {
                ""
            };
            return Ok(CommandExecutionOutcome::new(format!(
                "untrusted {} (remembered){suffix}{config_note}",
                canonical_ws.display()
            )));
        }

        // OPT_DENY_SESSION
        let suffix = if self.state.config().trust_project {
            self.apply_live_trust(ctx, config_dir, false)?
        } else {
            String::new()
        };
        Ok(CommandExecutionOutcome::new(format!(
            "untrusted {} for this session only{suffix}",
            canonical_ws.display()
        )))
    }
}

#[async_trait]
impl RuntimeCommandHandler for TrustCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let config_dir = self.effective_config_dir(ctx);
        let workspace = ctx.workspace().to_path_buf();
        let canonical_ws = std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone());
        let sub = args.trim().to_ascii_lowercase();

        match sub.as_str() {
            "" | "status" => Ok(CommandExecutionOutcome::new(format_trust_status(
                &workspace,
                &self.state.config(),
                &config_dir,
            ))),
            "prompt" => self.run_prompt(ctx, &config_dir).await,
            "enable" | "allow" | "on" => {
                let suffix = self.apply_live_trust(ctx, &config_dir, true)?;
                if let Some(store) = self.trust_store(&config_dir) {
                    store.set(&canonical_ws, true)?;
                }
                Ok(CommandExecutionOutcome::new(format!(
                    "trusted {}{suffix}",
                    canonical_ws.display()
                )))
            }
            "disable" | "revoke" | "off" => {
                if let Some(store) = self.trust_store(&config_dir) {
                    store.set(&canonical_ws, false)?;
                }
                let suffix = self.apply_live_trust(ctx, &config_dir, false)?;
                let config_note = if Self::user_config_grants_trust(&config_dir) {
                    "\nnote: user config.toml sets trust_project = true, which overrides trust.json on next launch"
                } else {
                    ""
                };
                Ok(CommandExecutionOutcome::new(format!(
                    "untrusted {}{suffix}{config_note}",
                    canonical_ws.display()
                )))
            }
            _ => Err(LoomError::new(ErrorKind::InvalidRequest, TRUST_USAGE)),
        }
    }
}

pub(crate) fn format_trust_status(workspace: &Path, config: &Config, config_dir: &Path) -> String {
    let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let user_config_trusted = TrustCommandHandler::user_config_grants_trust(config_dir);
    let entry_result = default_trust_store(Some(config_dir))
        .map(|store| store.get_entry(&canonical_ws))
        .transpose()
        .map(Option::flatten);
    let status = match (config.trust_project, user_config_trusted, entry_result) {
        (true, true, _) => "trusted (config)".to_string(),
        (
            true,
            false,
            Ok(Some(TrustEntry {
                path,
                trusted: true,
            })),
        ) => {
            if path == canonical_ws {
                "trusted".to_string()
            } else {
                format!("trusted via {}", path.display())
            }
        }
        (true, false, Err(error)) => {
            format!("trusted (session only; error reading trust.json: {error})")
        }
        (true, false, _) => "trusted (session only)".to_string(),
        (false, _, Err(error)) => format!("untrusted (error reading trust.json: {error})"),
        (
            false,
            _,
            Ok(Some(TrustEntry {
                path,
                trusted: false,
            })),
        ) => {
            if path == canonical_ws {
                "untrusted (denied)".to_string()
            } else {
                format!("untrusted (denied via {})", path.display())
            }
        }
        (false, _, _) => "untrusted".to_string(),
    };
    let inventory = scan_project_trust_inventory(workspace);
    if inventory.has_any() {
        format!(
            "workspace: {}\ntrust: {status}\nresources: {}",
            canonical_ws.display(),
            inventory.summary()
        )
    } else {
        format!("workspace: {}\ntrust: {status}", canonical_ws.display())
    }
}
