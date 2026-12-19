mod subagent_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::config::{Config, SubagentDefinitionConfig};
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_coding_agent::tools::{SendMessageTool, StopSubagentTool};
use loom_coding_agent::{
    CodingPermissionSnapshot, SendMessageOutcome, SubagentContext, SubagentHost,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, HookRegistry, ModelParams, ModelProvider,
    PermissionMode, Role, Tool, ToolContext, Toolkit,
};
use loom_resources::ResourceSet;
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind, latest_prompt_snapshot,
};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, ChildState};
use loom_testing::ScriptedProvider;
use serde_json::json;

use subagent_support::{
    RoutingProvider, add_child_model_definition, assistant_text, child_metadata, child_session_id,
    definition_config, load_entries, notification_entries, run, session_entries, status_records,
    test_config, tool_call, tool_names, tool_result_text, user_texts, wait_for_notification,
    wait_for_notification_count, wait_until, workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn background_config() -> Config {
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        definition_config("background worker", Some("child-model"), None, vec![]),
    );
    config
}

fn parent_child_links(entries: &[EntryKind], child_id: &str) -> usize {
    entries
        .iter()
        .filter(|entry| matches!(
            entry,
            EntryKind::Custom {
                namespace: Some(namespace),
                data
            } if namespace == "subagent"
                && data.get("record").is_none()
                && data.get("child_session_id").and_then(|value| value.as_str()) == Some(child_id)
        ))
        .count()
}

#[tokio::test]
async fn respond_to_coordinator_reports_to_parent_and_cannot_be_removed() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "reporter",
        "child-model",
        SubagentDefinitionConfig {
            prompt: Some("REPORTER PROMPT".to_string()),
            ..definition_config(
                "reports progress",
                Some("child-model"),
                Some(vec!["read", "respond_to_coordinator"]),
                vec!["respond_to_coordinator"],
            )
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "report task", "subagent": "reporter"}),
        )],
    );
    provider.push_text("test-model", "parent done");
    provider.push_calls(
        "child-model",
        vec![(
            "call_report",
            "respond_to_coordinator",
            json!({"summary": "done", "message": "all set"}),
        )],
    );
    provider.push_text("child-model", "child final");

    let mut session =
        CodingSession::new_with_provider(&ws, config, provider.clone() as Arc<dyn ModelProvider>)
            .unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_for_cb = wakes.clone();
    session.set_wake_notifier(Arc::new(move || {
        wakes_for_cb.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(
        run(&mut session, "delegate report").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child final"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);

    let parent_requests = provider.requests_for("test-model");
    let root_tools = tool_names(parent_requests.last().unwrap());
    assert!(
        !root_tools.contains(&"respond_to_coordinator"),
        "root must not expose coordinator tool: {root_tools:?}"
    );
    let child_requests = provider.requests_for("child-model");
    assert_eq!(
        tool_names(&child_requests[0]),
        vec!["read", "respond_to_coordinator"]
    );
    let child_session = session.store().load(&child_id).unwrap();
    let snapshot = latest_prompt_snapshot(&child_session).unwrap().unwrap();
    assert_eq!(snapshot.tools, vec!["read", "respond_to_coordinator"]);
    let root_entries = session_entries(&session);
    let root_session = session.store().load(session.session_id()).unwrap();
    let root_snapshot = latest_prompt_snapshot(&root_session).unwrap().unwrap();
    assert!(
        !root_snapshot
            .tools
            .iter()
            .any(|name| name == "respond_to_coordinator"),
        "{:?}",
        root_snapshot.tools
    );

    let notifications = notification_entries(&root_entries);
    assert_eq!(notifications.len(), 1, "{notifications:?}");
    let (notified_id, kind, text, definition) = notifications[0];
    assert_eq!(notified_id, child_id);
    assert_eq!(kind, SubagentNotificationKind::Message);
    assert_eq!(text, "done\nall set");
    assert_eq!(definition, Some("reporter"));
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let wake_inputs = session.take_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    let framed = subagent_support::all_text(&wake_inputs[0].input.to_user_message());
    assert!(
        framed.starts_with("[subagent notification: message]"),
        "{framed}"
    );
    assert!(framed.contains(&format!("child: {child_id}")));
    assert!(framed.contains("definition: reporter"));
    assert!(framed.contains("done\nall set"));
}

#[tokio::test]
async fn send_message_steers_running_child() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "first task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.gate_next("child-model");
    provider.push_text("child-model", "first answer");
    provider.push_text("child-model", "second answer");

    let mut session = CodingSession::new_with_provider(
        &ws,
        background_config(),
        provider.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    assert!(wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await);

    provider.push(
        "test-model",
        tool_call(
            "call_send",
            "send_message",
            json!({"child_session_id": child_id, "text": "follow up"}),
        ),
    );
    provider.push_text("test-model", "sent done");
    run(&mut session, "send follow up").await;
    let sent = tool_result_text(&session, "send_message");
    assert_eq!(sent, format!("sent to {child_id}"));
    assert_eq!(provider.request_count("child-model"), 1);

    provider.release_gate("child-model");
    let notification = wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;
    let EntryKind::SubagentNotification { text, .. } = &notification else {
        panic!("expected notification");
    };
    assert_eq!(text, "second answer");
    assert_eq!(provider.request_count("child-model"), 2);
    let second_request = &provider.requests_for("child-model")[1];
    let second_users = user_texts(second_request);
    assert!(
        second_users.iter().any(|text| text == "follow up"),
        "{second_users:?}"
    );
    let child_entries = load_entries(&session.store(), &child_id);
    let user_follow_ups = child_entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                EntryKind::Message { message }
                    if message.role == Role::User
                        && subagent_support::all_text(message) == "follow up"
            )
        })
        .count();
    assert_eq!(user_follow_ups, 1);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant
                && subagent_support::all_text(message) == "second answer"
    )));
}

