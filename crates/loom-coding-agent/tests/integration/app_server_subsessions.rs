//! Integration tests for Slice 3b coding-agent app-server subsession wiring:
//! single-owner child sessions, `session/list` live filtering + `active_work`,
//! `session/create` & `session/fork` `profile`, lock-free `trigger/list`,
//! `/agents` command action, and approval bubbling with `approved_always` clamping.

use crate::app_server_support;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::app_server_support::{Client, ServerHandle, test_config, text_prompt};
use loom_app_server::{BackendFactory, ServerConfig, SessionOwnershipRegistry, serve};
use loom_coding_agent::app_server::{SubagentHostRegistry, app_server_factory_with_registry};
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{Config, workspace_layout};
use loom_coding_agent::session::{SessionOptions, sessions_dir};
use loom_core::{
    ContentBlock, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream, Role, StopReason,
};
use loom_protocol::SessionEvent;
use loom_protocol::methods;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, SubagentDefinition};
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Clone)]
struct RecordingProvider {
    turns: Arc<Mutex<VecDeque<Vec<ModelEvent>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    on_stream: Option<Arc<Notify>>,
    gate: Option<Arc<Notify>>,
}

impl RecordingProvider {
    fn new(turns: Vec<Vec<ModelEvent>>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
            on_stream: None,
            gate: None,
        }
    }

    fn with_gate(mut self, on_stream: Arc<Notify>, gate: Arc<Notify>) -> Self {
        self.on_stream = Some(on_stream);
        self.gate = Some(gate);
        self
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        "recording"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let events = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![ModelEvent::Message(Message::assistant_text("ok"))]);
        let on_stream = self.on_stream.clone();
        let gate = self.gate.clone();
        Box::pin(futures::stream::unfold(
            (events.into_iter(), on_stream, gate),
            |(mut iter, on_stream, gate)| async move {
                if let Some(notify) = on_stream {
                    notify.notify_one();
                }
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                iter.next().map(|event| (event, (iter, None, None)))
            },
        ))
    }
}

