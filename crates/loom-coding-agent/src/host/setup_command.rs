//! In-TUI `/setup` command driving a step-by-step modal wizard through
//! [`loom_app_server::ExtensionUiBroker`].
//!
//! Because it uses standard `UiDocument` nodes (`Select`, `Form`, masked
//! `Input`, and `Confirm`), `loom-tui` stays domain-agnostic while rendering
//! native modals for provider configuration and connectivity probing.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{ExtensionUiBroker, ExtensionUiRequest};
use loom_core::LoomError;
use loom_runtime::{CommandContext, CommandExecutionOutcome, RuntimeCommandHandler, TrustEntry};
use loom_ui_contract::{ExtensionUiAction, UiDocument, UiNode};

use crate::config::{
    CREDENTIALS_FILE_NAME, Config, CredentialSource, CredentialsFile, DEFAULT_MODEL,
    OnboardingProviderPreset, OnboardingState, ProbeOutcome, ProviderReadiness, STATE_FILE_NAME,
    apply_provider_selection_to_config, apply_provider_selection_to_runtime_config, build_catalog,
    default_config_dir, default_trust_store, detect_provider_readiness, parse_setup_context_window,
    probe_provider_connection, resolve_model_with_env, validate_setup_base_url,
};
use crate::frontend::project_onboarding::scan_project_trust_inventory;

const SETUP_EXTENSION_ID: &str = "loom.setup";

pub(crate) struct SetupCommandHandler {
    explicit_api_key_store: bool,
}

impl SetupCommandHandler {
    pub(crate) fn new(explicit_api_key_store: bool) -> Self {
        Self {
            explicit_api_key_store,
        }
    }
}

#[async_trait]
impl RuntimeCommandHandler for SetupCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let arg = args.trim().to_ascii_lowercase();
        let key_store = ctx.session().services().api_key_store();
        let live_trusted = Some(ctx.config().trust_project);
        let env_lookup = |key: &str| -> Option<String> {
            if self.explicit_api_key_store {
                key_store.get(key)
            } else {
                std::env::var(key).ok()
            }
        };
        if arg == "status" {
            return Ok(CommandExecutionOutcome::new(format_setup_status_with_env(
                Some(ctx.workspace()),
                ctx.config_dir(),
                &env_lookup,
                live_trusted,
            )?));
        }

        let Some(broker) = attached_ui_broker(ctx) else {
            return Ok(CommandExecutionOutcome::new(format!(
                "{}\n\nNo interactive UI is attached. Run `loom setup` in a terminal or set ANTHROPIC_API_KEY / OPENAI_API_KEY.",
                format_setup_status_with_env(
                    Some(ctx.workspace()),
                    ctx.config_dir(),
                    &env_lookup,
                    live_trusted,
                )?
            )));
        };

        run_setup_wizard(ctx, broker, self.explicit_api_key_store).await
    }
}

pub(crate) fn attached_ui_broker(ctx: &CommandContext<'_>) -> Option<Arc<dyn ExtensionUiBroker>> {
    let slot = ctx.session().extension_ui_slot();
    let guard = slot.lock().ok();
    guard.and_then(|g| g.clone())
}