#[tokio::test]
async fn send_message_resumes_finished_child_without_new_link() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "first task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push_text("child-model", "first answer");
    provider.push_text("child-model", "resumed answer");

    let mut session = CodingSession::new_with_provider(
        &ws,
        background_config(),
        provider.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;

    provider.push(
        "test-model",
        tool_call(
            "call_send",
            "send_message",
            json!({"child_session_id": child_id, "text": "again"}),
        ),
    );
    provider.push_text("test-model", "resume done");
    run(&mut session, "send again").await;
    let sent = tool_result_text(&session, "send_message");
    assert_eq!(sent, format!("resumed {child_id}"));

    let notifications = wait_for_notification_count(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        2,
        TIMEOUT,
    )
    .await;
    let EntryKind::SubagentNotification { text, .. } = notifications.last().unwrap() else {
        panic!("expected notification");
    };
    assert_eq!(text, "resumed answer");
    let child_entries = load_entries(&session.store(), &child_id);
    let again_count = child_entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                EntryKind::Message { message }
                    if message.role == Role::User
                        && subagent_support::all_text(message) == "again"
            )
        })
        .count();
    assert_eq!(again_count, 1);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant
                && subagent_support::all_text(message) == "resumed answer"
    )));
    let parent_entries = session_entries(&session);
    assert_eq!(parent_child_links(&parent_entries, &child_id), 1);
}