fn spawn_with_registry(
    workspace: &Path,
    config: Config,
    provider: Option<Arc<dyn ModelProvider>>,
    options: SessionOptions,
) -> (
    Client,
    ServerHandle,
    SubagentHostRegistry,
    Arc<dyn SessionStore>,
) {
    let layout = workspace_layout(workspace);
    let store: Arc<dyn SessionStore> = options
        .session_store
        .clone()
        .unwrap_or_else(|| Arc::new(FileSessionStore::new(sessions_dir(workspace))));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let session_list_decorator: loom_app_server::SessionListDecorator =
        Arc::new(|session, entry| {
            let parent = session.entries.iter().find_map(|e| {
                let EntryKind::Custom {
                    namespace: Some(ns),
                    data,
                } = &e.kind
                else {
                    return None;
                };
                if ns == "subagent" && data.get("child_session_id").is_none() {
                    data.get("parent_session_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                }
            });
            entry.relationship =
                parent.map(
                    |parent_session_id| loom_protocol::results::SessionRelationship {
                        parent_session_id: Some(parent_session_id),
                        kind: Some("subagent".to_string()),
                    },
                );
        });
    let server_config = ServerConfig::new(Arc::new(FileBlobStore::for_layout(&layout)))
        .with_ownership(ownership)
        .with_store(store.clone())
        .with_session_list_decorator(session_list_decorator)
        .with_live_session_decorator(registry.live_session_decorator())
        .with_trigger_provider(registry.trigger_provider());
    let mut opts = options;
    opts.session_store = Some(store.clone());
    let factory: BackendFactory = app_server_factory_with_registry(
        workspace.to_path_buf(),
        config,
        provider,
        opts,
        registry.clone(),
    );
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    (Client::new(client_io), handle, registry, store)
}

fn write_agent_md(dir: &Path, name: &str, frontmatter: &str, body: &str) {
    let agents_dir = dir.join(".agents").join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join(format!("{name}.md")),
        format!("---\n{frontmatter}\n---\n{body}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn single_owner_child_runs_narrowed_wakes_idle_and_gates_killed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(RecordingProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first-turn"))],
        vec![ModelEvent::Message(Message::assistant_text("woke-turn"))],
    ]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, store) =
        spawn_with_registry(&workspace, test_config(), Some(provider.clone()), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry
        .host_for_parent(&parent_id)
        .expect("parent host registered");

    // Spawn a narrowed read-only child with only `read` tool.
    let mut def = SubagentDefinition::named("reader");
    def.description = "reads files only".to_string();
    def.tools = Some(vec!["read".to_string()]);
    def.read_only = true;
    def.permission_mode = Some(loom_core::PermissionMode::new("dont-ask"));
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("reader")
        .with_definition(def);
    let child_handle = host
        .spawn_child_with_worktree(spec, false)
        .await
        .expect("spawn child");
    let child_id = child_handle.child_session_id;
    host.runtime().ensure_tracked_child(
        &child_id,
        loom_subagent::TrackedChildMeta::new(&parent_id, None, 1, Some("reader".to_string())),
        loom_subagent::ChildState::Idle,
        loom_subagent::ChildPhase::Finished,
    );

    // Subscribe directly to child_id and prompt (waking Idle child).
    let sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    assert_eq!(sub["snapshot"]["status"], "idle");
    assert_eq!(sub["snapshot"]["subsession"]["child_session_id"], child_id);

    client
        .call(
            methods::SESSION_PROMPT,
            text_prompt(&child_id, "inspect workspace", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event, SessionEvent::AgentEnd { .. }))
    );

    // Child must run with narrowed toolset (`read` only), never root `bash`/`write`.
    let reqs = provider.requests();
    assert!(!reqs.is_empty());
    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tool_names.contains(&"read"), "tools: {tool_names:?}");
    assert!(
        !tool_names.contains(&"bash"),
        "child must not inherit root bash: {tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"write"),
        "child must not inherit root write: {tool_names:?}"
    );

    // Second prompt wakes the now-Idle child again.
    let _ = app_server_support::wait_idle(&mut client, &child_id).await;
    client
        .call(
            methods::SESSION_PROMPT,
            text_prompt(&child_id, "second turn", "follow_up"),
        )
        .await;
    let _ = client.until_agent_end().await;
    assert_eq!(provider.requests().len(), 2);

    // Kill the child permanently.
    host.runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .expect("kill child");
    assert!(store.load(&child_id).is_ok());

    // Mutating RPCs must fail with -32003 and details.reason = "session_killed".
    for (method, params) in [
        (
            methods::SESSION_PROMPT,
            text_prompt(&child_id, "after kill", "follow_up"),
        ),
        (
            methods::SESSION_SET_MODEL,
            json!({"session_id": child_id, "model": "test-model"}),
        ),
        (methods::SESSION_COMPACT, json!({"session_id": child_id})),
    ] {
        let err = client.call_err(method, params).await;
        assert_eq!(
            err["code"], -32003,
            "expected INVALID_STATE for {method}: {err}"
        );
        assert_eq!(
            err["data"]["details"]["reason"], "session_killed",
            "expected session_killed for {method}: {err}"
        );
    }

    // Read-only RPCs remain open.
    let read = client
        .call(methods::SESSION_READ, json!({"session_id": child_id}))
        .await;
    assert_eq!(read["snapshot"]["status"], "killed");
    let history = client
        .call(methods::SESSION_HISTORY, json!({"session_id": child_id}))
        .await;
    assert!(!history["messages"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn session_list_filters_parent_and_active_work_reflects_running_subagents() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(RecordingProvider::new(vec![]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, _store) =
        spawn_with_registry(&workspace, test_config(), Some(provider), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _other_root = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry.host_for_parent(&parent_id).unwrap();

    let def = SubagentDefinition::named("worker");
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("worker")
        .with_definition(def.clone());
    let child_id = host
        .spawn_child_with_worktree(spec, false)
        .await
        .unwrap()
        .child_session_id;
    host.runtime().ensure_tracked_child(
        &child_id,
        loom_subagent::TrackedChildMeta::new(&parent_id, Some(&def), 1, Some("worker".to_string())),
        loom_subagent::ChildState::Running,
        loom_subagent::ChildPhase::Running,
    );

    let list = client
        .call(
            methods::SESSION_LIST,
            json!({"parent_session_id": parent_id}),
        )
        .await;
    let items = list["sessions"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["session_id"], child_id);
    assert_eq!(items[0]["subsession"]["state"], "running");
    assert_eq!(items[0]["subsession"]["label"], "worker");

    let snap = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": parent_id}))
        .await;
    assert_eq!(snap["snapshot"]["active_work"]["subagents"], 1);
}

#[tokio::test]
async fn create_and_fork_apply_main_agent_profile_and_reject_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    write_agent_md(
        &workspace,
        "architect",
        "name: architect\ndescription: main profile\nmainAgent: true\nreadOnly: true\ncolor: info\nthoughtLevel: high\ntools:\n  - read",
        "You are an architect.",
    );
    write_agent_md(
        &workspace,
        "helper",
        "name: helper\ndescription: subagent only\nmainAgent: false",
        "Helper only.",
    );

    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(RecordingProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("arch-reply"),
    )]]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, _registry, _store) =
        spawn_with_registry(&workspace, config, Some(provider.clone()), options);
    client.initialize().await;

    // mainAgent: true succeeds.
    let session_id = client
        .call(methods::SESSION_CREATE, json!({"profile": "architect"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let sub = client
        .call(
            methods::SESSION_SUBSCRIBE,
            json!({"session_id": session_id}),
        )
        .await;
    assert_eq!(sub["snapshot"]["info"]["metadata"]["profile"], "architect");
    assert_eq!(sub["snapshot"]["info"]["metadata"]["color"], "info");
    assert_eq!(sub["snapshot"]["info"]["thinking_level"], "high");

    client
        .call(
            methods::SESSION_PROMPT,
            text_prompt(&session_id, "design it", "follow_up"),
        )
        .await;
    let _ = client.until_agent_end().await;
    let reqs = provider.requests();
    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tool_names.contains(&"read"), "tools: {tool_names:?}");
    assert!(!tool_names.contains(&"write"), "tools: {tool_names:?}");

    // mainAgent: false and unknown fail closed.
    let _ = client
        .call_err(methods::SESSION_CREATE, json!({"profile": "helper"}))
        .await;
    let _ = client
        .call_err(
            methods::SESSION_CREATE,
            json!({"profile": "does-not-exist"}),
        )
        .await;

    // Fork with profile: succeeds for mainAgent: true, fails for helper/unknown.
    let _ = app_server_support::wait_idle(&mut client, &session_id).await;
    let root_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call_err(
            methods::SESSION_FORK,
            json!({"session_id": root_id, "profile": "helper"}),
        )
        .await;
    let _ = client
        .call_err(
            methods::SESSION_FORK,
            json!({"session_id": root_id, "profile": "missing"}),
        )
        .await;
    let _ = client
        .call(
            methods::SESSION_FORK,
            json!({"session_id": session_id, "profile": "architect"}),
        )
        .await;
}

#[tokio::test]
async fn trigger_list_is_lock_free_disambiguates_duplicates_and_excludes_killed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let on_stream = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let provider =
        Arc::new(RecordingProvider::new(vec![]).with_gate(on_stream.clone(), gate.clone()));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, _store) =
        spawn_with_registry(&workspace, test_config(), Some(provider), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry.host_for_parent(&parent_id).unwrap();

    let def = SubagentDefinition::named("worker");
    let mut ids = Vec::new();
    for _ in 0..3 {
        let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
            .with_name("worker")
            .with_definition(def.clone());
        let cid = host
            .spawn_child_with_worktree(spec, false)
            .await
            .unwrap()
            .child_session_id;
        host.runtime().ensure_tracked_child(
            &cid,
            loom_subagent::TrackedChildMeta::new(
                &parent_id,
                Some(&def),
                1,
                Some("worker".to_string()),
            ),
            loom_subagent::ChildState::Idle,
            loom_subagent::ChildPhase::Finished,
        );
        ids.push(cid);
    }
    // Kill the 3rd child so it is excluded from trigger/list.
    host.runtime()
        .stop_subtree_with_mode(&ids[2], loom_subagent::StopMode::Kill)
        .unwrap();

    // Start a blocking turn on the parent session.
    client
        .call(
            methods::SESSION_PROMPT,
            text_prompt(&parent_id, "hold turn", "follow_up"),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), on_stream.notified())
        .await
        .expect("turn should enter provider stream");

    // trigger/list must answer immediately WITHOUT blocking on backend.lock().
    let triggers = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.call(
            methods::TRIGGER_LIST,
            json!({"session_id": parent_id, "prefix": "@"}),
        ),
    )
    .await
    .expect("trigger/list must be lock-free");

    let groups = triggers["groups"].as_array().unwrap();
    let sub_group = groups
        .iter()
        .find(|g| g["kind"] == "subsession")
        .expect("subsession group");
    let sub_items = sub_group["items"].as_array().unwrap();
    assert_eq!(
        sub_items.len(),
        2,
        "killed child must be excluded: {sub_items:?}"
    );
    assert_eq!(sub_items[0]["id"], ids[0]);
    assert_eq!(sub_items[0]["disambiguator"], "#1");
    assert_eq!(sub_items[0]["insert_text"], "@worker#1 ");
    assert_eq!(sub_items[1]["id"], ids[1]);
    assert_eq!(sub_items[1]["disambiguator"], "#2");
    assert_eq!(sub_items[1]["insert_text"], "@worker#2 ");

    assert!(
        groups.iter().all(|g| g["kind"] != "profile"),
        "built-in subagent-only definitions must not appear as main-agent profiles: {groups:?}"
    );

    gate.notify_one();
    let _ = client.until_agent_end().await;
    let _ = app_server_support::wait_idle(&mut client, &parent_id).await;

    // On an idle session, trigger/list must not duplicate groups from both
    // trigger_provider and backend.list_triggers (B-1).
    for sid in [parent_id.as_str(), ids[0].as_str()] {
        let idle_triggers = client
            .call(
                methods::TRIGGER_LIST,
                json!({"session_id": sid, "prefix": "@"}),
            )
            .await;
        let idle_groups = idle_triggers["groups"].as_array().unwrap();
        let idle_sub_groups: Vec<&Value> = idle_groups
            .iter()
            .filter(|g| g["kind"] == "subsession")
            .collect();
        assert_eq!(
            idle_sub_groups.len(),
            1,
            "idle session {sid} returned duplicate subsession groups: {idle_groups:?}"
        );
        let idle_items = idle_sub_groups[0]["items"].as_array().unwrap();
        assert_eq!(idle_items.len(), 2, "{idle_items:?}");
    }
}

