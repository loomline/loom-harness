use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};

use loom_core::execution::{
    CommitSeq, EffectCommitPort, ExecutionControl, ExecutionEffects, ExecutionFrame,
    ExecutionServices, ExecutionTrigger, InvocationContext, InvocationIdentity,
    MemoryStateAccessor, MergedBatchEffects, ModelAttemptContext, NoopExecutionServices,
    OperationCommitPort, OperationIntentRecord, OperationKind, OperationOutcomeRecord,
    OperationOutcomeStatus, StateDelta, StateKey, StateOperation, StateScope,
    canonical_arguments_digest, merge_batch_effects,
};
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, ArtifactRef, CancellationToken, ContentBlock,
    ErrorKind, LoomError, Message, Middleware, MiddlewareContext, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Next, RetryConfig, RetryMiddleware, StopReason, Tool, ToolContext,
    ToolResult,
};

struct RecordingProvider {
    turns: Mutex<Vec<Vec<ModelEvent>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl RecordingProvider {
    fn new(turns: Vec<Vec<ModelEvent>>) -> (Self, Arc<Mutex<Vec<ModelRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                turns: Mutex::new(turns),
                requests: Arc::clone(&requests),
            },
            requests,
        )
    }
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        "recording"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let mut turns = self.turns.lock().unwrap();
        let events = if turns.is_empty() {
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("done"),
            ]))]
        } else {
            turns.remove(0)
        };
        Box::pin(futures::stream::iter(events))
    }
}

struct RecordingCommitPort {
    intents: Arc<Mutex<Vec<Vec<OperationIntentRecord>>>>,
    outcomes: Arc<Mutex<Vec<OperationOutcomeRecord>>>,
    events: Arc<Mutex<Vec<String>>>,
    fail_intents: bool,
}

impl RecordingCommitPort {
    fn new(fail_intents: bool) -> Self {
        Self {
            intents: Arc::new(Mutex::new(Vec::new())),
            outcomes: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(Vec::new())),
            fail_intents,
        }
    }
}

#[async_trait]
impl OperationCommitPort for RecordingCommitPort {
    async fn commit_intents(&self, intents: Vec<OperationIntentRecord>) -> Result<(), LoomError> {
        let ids: Vec<String> = intents.iter().map(|i| i.tool_call_id.clone()).collect();
        self.events
            .lock()
            .unwrap()
            .push(format!("intents:{}", ids.join(",")));
        self.intents.lock().unwrap().push(intents);
        if self.fail_intents {
            return Err(LoomError::session("intent commit failed"));
        }
        Ok(())
    }

    async fn commit_outcome(&self, outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("outcome:{}", outcome.tool_call_id));
        self.outcomes.lock().unwrap().push(outcome);
        Ok(())
    }
}

struct RecordingEffectPort {
    commits: Arc<Mutex<Vec<MergedBatchEffects>>>,
}

