mod extension_support;
mod seam_support;
mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, LoomError, Message, ModelEvent, PermissionMode,
    Role, ToolGroup,
};
use loom_ext::abi::{
    InputDelivery, InputOutcome, InputRequest, SERVICE_INPUT_ADMISSION, SERVICE_SESSION_LOG,
    SERVICE_UI,
};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_session::{EntryId, EntryKind, Session, SessionEntry, SessionStore, SessionSummary};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use loom_ui_contract::{UiDescriptor, UiSlot};
use serde_json::json;

use extension_support::{RecordingAdapter, RecordingSource, TestExt, invoke_service, spec_with};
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

fn gated_hooks() -> RuntimeHooks {
    RuntimeHooks::new()
        .with_tool(Arc::new(TestTool::new("gated-tool")))
        .with_tool_groups([ToolGroup::new("web", "browse", ["gated-tool"], false)])
}

async fn populate_ephemeral_state(session: &RuntimeSession) {
    let controller = session
        .extension_controller()
        .expect("extension controller");
    let scope = session.main_scope();
    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_UI,
        "set_descriptor",
        json!({ "descriptor": descriptor("status-1", false) }),
    )
    .await
    .unwrap();
    let req = InputRequest::new(
        "user",
        InputDelivery::Queue,
        "wake-1",
        AgentInput::text("queued wake"),
    );
    let out = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(&req).unwrap(),
    )
    .await
    .unwrap();
    let outcome: InputOutcome = serde_json::from_value(out).unwrap();
    assert_eq!(
        outcome,
        InputOutcome::Admitted {
            delivery: InputDelivery::Queue
        }
    );
    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope,
        SERVICE_SESSION_LOG,
        "set_state",
        json!({ "key": "progress", "value": { "done": false } }),
    )
    .await
    .unwrap();
    controller
        .admitter
        .set_last_trigger(session.session_id(), "background");
    session.steer("stale steering");
    assert!(
        controller
            .admitter
            .local_user_pending_flag()
            .load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn reset_to_new_session_swaps_identity_clears_state_and_writes_initial_entries() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("fresh reply"),
    )]]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options()
            .with_extension_host_spec(spec_with(adapter.clone(), source)),
        gated_hooks(),
    )
    .unwrap();
    let old_id = session.session_id().to_string();
    session.toolkit().activate_group("web").unwrap();
    assert_eq!(session.add_permission_rule(rule("session-added")), Ok(true));
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    populate_ephemeral_state(&session).await;
    let old_entries = env.store.entries(&old_id).unwrap();
    assert_eq!(old_entries.len(), 4);
    let marker = adapter.log().len();

    let new_id = session.reset_to_new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(session.session_id(), new_id);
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

    let controller = session.extension_controller().unwrap().clone();
    assert_eq!(controller.admitter.queued_wake_count(&new_id), 0);
    assert_eq!(session.last_trigger(), "user");
    assert!(
        !controller
            .admitter
            .local_user_pending_flag()
            .load(Ordering::SeqCst)
    );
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

    let log = adapter.log();
    let after = &log[marker..];
    assert!(
        after.iter().any(|entry| entry == "session_start:Switch"),
        "{after:?}"
    );
    assert!(
        after
            .iter()
            .any(|entry| entry.contains(&format!("set_active_scope:{new_id}"))),
        "{after:?}"
    );
    let last_scope = adapter.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, new_id);
    assert_eq!(last_scope.agent_id, None);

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

    let scope = session.main_scope();
    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope,
        SERVICE_UI,
        "set_descriptor",
        json!({ "descriptor": descriptor("after-reset", true) }),
    )
    .await
    .unwrap();
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    session.clear_ui_descriptors();
    assert!(session.ui_descriptor_state().0.is_empty());
    session.shutdown();
}

#[tokio::test]
async fn reset_to_new_session_rebuild_rejection_restores_session_and_extension_state() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let hook = Arc::new(RecordingRebuildHook::new("guard", shared_log()));
    let hooks = gated_hooks().with_rebuild_hook(hook.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        env.options()
            .with_extension_host_spec(spec_with(adapter.clone(), source)),
        hooks,
    )
    .unwrap();
    let old_id = session.session_id().to_string();
    session.toolkit().activate_group("web").unwrap();
    assert_eq!(session.add_permission_rule(rule("session-added")), Ok(true));
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    populate_ephemeral_state(&session).await;
    let old_entries = env.store.entries(&old_id).unwrap();
    let marker = adapter.log().len();
    hook.clear_views();
    hook.set_reject(Some("reset rejected"));

    let error = session.reset_to_new_session().unwrap_err();
    assert!(error.to_string().contains("reset rejected"), "{error}");
    assert_eq!(session.session_id(), old_id);
    let sessions = env.store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, old_id);
    assert_eq!(env.store.entries(&old_id).unwrap().len(), old_entries.len());
    assert_eq!(session.toolkit().active_groups(), vec!["web".to_string()]);
    assert!(
        session
            .toolkit()
            .active_definitions()
            .iter()
            .any(|definition| definition.name == "gated-tool")
    );
    assert_eq!(session.ui_descriptor_state().0.len(), 1);
    let controller = session.extension_controller().unwrap().clone();
    assert_eq!(controller.admitter.queued_wake_count(&old_id), 1);
    assert_eq!(session.take_extension_state_updates().len(), 1);
    assert_eq!(session.last_trigger(), "background");
    assert!(
        controller
            .admitter
            .local_user_pending_flag()
            .load(Ordering::SeqCst)
    );
    assert_eq!(hook.before_views().len(), 1);
    assert!(hook.after_views().is_empty());

    let log = adapter.log();
    let after = &log[marker..];
    assert!(!after.iter().any(|entry| entry == "session_start:Switch"));
    let last_scope = adapter.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, old_id);
    assert_eq!(last_scope.agent_id, None);

    hook.set_reject(None);
    let new_id = session.reset_to_new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(session.session_id(), new_id);
    assert!(session.ui_descriptor_state().0.is_empty());
    assert_eq!(session.last_trigger(), "user");
    env.store
        .delete(&new_id)
        .expect("rollback cleanup keeps store deletable");
    session.shutdown();
}

