//! Secondary-host proof for Phase 5A subagent delegation without
//! `loom-coding-agent`: enable, replace, and disable delegation, reusable
//! tools, lifecycle hooks, and scoped handle isolation.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::ContextHandleRef;
use loom_core::{
    CancellationToken, ErrorKind, Hook, HookEvent, HookRegistry, LoomError, PermissionDecision,
    PermissionMode, PermissionRequest, Tool, ToolContext, ToolResult, Toolkit,
};
use loom_policy::PermissionRule;
use loom_session::{EntryKind, SessionStore};
use loom_subagent::{
    ChildAgentRunner, ChildContextManifest, ChildDerivationOptions, ChildExecutionSpec,
    ChildReturnEnvelope, ChildRunResult, ChildRunSpec, ChildServiceGrants, ChildSessionHandle,
    ChildSessionLauncher, ChildSessionSpec, DelegateTool, ListSubagentsTool, ParentContext,
    RuntimeSubagentToolHost, SEND_MESSAGE_TOOL_NAME, ScopedHandlePolicy, ScopedHandleReader,
    SendMessageTool, StopSubagentTool, SubagentDefinition, SubagentLimits,
    SubagentPermissionSnapshot, SubagentProgress, SubagentRegistry, SubagentRuntime, TaskSpawner,
    derive_child_context,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::{Value, json};

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct SecondaryLauncher;

#[async_trait]
impl ChildSessionLauncher for SecondaryLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: "sec-child-1".to_string(),
            mode: spec.mode,
        })
    }
}

struct SecondaryRunner;

#[async_trait]
impl ChildAgentRunner for SecondaryRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(sink) = progress {
            sink(json!({"phase": "secondary-run"}));
        }
        let envelope = ChildReturnEnvelope::from_plain_text(&spec.child_session_id, "secondary ok")
            .with_definition("researcher")
            .with_key_findings(["verified handle isolation"]);
        Ok(ChildRunResult::new("secondary ok").with_envelope(envelope))
    }
}

struct CustomHook {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for CustomHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        match event {
            HookEvent::SubagentSpawned { child_session_id } => {
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("spawned:{child_session_id}"));
            }
            HookEvent::SubagentProgress {
                child_session_id, ..
            } => {
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("progress:{child_session_id}"));
            }
            HookEvent::SubagentEnded {
                child_session_id,
                status,
            } => {
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("ended:{child_session_id}:{status}"));
            }
            _ => {}
        }
        Ok(())
    }
}

struct ReplacementTool;

#[async_trait]
impl Tool for ReplacementTool {
    fn name(&self) -> &str {
        "custom_delegate"
    }

    fn description(&self) -> &str {
        "secondary-host replacement tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("replaced")
    }
}