impl RecordingEffectPort {
    fn new() -> Self {
        Self {
            commits: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl EffectCommitPort for RecordingEffectPort {
    async fn commit_effects(
        &self,
        _execution: loom_core::ExecutionRef,
        effects: MergedBatchEffects,
    ) -> Result<(), LoomError> {
        self.commits.lock().unwrap().push(effects);
        Ok(())
    }
}

struct FnTool {
    name: &'static str,
    run: Arc<dyn Fn(Value, ToolContext) -> ToolResult + Send + Sync>,
}

#[async_trait]
impl Tool for FnTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": true })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        (self.run)(args, ctx)
    }
}

fn tool_call_turn(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
    let blocks = calls
        .into_iter()
        .map(|(id, name, args)| ContentBlock::tool_call(id, name, args))
        .collect();
    let mut msg = Message::assistant(blocks);
    msg.stop_reason = Some(StopReason::ToolUse);
    vec![ModelEvent::Message(msg)]
}

#[test]
fn canonical_arguments_digest_ignores_object_key_order() {
    let a = json!({ "b": 1, "a": 2, "nested": { "z": true, "y": [3, 4] } });
    let b = json!({ "nested": { "y": [3, 4], "z": true }, "a": 2, "b": 1 });
    let digest_a = canonical_arguments_digest(&a);
    let digest_b = canonical_arguments_digest(&b);
    assert!(digest_a.starts_with("sha256:"));
    assert_eq!(digest_a.len(), "sha256:".len() + 64);
    assert_eq!(digest_a, digest_b);

    let c = json!({ "a": 2, "b": 99 });
    assert_ne!(digest_a, canonical_arguments_digest(&c));

    // Known SHA-256 vector for `{}`:
    assert_eq!(
        canonical_arguments_digest(&json!({})),
        "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
    );
}

#[test]
fn execution_ref_and_frame_lineage() {
    let identity =
        InvocationIdentity::root("sess-1", "agent-a", "inv-7", ExecutionTrigger::UserInput)
            .with_branch(Some("main"));
    let root_ref = identity.to_execution_ref();
    assert_eq!(root_ref.session_id, "sess-1");
    assert_eq!(root_ref.branch_id.as_deref(), Some("main"));
    assert_eq!(root_ref.operation_id, None);
    assert_eq!(root_ref.parent_operation_id, None);

    let op_ref = root_ref.for_operation("op-1");
    assert_eq!(op_ref.operation_id.as_deref(), Some("op-1"));
    assert_eq!(op_ref.parent_operation_id, None);

    let nested_ref = op_ref.for_nested_operation("op-2");
    assert_eq!(nested_ref.operation_id.as_deref(), Some("op-2"));
    assert_eq!(nested_ref.parent_operation_id.as_deref(), Some("op-1"));

    let attempt1 = ModelAttemptContext::new(root_ref.clone(), "m-1", 1, CancellationToken::new());
    let attempt2 = attempt1.next_attempt();
    assert_eq!(attempt2.model_call_id, "m-1");
    assert_eq!(attempt2.attempt, 2);
    assert_eq!(attempt2.execution, root_ref);
    assert_eq!(
        attempt2.frame(),
        ExecutionFrame::ModelAttempt {
            model_call_id: "m-1".to_string(),
            attempt: 2,
        }
    );
}

#[test]
fn retry_middleware_increments_model_attempt_preserving_call_id() {
    futures::executor::block_on(async {
        struct AttemptCaptureMiddleware {
            seen: Arc<Mutex<Vec<(String, u32)>>>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl Middleware for AttemptCaptureMiddleware {
            async fn model_call(
                &self,
                _ctx: &MiddlewareContext<'_>,
                request: ModelRequest,
                _next: Next<ModelRequest, ModelStream>,
            ) -> ModelStream {
                self.seen.lock().unwrap().push((
                    request.attempt.model_call_id.clone(),
                    request.attempt.attempt,
                ));
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let event = if n == 0 {
                    ModelEvent::Error(LoomError::provider("transient"))
                } else {
                    ModelEvent::Message(Message::assistant(vec![ContentBlock::text("ok")]))
                };
                Box::pin(futures::stream::once(async move { event }))
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::new(AttemptCaptureMiddleware {
            seen: Arc::clone(&seen),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let (provider, _) = RecordingProvider::new(vec![]);
        let agent = Agent::builder(Arc::new(provider), "test-model")
            .middleware(Arc::new(RetryMiddleware::new(
                RetryConfig::new(
                    2,
                    std::time::Duration::from_millis(1),
                    std::time::Duration::from_millis(5),
                )
                .with_jitter(false),
            )))
            .middleware(capture)
            .invocation_context(InvocationContext::new(
                InvocationIdentity::root("s1", "a1", "inv-9", ExecutionTrigger::UserInput),
                ExecutionControl::new(CancellationToken::new()),
                Arc::new(NoopExecutionServices),
                Arc::new(MemoryStateAccessor::new()),
                AgentInput::default(),
            ))
            .build();

        let (mut run, _) = agent
            .start(vec![], "hi", CancellationToken::new())
            .expect("start");
        let mut end = None;
        while let Some(ev) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = ev {
                end = Some(reason);
            }
        }
        assert_eq!(end, Some(AgentEndReason::Completed));
        let recorded = seen.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                ("inv-9-model-1".to_string(), 1),
                ("inv-9-model-1".to_string(), 2)
            ]
        );
    });
}

#[test]
fn capability_views_and_overlay_isolation() {
    let key = StateKey::new(StateScope::Session, "ns", "count");
    let state = Arc::new(
        MemoryStateAccessor::new()
            .with_value(key.clone(), json!(10))
            .with_revision(StateScope::Session, CommitSeq::new(3)),
    );
    let services: Arc<dyn ExecutionServices> = Arc::new(NoopExecutionServices);
    let inv = InvocationContext::new(
        InvocationIdentity::root("s1", "a1", "inv-1", ExecutionTrigger::UserInput),
        ExecutionControl::new(CancellationToken::new()),
        services,
        state,
        AgentInput::default(),
    );

    let ro = inv.readonly(ExecutionFrame::Invocation);
    assert_eq!(ro.get_state(&key), Some(json!(10)));
    assert_eq!(ro.state_revision(StateScope::Session), CommitSeq::new(3));

    let ctx_a = inv.context(ExecutionFrame::Operation {
        kind: OperationKind::Tool,
        attempt: 1,
    });
    let ctx_b = inv.context(ExecutionFrame::Operation {
        kind: OperationKind::Tool,
        attempt: 1,
    });

    ctx_a.record_state_delta(StateDelta {
        key: key.clone(),
        operation: StateOperation::Set(json!(20)),
        base_revision: None,
    });
    // Overlay A sees its own write; overlay B still sees committed snapshot.
    assert_eq!(ctx_a.get_state(&key), Some(json!(20)));
    assert_eq!(ctx_b.get_state(&key), Some(json!(10)));
}

#[test]
fn merge_batch_effects_handles_conflicts_and_commutative_ops() {
    let set_key = StateKey::new(StateScope::Session, "ns", "k");
    let append_key = StateKey::new(StateScope::Session, "ns", "log");
    let counter_key = StateKey::new(StateScope::Session, "ns", "hits");

    // Concurrent Set conflicts.
    let conflict = merge_batch_effects(&[
        ExecutionEffects {
            state: vec![StateDelta {
                key: set_key.clone(),
                operation: StateOperation::Set(json!("a")),
                base_revision: Some(CommitSeq::new(1)),
            }],
            ..Default::default()
        },
        ExecutionEffects {
            state: vec![StateDelta {
                key: set_key.clone(),
                operation: StateOperation::Set(json!("b")),
                base_revision: Some(CommitSeq::new(1)),
            }],
            ..Default::default()
        },
    ]);
    let err = conflict.expect_err("must conflict");
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(err.details, Some(json!({ "code": "state_conflict" })));

    // Append and CounterAdd merge commutatively in source order.
    let merged = merge_batch_effects(&[
        ExecutionEffects {
            state: vec![
                StateDelta {
                    key: append_key.clone(),
                    operation: StateOperation::Append(vec![json!(1)]),
                    base_revision: Some(CommitSeq::new(2)),
                },
                StateDelta {
                    key: counter_key.clone(),
                    operation: StateOperation::CounterAdd(3),
                    base_revision: Some(CommitSeq::new(2)),
                },
            ],
            ..Default::default()
        },
        ExecutionEffects {
            state: vec![
                StateDelta {
                    key: append_key.clone(),
                    operation: StateOperation::Append(vec![json!(2), json!(3)]),
                    base_revision: Some(CommitSeq::new(2)),
                },
                StateDelta {
                    key: counter_key.clone(),
                    operation: StateOperation::CounterAdd(7),
                    base_revision: Some(CommitSeq::new(2)),
                },
            ],
            ..Default::default()
        },
    ])
    .expect("commutative merge");

    let log_delta = merged.state.iter().find(|d| d.key == append_key).unwrap();
    assert_eq!(
        log_delta.operation,
        StateOperation::Append(vec![json!(1), json!(2), json!(3)])
    );
    let hits_delta = merged.state.iter().find(|d| d.key == counter_key).unwrap();
    assert_eq!(hits_delta.operation, StateOperation::CounterAdd(10));
}

#[test]
fn operation_commit_port_commits_all_intents_before_any_tool_runs() {
    futures::executor::block_on(async {
        let port = Arc::new(RecordingCommitPort::new(false));
        let events_for_tool = Arc::clone(&port.events);
        let tool = Arc::new(FnTool {
            name: "work",
            run: Arc::new(move |args, ctx| {
                let label = args["id"].as_str().unwrap_or("?").to_string();
                events_for_tool
                    .lock()
                    .unwrap()
                    .push(format!("run:{}:{}", ctx.call_id, label));
                ToolResult::text("ok")
            }),
        });
        let (provider, _) = RecordingProvider::new(vec![
            tool_call_turn(vec![
                ("c1", "work", json!({ "b": 2, "a": 1, "id": "first" })),
                ("c2", "work", json!({ "a": 1, "b": 2, "id": "second" })),
            ]),
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("all done"),
            ]))],
        ]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(tool)
            .operation_commit_port(port.clone())
            .build();

        let (mut run, _) = agent
            .start(vec![], "go", CancellationToken::new())
            .expect("start");
        let mut end = None;
        while let Some(ev) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = ev {
                end = Some(reason);
            }
        }
        assert_eq!(end, Some(AgentEndReason::Completed));
        let timeline = port.events.lock().unwrap().clone();
        assert_eq!(timeline[0], "intents:c1,c2");
        assert!(timeline.iter().any(|e| e == "run:c1:first"));
        assert!(timeline.iter().any(|e| e == "run:c2:second"));
        assert!(timeline.iter().any(|e| e == "outcome:c1"));
        assert!(timeline.iter().any(|e| e == "outcome:c2"));

        let outcomes = port.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|o| o.status == OperationOutcomeStatus::Completed)
        );
    });
}

