//! Behavioral tests for declarative settle boundary validation and events.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, Hook, HookPoint, HookRegistry, LoomError,
    Message, ModelEvent, PendingBoundaryEntry, TurnControl, TurnEndAction,
};
use loom_testing::ScriptedProvider;
use serde_json::json;

struct SettleActionHook {
    calls: AtomicUsize,
    action: TurnEndAction,
}

#[async_trait]
impl Hook for SettleActionHook {
    async fn before_settle(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        if count == 0 && !continuation_active {
            Ok(Some(self.action.clone()))
        } else {
            Ok(None)
        }
    }
}

fn collect_events(agent: &Agent, prompt: &str) -> Vec<AgentEvent> {
    block_on(async {
        let (mut run, _) = agent
            .start(Vec::new(), prompt, CancellationToken::new())
            .expect("agent start");
        let mut events = Vec::new();
        while let Some(event) = run.next().await {
            events.push(event);
        }
        events
    })
}

#[test]
fn before_settle_rejects_missing_or_blank_continue_reason() {
    for reason in [None, Some("".to_string()), Some("   \t\n ".to_string())] {
        let hook = Arc::new(SettleActionHook {
            calls: AtomicUsize::new(0),
            action: TurnEndAction {
                items: Vec::new(),
                control: TurnControl::ForceContinue,
                reason,
                entries: vec![PendingBoundaryEntry::Custom {
                    custom_type: "meta".to_string(),
                    data: json!({"ok": true}),
                }],
            },
        });
        let mut hooks = HookRegistry::new();
        hooks.add(hook.clone());
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant_text("first"))],
            vec![ModelEvent::Message(Message::assistant_text("unexpected"))],
        ]));
        let agent = Agent::builder(provider, "scripted")
            .hooks(hooks.clone())
            .build();

        let events = collect_events(&agent, "go");
        assert_eq!(hook.calls.load(Ordering::SeqCst), 1);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentEvent::BoundaryEntries { .. })),
            "rejected settle action must not emit boundary entries"
        );
        assert!(
            !events.iter().any(|e| {
                matches!(e, AgentEvent::MessageEnd { message }
                    if message.content.iter().any(|b| matches!(b, loom_core::ContentBlock::Text { text } if text == "unexpected")))
            }),
            "missing/blank reason must not trigger continuation"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed
                }
            )),
            "rejected settle decision should settle cleanly"
        );
        assert!(
            hooks.audit_records().iter().any(|record| {
                record.point == HookPoint::RunBeforeSettle
                    && record.decision == "settle_action_rejected"
            }),
            "rejection should be audited"
        );
    }
}

#[test]
fn before_settle_continues_with_reason_and_emits_valid_boundary_entries() {
    let expected_entries = vec![
        PendingBoundaryEntry::Custom {
            custom_type: "checkpoint".to_string(),
            data: json!({"step": 1}),
        },
        PendingBoundaryEntry::CustomMessage {
            custom_type: "note".to_string(),
            content: json!("recheck output"),
            display: true,
            details: Some(json!({"source": "verifier"})),
        },
    ];
    let hook = Arc::new(SettleActionHook {
        calls: AtomicUsize::new(0),
        action: TurnEndAction {
            items: Vec::new(),
            control: TurnControl::ForceContinue,
            reason: Some("  verification incomplete  ".to_string()),
            entries: expected_entries.clone(),
        },
    });
    let mut hooks = HookRegistry::new();
    hooks.add(hook.clone());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("draft"))],
        vec![ModelEvent::Message(Message::assistant_text("verified"))],
    ]));
    let agent = Agent::builder(provider, "scripted").hooks(hooks).build();

    let events = collect_events(&agent, "go");
    assert_eq!(hook.calls.load(Ordering::SeqCst), 2);
    assert!(events.iter().any(|e| {
        matches!(e, AgentEvent::BoundaryEntries { entries } if entries == &expected_entries)
    }));
    assert!(events.iter().any(|e| {
        matches!(e, AgentEvent::MessageEnd { message }
            if message.content.iter().any(|b| matches!(b, loom_core::ContentBlock::Text { text } if text == "verified")))
    }));
}

#[test]
fn before_settle_rejects_blank_custom_type_in_boundary_entries() {
    let hook = Arc::new(SettleActionHook {
        calls: AtomicUsize::new(0),
        action: TurnEndAction {
            items: Vec::new(),
            control: TurnControl::Continue,
            reason: None,
            entries: vec![
                PendingBoundaryEntry::Custom {
                    custom_type: "valid".to_string(),
                    data: json!({}),
                },
                PendingBoundaryEntry::Custom {
                    custom_type: "   ".to_string(),
                    data: json!({}),
                },
            ],
        },
    });
    let mut hooks = HookRegistry::new();
    hooks.add(hook);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let agent = Agent::builder(provider, "scripted")
        .hooks(hooks.clone())
        .build();

    let events = collect_events(&agent, "go");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::BoundaryEntries { .. }))
    );
    assert!(hooks.audit_records().iter().any(|record| {
        record.point == HookPoint::RunBeforeSettle && record.decision == "settle_action_rejected"
    }));
}