#[tokio::test]
async fn agents_command_advertised_with_inspect_subsessions_action() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(RecordingProvider::new(vec![]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, _registry, _store) =
        spawn_with_registry(&workspace, test_config(), Some(provider), options);
    client.initialize().await;

    let session_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let result = client
        .call(methods::COMMAND_LIST, json!({"session_id": session_id}))
        .await;
    let commands = result["commands"].as_array().unwrap();
    let agents = commands
        .iter()
        .find(|cmd| cmd["name"] == "agents")
        .expect("/agents command must be advertised");
    assert_eq!(agents["action"]["kind"], "inspect_subsessions");
    assert!(
        commands.iter().any(|cmd| cmd["name"] == "tasks"),
        "/tasks must remain for background processes"
    );
}

#[tokio::test]
async fn child_approval_bubbles_with_attribution_and_clamps_approved_always() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();
    let user_config_path = config_dir.join("config.toml");

    // Child asks to write a file under `default` permission mode so approval fires.
    let provider = Arc::new(RecordingProvider::new(vec![
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "call-write-1",
                "write",
                json!({"path": "out.txt", "content": "hello"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("wrote-it"))],
    ]));

    let mut config = test_config();
    config.permission_mode = Some("default".to_string());
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, _store) =
        spawn_with_registry(&workspace, config, Some(provider), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry.host_for_parent(&parent_id).unwrap();

    let mut def = SubagentDefinition::named("editor");
    def.tools = Some(vec!["write".to_string()]);
    def.permission_mode = Some(loom_core::PermissionMode::new("default"));
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("editor")
        .with_definition(def.clone());
    let child_id = host
        .spawn_child_with_worktree(spec, false)
        .await
        .unwrap()
        .child_session_id;

    // Trigger child execution via SubagentHost while only parent is subscribed.
    let run_host = host.clone();
    let run_child_id = child_id.clone();
    let task = tokio::spawn(async move {
        let run_spec = loom_subagent::ChildRunSpec {
            child_session_id: run_child_id,
            definition: def,
            depth: 1,
            prompt: "create out.txt".to_string(),
            max_turns: 4,
            timeout_ms: None,
            context_manifest: None,
            extra_content: Vec::new(),
        };
        run_host
            .resume_child_with_worktree(&run_spec, loom_core::CancellationToken::new(), None)
            .await
    });

    // Parent subscriber must receive bubbled InteractionPending attributed to child.
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client
            .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. })),
    )
    .await
    .expect("bubbled interaction_pending");
    let interaction = events
        .into_iter()
        .find_map(|p| match p.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("pending interaction");
    assert_eq!(interaction.session_id.as_deref(), Some(child_id.as_str()));
    assert_eq!(
        interaction.parent_session_id.as_deref(),
        Some(parent_id.as_str())
    );
    assert_eq!(interaction.source_label.as_deref(), Some("editor"));

    // Resolve with approved_always — narrowed child clamps to single-use approved.
    let resolved = client
        .call(
            methods::INTERACTION_RESOLVE,
            json!({
                "session_id": child_id,
                "interaction_id": interaction.id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");

    let outcome = task.await.unwrap().expect("child should finish");
    assert_eq!(outcome.final_text, "wrote-it");
    assert!(workspace.join("out.txt").exists());
    assert!(
        !user_config_path.exists(),
        "narrowed child approved_always must never write global config.toml"
    );
}

#[tokio::test]
async fn subsession_updated_uses_runtime_epoch_and_monotonic_seq_without_resync() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(RecordingProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("child-done"),
    )]]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, _store) =
        spawn_with_registry(&workspace, test_config(), Some(provider), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let parent_sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": parent_id}))
        .await;
    let parent_epoch = parent_sub["snapshot"]["log_epoch"].as_u64().unwrap();
    let parent_seq = parent_sub["snapshot"]["seq"].as_u64().unwrap();
    assert!(parent_epoch >= 1, "parent log_epoch must start >= 1");
    let mut parent_cursor =
        loom_app_client::SessionCursor::new(&parent_id, parent_epoch, parent_seq);
    let parent_snapshot: loom_protocol::Snapshot =
        serde_json::from_value(parent_sub["snapshot"].clone()).unwrap();
    let mut parent_state = loom_tui::AppState::from_snapshot(&parent_snapshot);

    let host = registry.host_for_parent(&parent_id).unwrap();
    let def = SubagentDefinition::named("worker");
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("worker")
        .with_definition(def);
    let child_id = host
        .spawn_child_with_worktree(spec, false)
        .await
        .unwrap()
        .child_session_id;

    let child_sub = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    let child_epoch = child_sub["snapshot"]["log_epoch"].as_u64().unwrap();
    let child_seq = child_sub["snapshot"]["seq"].as_u64().unwrap();
    assert!(child_epoch >= 1, "child log_epoch must start >= 1");
    let mut child_cursor = loom_app_client::SessionCursor::new(&child_id, child_epoch, child_seq);

    client
        .call(
            methods::SESSION_PROMPT,
            text_prompt(&child_id, "say done", "follow_up"),
        )
        .await;

    let events = tokio::time::timeout(std::time::Duration::from_secs(10), client.until_agent_end())
        .await
        .expect("child turn should finish");

    let parent_updates: Vec<_> = events
        .iter()
        .filter(|params| {
            params.session_id == parent_id
                && matches!(params.event, SessionEvent::SubsessionUpdated { .. })
        })
        .collect();
    assert!(
        parent_updates.len() >= 2,
        "expected starting and finished SubsessionUpdated on parent, got {parent_updates:?}"
    );
    let mut prev_seq = parent_seq;
    for params in parent_updates {
        assert_eq!(
            params.log_epoch, parent_epoch,
            "SubsessionUpdated must use parent runtime log_epoch"
        );
        assert!(
            params.seq > prev_seq,
            "SubsessionUpdated seq {} must increase past {prev_seq}",
            params.seq
        );
        prev_seq = params.seq;
        let advance = parent_cursor.advance(params);
        assert_eq!(
            advance,
            loom_app_client::CursorAdvance::Advanced,
            "SubsessionUpdated must advance parent SessionCursor without EpochChanged/Gap"
        );
        let effects = parent_state.handle_session_event(params);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, loom_tui::Effect::ResyncTranscript)),
            "SubsessionUpdated must not trigger ResyncTranscript: {effects:?}"
        );
    }
    assert_eq!(parent_state.subsessions.len(), 1);
    assert_eq!(
        parent_state.subsessions[0].state,
        loom_protocol::subsession::SubsessionState::Idle
    );

    // Advance child_cursor across the entire child runtime stream in order
    // (skipping parent-forwarded child events, which carry `parent_epoch` and
    // feed the read-only side panel rather than the child tab cursor).
    let mut child_update_count = 0usize;
    for params in events.iter().filter(|p| p.session_id == child_id) {
        if params.log_epoch != child_epoch {
            assert_eq!(
                params.log_epoch, parent_epoch,
                "unexpected epoch on child event {:?}: {:?}",
                params.event, params.log_epoch
            );
            continue;
        }
        let advance = child_cursor.advance(params);
        assert!(
            matches!(
                advance,
                loom_app_client::CursorAdvance::Advanced
                    | loom_app_client::CursorAdvance::Transient
            ),
            "unexpected child cursor result for {:?}: {advance:?}",
            params.event
        );
        if matches!(params.event, SessionEvent::SubsessionUpdated { .. }) {
            child_update_count += 1;
        }
    }
    assert!(
        child_update_count >= 2,
        "expected starting and finished SubsessionUpdated on child, got {child_update_count}"
    );
}

