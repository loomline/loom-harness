use super::*;
use crate::subagent_support;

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
        ..Default::default()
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
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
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
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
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
        let send = SendMessageTool::new(Arc::new(host.clone())).with_caller_session(caller.clone());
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

        let stop =
            StopSubagentTool::new(Arc::new(host.clone())).with_caller_session(caller.clone());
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
    let stop = StopSubagentTool::new(Arc::new(host.clone()));
    let result = stop
        .execute(json!({"child_session_id": child_id}), tool_context())
        .await;
    assert!(!result.is_error, "{}", tool_text(&result));
    assert_eq!(tool_text(&result), format!("killed {child_id}"));
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        ChildState::Killed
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
    let root_stop = StopSubagentTool::new(Arc::new(host.clone()))
        .execute(json!({"child_session_id": grandchild}), tool_context())
        .await;
    assert!(root_stop.is_error, "root must not stop a grandchild");
    assert!(tool_text(&root_stop).contains("unknown child session"));
    let child_stop = StopSubagentTool::new(Arc::new(host.clone()))
        .with_caller_session(child_id.clone())
        .execute(json!({"child_session_id": grandchild}), tool_context())
        .await;
    assert!(!child_stop.is_error, "{}", tool_text(&child_stop));
    assert_eq!(tool_text(&child_stop), format!("killed {grandchild}"));
    assert_eq!(
        host.runtime().child_status(&grandchild).unwrap().state,
        ChildState::Killed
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
                json!({"prompt": "child task", "subagent": "general-purpose"}),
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
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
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
            json!({"prompt": "child one", "subagent": "general-purpose"}),
        )]),
        subagent_support::assistant_calls(vec![(
            "call_child",
            "delegate",
            json!({"prompt": "leaf task", "subagent": "general-purpose"}),
        )]),
        assistant_text("leaf done"),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "nested").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let parent_tools = tool_names(&requests[0]);
    assert!(parent_tools.contains(&"send_message"), "{parent_tools:?}");
    let child_tools = tool_names(&requests[1]);
    for expected in ["delegate", "stop_subagent", "send_message"] {
        assert!(
            child_tools.contains(&expected),
            "child missing {expected}: {child_tools:?}"
        );
    }
    let leaf_tools = tool_names(&requests[2]);
    for excluded in ["delegate", "stop_subagent"] {
        assert!(
            !leaf_tools.contains(&excluded),
            "leaf must exclude {excluded}: {leaf_tools:?}"
        );
    }
    assert!(leaf_tools.contains(&"send_message"), "{leaf_tools:?}");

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
    let mut config = test_config();
    config.subagent.max_depth = Some(1);
    let provider = Arc::new(ScriptedProvider::new(vec![
        subagent_support::assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "leaf task", "subagent": "general-purpose"}),
        )]),
        assistant_text("leaf done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let child_tools = tool_names(&requests[1]);
    for excluded in ["delegate", "stop_subagent"] {
        assert!(!child_tools.contains(&excluded), "{child_tools:?}");
    }
    assert!(child_tools.contains(&"send_message"), "{child_tools:?}");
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
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let root_id = session.session_id().to_string();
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
            json!({"prompt": "grandchild task", "subagent": "general-purpose"}),
        ),
    );
    provider.push_text("test-model", "grandchild done");
    provider.push(
        "test-model",
        tool_call(
            "call_report",
            "send_message",
            json!({"child_session_id": root_id, "text": "nested report"}),
        ),
    );
    provider.push_text("test-model", "child final");
    provider.push_text("test-model", "parent done");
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
            json!({"prompt": "grandchild task", "subagent": "general-purpose"}),
        ),
    );
    provider.push_text("child-model", "grandchild done");
    provider.push_text("child-model", "child final");

    let mut session = CodingSession::builder(&ws)
        .config(config.clone())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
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
    let mut resumed = CodingSession::builder(&ws)
        .config(changed)
        .provider(provider2.clone() as Arc<dyn ModelProvider>)
        .resume(&parent_id)
        .build()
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