#[test]
fn failed_intent_commit_prevents_all_tool_execution() {
    futures::executor::block_on(async {
        let port = Arc::new(RecordingCommitPort::new(true));
        let ran = Arc::new(AtomicBool::new(false));
        let ran_flag = Arc::clone(&ran);
        let tool = Arc::new(FnTool {
            name: "work",
            run: Arc::new(move |_, _| {
                ran_flag.store(true, Ordering::SeqCst);
                ToolResult::text("should not run")
            }),
        });
        let (provider, _) = RecordingProvider::new(vec![tool_call_turn(vec![
            ("c1", "work", json!({})),
            ("c2", "work", json!({})),
        ])]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(tool)
            .operation_commit_port(port.clone())
            .build();

        let (mut run, _) = agent
            .start(vec![], "go", CancellationToken::new())
            .expect("start");
        let mut end = None;
        let mut errors = Vec::new();
        while let Some(ev) = run.next().await {
            match ev {
                AgentEvent::Error { error } => errors.push(error),
                AgentEvent::AgentEnd { reason } => end = Some(reason),
                _ => {}
            }
        }
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(end, Some(AgentEndReason::Error));
        assert!(errors.iter().any(|e| e.kind == ErrorKind::Session));
        assert!(port.outcomes.lock().unwrap().is_empty());
    });
}

#[test]
fn parallel_suspension_commits_completed_sibling_and_discards_suspended_overlay() {
    futures::executor::block_on(async {
        let effect_port = Arc::new(RecordingEffectPort::new());
        let completed_key = StateKey::new(StateScope::Session, "ns", "completed");
        let suspended_key = StateKey::new(StateScope::Session, "ns", "suspended");
        let completed_key_t = completed_key.clone();
        let suspended_key_t = suspended_key.clone();

        let done_tool = Arc::new(FnTool {
            name: "complete_me",
            run: Arc::new(move |_, ctx| {
                ctx.record_state_delta(StateDelta {
                    key: completed_key_t.clone(),
                    operation: StateOperation::Set(json!(true)),
                    base_revision: None,
                })
                .unwrap();
                ctx.record_artifact(ArtifactRef {
                    id: "art-1".to_string(),
                    location: "blob:1".to_string(),
                    bytes: 5,
                    sha256: None,
                })
                .unwrap();
                ctx.request_end_invocation();
                ToolResult::text("sibling ok")
            }),
        });
        let suspend_tool = Arc::new(FnTool {
            name: "ask_me",
            run: Arc::new(move |_, ctx| {
                ctx.record_state_delta(StateDelta {
                    key: suspended_key_t.clone(),
                    operation: StateOperation::Set(json!("should_discard")),
                    base_revision: None,
                })
                .unwrap();
                ctx.request_credential(
                    loom_core::CredentialPrompt::new("int-1", "https://api.example", "need token")
                        .with_scopes(vec!["read".to_string()])
                        .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
                ToolResult::text("suspended")
            }),
        });

        let (provider, requests) = RecordingProvider::new(vec![
            tool_call_turn(vec![
                ("c1", "complete_me", json!({})),
                ("c2", "ask_me", json!({})),
            ]),
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("should never run"),
            ]))],
        ]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(done_tool)
            .tool(suspend_tool)
            .effect_commit_port(effect_port.clone())
            .build();

        let (mut run, _) = agent
            .start(vec![], "go", CancellationToken::new())
            .expect("start");
        let mut end = None;
        while let Some(ev) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = ev {
                end = Some(reason);
            }
        }

        assert_eq!(end, Some(AgentEndReason::Suspended));
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "no next model call may run after suspension"
        );

        let commits = effect_port.commits.lock().unwrap();
        assert_eq!(commits.len(), 1);
        let merged = &commits[0];
        assert_eq!(merged.suspensions.len(), 1);
        assert_eq!(merged.suspensions[0].interaction_id(), "int-1");
        assert!(!merged.end_invocation, "end_invocation must be deferred");
        assert_eq!(merged.state.len(), 1);
        assert_eq!(merged.state[0].key, completed_key);
        assert!(!merged.state.iter().any(|d| d.key == suspended_key));
        assert_eq!(merged.artifacts.len(), 1);
    });
}

