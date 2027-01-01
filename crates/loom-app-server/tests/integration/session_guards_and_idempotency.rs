//! Regression tests covering session metadata names, killed/deleting/non-interactive
//! guards, atomic `session/set_name` commits, error-free command/extension caching,
//! cold `session/load` cwd forwarding, `board/post` transient gating, `session/continue`
//! resumability, and method/server-scoped idempotency caches.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, BoardProvider, CommandFacet, ControlFacet,
    ExtensionFacet, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, CommitSeq, ErrorKind, ExecutionRef,
    ExecutionTrigger, LoomError, Message, PermissionBroker,
};
use loom_protocol::board::{
    BoardMarkReadParams, BoardPostDto, BoardPostParams, BoardReadParams, BoardReadResult,
    BoardSummary,
};
use loom_protocol::error_codes;
use loom_protocol::methods;
use loom_protocol::results::{CommandInfo, CommandRunResult, ExtensionInfo};
use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
use loom_session::{
    CommitReceipt, DurabilityLevel, EntryId, EntryKind, FileSessionStore, Session, SessionEntry,
    SessionStore, SessionSummary, WriterLease, session_name, set_session_name,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct RpcClient {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
}

impl RpcClient {
    fn new(stream: tokio::io::DuplexStream) -> Self {
        let (r, w) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
        }
    }

    async fn send(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "server closed unexpectedly");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id") == Some(&json!(id)) {
                return msg;
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let msg = self.send(method, params).await;
        assert!(msg.get("error").is_none(), "{method} failed: {msg}");
        msg["result"].clone()
    }

    async fn call_err(&mut self, method: &str, params: Value) -> Value {
        let msg = self.send(method, params).await;
        assert!(
            msg.get("error").is_some(),
            "{method} unexpectedly succeeded: {msg}"
        );
        msg["error"].clone()
    }

    async fn initialize(&mut self) {
        self.call(
            methods::INITIALIZE,
            json!({
                "client_info": { "name": "guards-test", "version": "0.1.0" },
                "protocol_version": 1
            }),
        )
        .await;
    }

    async fn try_recv_notification(&mut self) -> Option<Value> {
        let mut line = String::new();
        match tokio::time::timeout(
            std::time::Duration::from_millis(80),
            self.reader.read_line(&mut line),
        )
        .await
        {
            Ok(Ok(n)) if n > 0 => serde_json::from_str(&line).ok(),
            _ => None,
        }
    }
}

struct FlexibleBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    killed: Arc<AtomicBool>,
    subsession: Option<SubsessionDescriptor>,
    children: Arc<StdMutex<Vec<SubsessionDescriptor>>>,
    fail_commands: Arc<AtomicBool>,
    fail_extensions: Arc<AtomicBool>,
    list_commands_calls: Arc<AtomicUsize>,
    list_extensions_calls: Arc<AtomicUsize>,
    pause_reason: Arc<StdMutex<Option<String>>>,
    turn_runs: Arc<AtomicUsize>,
}

#[async_trait]
impl ControlFacet for FlexibleBackend {
    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Ok(())
    }
    async fn switch_leaf(
        &mut self,
        entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.store
            .set_leaf(&self.session_id, &entry_id.to_string())?;
        Ok(None)
    }
    async fn set_model(&mut self, _model: &str) -> Result<(), LoomError> {
        Ok(())
    }
    async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
        Ok(())
    }
    async fn set_thinking_level(&mut self, _level: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

#[async_trait]
impl CommandFacet for FlexibleBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        self.list_commands_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_commands.load(Ordering::SeqCst) {
            return Err(LoomError::new(ErrorKind::Internal, "commands boom"));
        }
        Ok(vec![CommandInfo {
            name: "ping".to_string(),
            description: "pong".to_string(),
            kind: loom_protocol::results::CommandKind::default(),
            source: Some("test".to_string()),
            argument_hint: None,
            output_action: loom_protocol::results::CommandOutputAction::default(),
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        }])
    }
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        Ok(CommandRunResult::display(format!("ran {name}")))
    }
}