#[tokio::test]
async fn send_message_cold_resumes_persisted_child_and_rejects_unowned() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        SubagentDefinitionConfig {
            prompt: Some("PINNED PROMPT".to_string()),
            ..definition_config(
                "pinned worker",
                Some("child-model"),
                Some(vec!["read", "grep"]),
                vec!["grep"],
            )
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "first task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push_text("child-model", "first answer");

    let mut session = CodingSession::new_with_provider(
        &ws,
        config.clone(),
        provider.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    let parent_id = session.session_id().to_string();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    wait_for_notification(
        &session.store(),
        &parent_id,
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;
    let child_entries = load_entries(&session.store(), &child_id);
    let metadata = child_metadata(&child_entries).expect("child metadata");
    assert_eq!(metadata["definition_spec"]["name"], json!("worker"));
    assert_eq!(
        metadata["definition_spec"]["prompt"],
        json!("PINNED PROMPT")
    );
    assert_eq!(metadata["depth"], json!(1));
    drop(session);

    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push(
        "test-model",
        tool_call(
            "call_send_cold",
            "send_message",
            json!({"child_session_id": child_id, "text": "cold again"}),
        ),
    );
    provider2.push_text("test-model", "cold done");
    provider2.push_text("child-model", "cold resumed answer");
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        config.clone(),
        &parent_id,
        provider2.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let records = recorded.clone();
    resumed.set_child_event_sink(Arc::new(move |id, event| {
        records.lock().unwrap().push((id, event));
    }));
    run(&mut resumed, "cold ping").await;
    let sent = tool_result_text(&resumed, "send_message");
    assert_eq!(sent, format!("resumed {child_id}"));
    let delivered = wait_until(TIMEOUT, || {
        load_entries(&resumed.store(), &parent_id).iter().any(|entry| matches!(
            entry,
            EntryKind::SubagentNotification { kind: SubagentNotificationKind::Completed, text, .. }
                if text == "cold resumed answer"
        ))
    })
    .await;
    assert!(delivered, "cold resume completion notification missing");
    let child_requests = provider2.requests_for("child-model");
    assert_eq!(child_requests.len(), 1);
    assert_eq!(
        tool_names(&child_requests[0]),
        vec!["read", "respond_to_coordinator"]
    );
    let system = child_requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("PINNED PROMPT"), "{system}");
    let users = user_texts(&child_requests[0]);
    assert!(users.iter().any(|text| text == "first task"), "{users:?}");
    assert!(users.iter().any(|text| text == "cold again"), "{users:?}");
    let child_entries = load_entries(&resumed.store(), &child_id);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant
                && subagent_support::all_text(message) == "cold resumed answer"
    )));
    let parent_entries = load_entries(&resumed.store(), &parent_id);
    assert_eq!(parent_child_links(&parent_entries, &child_id), 1);
    let wake_inputs = resumed.take_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    let framed = subagent_support::all_text(&wake_inputs[0].input.to_user_message());
    assert!(
        framed.starts_with("[subagent notification: completed]"),
        "{framed}"
    );
    assert!(framed.contains("cold resumed answer"));
    let recorded = recorded.lock().unwrap().clone();
    assert!(recorded.iter().any(|(id, event)| {
        id == &child_id
            && matches!(
                event,
                AgentEvent::MessageEnd { message }
                    if message.role == Role::User
                        && subagent_support::all_text(message) == "cold again"
            )
    }));

    let provider3 = Arc::new(RoutingProvider::new());
    provider3.push(
        "test-model",
        tool_call(
            "call_send_hijack",
            "send_message",
            json!({"child_session_id": child_id, "text": "hijack"}),
        ),
    );
    provider3.push_text("test-model", "done");
    let mut other =
        CodingSession::new_with_provider(&ws, config, provider3.clone() as Arc<dyn ModelProvider>)
            .unwrap();
    run(&mut other, "try hijack").await;
    let err = tool_result_text(&other, "send_message");
    assert!(err.contains("unknown child session"), "{err}");
    assert_ne!(other.session_id(), parent_id);
}

struct CallbackProvider {
    callback: Box<dyn Fn(&loom_core::ModelRequest) -> loom_core::ModelStream + Send + Sync>,
    requests: Mutex<Vec<String>>,
}

impl CallbackProvider {
    fn new(
        callback: impl Fn(&loom_core::ModelRequest) -> loom_core::ModelStream + Send + Sync + 'static,
    ) -> Self {
        Self {
            callback: Box::new(callback),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn request_count(&self, model: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request_model| request_model.as_str() == model)
            .count()
    }
}

impl ModelProvider for CallbackProvider {
    fn name(&self) -> &str {
        "callback"
    }