pub(crate) async fn run_setup_wizard(
    ctx: &mut CommandContext<'_>,
    broker: Arc<dyn ExtensionUiBroker>,
    explicit_api_key_store: bool,
) -> Result<CommandExecutionOutcome, LoomError> {
    let session_id = ctx.session_id().to_string();
    let key_store = ctx.session().services().api_key_store();
    // Only treat the injected key store as env authority; default sessions
    // chain EnvApiKeyStore ahead of CredentialsFileApiKeyStore, so querying
    // key_store directly would misclassify credentials.toml entries as env vars.
    let env_lookup = |name: &str| -> Option<String> {
        let value = if explicit_api_key_store {
            key_store.get(name)
        } else {
            std::env::var(name).ok()
        };
        value.filter(|v| !v.trim().is_empty())
    };
    let (config_path, creds_path, state_path) = match ctx.config_dir() {
        Some(dir) => (
            dir.join("config.toml"),
            Some(dir.join(CREDENTIALS_FILE_NAME)),
            Some(dir.join(STATE_FILE_NAME)),
        ),
        None => (
            Config::user_config_path()
                .ok_or_else(|| LoomError::config("could not locate user config directory"))?,
            CredentialsFile::default_path(),
            OnboardingState::default_path(),
        ),
    };
    let mut existing_creds = creds_path
        .as_deref()
        .map(CredentialsFile::load_from)
        .transpose()?
        .unwrap_or_default();
    let mut existing_state = state_path
        .as_deref()
        .map(OnboardingState::load_from)
        .transpose()?
        .unwrap_or_default();

    // Step 1: select provider preset, defaulting to the first detected key.
    let options: Vec<String> = OnboardingProviderPreset::ALL
        .iter()
        .map(|preset| preset.label().to_string())
        .collect();
    let default_index = OnboardingProviderPreset::ALL
        .iter()
        .position(|preset| {
            preset
                .env_var()
                .is_some_and(|name| env_lookup(name).is_some())
        })
        .unwrap_or(0);
    let step1 = UiDocument {
            title: Some("Loom Setup (1/2) — Choose Provider".to_string()),
            body: vec![
                UiNode::Text {
                    text: "Select the model provider to configure. Environment variables are always preferred over stored keys.".to_string(),
                    link: None,
                },
                UiNode::Select {
                    id: "provider".to_string(),
                    label: "Provider".to_string(),
                    options: options.clone(),
                    default: Some(options[default_index].clone()),
                },
            ],
            actions: Vec::new(),
        };
    let handle1 = broker
        .show(ExtensionUiRequest {
            session_id: session_id.clone(),
            extension: SETUP_EXTENSION_ID.to_string(),
            generation: 1,
            document: step1,
        })
        .await?;
    let resp1 = broker.wait(&handle1).await?;
    if resp1.action == ExtensionUiAction::Cancelled {
        return Ok(CommandExecutionOutcome::new("setup cancelled"));
    }
    let chosen_label = string_value(&resp1.values, "provider").unwrap_or_default();
    let preset = OnboardingProviderPreset::ALL
        .iter()
        .copied()
        .find(|p| p.label() == chosen_label)
        .unwrap_or(OnboardingProviderPreset::Anthropic);

    // Step 2: credentials, base URL (if applicable), and default model.
    let env_detected = preset.env_var().filter(|name| env_lookup(name).is_some());
    let mut fields = Vec::new();
    fields.push(UiNode::Input {
        id: "base_url".to_string(),
        label: if preset == OnboardingProviderPreset::CustomOpenAi {
            "Base URL (required)".to_string()
        } else {
            "Base URL (optional, blank for default)".to_string()
        },
        placeholder: preset
            .default_base_url()
            .map(str::to_string)
            .or_else(|| Some("https://api.example.com/v1".to_string())),
        default: preset.default_base_url().map(str::to_string),
        secret: false,
        multiline: false,
    });
    if let Some(env_name) = env_detected {
        fields.push(UiNode::Text {
            text: format!("Detected {env_name} in environment (will be used automatically)."),
            link: None,
        });
    } else if preset.env_var().is_some() {
        let has_stored_key = existing_creds.api_key(preset.slug()).is_some();
        fields.push(UiNode::Input {
            id: "api_key".to_string(),
            label: if has_stored_key {
                "API Key (blank keeps existing stored key; stored with 0600 perms)".to_string()
            } else if preset.requires_api_key() {
                "API Key (stored with 0600 perms)".to_string()
            } else {
                "API Key (optional)".to_string()
            },
            placeholder: Some("sk-...".to_string()),
            default: None,
            secret: true,
            multiline: false,
        });
    }
    fields.push(UiNode::Input {
        id: "model".to_string(),
        label: "Default model".to_string(),
        placeholder: None,
        default: Some(preset.default_model().to_string()),
        secret: false,
        multiline: false,
    });
    if preset == OnboardingProviderPreset::CustomOpenAi {
        fields.push(UiNode::Input {
            id: "context_window".to_string(),
            label: "Context window override (tokens, optional)".to_string(),
            placeholder: Some("e.g. 128000 (affects compaction threshold)".to_string()),
            default: None,
            secret: false,
            multiline: false,
        });
    }

    let step2 = UiDocument {
        title: Some(format!("Loom Setup (2/2) — {}", preset.slug())),
        body: vec![UiNode::Form {
            fields,
            submit_label: Some("Check & Save".to_string()),
        }],
        actions: Vec::new(),
    };
    let handle2 = broker
        .show(ExtensionUiRequest {
            session_id: session_id.clone(),
            extension: SETUP_EXTENSION_ID.to_string(),
            generation: 1,
            document: step2,
        })
        .await?;
    let resp2 = broker.wait(&handle2).await?;
    if resp2.action == ExtensionUiAction::Cancelled {
        return Ok(CommandExecutionOutcome::new("setup cancelled"));
    }

    let model = string_value(&resp2.values, "model")
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| preset.default_model().to_string());
    let raw_base_url = string_value(&resp2.values, "base_url");
    let base_url = validate_setup_base_url(preset, raw_base_url.as_deref())?;
    let raw_context_window = string_value(&resp2.values, "context_window");
    let context_window = if preset == OnboardingProviderPreset::CustomOpenAi {
        parse_setup_context_window(raw_context_window.as_deref())?
    } else {
        None
    };
    let entered_key = string_value(&resp2.values, "api_key")
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    let effective_key = entered_key
        .clone()
        .or_else(|| env_detected.and_then(env_lookup))
        .or_else(|| existing_creds.api_key(preset.slug()).map(str::to_string));

    // Step 3: single-attempt connectivity probe before saving.
    let probe = probe_provider_connection(
        preset,
        &model,
        base_url.as_deref(),
        effective_key.as_deref(),
    )
    .await;
    if !probe.is_ok() && !matches!(probe, ProbeOutcome::Skipped { .. }) {
        let confirm_doc = UiDocument {
            title: Some("Connectivity Check Failed".to_string()),
            body: vec![
                UiNode::Text {
                    text: probe.summary(),
                    link: None,
                },
                UiNode::Confirm {
                    id: "save_anyway".to_string(),
                    label: "Save configuration anyway?".to_string(),
                    default: Some(false),
                },
            ],
            actions: Vec::new(),
        };
        let handle3 = broker
            .show(ExtensionUiRequest {
                session_id,
                extension: SETUP_EXTENSION_ID.to_string(),
                generation: 1,
                document: confirm_doc,
            })
            .await?;
        let resp3 = broker.wait(&handle3).await?;
        let save_anyway = resp3
            .values
            .get("save_anyway")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if resp3.action == ExtensionUiAction::Cancelled || !save_anyway {
            return Ok(CommandExecutionOutcome::new(format!(
                "setup cancelled ({})",
                probe.summary()
            )));
        }
    }

    if let Some(key) = entered_key
        && let Some(creds_path) = creds_path
    {
        existing_creds.set_api_key(preset.slug(), key);
        existing_creds.save_to(&creds_path)?;
    }

    apply_provider_selection_to_config(
        &config_path,
        preset,
        &model,
        base_url.as_deref(),
        context_window,
    )?;

    if let Some(state_path) = state_path {
        existing_state.mark_onboarding_complete();
        existing_state.save_to(&state_path)?;
    }

    let mut next_runtime = ctx.config().clone();
    apply_provider_selection_to_runtime_config(
        &mut next_runtime,
        preset,
        &model,
        base_url.as_deref(),
        context_window,
    );
    let apply_result = ctx.session_mut().apply_runtime_config(next_runtime);
    let message = match apply_result {
        Ok(()) if ctx.session().has_provider_override() => format!(
            "saved provider `{}` (model `{model}`) — {}\nconfig updated; active session keeps its explicit provider override.",
            preset.slug(),
            probe.summary()
        ),
        Ok(()) => format!(
            "saved provider `{}` (model `{model}`) — {}\napplied live; ready to send messages.",
            preset.slug(),
            probe.summary()
        ),
        Err(error) => format!(
            "saved provider `{}` (model `{model}`) — {}\nlive apply failed: {error}",
            preset.slug(),
            probe.summary()
        ),
    };
    Ok(CommandExecutionOutcome::new(message))
}