#[test]
fn cooperative_end_invocation_completes_after_tool_results() {
    futures::executor::block_on(async {
        let tool = Arc::new(FnTool {
            name: "finish",
            run: Arc::new(|_, ctx| {
                ctx.request_end_invocation();
                ToolResult::text("done early")
            }),
        });
        let (provider, requests) = RecordingProvider::new(vec![
            tool_call_turn(vec![("c1", "finish", json!({}))]),
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("should not run"),
            ]))],
        ]);
        let agent = Agent::builder(Arc::new(provider), "m").tool(tool).build();

        let (mut run, _) = agent
            .start(vec![], "go", CancellationToken::new())
            .expect("start");
        let mut saw_tool_result_msg = false;
        let mut end = None;
        while let Some(ev) = run.next().await {
            match ev {
                AgentEvent::MessageEnd { message } if message.role == loom_core::Role::Tool => {
                    saw_tool_result_msg = true;
                }
                AgentEvent::AgentEnd { reason } => end = Some(reason),
                _ => {}
            }
        }
        assert!(saw_tool_result_msg);
        assert_eq!(end, Some(AgentEndReason::Completed));
        assert_eq!(requests.lock().unwrap().len(), 1);
    });
}

#[test]
fn same_owner_state_folding_preserves_preceding_set_and_delete() {
    let arr_key = StateKey::new(StateScope::Session, "ns", "items");
    let cnt_key = StateKey::new(StateScope::Session, "ns", "count");
    let del_key = StateKey::new(StateScope::Session, "ns", "reset");
    let bad_key = StateKey::new(StateScope::Session, "ns", "bad");

    let folded = merge_batch_effects(&[ExecutionEffects {
        state: vec![
            StateDelta {
                key: arr_key.clone(),
                operation: StateOperation::Set(json!([1])),
                base_revision: None,
            },
            StateDelta {
                key: arr_key.clone(),
                operation: StateOperation::Append(vec![json!(2)]),
                base_revision: None,
            },
            StateDelta {
                key: cnt_key.clone(),
                operation: StateOperation::Set(json!(10)),
                base_revision: None,
            },
            StateDelta {
                key: cnt_key.clone(),
                operation: StateOperation::CounterAdd(5),
                base_revision: None,
            },
            StateDelta {
                key: del_key.clone(),
                operation: StateOperation::Delete,
                base_revision: None,
            },
            StateDelta {
                key: del_key.clone(),
                operation: StateOperation::Append(vec![json!("fresh")]),
                base_revision: None,
            },
        ],
        ..ExecutionEffects::default()
    }])
    .expect("same-owner sequential mutations fold cleanly");

    let by_key: std::collections::BTreeMap<_, _> = folded
        .state
        .into_iter()
        .map(|d| (d.key, d.operation))
        .collect();
    assert_eq!(by_key[&arr_key], StateOperation::Set(json!([1, 2])));
    assert_eq!(by_key[&cnt_key], StateOperation::Set(json!(15)));
    assert_eq!(by_key[&del_key], StateOperation::Set(json!(["fresh"])));

    let err = merge_batch_effects(&[ExecutionEffects {
        state: vec![
            StateDelta {
                key: bad_key.clone(),
                operation: StateOperation::Set(json!("not-an-array")),
                base_revision: None,
            },
            StateDelta {
                key: bad_key,
                operation: StateOperation::Append(vec![json!(1)]),
                base_revision: None,
            },
        ],
        ..ExecutionEffects::default()
    }])
    .expect_err("appending to a non-array Set must conflict");
    assert_eq!(err.kind, ErrorKind::Conflict);
}

