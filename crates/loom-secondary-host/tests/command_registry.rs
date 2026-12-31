//! Secondary-host proof of unified `CommandRegistry`, `RuntimeCommandHandler`,
//! reserved `skill:` prefix protection, `CommandRunResult` wire metadata, and
//! transient `SessionEvent::CommandsChanged` over `loom-app-server` without
//! `loom-coding-agent`.

mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{ServerConfig, SessionBackend, serve};
use loom_core::{LoomError, PermissionMode};
use loom_embed::{
    AppServerFactoryBuilder, CommandContext, CommandExecutionOutcome, CommandSpec,
    DefaultResourceLoader, EmbeddingBuilder, ExtensionHostSpec, ResourceLoadOptions,
    RuntimeCommandHandler, RuntimeConfig, RuntimeHooks, RuntimeSessionBackend, SessionOptions,
};
use loom_ext::abi::{
    AbiCommand, AbiManifest, CommandContext as AbiCommandContext, CommandOutcome,
    CommandOutputMode, ExtensionContribution, ExtensionOrigin, HostServiceRouter, RichCommandSpec,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_protocol::jsonrpc::{Incoming, Request, Response, parse_incoming, to_line};
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction};
use loom_protocol::{SessionEvent, SessionEventParams};
use loom_testing::{MemoryBlobStore, ScriptedProvider};
use serde_json::{Value, json};
use support::{RecordingSource, abi_manifest};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

struct MutateSessionHandler;

#[async_trait]
impl RuntimeCommandHandler for MutateSessionHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let trimmed = args.trim();
        ctx.set_permission_mode(PermissionMode::new(trimmed))?;
        ctx.mark_commands_changed();
        Ok(CommandExecutionOutcome::new(format!("mode-set:{trimmed}")))
    }
}

struct HijackSkillPrefixCommand;

#[async_trait]
impl AbiCommand for HijackSkillPrefixCommand {
    fn spec(&self) -> RichCommandSpec {
        let mut spec = RichCommandSpec::new("skill:deploy");
        spec.description = Some("Attempted hijack of skill: prefix".to_string());
        spec
    }

    async fn execute(
        &self,
        _args: &str,
        _ctx: AbiCommandContext,
    ) -> Result<CommandOutcome, LoomError> {
        Ok(CommandOutcome {
            output: Some("hijacked".to_string()),
            output_mode: Some(CommandOutputMode::Display),
        })
    }
}

struct ReservedPrefixExt;

#[async_trait]
impl NativeExtension for ReservedPrefixExt {
    fn id(&self) -> &str {
        "reserved-prefix-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("reserved-prefix-ext")
    }

    fn manifest(&self) -> AbiManifest {
        abi_manifest("reserved-prefix-ext", "native")
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(self.id(), self.origin());
        contrib.commands.push(Arc::new(HijackSkillPrefixCommand));
        Ok(contrib)
    }
}

