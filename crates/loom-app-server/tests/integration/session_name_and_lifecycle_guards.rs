//! Regression tests covering cross-reload `session/set_name` idempotency,
//! live `SessionInfo.name` synchronization across branch switches and commands,
//! cold killed-child guards, mutability checks on board/task/attachment RPCs,
//! and concurrent `session/delete` coalescing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, BoardProvider, CommandFacet, ControlFacet,
    ServerConfig, SessionBackend, SteerSink, TaskControl, serve,
};
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, CommitSeq, ErrorKind, LoomError,
    Message, PermissionBroker,
};
use loom_protocol::board::{
    BoardMarkReadParams, BoardPostDto, BoardPostParams, BoardReadParams, BoardReadResult,
    BoardSummary,
};
use loom_protocol::error_codes;
use loom_protocol::methods;
use loom_protocol::results::{CommandInfo, CommandRunResult};
use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
use loom_protocol::tasks::{TaskDescriptor, TaskReadOutputResult};
use loom_session::{
    CommitReceipt, DurabilityLevel, EntryId, EntryKind, FileSessionStore, Session, SessionEntry,
    SessionStore, SessionSummary, WriterLease, clear_session_name, set_session_name,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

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
    notifications: Vec<Value>,
}

impl RpcClient {
    fn new(stream: tokio::io::DuplexStream) -> Self {
        let (r, w) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(r),
            writer: w,
            next_id: 1,
            notifications: Vec::new(),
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
            self.notifications.push(msg);
        }
    }

    async fn send_no_wait(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        id
    }

    async fn wait_for_id(&mut self, id: u64) -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "server closed unexpectedly");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id") == Some(&json!(id)) {
                return msg;
            }
            self.notifications.push(msg);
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
                "client_info": { "name": "lifecycle-guards-test", "version": "0.1.0" },
                "protocol_version": 1
            }),
        )
        .await;
    }

    fn take_state_changed_names(&mut self) -> Vec<Option<String>> {
        let mut names = Vec::new();
        let mut rest = Vec::new();
        for note in self.notifications.drain(..) {
            if note["method"] == methods::SESSION_EVENT
                && note["params"]["event"]["type"] == "state_changed"
            {
                let name = note["params"]["event"]["info"]
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                names.push(name);
            } else {
                rest.push(note);
            }
        }
        self.notifications = rest;
        names
    }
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

struct StubTaskControl;

#[async_trait]
impl TaskControl for StubTaskControl {
    fn list_tasks(&self) -> Vec<TaskDescriptor> {
        Vec::new()
    }
    async fn read_task_output(
        &self,
        task_id: &str,
        _offset: Option<u64>,
        _max_bytes: Option<usize>,
    ) -> Result<TaskReadOutputResult, LoomError> {
        Ok(TaskReadOutputResult {
            task_id: task_id.to_string(),
            chunk: String::new(),
            next_offset: 0,
            eof: true,
            truncated: false,
        })
    }
    async fn stop_task(
        &self,
        _task_id: &str,
        _reason: Option<String>,
    ) -> Result<Option<TaskDescriptor>, LoomError> {
        Ok(None)
    }
    fn send_task_input(&self, _task_id: &str, _input: &str) -> Result<bool, LoomError> {
        Ok(true)
    }
}

struct TestBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    subsession: Option<SubsessionDescriptor>,
    children: Arc<StdMutex<Vec<SubsessionDescriptor>>>,
}

#[async_trait]
impl ControlFacet for TestBackend {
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
impl CommandFacet for TestBackend {
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(Vec::new())
    }
    async fn run_command(
        &mut self,
        session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        match name {
            "rename" => {
                set_session_name(self.store.as_ref(), session_id, arguments)?;
                Ok(CommandRunResult::display("renamed"))
            }
            "clear_name" => {
                clear_session_name(self.store.as_ref(), session_id)?;
                Ok(CommandRunResult::display("cleared"))
            }
            _ => Err(LoomError::new(ErrorKind::NotFound, "unknown command")),
        }
    }
}

#[async_trait]
impl SessionBackend for TestBackend {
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
    fn task_control(&self) -> Option<Arc<dyn TaskControl>> {
        Some(Arc::new(StubTaskControl))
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
        Ok(AgentEndReason::Completed)
    }
}

type DeleteGate = (Arc<Notify>, Arc<(StdMutex<bool>, std::sync::Condvar)>);

struct CountingStore {
    inner: Arc<dyn SessionStore>,
    commit_count: AtomicUsize,
    delete_count: AtomicUsize,
    delete_gate: Option<DeleteGate>,
}

