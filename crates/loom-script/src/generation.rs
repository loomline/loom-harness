//! Generation construction and per-generation metadata assembly.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use loom_ext::{
    ExecutionScope, ExtensionError as LoomExtensionError, ExtensionHost as LoomExtensionHost,
    ExtensionSnapshot, RegisteredCommand, RegisteredSkill, RegisteredTemplate,
};

use crate::actor::{ActorHandle, spawn_actor};
use crate::bus::LuaBusHandler;
use crate::command::LuaCommand;
use crate::hook::{HookRegistration, LuaEventHandler, LuaHook};
use crate::manifest::{LoadPlanItem, PlannedExtension};
use crate::middleware::LuaMiddleware;
use crate::provider::LuaProvider;
use crate::registrations::{MiddlewareRegistration, RegistrationDescriptor, ToolRegistration};
use crate::session_mutation::LuaSessionMutationHandler;
use crate::set::ScopedExtensionSource;
use crate::settled::LuaSettledHandler;
use crate::tool::LuaTool;
use crate::{ExtensionError, ExtensionInfo};

pub(crate) struct BuiltGeneration {
    pub(crate) snapshot: ExtensionSnapshot,
    pub(crate) actor: Option<ActorHandle>,
    pub(crate) metadata: Vec<ExtensionInfo>,
    pub(crate) load_errors: Vec<ExtensionError>,
    pub(crate) sources: Vec<ScopedExtensionSource>,
    pub(crate) bus_subscriptions: usize,
}

/// Derives stable metadata for a load error detected before a script could be
/// planned (manifest parse or validation failure). The name falls back to the
/// package directory or script file stem so failed extensions still appear in
/// `extension/list` with their error.
pub(crate) fn failed_extension_info(error: &ExtensionError) -> ExtensionInfo {
    let source = Path::new(&error.source);
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("extension");
    let name = if source.file_name().and_then(|name| name.to_str()) == Some("manifest.toml") {
        source
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or(stem)
            .to_string()
    } else if source.extension().and_then(|ext| ext.to_str()) == Some("lua") {
        stem.to_string()
    } else {
        error.source.clone()
    };
    ExtensionInfo {
        id: name.clone(),
        name,
        version: String::new(),
        source: error.source.clone(),
        api_version: None,
        capabilities: Vec::new(),
        errors: vec![error.clone()],
    }
}