    fn stream(&self, request: loom_core::ModelRequest) -> loom_core::ModelStream {
        self.requests.lock().unwrap().push(request.model.clone());
        (self.callback)(&request)
    }
}

fn child_tool_result_text(entries: &[EntryKind], tool_name: &str) -> String {
    for entry in entries {
        if let EntryKind::Message { message } = entry
            && message.role == Role::Tool
        {
            for block in &message.content {
                if let loom_core::ContentBlock::ToolResult {
                    tool_name: Some(name),
                    content,
                    ..
                } = block
                    && name == tool_name
                {
                    return content
                        .iter()
                        .filter_map(|block| match block {
                            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
    }
    panic!("no child tool result for `{tool_name}`");
}

fn tool_text(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_context() -> ToolContext {
    ToolContext {
        call_id: "call".to_string(),
        tool_name: "tool".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

#[tokio::test]
async fn live_send_and_stop_reject_unowned_callers_and_allow_owner() {
    let (_dir, ws) = workspace();
    let mut config = background_config();
    config.subagent.max_depth = Some(3);
    let provider = Arc::new(RoutingProvider::new());
    provider.pending_forever("child-model");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&ws)));
    let parent = store.create().unwrap();
    let other = store.create().unwrap();
    let context = SubagentContext {
        workspace: ws.clone(),
        store: store.clone(),
        services: None,
        provider: provider.clone() as Arc<dyn ModelProvider>,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config,
        session_id: parent.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&ws, &parent.id),
        ),
        resources: Arc::new(ResourceSet::default()),
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: Default::default(),
        #[cfg(feature = "scripting")]
        extension_hooks: loom_core::HookRegistry::new(),
        #[cfg(feature = "scripting")]
        extension_set: None,
    };
    let host = SubagentHost::new(context).unwrap();
    let definition = host.resolve_definition("worker").unwrap();
    let spec = ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition.clone())
        .with_depth(1);
    let handle = host
        .delegate_background(spec, "long task", false, None)
        .await
        .unwrap();
    let child_id = handle.child_session_id;
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(
        started,
        "background child did not start: status={:?}",
        host.runtime().child_status(&child_id)
    );
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        ChildState::Running
    );

    for caller in [other.id.clone(), child_id.clone()] {
        let send = SendMessageTool::new(host.clone()).with_caller_session(caller.clone());
        let result = send
            .execute(
                json!({"child_session_id": child_id, "text": "hijack"}),
                tool_context(),
            )
            .await;
        assert!(result.is_error, "unowned send from {caller} must fail");
        let text = tool_text(&result);
        assert!(text.contains("unknown child session"), "{text}");
        assert_eq!(
            host.runtime().child_status(&child_id).unwrap().state,
            ChildState::Running
        );

        let stop = StopSubagentTool::new(host.clone()).with_caller_session(caller.clone());
        let result = stop
            .execute(json!({"child_session_id": child_id}), tool_context())
            .await;
        assert!(result.is_error, "unowned stop from {caller} must fail");
        let text = tool_text(&result);
        assert!(text.contains("unknown child session"), "{text}");
        assert_eq!(
            host.runtime().child_status(&child_id).unwrap().state,
            ChildState::Running
        );
    }

    let sent = host.send_message(&child_id, "owned follow up").unwrap();
    assert_eq!(sent, SendMessageOutcome::Sent);
    let stop = StopSubagentTool::new(host.clone());
    let result = stop
        .execute(json!({"child_session_id": child_id}), tool_context())
        .await;
    assert!(!result.is_error, "{}", tool_text(&result));
    assert_eq!(tool_text(&result), format!("stopped {child_id}"));
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        ChildState::Stopped
    );

    provider.pending_forever("child-model");
    let grandchild = host
        .delegate_background(
            ChildSessionSpec::new(child_id.clone(), ChildSessionMode::Fresh)
                .with_definition(definition)
                .with_depth(2),
            "nested long task",
            false,
            None,
        )
        .await
        .unwrap()
        .child_session_id;
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 2).await;
    assert!(started, "grandchild did not start");
    let root_stop = StopSubagentTool::new(host.clone())
        .execute(json!({"child_session_id": grandchild}), tool_context())
        .await;
    assert!(root_stop.is_error, "root must not stop a grandchild");
    assert!(tool_text(&root_stop).contains("unknown child session"));
    let child_stop = StopSubagentTool::new(host.clone())
        .with_caller_session(child_id.clone())
        .execute(json!({"child_session_id": grandchild}), tool_context())
        .await;
    assert!(!child_stop.is_error, "{}", tool_text(&child_stop));
    assert_eq!(tool_text(&child_stop), format!("stopped {grandchild}"));
    assert_eq!(
        host.runtime().child_status(&grandchild).unwrap().state,
        ChildState::Stopped
    );
}