#[test]
fn suspension_without_state_or_artifacts_still_invokes_effect_commit_port() {
    futures::executor::block_on(async {
        let effect_port = Arc::new(RecordingEffectPort::new());
        let suspend_only = Arc::new(FnTool {
            name: "confirm",
            run: Arc::new(|_, ctx| {
                ctx.request_confirmation(loom_core::ConfirmationPrompt::new(
                    "int-only",
                    "sha256:abc",
                    "needs approval",
                ))
                .unwrap();
                ToolResult::text("waiting")
            }),
        });
        let (provider, _) =
            RecordingProvider::new(vec![tool_call_turn(vec![("c1", "confirm", json!({}))])]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(suspend_only)
            .effect_commit_port(effect_port.clone())
            .build();

        let (mut run, _) = agent
            .start(vec![], "go", CancellationToken::new())
            .expect("start");
        let mut end = None;
        while let Some(ev) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = ev {
                end = Some(reason);
            }
        }
        assert_eq!(end, Some(AgentEndReason::Suspended));
        let commits = effect_port.commits.lock().unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].suspensions.len(), 1);
        assert_eq!(commits[0].suspensions[0].interaction_id(), "int-only");
    });
}

#[test]
fn tool_resume_context_roundtrips_and_stamps_missing_digest_on_suspend() {
    use loom_core::{InteractionResolution, SuspensionResolutionEntry, ToolResumeContext};

    let resume = ToolResumeContext {
        suspension_id: "ix-2".to_string(),
        attempt: 3,
        resolutions: vec![
            SuspensionResolutionEntry {
                interaction_id: "ix-1".to_string(),
                resolution: InteractionResolution::answered("alpha"),
            },
            SuspensionResolutionEntry {
                interaction_id: "ix-2".to_string(),
                resolution: InteractionResolution::approved(),
            },
        ],
        checkpoint: Some(json!({"step": 2, "cursor": "abc"})),
    };
    let encoded = serde_json::to_value(&resume).unwrap();
    let decoded: ToolResumeContext = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, resume);
    assert_eq!(
        decoded.latest_resolution(),
        Some(&InteractionResolution::approved())
    );

    futures::executor::block_on(async {
        let effect_port = Arc::new(RecordingEffectPort::new());
        let suspend_no_digest = Arc::new(FnTool {
            name: "cred_step",
            run: Arc::new(|_, ctx| {
                ctx.request_credential(
                    loom_core::CredentialPrompt::new(
                        "ix-cred",
                        "https://api.example",
                        "need credential",
                    )
                    .with_scopes(vec!["read".to_string()])
                    .with_remaining_timeout_ms(10_000)
                    .with_extension_metadata(Some("my-ext".to_string()), Some(7))
                    .with_checkpoint(json!({"phase": "token"})),
                )
                .unwrap();
                ToolResult::text("waiting")
            }),
        });
        let args = json!({"b": 2, "a": 1});
        let expected_digest = loom_core::canonical_arguments_digest(&args);
        let (provider, _) =
            RecordingProvider::new(vec![tool_call_turn(vec![("c-cred", "cred_step", args)])]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(suspend_no_digest)
            .effect_commit_port(effect_port.clone())
            .build();
        let (mut run, _) = agent
            .start(vec![], "go", CancellationToken::new())
            .expect("start");
        let mut end = None;
        while let Some(ev) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = ev {
                end = Some(reason);
            }
        }
        assert_eq!(end, Some(AgentEndReason::Suspended));
        let commits = effect_port.commits.lock().unwrap();
        let req = &commits[0].suspensions[0];
        assert_eq!(req.argument_digest(), Some(expected_digest.as_str()));
        assert_eq!(req.extension_id(), Some("my-ext"));
        assert_eq!(req.extension_generation(), Some(7));
        assert_eq!(req.checkpoint(), Some(&json!({"phase": "token"})));
    });
}