#[async_trait]
impl ExtensionFacet for FlexibleBackend {
    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        self.list_extensions_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_extensions.load(Ordering::SeqCst) {
            return Err(LoomError::new(ErrorKind::Internal, "extensions boom"));
        }
        Ok((
            1,
            vec![ExtensionInfo {
                name: "ext-a".to_string(),
                version: "0.1.0".to_string(),
                source: None,
                api_version: None,
                capabilities: Vec::new(),
                errors: Vec::new(),
            }],
        ))
    }
    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        Ok(true)
    }
}

#[async_trait]
impl SessionBackend for FlexibleBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        Some("test-model".to_string())
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }
    fn is_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
    fn pause_reason(&self) -> Option<String> {
        self.pause_reason.lock().unwrap().clone()
    }
    fn subsession_descriptor(&self) -> Option<SubsessionDescriptor> {
        self.subsession.clone()
    }
    fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
        self.children.lock().unwrap().clone()
    }
    fn control_facet(&self) -> Option<&dyn ControlFacet> {
        Some(self)
    }
    fn control_facet_mut(&mut self) -> Option<&mut dyn ControlFacet> {
        Some(self)
    }
    fn command_facet(&self) -> Option<&dyn CommandFacet> {
        Some(self)
    }
    fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
        Some(self)
    }
    fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
        Some(self)
    }
    fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
        Some(self)
    }
    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.turn_runs.fetch_add(1, Ordering::SeqCst);
        Ok(AgentEndReason::Completed)
    }
}

fn spawn(
    config: ServerConfig,
    factory: BackendFactory,
) -> (RpcClient, tokio::task::JoinHandle<Result<(), LoomError>>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let handle = tokio::spawn(serve(sr, sw, config, factory));
    (RpcClient::new(client_io), handle)
}

#[derive(Clone, Default)]
struct HarnessFlags {
    killed: Arc<AtomicBool>,
    fail_commands: Arc<AtomicBool>,
    fail_extensions: Arc<AtomicBool>,
    list_commands_calls: Arc<AtomicUsize>,
    list_extensions_calls: Arc<AtomicUsize>,
    pause_reason: Arc<StdMutex<Option<String>>>,
    turn_runs: Arc<AtomicUsize>,
    seen_cwds: Arc<StdMutex<Vec<Option<String>>>>,
    subsessions: Arc<StdMutex<std::collections::HashMap<String, SubsessionDescriptor>>>,
    children: Arc<StdMutex<Vec<SubsessionDescriptor>>>,
}

impl HarnessFlags {
    fn factory(&self, store: Arc<dyn SessionStore>) -> BackendFactory {
        let flags = self.clone();
        Arc::new(move |request: BackendRequest| {
            flags.seen_cwds.lock().unwrap().push(request.cwd.clone());
            let id = request
                .session_id
                .unwrap_or_else(|| store.create().unwrap().id);
            let subsession = flags.subsessions.lock().unwrap().get(&id).cloned();
            Ok(Box::new(FlexibleBackend {
                session_id: id,
                store: store.clone(),
                killed: flags.killed.clone(),
                subsession,
                children: flags.children.clone(),
                fail_commands: flags.fail_commands.clone(),
                fail_extensions: flags.fail_extensions.clone(),
                list_commands_calls: flags.list_commands_calls.clone(),
                list_extensions_calls: flags.list_extensions_calls.clone(),
                pause_reason: flags.pause_reason.clone(),
                turn_runs: flags.turn_runs.clone(),
            }))
        })
    }
}

fn server_config(dir: &std::path::Path, store: Arc<dyn SessionStore>) -> ServerConfig {
    ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.join("blobs"))))
        .with_store(store)
        .with_capabilities(BackendCapabilities {
            extensions: true,
            commands: true,
            boards: true,
            permission_modes: vec!["ask".to_string(), "accept-edits".to_string()],
            ..BackendCapabilities::default()
        })
}