#[tokio::test]
async fn nested_child_stop_tool_is_scoped_to_the_child_session() {
    let (_dir, ws) = workspace();
    let mut config = background_config();
    config.subagent.max_depth = Some(2);
    let sibling_id = Arc::new(Mutex::new(None::<String>));
    let shared_sibling = sibling_id.clone();
    let step = Arc::new(Mutex::new(0usize));
    let shared_step = step.clone();
    let provider = Arc::new(CallbackProvider::new(move |request| {
        if request.model == "child-model" {
            return Box::pin(futures::stream::pending());
        }
        let current = {
            let mut guard = shared_step.lock().unwrap();
            let current = *guard;
            *guard += 1;
            current
        };
        let events = match current {
            0 => subagent_support::assistant_calls(vec![(
                "call_bg",
                "delegate",
                json!({"prompt": "sibling task", "subagent": "worker", "run_in_background": true}),
            )]),
            1 => assistant_text("parent one"),
            2 => subagent_support::assistant_calls(vec![(
                "call_child_delegate",
                "delegate",
                json!({"prompt": "child task"}),
            )]),
            3 => {
                let sibling = shared_sibling
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("sibling child id");
                subagent_support::assistant_calls(vec![(
                    "call_stop_sibling",
                    "stop_subagent",
                    json!({"child_session_id": sibling}),
                )])
            }
            4 => assistant_text("child done"),
            _ => assistant_text("parent done"),
        };
        Box::pin(futures::stream::iter(events))
    }));
    let mut session =
        CodingSession::new_with_provider(&ws, config, provider.clone() as Arc<dyn ModelProvider>)
            .unwrap();
    run(&mut session, "start sibling").await;
    let live_sibling = child_session_id(&tool_result_text(&session, "delegate"));
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(started, "sibling child did not start");
    *sibling_id.lock().unwrap() = Some(live_sibling);

    run(&mut session, "delegate child").await;
    let nested_child = child_session_id(&tool_result_text(&session, "delegate"));
    let child_entries = load_entries(&session.store(), &nested_child);
    let stop_error = child_tool_result_text(&child_entries, "stop_subagent");
    assert!(stop_error.contains("unknown child session"), "{stop_error}");
    assert_eq!(provider.request_count("test-model"), 6);
}

#[tokio::test]
async fn leaf_and_non_leaf_child_tools_follow_max_depth() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(2);
    let provider = Arc::new(ScriptedProvider::new(vec![
        subagent_support::assistant_calls(vec![(
            "call_parent",
            "delegate",
            json!({"prompt": "child one"}),
        )]),
        subagent_support::assistant_calls(vec![(
            "call_child",
            "delegate",
            json!({"prompt": "leaf task"}),
        )]),
        assistant_text("leaf done"),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::new_with_provider(&ws, config, provider.clone()).unwrap();
    assert_eq!(run(&mut session, "nested").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let parent_tools = tool_names(&requests[0]);
    assert!(
        !parent_tools.contains(&"respond_to_coordinator"),
        "{parent_tools:?}"
    );
    let child_tools = tool_names(&requests[1]);
    for expected in [
        "delegate",
        "send_message",
        "stop_subagent",
        "respond_to_coordinator",
    ] {
        assert!(
            child_tools.contains(&expected),
            "child missing {expected}: {child_tools:?}"
        );
    }
    let leaf_tools = tool_names(&requests[2]);
    for excluded in ["delegate", "send_message", "stop_subagent"] {
        assert!(
            !leaf_tools.contains(&excluded),
            "leaf must exclude {excluded}: {leaf_tools:?}"
        );
    }
    assert!(
        leaf_tools.contains(&"respond_to_coordinator"),
        "{leaf_tools:?}"
    );

    let statuses = status_records(&session_entries(&session));
    assert!(
        statuses
            .iter()
            .any(|record| record["status"] == "completed")
    );
}

#[tokio::test]
async fn default_leaf_child_excludes_coordination_tools() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        subagent_support::assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "leaf task"}),
        )]),
        assistant_text("leaf done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&ws, test_config(), provider.clone()).unwrap();
    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let child_tools = tool_names(&requests[1]);
    for excluded in ["delegate", "send_message", "stop_subagent"] {
        assert!(!child_tools.contains(&excluded), "{child_tools:?}");
    }
    assert!(
        child_tools.contains(&"respond_to_coordinator"),
        "{child_tools:?}"
    );
}