#[test]
fn start_with_resume_delivers_resume_context_and_attempt_to_tool() {
    use loom_core::{InteractionResolution, SuspensionResolutionEntry, ToolResumeContext};
    use std::collections::HashMap;

    futures::executor::block_on(async {
        let seen = Arc::new(Mutex::new(None));
        let seen_clone = Arc::clone(&seen);
        let tool = Arc::new(FnTool {
            name: "resumable",
            run: Arc::new(move |_, ctx| {
                *seen_clone.lock().unwrap() = Some((ctx.attempt, ctx.resume.clone()));
                ToolResult::text("done")
            }),
        });
        let (provider, _) = RecordingProvider::new(vec![
            tool_call_turn(vec![("call-r", "resumable", json!({}))]),
            vec![ModelEvent::Message(Message::assistant_text("completed"))],
        ]);
        let agent = Agent::builder(Arc::new(provider), "m").tool(tool).build();
        let resume = ToolResumeContext {
            suspension_id: "ix-r".to_string(),
            attempt: 4,
            resolutions: vec![SuspensionResolutionEntry {
                interaction_id: "ix-r".to_string(),
                resolution: InteractionResolution::answered("ok"),
            }],
            checkpoint: Some(json!({"stage": "final"})),
        };
        let mut map = HashMap::new();
        map.insert("call-r".to_string(), resume.clone());
        let (mut run, _) = agent
            .start_with_resume(vec![], "go", map, CancellationToken::new())
            .expect("start_with_resume");
        let mut end = None;
        while let Some(ev) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = ev {
                end = Some(reason);
            }
        }
        assert_eq!(end, Some(AgentEndReason::Completed));
        assert_eq!(*seen.lock().unwrap(), Some((4, Some(resume))));
    });
}