#[tokio::test]
async fn session_name_uses_branch_aware_metadata_and_normalizes_input() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let flags = HarnessFlags::default();
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store.clone()),
    );
    client.initialize().await;

    let sid = store.create().unwrap().id;
    let root = store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();
    // Legacy Custom metadata must be ignored.
    store
        .append(
            &sid,
            EntryKind::Custom {
                data: json!({ "name": "legacy-custom" }),
                namespace: Some("session".to_string()),
            },
        )
        .unwrap();
    let cold_legacy = client
        .call(methods::SESSION_READ, json!({ "session_id": sid }))
        .await;
    assert!(cold_legacy["snapshot"]["info"].get("name").is_none());

    // Set via RPC with surrounding whitespace -> trimmed and persisted via SessionMetadata.
    let res = client
        .call(
            methods::SESSION_SET_NAME,
            json!({ "session_id": sid, "name": "  branch-a  " }),
        )
        .await;
    assert_eq!(res["name"], "branch-a");
    let loaded = store.load(&sid).unwrap();
    assert_eq!(session_name(&loaded).as_deref(), Some("branch-a"));

    // Reject names > 256 characters.
    let too_long = "a".repeat(257);
    let err = client
        .call_err(
            methods::SESSION_SET_NAME,
            json!({ "session_id": sid, "name": too_long }),
        )
        .await;
    assert_eq!(err["code"], error_codes::INVALID_PARAMS);

    // Switch leaf back to root: branch-a name is not on root's path.
    store.set_leaf(&sid, &root.id).unwrap();
    let on_root = store.load(&sid).unwrap();
    assert_eq!(session_name(&on_root), None);
    let root_read = client
        .call(methods::SESSION_READ, json!({ "session_id": sid }))
        .await;
    assert!(root_read["snapshot"]["info"].get("name").is_none());

    // Interop with loom_session::set_session_name on the new branch.
    set_session_name(store.as_ref(), &sid, "branch-b").unwrap();
    let list = client.call(methods::SESSION_LIST, json!({})).await;
    assert_eq!(list["sessions"][0]["name"], "branch-b");
}

struct BarrierStore {
    inner: Arc<dyn SessionStore>,
    gate: Arc<(StdMutex<usize>, std::sync::Condvar)>,
    overlapped: Arc<AtomicBool>,
}

impl SessionStore for BarrierStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }
    fn load(&self, id: &str) -> Result<Session, LoomError> {
        let s = self.inner.load(id)?;
        let (lock, cvar) = &*self.gate;
        let mut count = lock.lock().unwrap();
        *count += 1;
        if *count == 1 {
            let (guard, timeout) = cvar
                .wait_timeout(count, std::time::Duration::from_secs(2))
                .unwrap();
            if !timeout.timed_out() && *guard >= 2 {
                self.overlapped.store(true, Ordering::SeqCst);
            }
        } else {
            cvar.notify_all();
        }
        Ok(s)
    }
    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        self.inner.append(id, kind)
    }
    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }
    fn set_leaf(&self, id: &str, entry_id: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, entry_id)
    }
    fn fork(&self, id: &str, from_entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, from_entry_id)
    }
    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }
    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
    fn commit_batch(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        branch_id: &str,
        entries: Vec<EntryKind>,
        parent_id: Option<&EntryId>,
        expected_revision: Option<CommitSeq>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        self.inner.commit_batch(
            id,
            lease,
            branch_id,
            entries,
            parent_id,
            expected_revision,
            durability,
        )
    }
}