#[tokio::test]
async fn nested_child_report_reaches_real_parent() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(2);
    config.subagents.insert(
        "nested".to_string(),
        definition_config("nested worker", None, None, vec![]),
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_parent",
            "delegate",
            json!({"prompt": "child task", "subagent": "nested"}),
        ),
    );
    provider.push(
        "test-model",
        tool_call(
            "call_grandchild",
            "delegate",
            json!({"prompt": "grandchild task"}),
        ),
    );
    provider.push_text("test-model", "grandchild done");
    provider.push(
        "test-model",
        tool_call(
            "call_report",
            "respond_to_coordinator",
            json!({"summary": "done", "message": "nested report"}),
        ),
    );
    provider.push_text("test-model", "child final");
    provider.push_text("test-model", "parent done");

    let mut session =
        CodingSession::new_with_provider(&ws, config, provider.clone() as Arc<dyn ModelProvider>)
            .unwrap();
    run(&mut session, "root task").await;
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child final"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);
    let root_entries = session_entries(&session);
    let root_notifications = notification_entries(&root_entries);
    assert!(
        root_notifications.iter().any(|(id, kind, text, _)| {
            *id == child_id
                && *kind == SubagentNotificationKind::Message
                && text.contains("nested report")
        }),
        "root must receive a nested child report: {root_notifications:?}"
    );
    let child_entries = load_entries(&session.store(), &child_id);
    assert!(
        notification_entries(&child_entries)
            .iter()
            .all(|(_, kind, _, _)| *kind != SubagentNotificationKind::Message),
        "child must not report to its own session"
    );
}

#[tokio::test]
async fn cold_resume_uses_pinned_metadata_after_child_spawned_grandchild() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(2);
    add_child_model_definition(
        &mut config,
        "nested",
        "child-model",
        SubagentDefinitionConfig {
            prompt: Some("OLD PINNED PROMPT".to_string()),
            ..definition_config("nested worker", Some("child-model"), None, vec![])
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_parent",
            "delegate",
            json!({"prompt": "child task", "subagent": "nested"}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push(
        "child-model",
        tool_call(
            "call_grandchild",
            "delegate",
            json!({"prompt": "grandchild task"}),
        ),
    );
    provider.push_text("child-model", "grandchild done");
    provider.push_text("child-model", "child final");

    let mut session = CodingSession::new_with_provider(
        &ws,
        config.clone(),
        provider.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    let parent_id = session.session_id().to_string();
    run(&mut session, "start").await;
    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    drop(session);

    let mut changed = config.clone();
    changed.subagents.insert(
        "nested".to_string(),
        SubagentDefinitionConfig {
            prompt: Some("NEW CONFIG PROMPT".to_string()),
            ..definition_config("nested worker", Some("child-model"), None, vec![])
        },
    );
    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push(
        "test-model",
        tool_call(
            "call_send",
            "send_message",
            json!({"child_session_id": child_id, "text": "cold ping"}),
        ),
    );
    provider2.push_text("test-model", "cold done");
    provider2.push_text("child-model", "cold child answer");
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        changed,
        &parent_id,
        provider2.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    run(&mut resumed, "resume child").await;
    let sent = tool_result_text(&resumed, "send_message");
    assert_eq!(sent, format!("resumed {child_id}"));
    let delivered = wait_until(TIMEOUT, || {
        load_entries(&resumed.store(), &parent_id)
            .iter()
            .any(|entry| {
                matches!(
                    entry,
                    EntryKind::SubagentNotification {
                        kind: SubagentNotificationKind::Completed,
                        text,
                        ..
                    } if text == "cold child answer"
                )
            })
    })
    .await;
    assert!(delivered, "cold resume completion notification missing");
    let requests = provider2.requests_for("child-model");
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("OLD PINNED PROMPT"), "{system}");
    assert!(!system.contains("NEW CONFIG PROMPT"), "{system}");
    assert!(
        tool_names(&requests[0]).contains(&"delegate"),
        "pinned depth must keep delegation available: {:?}",
        tool_names(&requests[0])
    );
}

#[tokio::test]
async fn send_message_rejects_empty_text() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_send_empty",
            "send_message",
            json!({"child_session_id": "missing", "text": "  "}),
        ),
    );
    provider.push_text("test-model", "done");
    let mut session = CodingSession::new_with_provider(
        &ws,
        test_config(),
        provider.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    run(&mut session, "send empty").await;
    let err = tool_result_text(&session, "send_message");
    assert!(err.contains("child input must not be empty"), "{err}");
}
