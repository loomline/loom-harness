mod session_support;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, ContentBlock, ModelEvent, PermissionBroker, PermissionDecision,
    PermissionRequest, Role, ToolAnnotations,
};
use loom_runtime::{PermissionOverlay, RuntimeHooks};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, TestTool, default_mode_config};

struct AnnotationOverlay;

impl PermissionOverlay for AnnotationOverlay {
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        base_has_matching_rule: bool,
    ) -> PermissionDecision {
        if base_has_matching_rule {
            return base;
        }
        if request.annotations.destructive_hint {
            return PermissionDecision::deny("destructive tool denied");
        }
        if request.annotations.open_world_hint {
            return PermissionDecision::allow();
        }
        if request.annotations.idempotent_hint {
            return PermissionDecision::ask("confirm idempotent call");
        }
        base
    }
}

struct ScriptedBroker {
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<PermissionRequest>>,
    calls: AtomicUsize,
}

impl ScriptedBroker {
    fn new(decisions: Vec<PermissionDecision>) -> Self {
        Self {
            decisions: Mutex::new(decisions.into()),
            seen: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    fn seen_tools(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.tool_name.clone())
            .collect()
    }
}

#[async_trait]
impl PermissionBroker for ScriptedBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(request.clone());
        self.decisions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| PermissionDecision::deny("no broker decision"))
    }
}

fn tool_call(id: &str, name: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(loom_core::Message::assistant(vec![
        ContentBlock::tool_call(id, name, json!({})),
    ]))]
}

fn results(projected: &[loom_core::Message]) -> Vec<(String, bool, String)> {
    projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some((tool_call_id.clone(), *is_error, text))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn annotation_overlay_decides_allow_ask_and_deny_in_dont_ask_mode() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call("call-open", "open"),
        tool_call("call-confirm", "confirm"),
        tool_call("call-destroy", "destroy"),
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "done",
        ))],
    ]));
    let broker = Arc::new(ScriptedBroker::new(vec![PermissionDecision::allow()]));
    let mut config = default_mode_config("gpt-4o-mini");
    config.permission_mode = Some("dont-ask".into());

    let open_annotations = ToolAnnotations {
        open_world_hint: true,
        ..ToolAnnotations::default()
    };
    let confirm_annotations = ToolAnnotations {
        idempotent_hint: true,
        ..ToolAnnotations::default()
    };
    let destroy_annotations = ToolAnnotations {
        destructive_hint: true,
        ..ToolAnnotations::default()
    };

    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(
            TestTool::new("open").annotations(open_annotations),
        ))
        .with_tool(Arc::new(
            TestTool::new("confirm").annotations(confirm_annotations),
        ))
        .with_tool(Arc::new(
            TestTool::new("destroy").annotations(destroy_annotations),
        ))
        .with_permission_overlay(Arc::new(AnnotationOverlay))
        .with_permission_broker(broker.clone());

    let mut session = env.start(config, "gpt-4o-mini", Some(provider), hooks);
    let reason = session
        .run_turn("go", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let results = results(&session.project().unwrap());
    let by_id = |id: &str| {
        results
            .iter()
            .find(|(call_id, _, _)| call_id == id)
            .unwrap_or_else(|| panic!("missing result for {id}: {results:?}"))
    };
    assert!(!by_id("call-open").1);
    assert!(by_id("call-open").2.contains("open:ok"));
    assert!(!by_id("call-confirm").1);
    assert!(by_id("call-confirm").2.contains("confirm:ok"));
    assert!(by_id("call-destroy").1);
    assert!(by_id("call-destroy").2.contains("destructive tool denied"));

    assert_eq!(broker.calls.load(Ordering::SeqCst), 1);
    assert_eq!(broker.seen_tools(), vec!["confirm".to_string()]);
    let seen = broker.seen.lock().unwrap();
    assert!(seen[0].annotations.idempotent_hint);
}

#[tokio::test]
async fn broker_deny_and_explicit_rule_deny_fail_closed() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call("call-confirm", "confirm"),
        tool_call("call-ruled", "ruled"),
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "done",
        ))],
    ]));
    let broker = Arc::new(ScriptedBroker::new(vec![PermissionDecision::deny(
        "user said no",
    )]));
    let mut config = default_mode_config("gpt-4o-mini");
    config
        .permissions
        .rules
        .push(loom_runtime::PermissionRuleConfig {
            action: "deny".into(),
            tool: "ruled".into(),
            command: None,
            path: None,
            workdir: None,
            argument_contains: None,
            reason: Some("blocked by policy".into()),
        });

    let confirm_annotations = ToolAnnotations {
        idempotent_hint: true,
        ..ToolAnnotations::default()
    };
    let ruled_annotations = ToolAnnotations {
        open_world_hint: true,
        ..ToolAnnotations::default()
    };
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(
            TestTool::new("confirm").annotations(confirm_annotations),
        ))
        .with_tool(Arc::new(
            TestTool::new("ruled").annotations(ruled_annotations),
        ))
        .with_permission_overlay(Arc::new(AnnotationOverlay))
        .with_permission_broker(broker.clone());
    let mut session = env.start(config, "gpt-4o-mini", Some(provider), hooks);
    let reason = session
        .run_turn("go", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let results = results(&session.project().unwrap());
    let confirm = results
        .iter()
        .find(|(id, _, _)| id == "call-confirm")
        .unwrap();
    assert!(confirm.1);
    assert!(confirm.2.contains("user said no"), "{:?}", confirm.2);
    let ruled = results
        .iter()
        .find(|(id, _, _)| id == "call-ruled")
        .unwrap();
    assert!(ruled.1);
    assert!(ruled.2.contains("blocked by policy"), "{:?}", ruled.2);
    assert_eq!(broker.calls.load(Ordering::SeqCst), 1);
    assert_eq!(broker.seen_tools(), vec!["confirm".to_string()]);
}