#[test]
fn session_set_name_commits_atomically_with_expected_revision() {
    let dir = tempfile::tempdir().unwrap();
    let file_store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let sid = file_store.create().unwrap().id;
    let initial_rev = file_store.load(&sid).unwrap().commit_seq.as_u64();
    let overlapped = Arc::new(AtomicBool::new(false));
    let barrier_store: Arc<dyn SessionStore> = Arc::new(BarrierStore {
        inner: file_store,
        gate: Arc::new((StdMutex::new(0), std::sync::Condvar::new())),
        overlapped: overlapped.clone(),
    });
    let flags = HarnessFlags::default();
    let factory = flags.factory(barrier_store.clone());
    let cfg = server_config(dir.path(), barrier_store);

    let run_client = |name: &'static str, sid: String, cfg: ServerConfig, f: BackendFactory| {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let (mut client, _h) = spawn(cfg, f);
                client.initialize().await;
                client
                    .send(
                        methods::SESSION_SET_NAME,
                        json!({
                            "session_id": sid,
                            "name": name,
                            "expected_revision": initial_rev
                        }),
                    )
                    .await
            })
        })
    };

    let t1 = run_client("one", sid.clone(), cfg.clone(), factory.clone());
    let t2 = run_client("two", sid, cfg, factory);
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    assert!(
        overlapped.load(Ordering::SeqCst),
        "expected both concurrent calls to overlap at pre-check barrier"
    );
    let oks = [&r1, &r2]
        .iter()
        .filter(|m| m.get("result").is_some())
        .count();
    let conflicts = [&r1, &r2]
        .iter()
        .filter(|m| {
            m.get("error").and_then(|e| e.get("code")) == Some(&json!(error_codes::CONFLICT))
        })
        .count();
    assert_eq!(oks, 1, "expected exactly one winner: {r1} / {r2}");
    assert_eq!(conflicts, 1, "expected exactly one conflict: {r1} / {r2}");
}

#[tokio::test]
async fn killed_session_rejects_fork_set_name_and_dequeue_input() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let flags = HarnessFlags::default();
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store),
    );
    client.initialize().await;

    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    flags.killed.store(true, Ordering::SeqCst);

    for (method, params) in [
        (methods::SESSION_FORK, json!({ "session_id": sid })),
        (
            methods::SESSION_SET_NAME,
            json!({ "session_id": sid, "name": "nope" }),
        ),
        (
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": sid, "input_id": "in-1" }),
        ),
    ] {
        let err = client.call_err(method, params).await;
        assert_eq!(err["code"], error_codes::INVALID_STATE, "{method}: {err}");
        assert_eq!(
            err["data"]["details"]["reason"], "session_killed",
            "{method}: {err}"
        );
    }
}

#[tokio::test]
async fn command_and_extension_errors_are_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let flags = HarnessFlags::default();
    flags.fail_commands.store(true, Ordering::SeqCst);
    flags.fail_extensions.store(true, Ordering::SeqCst);
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store),
    );
    client.initialize().await;

    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    // Initial session/create failed both list calls; cache must remain empty so subsequent calls retry.
    let err_cmd = client
        .call_err(methods::COMMAND_LIST, json!({ "session_id": sid }))
        .await;
    assert_eq!(err_cmd["code"], error_codes::INTERNAL_ERROR);
    let err_ext = client
        .call_err(methods::EXTENSION_LIST, json!({ "session_id": sid }))
        .await;
    assert_eq!(err_ext["code"], error_codes::INTERNAL_ERROR);

    flags.fail_commands.store(false, Ordering::SeqCst);
    flags.fail_extensions.store(false, Ordering::SeqCst);

    let cmds = client
        .call(methods::COMMAND_LIST, json!({ "session_id": sid }))
        .await;
    assert_eq!(cmds["commands"][0]["name"], "ping");
    let exts = client
        .call(methods::EXTENSION_LIST, json!({ "session_id": sid }))
        .await;
    assert_eq!(exts["extensions"][0]["name"], "ext-a");
    assert!(flags.list_commands_calls.load(Ordering::SeqCst) >= 3);
    assert!(flags.list_extensions_calls.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn session_load_forwards_cwd_only_on_cold_load() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let sid = store.create().unwrap().id;
    let flags = HarnessFlags::default();
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store),
    );
    client.initialize().await;

    client
        .call(
            methods::SESSION_LOAD,
            json!({ "session_id": sid, "cwd": "/tmp/cold-cwd" }),
        )
        .await;
    client
        .call(
            methods::SESSION_LOAD,
            json!({ "session_id": sid, "cwd": "/tmp/ignored-live-cwd" }),
        )
        .await;

    let seen = flags.seen_cwds.lock().unwrap().clone();
    assert_eq!(seen, vec![Some("/tmp/cold-cwd".to_string())]);
}

struct StubBoard;