#[tokio::test]
async fn reset_to_new_session_append_failure_deletes_new_session_and_restores_old() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let failing = Arc::new(FailingAppendStore::new(env.store.clone()));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_session_store(failing.clone())
        .with_extension_host_spec(spec_with(adapter.clone(), source));
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant_text(
                "after rollback",
            ))],
            vec![ModelEvent::Message(Message::assistant_text("after steer"))],
        ]))),
        options,
        gated_hooks(),
    )
    .unwrap();
    let old_id = session.session_id().to_string();
    session.toolkit().activate_group("web").unwrap();
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .unwrap();
    populate_ephemeral_state(&session).await;
    let old_entries = env.store.entries(&old_id).unwrap();
    let marker = adapter.log().len();

    failing.arm();
    let error = session.reset_to_new_session().unwrap_err();
    failing.disarm();
    assert!(
        error.to_string().contains("snapshot append failed"),
        "{error}"
    );
    assert_eq!(session.session_id(), old_id);
    let sessions = env.store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, old_id);
    let after_entries = env.store.entries(&old_id).unwrap();
    assert_eq!(after_entries.len(), old_entries.len());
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
    let controller = session.extension_controller().unwrap().clone();
    assert_eq!(controller.admitter.queued_wake_count(&old_id), 1);
    assert_eq!(session.take_extension_state_updates().len(), 1);
    assert_eq!(session.last_trigger(), "background");
    assert!(
        controller
            .admitter
            .local_user_pending_flag()
            .load(Ordering::SeqCst)
    );

    let log = adapter.log();
    let after = &log[marker..];
    assert!(!after.iter().any(|entry| entry == "session_start:Switch"));
    let last_scope = adapter.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, old_id);
    assert_eq!(last_scope.agent_id, None);

    let mut assistants = Vec::new();
    session
        .run_turn("continue", CancellationToken::new(), &mut |event| {
            if let loom_core::AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                assistants.push(text_of_message(message));
            }
        })
        .await
        .unwrap();
    // Stale steering preserved across rollback now delivers on turn 2 rather
    // than being orphaned by `rebuild_agent()`.
    assert_eq!(assistants, vec!["after rollback", "after steer"]);
    session.shutdown();
}

#[tokio::test]
async fn switch_session_resets_settle_budget_and_self_switch_preserves_state() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext").with_lifecycle(
        |event, scope, generation, router| async move {
            if matches!(event, loom_ext::abi::LifecycleEvent::AgentSettled { .. }) {
                let req = InputRequest::new(
                    "wake",
                    InputDelivery::Queue,
                    format!("settle-wake-{}", scope.session_id),
                    AgentInput::text("wake after settle"),
                );
                let _ = router
                    .invoke(loom_ext::abi::ServiceCall::new(
                        "fake-ext",
                        generation,
                        scope,
                        CancellationToken::new(),
                        SERVICE_INPUT_ADMISSION,
                        "request_input",
                        serde_json::to_value(&req).unwrap(),
                    ))
                    .await;
            }
            Ok(())
        },
    ));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        env.options()
            .with_extension_host_spec(spec_with(adapter, source))
            .with_max_settled_wake_continuations(3),
        gated_hooks(),
    )
    .unwrap();
    let session_id = session.session_id().to_string();
    assert_eq!(
        session
            .dispatch_settled("user", Some(AgentEndReason::Completed), None)
            .await
            .unwrap(),
        1
    );
    assert_eq!(session.settled_wake_continuations(), 1);
    populate_ephemeral_state(&session).await;
    let controller = session.extension_controller().unwrap().clone();
    assert_eq!(controller.admitter.queued_wake_count(&session_id), 2);
    assert_eq!(session.ui_descriptor_state().0.len(), 1);

    // Self-switch must not wipe the live session's extension state, UI descriptors, or settle budget.
    session.switch_session(&session_id).await.unwrap();
    assert_eq!(
        controller.admitter.queued_wake_count(&session_id),
        2,
        "switching to the active session id must not clear its live state"
    );
    assert_eq!(
        session.ui_descriptor_state().0.len(),
        1,
        "switching to the active session id must not reset its UI descriptors"
    );
    assert_eq!(
        session.settled_wake_continuations(),
        1,
        "switching to the active session id must preserve settle budget"
    );

    // Switching to another session resets the settle continuation budget.
    let other_id = env.store.create().unwrap().id;
    session.switch_session(&other_id).await.unwrap();
    assert_eq!(session.session_id(), other_id);
    assert_eq!(session.settled_wake_continuations(), 0);
    session.shutdown();
}