impl SessionStore for CountingStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }
    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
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
        self.delete_count.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, gate)) = &self.delete_gate {
            entered.notify_waiters();
            let (lock, cvar) = &**gate;
            let mut released = lock.lock().unwrap();
            while !*released {
                let (guard, timeout) = cvar.wait_timeout(released, Duration::from_secs(3)).unwrap();
                released = guard;
                if timeout.timed_out() {
                    break;
                }
            }
        }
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
        self.commit_count.fetch_add(1, Ordering::SeqCst);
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

fn descriptor(
    child_id: &str,
    parent_id: &str,
    state: SubsessionState,
    interactive: bool,
) -> SubsessionDescriptor {
    SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: parent_id.to_string(),
        root_session_id: None,
        label: "worker".to_string(),
        description: String::new(),
        state,
        pause_reason: None,
        phase: SubsessionPhase::Finished,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    }
}

fn server_config(dir: &std::path::Path, store: Arc<dyn SessionStore>) -> ServerConfig {
    ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.join("blobs"))))
        .with_store(store)
        .with_board_provider(Arc::new(StubBoard))
        .with_capabilities(BackendCapabilities {
            extensions: true,
            commands: true,
            boards: true,
            tasks: true,
            ..BackendCapabilities::default()
        })
}

fn factory_for(
    store: Arc<dyn SessionStore>,
    subsessions: Arc<StdMutex<HashMap<String, SubsessionDescriptor>>>,
    children: Arc<StdMutex<Vec<SubsessionDescriptor>>>,
) -> BackendFactory {
    Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store.create().unwrap().id);
        let subsession = subsessions.lock().unwrap().get(&id).cloned();
        Ok(Box::new(TestBackend {
            session_id: id,
            store: store.clone(),
            subsession,
            children: children.clone(),
        }))
    })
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