#[test]
fn execute_resumed_tool_commits_cancelled_outcome_when_cancelled() {
    use loom_core::{
        ExecutionRef, InteractionResolution, ResumedToolOutcome, SuspensionResolutionEntry,
        ToolResumeContext,
    };

    futures::executor::block_on(async {
        let port = Arc::new(RecordingCommitPort::new(false));
        let tool = Arc::new(FnTool {
            name: "resumable",
            run: Arc::new(|_, _| ToolResult::text("should not complete")),
        });
        let (provider, _) = RecordingProvider::new(vec![]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(tool)
            .operation_commit_port(port.clone())
            .build();

        let cancel = CancellationToken::new();
        cancel.cancel();
        let exec = ExecutionRef::new("s1", "a1", "inv-1").for_operation("op-1");
        let resume = ToolResumeContext {
            suspension_id: "ix-1".to_string(),
            attempt: 2,
            resolutions: vec![SuspensionResolutionEntry {
                interaction_id: "ix-1".to_string(),
                resolution: InteractionResolution::approved(),
            }],
            checkpoint: None,
        };
        let outcome = agent
            .execute_resumed_tool(loom_core::ResumedToolRequest {
                call_id: "call-cancel".to_string(),
                tool_name: "resumable".to_string(),
                arguments: json!({}),
                execution: exec,
                resume,
                cancel,
                updates: None,
            })
            .await
            .expect("cancelled resumed tool returns Ok(Cancelled)");
        assert!(matches!(outcome, ResumedToolOutcome::Cancelled));

        let outcomes = port.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].tool_call_id, "call-cancel");
        assert_eq!(outcomes[0].status, OperationOutcomeStatus::Cancelled);
        assert_eq!(outcomes[0].error_kind, Some(ErrorKind::Cancelled));
    });
}