#[async_trait]
impl BoardProvider for StubBoard {
    async fn list_boards(&self, _session_id: &str) -> Result<Vec<BoardSummary>, LoomError> {
        Ok(Vec::new())
    }
    async fn read_board(&self, params: &BoardReadParams) -> Result<BoardReadResult, LoomError> {
        Ok(BoardReadResult {
            board_id: params.board_id.clone(),
            posts: Vec::new(),
            unread_from_seq: None,
            unread_count: 0,
            latest_seq: 0,
            adjacency: Vec::new(),
        })
    }
    async fn post_board(&self, params: &BoardPostParams) -> Result<BoardPostDto, LoomError> {
        Ok(BoardPostDto {
            seq: 1,
            post_id: "p1".to_string(),
            board_id: params.board_id.clone(),
            sender: "alice".to_string(),
            recipients: Vec::new(),
            mentions: Vec::new(),
            body: params.body.clone(),
            reply_to: None,
            created_at_ms: 1,
        })
    }
    async fn mark_read(&self, params: &BoardMarkReadParams) -> Result<u64, LoomError> {
        Ok(params.last_read_seq)
    }
}

#[tokio::test]
async fn board_post_skips_broadcast_for_unregistered_session() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let flags = HarnessFlags::default();
    let config = server_config(dir.path(), store.clone()).with_board_provider(Arc::new(StubBoard));
    let (mut client, _h) = spawn(config, flags.factory(store));
    client.initialize().await;

    let res = client
        .call(
            methods::BOARD_POST,
            json!({
                "session_id": "unregistered-session",
                "board_id": "team-a",
                "body": "hello"
            }),
        )
        .await;
    assert_eq!(res["post"]["seq"], 1);
    assert!(
        client.try_recv_notification().await.is_none(),
        "unregistered session must not emit a bogus (0, 0) board_posted event"
    );
}

#[tokio::test]
async fn non_interactive_child_rejects_mutating_rpcs() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let child_id = store.create().unwrap().id;
    let entry = store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::user("seed"),
            },
        )
        .unwrap();
    let flags = HarnessFlags::default();
    flags.subsessions.lock().unwrap().insert(
        child_id.clone(),
        SubsessionDescriptor {
            child_session_id: child_id.clone(),
            parent_session_id: "parent-1".to_string(),
            root_session_id: None,
            label: "readonly-worker".to_string(),
            description: String::new(),
            state: SubsessionState::Idle,
            pause_reason: None,
            phase: SubsessionPhase::Finished,
            started_at_ms: None,
            ended_at_ms: None,
            duration_ms: None,
            model: None,
            color: None,
            tool_use_id: None,
            pending_approvals: 0,
            interactive: false,
            depth: None,
            usage: None,
            last_activity_at_ms: None,
            current_activity: None,
            error: None,
        },
    );
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store),
    );
    client.initialize().await;
    let _ = client
        .call(methods::SESSION_LOAD, json!({ "session_id": child_id }))
        .await;

    for (method, params) in [
        (
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "content": [{ "type": "text", "text": "hi" }],
                "streaming_behavior": "follow_up"
            }),
        ),
        (methods::SESSION_CONTINUE, json!({ "session_id": child_id })),
        (methods::SESSION_COMPACT, json!({ "session_id": child_id })),
        (
            methods::COMMAND_RUN,
            json!({ "session_id": child_id, "name": "ping", "arguments": "" }),
        ),
        (
            methods::SESSION_SET_MODEL,
            json!({ "session_id": child_id, "model": "other" }),
        ),
        (
            methods::SESSION_SET_PERMISSION_MODE,
            json!({ "session_id": child_id, "mode": "ask" }),
        ),
        (
            methods::SESSION_SET_THINKING,
            json!({ "session_id": child_id, "level": "high" }),
        ),
        (
            methods::SESSION_SET_NAME,
            json!({ "session_id": child_id, "name": "renamed" }),
        ),
        (methods::SESSION_FORK, json!({ "session_id": child_id })),
        (
            methods::SESSION_SWITCH_LEAF,
            json!({ "session_id": child_id, "entry_id": entry.id }),
        ),
        (
            methods::SESSION_SET_LABEL,
            json!({ "session_id": child_id, "entry_id": entry.id, "label": "pin" }),
        ),
        (
            methods::SESSION_DEQUEUE_INPUT,
            json!({ "session_id": child_id, "input_id": "i1" }),
        ),
        (methods::EXTENSION_RELOAD, json!({ "session_id": child_id })),
        (methods::RESOURCE_RELOAD, json!({ "session_id": child_id })),
    ] {
        let err = client.call_err(method, params).await;
        assert_eq!(err["code"], error_codes::INVALID_STATE, "{method}: {err}");
        assert_eq!(
            err["data"]["details"]["reason"], "session_read_only",
            "{method}: {err}"
        );
    }
}

