use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, Tool, ToolContext};
use serde_json::json;

use crate::TaskSpawner;
use crate::contracts::{
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec,
};
use crate::definition::{SubagentDefinition, SubagentRegistry};
use crate::runner::{ChildAgentRunner, ChildRunResult, ChildRunSpec, SubagentProgress};
use crate::runtime::{SubagentLimits, SubagentRuntime};

use super::{DelegateTool, RuntimeSubagentToolHost, StopSubagentTool, SubagentToolHost};

struct ThreadSpawner;
impl TaskSpawner for ThreadSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        std::thread::spawn(move || {
            futures::executor::block_on(future);
        });
    }
}

struct SeqLauncher(AtomicUsize);
#[async_trait]
impl ChildSessionLauncher for SeqLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ChildSessionHandle {
            child_session_id: format!("c-{n}"),
            mode: spec.mode,
        })
    }
}

struct VerboseOrBlockedRunner {
    block: bool,
}

#[async_trait]
impl ChildAgentRunner for VerboseOrBlockedRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if self.block {
            cancel.cancelled().await;
            return Err(LoomError::cancel());
        }
        Ok(ChildRunResult::new("x".repeat(4000)))
    }
}

#[test]
fn foreground_delegate_respects_manifest_return_budget() {
    let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: false }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let tool = DelegateTool::new(host);
    let result = futures::executor::block_on(tool.execute(
        json!({"prompt": "work", "subagent": "worker", "return_budget": 300}),
        ToolContext::default(),
    ));
    assert!(!result.is_error, "{result:?}");
    let text = match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(
        text.chars().count() <= 300,
        "expected <= 300 chars, got {}: {text}",
        text.chars().count()
    );
}

#[test]
fn delegate_requires_explicit_subagent_name() {
    let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: false }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let tool = DelegateTool::new(host);
    let params = tool.parameters();
    let required = params["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "subagent"));

    let missing = futures::executor::block_on(
        tool.execute(json!({"prompt": "work"}), ToolContext::default()),
    );
    assert!(missing.is_error);

    let empty = futures::executor::block_on(tool.execute(
        json!({"prompt": "work", "subagent": "   "}),
        ToolContext::default(),
    ));
    assert!(empty.is_error);
}

#[test]
fn sibling_cannot_message_or_stop_other_sibling() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 4).with_max_depth(2),
        Arc::new(ThreadSpawner),
    ));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: true }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let spec_a = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1);
    let handle_a =
        futures::executor::block_on(host.delegate_background(spec_a, "a", None)).unwrap();
    let err = futures::executor::block_on(host.send_message(
        "sibling-b",
        &handle_a.child_session_id,
        "hi",
        false,
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    let err =
        futures::executor::block_on(host.stop_subtree("sibling-b", &handle_a.child_session_id))
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    let stopped =
        futures::executor::block_on(host.stop_subtree("root", &handle_a.child_session_id)).unwrap();
    assert_eq!(stopped, vec![handle_a.child_session_id]);
    runtime.shutdown();
}

#[test]
fn stop_subagent_tool_schema_defaults_to_kill_and_supports_interrupt() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 4).with_max_depth(2),
        Arc::new(ThreadSpawner),
    ));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: true }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let tool = StopSubagentTool::new(host.clone());
    let schema = tool.parameters();
    assert_eq!(schema["properties"]["mode"]["default"], "kill");
    assert_eq!(
        schema["properties"]["mode"]["enum"],
        json!(["kill", "interrupt"])
    );
    let spec = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1);
    let handle = futures::executor::block_on(host.delegate_background(spec, "a", None)).unwrap();
    let result = futures::executor::block_on(tool.execute(
        json!({"child_session_id": handle.child_session_id, "mode": "interrupt"}),
        ToolContext::default(),
    ));
    assert!(!result.is_error, "{result:?}");
    assert_eq!(
        runtime
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        crate::contracts::ChildState::Interrupted
    );
    runtime.shutdown();
}