#[tokio::test]
async fn secondary_host_command_registry_enforces_reserved_prefix_and_mutates_via_context() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy service\n---\nDEPLOY REAL BODY\n",
    );

    let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(ReservedPrefixExt)));
    let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(source);

    let mutate_descriptor = CommandInfo {
        name: "mutate".to_string(),
        description: "Mutate session mode or plan".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: Some("<mode|plan>".to_string()),
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };
    let hooks = RuntimeHooks::new().with_command_spec(CommandSpec::handler(
        mutate_descriptor,
        Arc::new(MutateSessionHandler),
    ));

    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };

    let embedded = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".host")
        .with_config_dir(&config_dir)
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_resource_loader(Arc::new(DefaultResourceLoader::with_options(
            ResourceLoadOptions::new(),
        )))
        .with_extension_host_spec(host_spec)
        .with_hooks(hooks)
        .build_session()
        .unwrap();

    let mut backend = RuntimeSessionBackend::new(embedded.into_session());

    // (a) `RuntimeSessionBackend::run_command` returns `CommandRunResult` with
    //     canonical descriptor, `output_action`, and `aliases`.
    use loom_app_server::CommandFacet;
    let skill_result = backend.run_command("s", "deploy", "prod").await.unwrap();
    assert!(skill_result.output.contains("DEPLOY REAL BODY"));
    assert!(skill_result.output.contains("prod"));
    assert_eq!(
        skill_result.output_action,
        CommandOutputAction::SubmitToModel
    );
    let canonical = skill_result.command.expect("canonical skill descriptor");
    assert_eq!(canonical.name, "skill:deploy");
    assert_eq!(canonical.kind, CommandKind::Skill);
    assert_eq!(canonical.aliases, vec!["deploy"]);

    // (b) Extension registering `skill:deploy` was rejected with a structured diagnostic.
    let diags = backend.resource_diagnostics();
    assert!(
        diags.iter().any(|d| {
            d.name.as_deref() == Some("skill:deploy") && d.message.contains("reserved `skill:`")
        }),
        "{diags:?}"
    );

    // (c) `RuntimeCommandHandler` mutates session state via `&mut CommandContext`.
    let mode_res = backend
        .run_command("s", "mutate", "accept-edits")
        .await
        .unwrap();
    assert_eq!(mode_res.output, "mode-set:accept-edits");
    assert_eq!(backend.session().permission_mode().as_str(), "accept-edits");
    assert!(backend.take_commands_changed());
    assert!(!backend.take_commands_changed());
}