#[test]
fn execute_resumed_tool_rejects_schema_coercion_mutation_changing_digest() {
    use loom_core::{
        ExecutionRef, InteractionResolution, SuspensionResolutionEntry, ToolResumeContext,
    };

    struct IntSchemaTool {
        ran: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Tool for IntSchemaTool {
        fn name(&self) -> &str {
            "int_tool"
        }

        fn description(&self) -> &str {
            "coerces string integer to number"
        }

        fn parameters(&self) -> serde_json::Value {
            json!({
                "type": "object",
                "properties": {"n": {"type": "integer"}},
                "required": ["n"]
            })
        }

        async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
            self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
            ToolResult::text("should not run")
        }
    }

    futures::executor::block_on(async {
        let port = Arc::new(RecordingCommitPort::new(false));
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tool = Arc::new(IntSchemaTool {
            ran: Arc::clone(&ran),
        });
        let (provider, _) = RecordingProvider::new(vec![]);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(tool)
            .operation_commit_port(port.clone())
            .build();

        let exec = ExecutionRef::new("s1", "a1", "inv-1").for_operation("op-1");
        let resume = ToolResumeContext {
            suspension_id: "ix-1".to_string(),
            attempt: 2,
            resolutions: vec![SuspensionResolutionEntry {
                interaction_id: "ix-1".to_string(),
                resolution: InteractionResolution::approved(),
            }],
            checkpoint: None,
        };
        let err = agent
            .execute_resumed_tool(loom_core::ResumedToolRequest {
                call_id: "call-coerce-drift".to_string(),
                tool_name: "int_tool".to_string(),
                arguments: json!({"n": "5"}),
                execution: exec,
                resume,
                cancel: CancellationToken::new(),
                updates: None,
            })
            .await
            .expect_err("coercion changing approved argument digest must fail closed");
        assert_eq!(err.kind, ErrorKind::Conflict);
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("argument_digest_mismatch")
        );
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "tool body must not run after coercion digest drift"
        );
        assert!(
            port.intents.lock().unwrap().is_empty(),
            "no OperationIntent may commit after coercion digest drift"
        );
    });
}