fn first_text(result: &ToolResult) -> &str {
    match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("expected text content block, got {other:?}"),
    }
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn secondary_host_enables_replaces_and_disables_subagent_delegation() {
    // 1. Enable: wire runtime, hooks, reusable tools, and handle reader with zero coding-agent.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(CustomHook { seen: seen.clone() }));
    let runtime = Arc::new(
        SubagentRuntime::with_spawner(SubagentLimits::new(2, 5), Arc::new(TokioSpawner))
            .with_hooks(hooks),
    );
    let mut registry = SubagentRegistry::new();
    registry
        .register(SubagentDefinition::named("researcher"))
        .unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SecondaryLauncher),
        Arc::new(SecondaryRunner),
        registry,
        "sec-root",
        Arc::new(|_| {}),
    ));

    let delegate = DelegateTool::new(host.clone());
    let send = SendMessageTool::new(host.clone());
    let stop = StopSubagentTool::new(host.clone());
    let list = ListSubagentsTool::new(host.clone());
    let enabled_toolkit = Toolkit::new(
        vec![
            Arc::new(delegate) as Arc<dyn Tool>,
            Arc::new(send) as Arc<dyn Tool>,
            Arc::new(stop) as Arc<dyn Tool>,
            Arc::new(list) as Arc<dyn Tool>,
        ],
        Vec::new(),
    );
    let find_tool =
        |tk: &Toolkit, name: &str| tk.active_tools().into_iter().find(|t| t.name() == name);
    assert!(find_tool(&enabled_toolkit, "delegate").is_some());
    assert!(find_tool(&enabled_toolkit, "send_message").is_some());
    assert!(find_tool(&enabled_toolkit, "stop_subagent").is_some());
    assert!(find_tool(&enabled_toolkit, "list_subagents").is_some());

    let result = find_tool(&enabled_toolkit, "delegate")
        .unwrap()
        .execute(
            json!({"prompt": "check secondary host", "subagent": "researcher"}),
            tool_ctx("delegate"),
        )
        .await;
    assert!(!result.is_error);
    let text = first_text(&result);
    assert!(text.contains("[untrusted subagent output"), "{text}");
    assert!(text.contains("secondary ok"), "{text}");
    assert!(text.contains("verified handle isolation"), "{text}");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &[
            "spawned:sec-child-1",
            "progress:sec-child-1",
            "ended:sec-child-1:idle",
        ]
    );

    // Scoped handle isolation & non-transitive execution spec.
    let blobs = Arc::new(MemoryBlobStore::new());
    let sessions = Arc::new(MemorySessionStore::new());
    let parent_sess = sessions.create().unwrap();
    let denied_entry = sessions
        .append(
            &parent_sess.id,
            EntryKind::Message {
                message: loom_core::Message::user("private"),
            },
        )
        .unwrap();
    let manifest = ChildContextManifest::new("isolated task");
    let spec = ChildExecutionSpec::new(
        "sec-child-1",
        "sec-root",
        "sec-root",
        1,
        2,
        SubagentPermissionSnapshot::new(
            PermissionMode::new("default"),
            vec![PermissionRule::new(
                "op",
                PermissionDecision::ask("approve op"),
            )],
            false,
        ),
        manifest.clone(),
        SubagentDefinition::named("researcher"),
    )
    .with_service_grants(ChildServiceGrants::deny_all());
    assert!(matches!(
        spec.permission_policy().evaluate(&PermissionRequest::new(
            "c1",
            "op",
            json!({}),
            PermissionMode::new("default"),
            false,
        )),
        PermissionDecision::Deny { .. }
    ));
    let reader = ScopedHandleReader::new(
        blobs,
        sessions,
        ScopedHandlePolicy::from_manifest(Some(&manifest)),
    );
    let err = reader
        .read_handle(
            &ContextHandleRef::SessionEntry(denied_entry.id),
            Some(&parent_sess.id),
            0,
            0,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // 2. Replace: host renames or substitutes delegation tools cleanly.
    let renamed = DelegateTool::new(host).with_name("secondary_delegate");
    assert_eq!(renamed.name(), "secondary_delegate");
    let replaced_toolkit =
        Toolkit::new(vec![Arc::new(ReplacementTool) as Arc<dyn Tool>], Vec::new());
    assert!(find_tool(&replaced_toolkit, "delegate").is_none());
    assert_eq!(
        first_text(
            &find_tool(&replaced_toolkit, "custom_delegate")
                .unwrap()
                .execute(json!({}), tool_ctx("custom_delegate"))
                .await
        ),
        "replaced"
    );

    // 3. Disable: omitting delegation tools + empty framework exclusions works with no coding-agent defaults.
    let parent = ParentContext::new(
        "sec-root",
        SubagentPermissionSnapshot::new(PermissionMode::new("default"), Vec::new(), false),
    );
    struct MessengerTool;
    #[async_trait]
    impl Tool for MessengerTool {
        fn name(&self) -> &str {
            SEND_MESSAGE_TOOL_NAME
        }
        fn description(&self) -> &str {
            "send_message"
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: loom_core::ToolContext,
        ) -> loom_core::ToolResult {
            loom_core::ToolResult::text("sent")
        }
    }
    let messenger: Arc<dyn Tool> = Arc::new(MessengerTool);
    let disabled_parent = ParentContext {
        toolkit: Toolkit::new(vec![Arc::new(ReplacementTool) as Arc<dyn Tool>], Vec::new()),
        ..parent
    };
    let derived = derive_child_context(
        &disabled_parent,
        "sec-child-2",
        &SubagentDefinition::named("secondary-worker"),
        &ChildDerivationOptions::default(),
        messenger,
    )
    .unwrap();
    let names: Vec<String> = derived
        .toolkit
        .active_tools()
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, vec!["custom_delegate", SEND_MESSAGE_TOOL_NAME]);
}