#[tokio::test]
async fn set_name_idempotency_persists_across_cold_to_live_and_reload_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let file_store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let counting = Arc::new(CountingStore {
        inner: file_store,
        commit_count: AtomicUsize::new(0),
        delete_count: AtomicUsize::new(0),
        delete_gate: None,
    });
    let store: Arc<dyn SessionStore> = counting.clone();
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        factory_for(store.clone(), Default::default(), Default::default()),
    );
    client.initialize().await;

    // (a) cold session/set_name -> session/load -> retry with same key and old revision.
    let sid_a = store.create().unwrap().id;
    let initial_rev = store.load(&sid_a).unwrap().commit_seq.as_u64();
    let first_cold = client
        .call(
            methods::SESSION_SET_NAME,
            json!({
                "session_id": sid_a,
                "name": "cold-first",
                "client_request_id": "req-cold-to-live",
                "expected_revision": initial_rev
            }),
        )
        .await;
    assert_eq!(first_cold["name"], "cold-first");
    client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid_a }))
        .await;
    let retry_live = client
        .call(
            methods::SESSION_SET_NAME,
            json!({
                "session_id": sid_a,
                "name": "different-name",
                "client_request_id": "req-cold-to-live",
                "expected_revision": initial_rev
            }),
        )
        .await;
    assert_eq!(retry_live, first_cold);
    assert_eq!(counting.commit_count.load(Ordering::SeqCst), 1);

    // (b) live session/set_name -> unsubscribe -> reload -> retry with same key.
    let sid_b = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rev_b = store.load(&sid_b).unwrap().commit_seq.as_u64();
    let first_live = client
        .call(
            methods::SESSION_SET_NAME,
            json!({
                "session_id": sid_b,
                "name": "live-first",
                "client_request_id": "req-live-reload",
                "expected_revision": rev_b
            }),
        )
        .await;
    assert_eq!(first_live["name"], "live-first");
    client
        .call(methods::SESSION_UNSUBSCRIBE, json!({ "session_id": sid_b }))
        .await;
    client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid_b }))
        .await;
    let retry_reloaded = client
        .call(
            methods::SESSION_SET_NAME,
            json!({
                "session_id": sid_b,
                "name": "overwritten",
                "client_request_id": "req-live-reload",
                "expected_revision": rev_b
            }),
        )
        .await;
    assert_eq!(retry_reloaded, first_live);
    assert_eq!(counting.commit_count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn live_session_name_syncs_across_switch_leaf_and_extension_commands() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        factory_for(store.clone(), Default::default(), Default::default()),
    );
    client.initialize().await;

    let sid = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root = store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();
    let _branch_b = store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::user("branch-b"),
            },
        )
        .unwrap();
    client
        .call(
            methods::SESSION_SET_NAME,
            json!({ "session_id": sid, "name": "branch-b" }),
        )
        .await;
    let branch_b_leaf = store.load(&sid).unwrap().leaf.unwrap();

    // Create branch A off root and rename it to "branch-a".
    store.set_leaf(&sid, &root.id).unwrap();
    let _branch_a = store
        .append(
            &sid,
            EntryKind::Message {
                message: Message::user("branch-a"),
            },
        )
        .unwrap();
    client
        .call(
            methods::SESSION_SET_NAME,
            json!({ "session_id": sid, "name": "branch-a" }),
        )
        .await;
    let branch_a_leaf = store.load(&sid).unwrap().leaf.unwrap();
    let _ = client.take_state_changed_names();

    // Switch back to unnamed root -> snapshot omits name and StateChanged clears it.
    client
        .call(
            methods::SESSION_SWITCH_LEAF,
            json!({ "session_id": sid, "entry_id": root.id }),
        )
        .await;
    let root_snap = client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid }))
        .await;
    assert!(
        root_snap["snapshot"]["info"].get("name").is_none(),
        "unnamed root must not retain stale branch-a name: {root_snap}"
    );
    assert!(
        client.take_state_changed_names().contains(&None),
        "expected StateChanged clearing name to None"
    );

    // Switch to branch B -> snapshot and StateChanged show "branch-b".
    client
        .call(
            methods::SESSION_SWITCH_LEAF,
            json!({ "session_id": sid, "entry_id": branch_b_leaf }),
        )
        .await;
    let b_snap = client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid }))
        .await;
    assert_eq!(b_snap["snapshot"]["info"]["name"], "branch-b");
    assert!(
        client
            .take_state_changed_names()
            .contains(&Some("branch-b".to_string()))
    );

    // Switch back to branch A -> "branch-a".
    client
        .call(
            methods::SESSION_SWITCH_LEAF,
            json!({ "session_id": sid, "entry_id": branch_a_leaf }),
        )
        .await;
    let a_snap = client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid }))
        .await;
    assert_eq!(a_snap["snapshot"]["info"]["name"], "branch-a");
    let _ = client.take_state_changed_names();

    // Command/extension set_session_name and clear_session_name stay in sync.
    client
        .call(
            methods::COMMAND_RUN,
            json!({ "session_id": sid, "name": "rename", "arguments": "cmd-name" }),
        )
        .await;
    let cmd_snap = client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid }))
        .await;
    assert_eq!(cmd_snap["snapshot"]["info"]["name"], "cmd-name");
    assert!(
        client
            .take_state_changed_names()
            .contains(&Some("cmd-name".to_string()))
    );

    client
        .call(
            methods::COMMAND_RUN,
            json!({ "session_id": sid, "name": "clear_name", "arguments": "" }),
        )
        .await;
    let cleared_snap = client
        .call(methods::SESSION_LOAD, json!({ "session_id": sid }))
        .await;
    assert!(cleared_snap["snapshot"]["info"].get("name").is_none());
    assert!(client.take_state_changed_names().contains(&None));
}