pub(crate) fn build_generation(
    loom_host: &LoomExtensionHost,
    workspace: &Path,
    config_dir: Option<&Path>,
    plan: Vec<LoadPlanItem>,
    callback_timeout: Duration,
    scope: Option<ExecutionScope>,
    model_catalog: Option<serde_json::Value>,
) -> BuiltGeneration {
    let mut builder = loom_host.begin_generation();
    builder.set_scope(scope);
    let generation = builder.generation();
    let mut load_errors = Vec::new();
    let mut metadata = Vec::new();
    let mut sources: Vec<ScopedExtensionSource> = Vec::new();
    let mut bus_subscriptions = 0usize;
    let actor = match spawn_actor(
        generation,
        workspace.to_path_buf(),
        config_dir.map(Path::to_path_buf),
        callback_timeout,
        model_catalog,
    ) {
        Ok(actor) => Some(actor),
        Err(error) => {
            let message = format!("failed to initialize scripting runtime: {error}");
            load_errors.push(ExtensionError {
                source: "loom".to_string(),
                message: message.clone(),
            });
            builder.record_error(LoomExtensionError::new(message));
            None
        }
    };

    for item in plan {
        match item {
            LoadPlanItem::Error(error) => {
                builder.record_error(LoomExtensionError::new(format!(
                    "{}: {}",
                    error.source, error.message
                )));
                metadata.push(failed_extension_info(&error));
                load_errors.push(error);
            }
            LoadPlanItem::Extension(planned) => {
                let PlannedExtension {
                    id,
                    manifest,
                    entry_path,
                    source,
                    ..
                } = planned;
                let Some(actor_ref) = actor.as_ref() else {
                    let error = ExtensionError {
                        source: source.clone(),
                        message: "scripting runtime unavailable".to_string(),
                    };
                    load_errors.push(error.clone());
                    metadata.push(ExtensionInfo {
                        id,
                        name: manifest.name,
                        version: manifest.version,
                        source,
                        api_version: manifest.api_version,
                        capabilities: manifest.requires,
                        errors: vec![error],
                    });
                    continue;
                };
                let mut api = match builder.begin_extension(id.clone(), manifest.clone()) {
                    Ok(api) => api,
                    Err(error) => {
                        let message = error.message;
                        let error = ExtensionError {
                            source: source.clone(),
                            message: message.clone(),
                        };
                        load_errors.push(error.clone());
                        builder
                            .record_error(LoomExtensionError::for_extension(id.clone(), message));
                        metadata.push(ExtensionInfo {
                            id,
                            name: manifest.name,
                            version: manifest.version,
                            source,
                            api_version: manifest.api_version,
                            capabilities: manifest.requires,
                            errors: vec![error],
                        });
                        continue;
                    }
                };
                let context = api.context().clone();
                let capabilities = context.capabilities().tokens().as_slice().to_vec();
                let mut ext_errors: Vec<ExtensionError> = Vec::new();
                let script = match std::fs::read_to_string(&entry_path) {
                    Ok(script) => script,
                    Err(error) => {
                        let error = ExtensionError {
                            source: source.clone(),
                            message: format!("failed to read script: {error}"),
                        };
                        drop(api);
                        builder.record_error(LoomExtensionError::for_extension(
                            id.clone(),
                            error.message.clone(),
                        ));
                        metadata.push(ExtensionInfo {
                            id,
                            name: manifest.name,
                            version: manifest.version,
                            source,
                            api_version: manifest.api_version,
                            capabilities,
                            errors: vec![error.clone()],
                        });
                        load_errors.push(error);
                        continue;
                    }
                };
                let outcome =
                    actor_ref.execute_script_blocking(context.clone(), source.clone(), script);
                let mut descriptors = Vec::new();
                let mut script_errors: Vec<ExtensionError> = Vec::new();
                match outcome {
                    Ok(outcome) => {
                        if let Some(message) = outcome.error {
                            script_errors.push(ExtensionError {
                                source: source.clone(),
                                message,
                            });
                        } else {
                            descriptors = outcome.registrations;
                        }
                    }
                    Err(message) => script_errors.push(ExtensionError {
                        source: source.clone(),
                        message,
                    }),
                }

                let mut registration_errors: Vec<ExtensionError> = Vec::new();
                let mut hook_regs: Vec<HookRegistration> = Vec::new();
                let mut source_tools: Vec<ToolRegistration> = Vec::new();
                let mut source_hooks: Vec<HookRegistration> = Vec::new();
                let mut source_middlewares: Vec<MiddlewareRegistration> = Vec::new();
                for descriptor in descriptors {
                    match descriptor {
                        RegistrationDescriptor::Tool(registration) => {
                            let tool = Arc::new(LuaTool {
                                actor: actor_ref.clone(),
                                context: context.clone(),
                                name: registration.name.clone(),
                                description: registration.description.clone(),
                                parameters: registration.parameters.clone(),
                                callback_key: registration.callback_key.clone(),
                                execution_mode: registration.execution_mode,
                                timeout: registration.timeout,
                                read_only: registration.read_only,
                                scope: registration.scope,
                                exposure: registration.exposure,
                                namespace: registration.namespace.clone(),
                                default_active: registration.default_active,
                                annotations: registration.annotations.clone(),
                            });
                            match api.register_tool(tool) {
                                Ok(_) => source_tools.push(registration),
                                Err(error) => registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                }),
                            }
                        }
                        RegistrationDescriptor::Hook {
                            event,
                            event_name,
                            callback_key,
                        } => hook_regs.push(HookRegistration {
                            event,
                            event_name,
                            callback_key,
                        }),
                        RegistrationDescriptor::Event {
                            kind,
                            event_name,
                            callback_key,
                        } => {
                            let handler = Arc::new(LuaEventHandler {
                                actor: actor_ref.clone(),
                                event_name,
                                callback_key,
                            });
                            if let Err(error) = api.on(kind, handler) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Settled { callback_key } => {
                            let handler = Arc::new(LuaSettledHandler {
                                actor: actor_ref.clone(),
                                callback_key,
                            });
                            if let Err(error) = api.on_settled(handler) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Middleware(registration) => {
                            let middleware = Arc::new(LuaMiddleware {
                                actor: actor_ref.clone(),
                                context: context.clone(),
                                name: registration.name.clone(),
                                callbacks: registration.callbacks.clone(),
                            });
                            match api.register_middleware(middleware) {
                                Ok(_) => source_middlewares.push(registration),
                                Err(error) => registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                }),
                            }
                        }
                        RegistrationDescriptor::Command {
                            name,
                            description,
                            callback_key,
                        } => {
                            let handler = Arc::new(LuaCommand {
                                actor: actor_ref.clone(),
                                name: name.clone(),
                                callback_key,
                            });
                            let command = RegisteredCommand::new(name, description, handler);
                            if let Err(error) = api.register_command(command) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Provider { name, callback_key } => {
                            let provider = Arc::new(LuaProvider {
                                actor: actor_ref.clone(),
                                context: context.clone(),
                                name,
                                callback_key,
                            });
                            if let Err(error) = api.register_provider(provider) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Skill {
                            name,
                            description,
                            instructions,
                        } => {
                            let skill = RegisteredSkill::new(name, description, instructions);
                            if let Err(error) = api.register_skill(skill) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Template {
                            name,
                            description,
                            template,
                        } => {
                            let template = RegisteredTemplate::new(name, description, template);
                            if let Err(error) = api.register_template(template) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Subagent { definition } => {
                            if let Err(error) =
                                loom_subagent::register_subagent(&mut api, definition)
                            {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::SessionMutation {
                            hook,
                            event_name,
                            callback_key,
                        } => {
                            let handler = Arc::new(LuaSessionMutationHandler {
                                actor: actor_ref.clone(),
                                hook,
                                event_name: event_name.clone(),
                                callback_key,
                            });
                            if let Err(error) = api.on_session_mutation(handler) {
                                registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                });
                            }
                        }
                        RegistrationDescriptor::Bus {
                            topic,
                            callback_key,
                        } => {
                            let handler = Arc::new(LuaBusHandler {
                                actor: actor_ref.clone(),
                                topic: topic.clone(),
                                callback_key,
                            });
                            match api.subscribe_bus(topic, handler) {
                                Ok(_) => bus_subscriptions += 1,
                                Err(error) => registration_errors.push(ExtensionError {
                                    source: source.clone(),
                                    message: error.message,
                                }),
                            }
                        }
                    }
                }
                if !hook_regs.is_empty() {
                    let hook = Arc::new(LuaHook {
                        actor: actor_ref.clone(),
                        context: context.clone(),
                        hooks: hook_regs.clone(),
                    });
                    match api.register_hook(hook) {
                        Ok(_) => source_hooks = hook_regs,
                        Err(error) => registration_errors.push(ExtensionError {
                            source: source.clone(),
                            message: error.message,
                        }),
                    }
                }
                drop(api);
                if !source_tools.is_empty()
                    || !source_hooks.is_empty()
                    || !source_middlewares.is_empty()
                {
                    sources.push(ScopedExtensionSource {
                        actor: actor_ref.clone(),
                        context: context.clone(),
                        tools: source_tools,
                        hooks: source_hooks,
                        middlewares: source_middlewares,
                    });
                }

                for error in script_errors.into_iter().chain(registration_errors) {
                    load_errors.push(error.clone());
                    ext_errors.push(error.clone());
                    builder
                        .record_error(LoomExtensionError::for_extension(id.clone(), error.message));
                }
                metadata.push(ExtensionInfo {
                    id,
                    name: manifest.name,
                    version: manifest.version,
                    source,
                    api_version: manifest.api_version,
                    capabilities,
                    errors: ext_errors,
                });
            }
        }
    }

    // Publication belongs to the host so preview and live generation builds
    // share one side-effect-free construction path. The caller owns the
    // finished snapshot and either publishes it or drops it with the actor.
    let snapshot = builder.finish();
    BuiltGeneration {
        snapshot,
        actor,
        metadata,
        load_errors,
        sources,
        bus_subscriptions,
    }
}