#[tokio::test]
async fn session_continue_rejects_healthy_non_resumable_session_even_with_recovery_note() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let flags = HarnessFlags::default();
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store.clone()),
    );
    client.initialize().await;

    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let err = client
        .call_err(
            methods::SESSION_CONTINUE,
            json!({ "session_id": sid, "recovery_note": "please continue" }),
        )
        .await;
    assert_eq!(err["code"], error_codes::INVALID_STATE);
    assert_eq!(flags.turn_runs.load(Ordering::SeqCst), 0);

    // An abandoned invocation makes the session resumable and continue succeeds.
    store
        .append(
            &sid,
            EntryKind::InvocationStarted {
                execution: ExecutionRef::new(&sid, "runtime", "inv-1"),
                parent_invocation_id: None,
                root_invocation_id: "inv-1".to_string(),
                trigger: ExecutionTrigger::Custom("prompt".to_string()),
                client_request_id: None,
            },
        )
        .unwrap();
    let ok = client
        .call(
            methods::SESSION_CONTINUE,
            json!({ "session_id": sid, "recovery_note": "recover" }),
        )
        .await;
    assert_eq!(ok["session_id"], sid);
}

#[tokio::test]
async fn idempotency_is_scoped_by_method_and_cached_across_cold_set_name_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let flags = HarnessFlags::default();
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        flags.factory(store.clone()),
    );
    client.initialize().await;

    // Session-level: same client_request_id across different methods must not collide.
    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let renamed = client
        .call(
            methods::SESSION_SET_NAME,
            json!({ "session_id": sid, "name": "first", "client_request_id": "shared-id" }),
        )
        .await;
    assert_eq!(renamed["name"], "first");
    let ran = client
        .call(
            methods::COMMAND_RUN,
            json!({
                "session_id": sid,
                "name": "ping",
                "arguments": "",
                "client_request_id": "shared-id"
            }),
        )
        .await;
    assert_eq!(ran["output"], "ran ping");

    // Cold session/set_name retry returns cached success even if expected_revision moved.
    let cold_id = store.create().unwrap().id;
    let first_cold = client
        .call(
            methods::SESSION_SET_NAME,
            json!({
                "session_id": cold_id,
                "name": "cold-name",
                "client_request_id": "cold-req"
            }),
        )
        .await;
    let retry_cold = client
        .call(
            methods::SESSION_SET_NAME,
            json!({
                "session_id": cold_id,
                "name": "other-name",
                "client_request_id": "cold-req",
                "expected_revision": 999
            }),
        )
        .await;
    assert_eq!(retry_cold, first_cold);

    // session/delete retry with same client_request_id returns cached success.
    let deleted = client
        .call(
            methods::SESSION_DELETE,
            json!({ "session_id": cold_id, "client_request_id": "del-req" }),
        )
        .await;
    assert_eq!(deleted["deleted"], true);
    let delete_retry = client
        .call(
            methods::SESSION_DELETE,
            json!({ "session_id": cold_id, "client_request_id": "del-req" }),
        )
        .await;
    assert_eq!(delete_retry, deleted);

    // Different client_request_id on deleted session still returns session_not_found.
    let missing = client
        .call_err(
            methods::SESSION_DELETE,
            json!({ "session_id": cold_id, "client_request_id": "other-del-req" }),
        )
        .await;
    assert_eq!(missing["code"], error_codes::SESSION_NOT_FOUND);
}