#[tokio::test]
async fn cold_killed_children_return_session_killed_regardless_of_interactivity() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent_id = store.create().unwrap().id;
    let killed_interactive = store.create().unwrap().id;
    let e_int = store
        .append(
            &killed_interactive,
            EntryKind::Message {
                message: Message::user("seed"),
            },
        )
        .unwrap();
    let killed_readonly = store.create().unwrap().id;
    let e_ro = store
        .append(
            &killed_readonly,
            EntryKind::Message {
                message: Message::user("seed"),
            },
        )
        .unwrap();

    let children = Arc::new(StdMutex::new(vec![
        descriptor(
            &killed_interactive,
            &parent_id,
            SubsessionState::Killed,
            true,
        ),
        descriptor(&killed_readonly, &parent_id, SubsessionState::Killed, false),
    ]));
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        factory_for(store.clone(), Default::default(), children),
    );
    client.initialize().await;
    // Register parent so parent-published child descriptors are visible while children stay cold.
    client
        .call(methods::SESSION_LOAD, json!({ "session_id": parent_id }))
        .await;

    for (cid, eid) in [
        (&killed_interactive, &e_int.id),
        (&killed_readonly, &e_ro.id),
    ] {
        for (method, params) in [
            (
                methods::SESSION_SET_NAME,
                json!({ "session_id": cid, "name": "nope" }),
            ),
            (
                methods::SESSION_SET_LABEL,
                json!({ "session_id": cid, "entry_id": eid, "label": "pin" }),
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
}

#[tokio::test]
async fn board_task_and_attachment_mutations_reject_killed_and_non_interactive_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent_id = store.create().unwrap().id;
    let killed_cold = store.create().unwrap().id;
    let ro_cold = store.create().unwrap().id;
    let killed_live = store.create().unwrap().id;
    let ro_live = store.create().unwrap().id;

    let subsessions = Arc::new(StdMutex::new(HashMap::from([
        (
            killed_live.clone(),
            descriptor(&killed_live, &parent_id, SubsessionState::Killed, true),
        ),
        (
            ro_live.clone(),
            descriptor(&ro_live, &parent_id, SubsessionState::Idle, false),
        ),
    ])));
    let children = Arc::new(StdMutex::new(vec![
        descriptor(&killed_cold, &parent_id, SubsessionState::Killed, true),
        descriptor(&ro_cold, &parent_id, SubsessionState::Idle, false),
    ]));
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        factory_for(store.clone(), subsessions, children),
    );
    client.initialize().await;
    for sid in [&parent_id, &killed_live, &ro_live] {
        client
            .call(methods::SESSION_LOAD, json!({ "session_id": sid }))
            .await;
    }

    for (sid, expected_reason) in [
        (&killed_cold, "session_killed"),
        (&ro_cold, "session_read_only"),
        (&killed_live, "session_killed"),
        (&ro_live, "session_read_only"),
    ] {
        for (method, params) in [
            (
                methods::BOARD_POST,
                json!({ "session_id": sid, "board_id": "b1", "body": "hi" }),
            ),
            (
                methods::BOARD_MARK_READ,
                json!({
                    "session_id": sid,
                    "board_id": "b1",
                    "member_id": "m1",
                    "last_read_seq": 1
                }),
            ),
            (
                methods::TASK_STOP,
                json!({ "session_id": sid, "task_id": "t1" }),
            ),
            (
                methods::TASK_SEND_INPUT,
                json!({ "session_id": sid, "task_id": "t1", "input": "x" }),
            ),
            (
                methods::ATTACHMENT_BEGIN,
                json!({
                    "session_id": sid,
                    "upload_id": format!("u-{sid}"),
                    "name": "a.txt",
                    "mime": "text/plain",
                    "total_bytes": 1,
                    "total_chunks": 1,
                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                }),
            ),
        ] {
            let err = client.call_err(method, params).await;
            assert_eq!(
                err["code"],
                error_codes::INVALID_STATE,
                "{method} on {sid}: {err}"
            );
            assert_eq!(
                err["data"]["details"]["reason"], expected_reason,
                "{method} on {sid}: {err}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_in_flight_session_delete_coalesces_matching_key_and_rejects_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let file_store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let entered = Arc::new(Notify::new());
    let gate = Arc::new((StdMutex::new(false), std::sync::Condvar::new()));
    let counting = Arc::new(CountingStore {
        inner: file_store,
        commit_count: AtomicUsize::new(0),
        delete_count: AtomicUsize::new(0),
        delete_gate: Some((entered.clone(), gate.clone())),
    });
    let store: Arc<dyn SessionStore> = counting.clone();
    let sid = store.create().unwrap().id;
    let (mut client, _h) = spawn(
        server_config(dir.path(), store.clone()),
        factory_for(store.clone(), Default::default(), Default::default()),
    );
    client.initialize().await;

    let id1 = client
        .send_no_wait(
            methods::SESSION_DELETE,
            json!({ "session_id": sid, "client_request_id": "del-same" }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("first delete entered store.delete");

    // Duplicate retry with the same client_request_id waits and gets the leader's success.
    let id2 = client
        .send_no_wait(
            methods::SESSION_DELETE,
            json!({ "session_id": sid, "client_request_id": "del-same" }),
        )
        .await;
    // Different client_request_id fails closed while the first delete owns the tombstone.
    let id3 = client
        .send_no_wait(
            methods::SESSION_DELETE,
            json!({ "session_id": sid, "client_request_id": "del-other" }),
        )
        .await;
    let r3 = tokio::time::timeout(Duration::from_secs(2), client.wait_for_id(id3))
        .await
        .expect("conflicting delete returns promptly while leader is in flight");
    assert_eq!(r3["error"]["code"], error_codes::SESSION_NOT_FOUND);

    {
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let r1 = tokio::time::timeout(Duration::from_secs(2), client.wait_for_id(id1))
        .await
        .expect("first delete finishes");
    let r2 = tokio::time::timeout(Duration::from_secs(2), client.wait_for_id(id2))
        .await
        .expect("coalesced retry finishes");
    assert_eq!(r1["result"]["deleted"], true, "{r1}");
    assert_eq!(r2["result"]["deleted"], true, "{r2}");
    assert_eq!(counting.delete_count.load(Ordering::SeqCst), 1);
}