fn string_value(values: &BTreeMap<String, serde_json::Value>, key: &str) -> Option<String> {
    values.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

pub(crate) fn format_setup_status(
    workspace: Option<&Path>,
    config_dir: Option<&Path>,
) -> Result<String, LoomError> {
    format_setup_status_with_env(workspace, config_dir, &|key| std::env::var(key).ok(), None)
}

pub(crate) fn format_setup_status_with_env(
    workspace: Option<&Path>,
    config_dir: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    live_trusted: Option<bool>,
) -> Result<String, LoomError> {
    let effective_config_dir = config_dir
        .map(Path::to_path_buf)
        .or_else(default_config_dir);
    let config = match (workspace, effective_config_dir.as_deref()) {
        (Some(ws), Some(dir)) => Config::load_with_config_dir(ws, dir)?,
        (Some(ws), None) => Config::load(ws)?,
        (None, Some(dir)) => Config::load_paths(None, Some(&dir.join("config.toml")))?,
        (None, None) => Config::load_paths(None, Config::user_config_path().as_deref())?,
    };
    let creds = effective_config_dir
        .as_deref()
        .map(|dir| CredentialsFile::load_from(&dir.join(CREDENTIALS_FILE_NAME)))
        .transpose()?
        .unwrap_or_default();
    let state = effective_config_dir
        .as_deref()
        .map(|dir| OnboardingState::load_from(&dir.join(STATE_FILE_NAME)))
        .transpose()?
        .unwrap_or_default();

    let readiness = detect_provider_readiness(&config, env, &creds);
    let provider_line = match readiness {
        ProviderReadiness::Ready { provider, source } => {
            let via = match source {
                CredentialSource::Env(name) => format!("env:{name}"),
                CredentialSource::CredentialsFile => "credentials.toml".to_string(),
            };
            format!("provider: ready ({provider}, via {via})")
        }
        ProviderReadiness::Missing => "provider: missing (run /setup or `loom setup`)".to_string(),
    };
    let catalog = build_catalog(&config);
    let model = resolve_model_with_env(&config, &catalog, env)
        .map(|resolved| resolved.model)
        .unwrap_or_else(|_| {
            config
                .model
                .clone()
                .unwrap_or_else(|| DEFAULT_MODEL.to_string())
        });
    let model_line = format!("model: {model}");
    let onboarding_line = if state.is_onboarding_complete() {
        "onboarding: complete"
    } else {
        "onboarding: pending"
    };
    let trust_line =
        format_workspace_trust_line(workspace, effective_config_dir.as_deref(), live_trusted);
    Ok(format!(
        "{provider_line}\n{model_line}\n{onboarding_line}\n{trust_line}"
    ))
}

fn format_workspace_trust_line(
    workspace: Option<&Path>,
    config_dir: Option<&Path>,
    live_trusted: Option<bool>,
) -> String {
    let Some(workspace) = workspace else {
        return "trust: unknown (no workspace)".to_string();
    };
    let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    if let Some(dir) = config_dir {
        let user_config_trusted = Config::load_file(&dir.join("config.toml"))
            .ok()
            .flatten()
            .is_some_and(|cfg| cfg.trust_project);
        if user_config_trusted {
            return if live_trusted == Some(false) {
                "trust: untrusted (session only; config.toml grants trust)".to_string()
            } else {
                "trust: trusted (config)".to_string()
            };
        }
        if let Some(store) = default_trust_store(Some(dir)) {
            match store.get_entry(&canonical_ws) {
                Ok(Some(TrustEntry {
                    path,
                    trusted: true,
                })) => {
                    if live_trusted == Some(false) {
                        return if path == canonical_ws {
                            "trust: untrusted (session only; trusted on disk)".to_string()
                        } else {
                            format!(
                                "trust: untrusted (session only; {} trusted on disk)",
                                path.display()
                            )
                        };
                    }
                    return if path == canonical_ws {
                        "trust: trusted".to_string()
                    } else {
                        format!("trust: trusted via {}", path.display())
                    };
                }
                Ok(Some(TrustEntry {
                    path,
                    trusted: false,
                })) => {
                    if live_trusted == Some(true) {
                        return "trust: trusted (session only)".to_string();
                    }
                    return if path == canonical_ws {
                        "trust: untrusted (denied)".to_string()
                    } else {
                        format!("trust: untrusted (denied via {})", path.display())
                    };
                }
                Ok(None) => {
                    if live_trusted == Some(true) {
                        return "trust: trusted (session only)".to_string();
                    }
                }
                Err(error) => {
                    if live_trusted == Some(true) {
                        return format!(
                            "trust: trusted (session only; error reading trust.json: {error})"
                        );
                    }
                    return format!("trust: untrusted (error reading trust.json: {error})");
                }
            }
        }
    } else if live_trusted == Some(true) {
        return "trust: trusted (session only)".to_string();
    }
    let inventory = scan_project_trust_inventory(workspace);
    if inventory.has_any() {
        format!("trust: untrusted ({})", inventory.summary())
    } else {
        "trust: no project resources".to_string()
    }
}