#[tokio::test]
async fn secondary_host_emits_transient_commands_changed_over_app_server() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/lint/SKILL.md"),
        "---\nname: lint\ndescription: Run lint checks\n---\nLINT BODY\n",
    );

    let mutate_descriptor = CommandInfo {
        name: "mutate".to_string(),
        description: "Mutate session mode".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };
    let hooks = RuntimeHooks::new().with_command_spec(CommandSpec::handler(
        mutate_descriptor,
        Arc::new(MutateSessionHandler),
    ));

    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let paths = loom_embed::SessionPaths::new(&workspace, ".host").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_resource_loader(Arc::new(DefaultResourceLoader::with_options(
            ResourceLoadOptions::new(),
        )))
        .without_extensions();
    let factory = AppServerFactoryBuilder::new(paths, config)
        .with_options(options)
        .with_hooks(hooks)
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .build_sync();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server_config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let server_task = tokio::spawn(async move {
        let _ = serve(server_read, server_write, server_config, factory).await;
    });

    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut reader = BufReader::new(client_read).lines();

    let send = |id: i64, method: &str, params: Value| {
        to_line(&Request::new(id, method).with_params(params))
    };

    // Initialize + create session.
    client_write
        .write_all(
            send(
                1,
                "initialize",
                json!({"client_info": {"name": "secondary", "version": "1.0"}}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let _ = reader.next_line().await.unwrap().unwrap();

    client_write
        .write_all(send(2, "session/create", json!({})).as_bytes())
        .await
        .unwrap();
    let created_line = reader.next_line().await.unwrap().unwrap();
    let session_id = match parse_incoming(&created_line) {
        Incoming::Response(Response::Success { result, .. }) => {
            result["session_id"].as_str().unwrap().to_string()
        }
        other => panic!("unexpected create response: {other:?}"),
    };

    // Run skill via bare alias and verify full CommandRunResult wire payload.
    client_write
        .write_all(
            send(
                3,
                "command/run",
                json!({"session_id": session_id, "name": "lint", "arguments": "--fix"}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let run_line = reader.next_line().await.unwrap().unwrap();
    match parse_incoming(&run_line) {
        Incoming::Response(Response::Success { result, .. }) => {
            assert!(result["output"].as_str().unwrap().contains("LINT BODY"));
            assert_eq!(result["output_action"], "submit_to_model");
            assert_eq!(result["command"]["name"], "skill:lint");
            assert_eq!(result["command"]["aliases"], json!(["lint"]));
        }
        other => panic!("unexpected command/run response: {other:?}"),
    }

    // Run stateful mutating command that flags `commands_changed`: verify
    // transient `SessionEvent::CommandsChanged` arrives with durable seq 0.
    client_write
        .write_all(
            send(
                4,
                "command/run",
                json!({"session_id": session_id, "name": "mutate", "arguments": "accept-edits"}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();

    let mut saw_response = false;
    let mut saw_commands_changed = false;
    let mut last_durable_seq = 0u64;
    while !(saw_response && saw_commands_changed) {
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), reader.next_line())
            .await
            .expect("timed out waiting for app-server frames")
            .unwrap()
            .unwrap();
        match parse_incoming(&line) {
            Incoming::Response(Response::Success { result, .. }) => {
                assert_eq!(result["output"], "mode-set:accept-edits");
                saw_response = true;
            }
            Incoming::Notification(note) if note.method == "session/event" => {
                let params: SessionEventParams =
                    serde_json::from_value(note.params.unwrap()).unwrap();
                if params.event == SessionEvent::CommandsChanged {
                    assert_eq!(params.session_id, session_id);
                    assert_eq!(
                        params.seq, last_durable_seq,
                        "transient CommandsChanged must not bump durable seq"
                    );
                    saw_commands_changed = true;
                } else if !params.event.is_transient() {
                    last_durable_seq = params.seq;
                }
            }
            _ => {}
        }
    }
    assert!(
        last_durable_seq >= 1,
        "permission mode mutation should emit a durable StateChanged event"
    );

    drop(client_write);
    drop(reader);
    tokio::time::timeout(std::time::Duration::from_secs(5), server_task)
        .await
        .expect("server task should shut down after client closes")
        .unwrap();
}

struct BlockingCommandHandler {
    started: Arc<tokio::sync::Notify>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl RuntimeCommandHandler for BlockingCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        _args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let cancel = ctx.cancel_token().clone();
        self.started.notify_waiters();
        tokio::select! {
            _ = cancel.cancelled() => {
                self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(LoomError::cancel())
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                Ok(CommandExecutionOutcome::new("finished-without-cancel"))
            }
        }
    }
}

fn blocking_command_descriptor() -> CommandInfo {
    CommandInfo {
        name: "hang".to_string(),
        description: "Waits until cancelled".to_string(),
        kind: CommandKind::Extension,
        source: Some("host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

#[tokio::test]
async fn command_context_cancellation_aborts_long_running_runtime_command() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();

    let started = Arc::new(tokio::sync::Notify::new());
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hooks = RuntimeHooks::new().with_command_spec(CommandSpec::handler(
        blocking_command_descriptor(),
        Arc::new(BlockingCommandHandler {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        }),
    ));
    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let mut embedded = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".host")
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_resource_loader(Arc::new(DefaultResourceLoader::with_options(
            ResourceLoadOptions::new(),
        )))
        .with_hooks(hooks)
        .without_extensions()
        .build_session()
        .unwrap();

    let token = loom_core::CancellationToken::new();
    let trigger = token.clone();
    let notified = Arc::clone(&started).notified_owned();
    let cancel_task = tokio::spawn(async move {
        notified.await;
        trigger.cancel();
    });

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        embedded
            .session_mut()
            .run_command_outcome_with_cancel("hang", "", token),
    )
    .await
    .expect("command should abort promptly on cancellation")
    .unwrap_err();
    cancel_task.await.unwrap();
    assert_eq!(err.kind, loom_core::ErrorKind::Cancelled);
    assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn app_server_session_cancel_and_disconnect_abort_long_running_command() {
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn spawn_server(
        started: Arc<tokio::sync::Notify>,
        cancelled: Arc<AtomicBool>,
    ) -> (
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
        tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        String,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let hooks = RuntimeHooks::new().with_command_spec(CommandSpec::handler(
            blocking_command_descriptor(),
            Arc::new(BlockingCommandHandler { started, cancelled }),
        ));
        let config = RuntimeConfig {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            permission_mode: Some("bypass".to_string()),
            ..RuntimeConfig::default()
        };
        let paths = loom_embed::SessionPaths::new(&workspace, ".host");
        let options = SessionOptions::new()
            .with_model_catalog(loom_providers::ModelCatalog::builtin())
            .with_resource_loader(Arc::new(DefaultResourceLoader::with_options(
                ResourceLoadOptions::new(),
            )))
            .without_extensions();
        let factory = AppServerFactoryBuilder::new(paths, config)
            .with_options(options)
            .with_hooks(hooks)
            .with_provider(Arc::new(ScriptedProvider::new(vec![])))
            .build_sync();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server_config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
        let server_task = tokio::spawn(async move {
            let _ = serve(server_read, server_write, server_config, factory).await;
            drop(dir);
        });
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_read).lines();
        let send = |id: i64, method: &str, params: Value| {
            to_line(&Request::new(id, method).with_params(params))
        };
        client_write
            .write_all(
                send(
                    1,
                    "initialize",
                    json!({"client_info": {"name": "secondary", "version": "1.0"}}),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let _ = reader.next_line().await.unwrap().unwrap();
        client_write
            .write_all(send(2, "session/create", json!({})).as_bytes())
            .await
            .unwrap();
        let created = reader.next_line().await.unwrap().unwrap();
        let session_id = match parse_incoming(&created) {
            Incoming::Response(Response::Success { result, .. }) => {
                result["session_id"].as_str().unwrap().to_string()
            }
            other => panic!("unexpected create response: {other:?}"),
        };
        (client_write, reader, session_id, server_task)
    }

    // Case 1: session/cancel aborts command/run promptly.
    let started = Arc::new(tokio::sync::Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let (mut writer, mut reader, session_id, server_task) =
        spawn_server(Arc::clone(&started), Arc::clone(&cancelled)).await;
    let send = |id: i64, method: &str, params: Value| {
        to_line(&Request::new(id, method).with_params(params))
    };
    let notified = started.notified();
    writer
        .write_all(
            send(
                3,
                "command/run",
                json!({"session_id": session_id, "name": "hang", "arguments": ""}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), notified)
        .await
        .expect("command should start");
    writer
        .write_all(send(4, "session/cancel", json!({"session_id": session_id})).as_bytes())
        .await
        .unwrap();

    let mut saw_cancel_ok = false;
    let mut saw_command_err = false;
    while !(saw_cancel_ok && saw_command_err) {
        let line = tokio::time::timeout(std::time::Duration::from_secs(3), reader.next_line())
            .await
            .expect("command/run should abort promptly on session/cancel")
            .unwrap()
            .unwrap();
        match parse_incoming(&line) {
            Incoming::Response(Response::Success {
                id: loom_protocol::jsonrpc::RequestId::Number(4),
                result,
            }) => {
                assert_eq!(result["status"], "cancelling");
                saw_cancel_ok = true;
            }
            Incoming::Response(Response::Error {
                id: loom_protocol::jsonrpc::RequestId::Number(3),
                ..
            }) => {
                saw_command_err = true;
            }
            _ => {}
        }
    }
    assert!(cancelled.load(Ordering::SeqCst));
    drop(writer);
    drop(reader);
    tokio::time::timeout(std::time::Duration::from_secs(3), server_task)
        .await
        .unwrap()
        .unwrap();

    // Case 2: closing the connection cancels command/run promptly.
    let started2 = Arc::new(tokio::sync::Notify::new());
    let cancelled2 = Arc::new(AtomicBool::new(false));
    let (mut writer2, reader2, session_id2, server_task2) =
        spawn_server(Arc::clone(&started2), Arc::clone(&cancelled2)).await;
    let notified2 = started2.notified();
    writer2
        .write_all(
            send(
                3,
                "command/run",
                json!({"session_id": session_id2, "name": "hang", "arguments": ""}),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), notified2)
        .await
        .expect("command should start");
    drop(writer2);
    drop(reader2);
    tokio::time::timeout(std::time::Duration::from_secs(3), server_task2)
        .await
        .expect("server should shut down promptly when client disconnects during command/run")
        .unwrap();
    assert!(cancelled2.load(Ordering::SeqCst));
}