#[tokio::test]
async fn child_approval_resolves_when_both_parent_and_child_are_subscribed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(RecordingProvider::new(vec![
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "call-write-both",
                "write",
                json!({"path": "both.txt", "content": "ok"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("both-done"))],
    ]));

    let mut config = test_config();
    config.permission_mode = Some("default".to_string());
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, _store) =
        spawn_with_registry(&workspace, config, Some(provider), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": parent_id}))
        .await;
    let host = registry.host_for_parent(&parent_id).unwrap();

    let mut def = SubagentDefinition::named("editor");
    def.tools = Some(vec!["write".to_string()]);
    def.permission_mode = Some(loom_core::PermissionMode::new("default"));
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("editor")
        .with_definition(def);
    let child_id = host
        .spawn_child_with_worktree(spec, false)
        .await
        .unwrap()
        .child_session_id;

    // Subscribe directly to child_id as well (so child_runtime exists in owners).
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    client
        .call(
            methods::SESSION_PROMPT,
            text_prompt(&child_id, "create both.txt", "follow_up"),
        )
        .await;

    let events = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client
            .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. })),
    )
    .await
    .expect("interaction_pending");
    let interaction = events
        .into_iter()
        .find_map(|p| match p.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("pending interaction");
    assert_eq!(interaction.session_id.as_deref(), Some(child_id.as_str()));
    assert_eq!(
        interaction.parent_session_id.as_deref(),
        Some(parent_id.as_str())
    );

    let resolved = client
        .call(
            methods::INTERACTION_RESOLVE,
            json!({
                "session_id": child_id,
                "interaction_id": interaction.id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");

    // Child waiter must wake and finish the turn rather than hanging forever.
    let end_events = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.events_until(|params| {
            params.session_id == child_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        }),
    )
    .await
    .expect("child turn must complete after approval resolve");
    assert!(
        end_events.iter().any(|p| matches!(
            &p.event,
            SessionEvent::InteractionResolved { interaction_id, .. } if interaction_id == &interaction.id
        )),
        "expected InteractionResolved event before AgentEnd"
    );
    assert!(workspace.join("both.txt").exists());
}

#[tokio::test]
async fn trigger_list_profile_group_filters_main_agent_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    write_agent_md(
        &workspace,
        "main-only",
        "name: main-only\ndescription: root profile only\nmainAgent: true\nsubagent: false",
        "You are a main-only profile.",
    );
    write_agent_md(
        &workspace,
        "sub-only",
        "name: sub-only\ndescription: delegated only\nmainAgent: false\nsubagent: true",
        "You are a subagent-only definition.",
    );
    write_agent_md(
        &workspace,
        "disabled-main",
        "name: disabled-main\ndescription: disabled profile\nmainAgent: true\nenabled: false",
        "Disabled profile.",
    );

    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(RecordingProvider::new(vec![]));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, _registry, _store) =
        spawn_with_registry(&workspace, config, Some(provider), options);
    client.initialize().await;

    let session_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let triggers = client
        .call(
            methods::TRIGGER_LIST,
            json!({"session_id": session_id, "prefix": "@"}),
        )
        .await;
    let groups = triggers["groups"].as_array().unwrap();
    let prof_groups: Vec<&Value> = groups.iter().filter(|g| g["kind"] == "profile").collect();
    assert_eq!(
        prof_groups.len(),
        1,
        "idle session returned duplicate profile groups: {groups:?}"
    );
    let prof_group = prof_groups[0];
    let ids: Vec<&str> = prof_group["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["main-only"], "unexpected profile items: {ids:?}");

    let created = client
        .call(methods::SESSION_CREATE, json!({"profile": "main-only"}))
        .await;
    assert!(created["session_id"].as_str().is_some());
    let _ = client
        .call(
            methods::SESSION_FORK,
            json!({"session_id": session_id, "profile": "main-only"}),
        )
        .await;
    let _ = client
        .call_err(methods::SESSION_CREATE, json!({"profile": "sub-only"}))
        .await;
    let _ = client
        .call_err(
            methods::SESSION_FORK,
            json!({"session_id": session_id, "profile": "sub-only"}),
        )
        .await;
}
