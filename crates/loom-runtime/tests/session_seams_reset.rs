mod extension_support;
mod seam_support;
mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, LoomError, Message, ModelEvent, PermissionMode,
    Role, ToolGroup,
};
use loom_ext::{
    Generation, InputDelivery, InputOutcome, RuntimeInputRequest, UiDescriptor, UiDescriptorSink,
    UiSlot,
};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_session::{
    EntryId, EntryKind, ExtensionStateSnapshot, Session, SessionEntry, SessionStore, SessionSummary,
};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::json;

use extension_support::{RecordingHost, execution_scope, snapshot_with_extension};
use seam_support::{RecordingRebuildHook, rule, shared_log};
use session_support::{TestEnv, TestTool, bypass_config};

struct FailingAppendStore {
    inner: Arc<MemorySessionStore>,
    fail_append_transaction: AtomicBool,
}

impl FailingAppendStore {
    fn new(inner: Arc<MemorySessionStore>) -> Self {
        Self {
            inner,
            fail_append_transaction: AtomicBool::new(false),
        }
    }

    fn arm(&self) {
        self.fail_append_transaction.store(true, Ordering::SeqCst);
    }

    fn disarm(&self) {
        self.fail_append_transaction.store(false, Ordering::SeqCst);
    }
}

impl SessionStore for FailingAppendStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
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

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        if self.fail_append_transaction.load(Ordering::SeqCst) {
            return Err(LoomError::session("snapshot append failed"));
        }
        self.inner.append_transaction(id, decide)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

fn descriptor(id: &str, ephemeral: bool) -> UiDescriptor {
    UiDescriptor {
        extension: "fake-ext".to_string(),
        id: id.to_string(),
        slot: UiSlot::Status,
        text: "running".to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral,
    }
}

fn text_of_message(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn gated_hooks(host: Arc<RecordingHost>) -> RuntimeHooks {
    RuntimeHooks::new()
        .with_tool(Arc::new(TestTool::new("gated-tool")))
        .with_tool_groups([ToolGroup::new("web", "browse", ["gated-tool"], false)])
        .with_extension_host(host, execution_scope("placeholder", "placeholder"))
}

fn populate_ephemeral_state(session: &RuntimeSession) {
    let runtime = session.extension_runtime();
    runtime
        .set_descriptor(
            "fake-ext",
            Generation::new(1),
            descriptor("status-1", false),
        )
        .unwrap();
    let queued = runtime.admit_request(
        "fake-ext",
        Generation::new(1),
        RuntimeInputRequest::new(
            "user",
            InputDelivery::Queue,
            "wake-1",
            AgentInput::text("queued wake"),
        ),
    );
    assert_eq!(queued.outcome, InputOutcome::Queued);
    assert!(queued.wake);
    runtime.push_state_update(ExtensionStateSnapshot {
        extension: "fake-ext".to_string(),
        key: "progress".to_string(),
        revision: 1,
        value: json!({"done": false}),
        status: None,
    });
    runtime.set_last_trigger("background");
    session.steer("stale steering");
    assert!(runtime.local_user_pending());
}

#[tokio::test]
async fn reset_to_new_session_swaps_identity_clears_state_and_writes_initial_entries() {
    let env = TestEnv::new();
    let host = Arc::new(RecordingHost::new(snapshot_with_extension(
        "fake-ext",
        1,
        |_| {},
    )));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("fresh reply"),
    )]]));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        gated_hooks(host.clone()),
    );
    let old_id = session.session_id().to_string();
    session.toolkit().activate_group("web").unwrap();
    assert_eq!(session.add_permission_rule(rule("session-added")), Ok(true));
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    populate_ephemeral_state(&session);
    let old_entries = env.store.entries(&old_id).unwrap();
    assert_eq!(old_entries.len(), 3);
    let marker = host.log().len();

    let new_id = session.reset_to_new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(session.session_id(), new_id);
    assert_eq!(session.extension_runtime().session_id(), new_id);
    assert!(
        env.store
            .list()
            .unwrap()
            .iter()
            .any(|summary| summary.id == new_id)
    );

    let entries = env.store.entries(&new_id).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(matches!(
        &entries[0].kind,
        EntryKind::ModelChange { model, provider }
            if model == "gpt-4o-mini" && provider.as_deref() == Some("openai")
    ));
    assert!(matches!(entries[1].kind, EntryKind::PromptSnapshot { .. }));
    let old_after = env.store.entries(&old_id).unwrap();
    assert_eq!(old_after.len(), old_entries.len());
    assert_eq!(old_after[0].id, old_entries[0].id);
    assert_eq!(old_after[1].id, old_entries[1].id);

    {
        let runtime = session.extension_runtime();
        assert_eq!(runtime.queued_wake_count(), 0);
        assert_eq!(runtime.last_trigger(), "user");
        assert!(!runtime.local_user_pending());
    }
    assert!(session.take_extension_state_updates().is_empty());
    assert!(session.take_wake_inputs().is_empty());
    assert!(session.ui_descriptor_state().0.is_empty());

    assert!(session.toolkit().active_groups().is_empty());
    assert_eq!(session.toolkit().groups().len(), 1);
    assert!(
        !session
            .toolkit()
            .active_definitions()
            .iter()
            .any(|definition| definition.name == "gated-tool")
    );

    let log = host.log();
    let after = &log[marker..];
    assert!(after.iter().any(|entry| entry == "clear_ephemeral"));
    assert!(after.iter().any(|entry| entry == "session_start:Switch"));
    assert!(
        after
            .iter()
            .any(|entry| entry.contains(&format!("set_session_scope:{new_id}"))),
        "{after:?}"
    );
    let last_scope = host.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, new_id);
    assert_eq!(last_scope.agent_id, new_id);

    let reason = session
        .run_turn("fresh", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| text_of_message(message) == "fresh")
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|message| text_of_message(message) != "stale steering")
    );
    assert!(matches!(&entries[0].kind, EntryKind::ModelChange { .. }));

    session
        .extension_runtime()
        .set_descriptor(
            "fake-ext",
            Generation::new(1),
            descriptor("after-reset", true),
        )
        .unwrap();
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    session.clear_ui_descriptors();
    assert!(session.ui_descriptor_state().0.is_empty());
    session.shutdown();
}