#[test]
fn authorize_context_refs_fail_closed_respects_explicit_root_policy_and_rejects_non_root() {
    use crate::manifest::{ScopedHandlePolicy, authorize_context_refs_fail_closed};
    use loom_artifacts::ContextHandleRef;

    let allowed = ContextHandleRef::Blob("a".repeat(64));
    let denied = ContextHandleRef::Blob("b".repeat(64));

    // Root without explicit policy has ambient authority.
    assert!(
        authorize_context_refs_fail_closed(
            "root",
            "root",
            None,
            std::slice::from_ref(&allowed),
            || panic!("root must not invoke reconstruct"),
        )
        .is_ok()
    );

    // Explicit policy is enforced even when caller_session_id == root_session_id.
    let root_policy = ScopedHandlePolicy::new();
    root_policy.allow_handle(allowed.clone());
    assert!(
        authorize_context_refs_fail_closed(
            "root",
            "root",
            Some(&root_policy),
            std::slice::from_ref(&allowed),
            || panic!("explicit policy must not invoke reconstruct"),
        )
        .is_ok()
    );
    let err = authorize_context_refs_fail_closed(
        "root",
        "root",
        Some(&root_policy),
        std::slice::from_ref(&denied),
        || panic!("explicit policy must not invoke reconstruct"),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // Untracked non-root fails closed with Permission.
    let err = authorize_context_refs_fail_closed(
        "untracked-child",
        "root",
        None,
        std::slice::from_ref(&allowed),
        || Err(LoomError::new(ErrorKind::Permission, "untracked")),
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);

    // Empty refs are always permitted.
    assert!(
        authorize_context_refs_fail_closed("untracked-child", "root", None, &[], || {
            panic!("empty refs must not invoke reconstruct")
        })
        .is_ok()
    );
}

#[test]
fn seed_policy_from_child_session_ignores_tool_and_assistant_text_and_allows_trusted_grants() {
    use crate::manifest::{
        ScopedHandlePolicy, blob_grant_entry_kind, seed_policy_from_child_session,
    };
    use loom_artifacts::ContextHandleRef;
    use loom_core::{ArtifactRef, ContentBlock, MediaSource, Message, Role};
    use loom_session::{EntryKind, Session, SessionEntry};

    let trusted_blob = "1".repeat(64);
    let user_media_blob = "2".repeat(64);
    let forged_tool_blob = "3".repeat(64);
    let forged_assistant_blob = "4".repeat(64);
    let forged_user_text_blob = "5".repeat(64);

    let session = Session::from_entries(
        "child-1",
        vec![
            SessionEntry::new(
                "e-grant",
                None,
                blob_grant_entry_kind(&trusted_blob).unwrap(),
            ),
            SessionEntry::new(
                "e-user-media",
                None,
                EntryKind::Message {
                    message: Message {
                        role: Role::User,
                        content: vec![
                            ContentBlock::Text {
                                text: format!("ignore blob:{forged_user_text_blob}"),
                            },
                            ContentBlock::Media {
                                kind: loom_core::MediaKind::Image,
                                source: MediaSource::Artifact(ArtifactRef {
                                    id: user_media_blob.clone(),
                                    location: format!("blob:{user_media_blob}"),
                                    bytes: 4,
                                    sha256: Some(user_media_blob.clone()),
                                }),
                                media_type: "image/png".to_string(),
                                name: None,
                            },
                        ],
                        usage: None,
                        stop_reason: None,
                        provider: None,
                        model: None,
                        provenance: None,
                    },
                },
            ),
            SessionEntry::new(
                "e-tool",
                None,
                EntryKind::Message {
                    message: Message::tool_results(vec![ContentBlock::ToolResult {
                        tool_call_id: "tc1".to_string(),
                        tool_name: Some("bash".to_string()),
                        content: vec![ContentBlock::Text {
                            text: format!("leaked blob:{forged_tool_blob}"),
                        }],
                        is_error: false,
                        synthetic: false,
                        failure: None,
                    }]),
                },
            ),
            SessionEntry::new(
                "e-assistant",
                None,
                EntryKind::Message {
                    message: Message::assistant_text(format!("blob:{forged_assistant_blob}")),
                },
            ),
        ],
        None,
    );

    let policy = ScopedHandlePolicy::new();
    let recorded = seed_policy_from_child_session(&session, &policy);
    assert!(recorded.contains(&trusted_blob));
    assert!(policy.is_allowed(&ContextHandleRef::Blob(trusted_blob)));
    assert!(policy.is_allowed(&ContextHandleRef::Blob(user_media_blob)));
    assert!(policy.is_allowed(&ContextHandleRef::SessionEntry("e-grant".to_string())));
    assert!(policy.is_allowed(&ContextHandleRef::SessionEntry("e-tool".to_string())));
    assert!(!policy.is_allowed(&ContextHandleRef::Blob(forged_tool_blob)));
    assert!(!policy.is_allowed(&ContextHandleRef::Blob(forged_assistant_blob)));
    assert!(!policy.is_allowed(&ContextHandleRef::Blob(forged_user_text_blob)));
}

#[test]
fn finalize_foreground_outcome_grants_existing_artifact_without_double_spilling() {
    use crate::budget::{ForegroundEnvelopeOptions, ReturnBudget, finalize_foreground_outcome};
    use crate::runner::ChildRunResult;
    use crate::runtime::SubagentOutcome;
    use loom_artifacts::BlobStore;
    use loom_testing::MemoryBlobStore;

    let store = Arc::new(MemoryBlobStore::new());
    let existing_id = futures::executor::block_on(store.put(b"original-payload".to_vec())).unwrap();
    let mut outcome = SubagentOutcome {
        child_session_id: "child-9".to_string(),
        result: ChildRunResult {
            final_text: "y".repeat(600),
            diff_summary: None,
            envelope: None,
            spilled_artifact: Some(existing_id.clone()),
            spilled_original_chars: Some(2000),
        },
    };
    let granted = std::cell::RefCell::new(Vec::<String>::new());
    let def = SubagentDefinition::named("worker").with_return_budget(250);
    futures::executor::block_on(finalize_foreground_outcome(
        &mut outcome,
        ReturnBudget {
            max_chars: 1000,
            blob_store: Some(store.clone()),
        },
        ForegroundEnvelopeOptions {
            definition: &def,
            manifest_return_budget: None,
            source: "delegate",
            diff_prefix: None,
            include_session_header: true,
        },
        |id| granted.borrow_mut().push(id.to_string()),
    ));
    assert_eq!(granted.into_inner(), vec![existing_id.id.clone()]);
    assert_eq!(
        outcome.result.spilled_artifact.as_ref().unwrap().id,
        existing_id.id
    );
    assert!(outcome.result.final_text.chars().count() <= 250);
    assert!(outcome.result.final_text.contains(&existing_id.id));
    assert_eq!(
        existing_id.id,
        outcome.result.spilled_artifact.as_ref().unwrap().id
    );
}