#[test]
fn reset_to_new_session_rebuild_rejection_restores_session_and_extension_state() {
    let env = TestEnv::new();
    let host = Arc::new(RecordingHost::new(snapshot_with_extension(
        "fake-ext",
        1,
        |_| {},
    )));
    let hook = Arc::new(RecordingRebuildHook::new("guard", shared_log()));
    let hooks = gated_hooks(host.clone()).with_rebuild_hook(hook.clone());
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        hooks,
    );
    let old_id = session.session_id().to_string();
    session.toolkit().activate_group("web").unwrap();
    assert_eq!(session.add_permission_rule(rule("session-added")), Ok(true));
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    populate_ephemeral_state(&session);
    let old_entries = env.store.entries(&old_id).unwrap();
    let marker = host.log().len();
    hook.clear_views();
    hook.set_reject(Some("reset rejected"));

    let error = session.reset_to_new_session().unwrap_err();
    assert!(error.to_string().contains("reset rejected"), "{error}");
    assert_eq!(session.session_id(), old_id);
    assert_eq!(session.extension_runtime().session_id(), old_id);
    let sessions = env.store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, old_id);
    let after = env.store.entries(&old_id).unwrap();
    assert_eq!(
        after.len(),
        old_entries.len(),
        "{:?}",
        after
            .iter()
            .map(|entry| format!("{:?}", entry.kind))
            .collect::<Vec<_>>()
    );
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    assert!(
        session
            .toolkit()
            .active_definitions()
            .iter()
            .any(|definition| definition.name == "gated-tool")
    );
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    assert_eq!(session.extension_runtime().queued_wake_count(), 1);
    assert_eq!(session.take_extension_state_updates().len(), 1);
    assert_eq!(session.extension_runtime().last_trigger(), "background");
    assert!(session.extension_runtime().local_user_pending());
    assert_eq!(hook.before_views().len(), 1);
    assert!(hook.after_views().is_empty());

    let log = host.log();
    let after = &log[marker..];
    assert!(!after.iter().any(|entry| entry == "clear_ephemeral"));
    assert!(!after.iter().any(|entry| entry == "session_start:Switch"));
    let last_scope = host.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, old_id);
    assert_eq!(last_scope.agent_id, old_id);

    hook.set_reject(None);
    let new_id = session.reset_to_new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(session.session_id(), new_id);
    assert!(session.ui_descriptor_state().0.is_empty());
    assert_eq!(session.extension_runtime().last_trigger(), "user");
    env.store
        .delete(&new_id)
        .expect("rollback cleanup keeps store deletable");
    session.shutdown();
}

#[tokio::test]
async fn reset_to_new_session_append_failure_deletes_new_session_and_restores_old() {
    let env = TestEnv::new();
    let host = Arc::new(RecordingHost::new(snapshot_with_extension(
        "fake-ext",
        1,
        |_| {},
    )));
    let failing = Arc::new(FailingAppendStore::new(env.store.clone()));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_session_store(failing.clone());
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("after rollback")),
        ]]))),
        options,
        gated_hooks(host.clone()),
    )
    .unwrap();
    let old_id = session.session_id().to_string();
    session.toolkit().activate_group("web").unwrap();
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .unwrap();
    populate_ephemeral_state(&session);
    let old_entries = env.store.entries(&old_id).unwrap();
    let marker = host.log().len();

    failing.arm();
    let error = session.reset_to_new_session().unwrap_err();
    failing.disarm();
    assert!(
        error.to_string().contains("snapshot append failed"),
        "{error}"
    );
    assert_eq!(session.session_id(), old_id);
    assert_eq!(session.extension_runtime().session_id(), old_id);
    let sessions = env.store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, old_id);
    let after_entries = env.store.entries(&old_id).unwrap();
    assert_eq!(
        after_entries.len(),
        old_entries.len(),
        "{:?}",
        after_entries
            .iter()
            .map(|entry| format!("{:?}", entry.kind))
            .collect::<Vec<_>>()
    );
    assert!(
        after_entries
            .iter()
            .zip(old_entries.iter())
            .all(|(a, b)| a.id == b.id)
    );
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    assert!(
        session
            .toolkit()
            .active_definitions()
            .iter()
            .any(|definition| definition.name == "gated-tool")
    );
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    assert_eq!(session.extension_runtime().queued_wake_count(), 1);
    assert_eq!(session.take_extension_state_updates().len(), 1);
    assert_eq!(session.extension_runtime().last_trigger(), "background");
    assert!(session.extension_runtime().local_user_pending());

    let log = host.log();
    let after = &log[marker..];
    assert!(!after.iter().any(|entry| entry == "clear_ephemeral"));
    assert!(!after.iter().any(|entry| entry == "session_start:Switch"));
    let last_scope = host.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, old_id);
    assert_eq!(last_scope.agent_id, old_id);

    let mut assistant = String::new();
    session
        .run_turn("continue", CancellationToken::new(), &mut |event| {
            if let loom_core::AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                assistant = text_of_message(message);
            }
        })
        .await
        .unwrap();
    assert_eq!(assistant, "after rollback");
    session.shutdown();
}
