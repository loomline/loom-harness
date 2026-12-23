use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_artifacts::{BlobStore, ContextHandleRef, read_artifact_page};
use loom_core::{
    ArtifactRef, CancellationToken, ErrorKind, HookRegistry, LoomError, PermissionMode, Tool,
    ToolContext, ToolExposure, ToolOrigin, ToolResult, Toolkit,
};
use loom_subagent::{
    ChildAgentRunner, ChildContextManifest, ChildDerivationOptions, ChildNotification,
    ChildNotificationKind, ChildNotificationSink, ChildReturnEnvelope, ChildRunResult,
    ChildRunSpec, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec,
    ParentContext, RespondToCoordinatorTool, ReturnBudget, ScopedBlobStore, ScopedHandlePolicy,
    SubagentDefinition, SubagentLimits, SubagentPermissionSnapshot, SubagentProgress,
    SubagentRuntime, TaskSpawner, derive_child_context,
};
use loom_testing::MemoryBlobStore;
use serde_json::{Value, json};

struct FixedLauncher {
    child_id: String,
}

#[async_trait]
impl ChildSessionLauncher for FixedLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: self.child_id.clone(),
            mode: spec.mode,
        })
    }
}

struct CapturingRunner {
    response: String,
    seen_specs: Arc<Mutex<Vec<ChildRunSpec>>>,
}

#[async_trait]
impl ChildAgentRunner for CapturingRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.seen_specs.lock().unwrap().push(spec);
        Ok(ChildRunResult {
            final_text: self.response.clone(),
            diff_summary: None,
        })
    }
}

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct StubTool {
    name: String,
    exposure: ToolExposure,
    default_active: bool,
}

impl StubTool {
    fn direct(name: &str) -> Self {
        Self {
            name: name.to_string(),
            exposure: ToolExposure::Direct,
            default_active: true,
        }
    }

    fn deferred(name: &str, default_active: bool) -> Self {
        Self {
            name: name.to_string(),
            exposure: ToolExposure::Deferred,
            default_active,
        }
    }
}

#[async_trait]
impl Tool for StubTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "stub tool for deferred activation testing"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn default_active(&self) -> bool {
        self.default_active
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.name.clone())
    }
}

#[test]
fn manifest_and_return_envelope_render_and_roundtrip_json() {
    let upper_hex = "A".repeat(64);
    let lower_hex = "a".repeat(64);
    let manifest = ChildContextManifest::new("Inspect the parser panic")
        .with_context_ref(ContextHandleRef::Blob(upper_hex))
        .with_context_ref(ContextHandleRef::SessionEntry("entry-42".to_string()))
        .with_constraint("Do not edit production files")
        .with_completion_criterion("Identify root cause with line number")
        .with_return_contract("Return summary and evidence handles")
        .with_context_budget(4_096)
        .with_return_budget(1_200);

    let encoded = serde_json::to_string(&manifest).unwrap();
    let decoded: ChildContextManifest = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, manifest);

    let prompt = manifest.render_prompt();
    assert!(prompt.contains("Inspect the parser panic"), "{prompt}");
    assert!(prompt.contains(&format!("blob:{lower_hex}")), "{prompt}");
    assert!(prompt.contains("entry:entry-42"), "{prompt}");
    assert!(prompt.contains("Do not edit production files"), "{prompt}");
    assert!(
        prompt.contains("Identify root cause with line number"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Return summary and evidence handles"),
        "{prompt}"
    );

    let envelope = ChildReturnEnvelope::new("child-99", "Found off-by-one slice")
        .with_key_findings(["Parser slices before UTF-8 boundary check"])
        .with_changes_or_outputs(["Added boundary regression test"])
        .with_evidence_refs([format!("blob:{lower_hex}"), "entry:entry-42".to_string()])
        .with_open_issues(["None"])
        .with_next_recommendation("Merge after CI passes");

    let encoded_env = serde_json::to_string(&envelope).unwrap();
    let decoded_env: ChildReturnEnvelope = serde_json::from_str(&encoded_env).unwrap();
    assert_eq!(decoded_env, envelope);

    let markdown = envelope.render_markdown();
    assert!(markdown.contains("## Summary"), "{markdown}");
    assert!(markdown.contains("Found off-by-one slice"), "{markdown}");
    assert!(markdown.contains("## Key Findings"), "{markdown}");
    assert!(markdown.contains("## Changes & Outputs"), "{markdown}");
    assert!(markdown.contains("## Evidence"), "{markdown}");
    assert!(
        markdown.contains(&format!("blob:{lower_hex}")),
        "{markdown}"
    );
    assert!(markdown.contains("## Open Issues"), "{markdown}");
    assert!(markdown.contains("## Next Recommendation"), "{markdown}");
    assert!(
        markdown.contains("subagent session: child-99"),
        "{markdown}"
    );
}

#[tokio::test]
async fn subagent_runtime_narrows_return_budget_from_manifest_and_never_widens() {
    let blob_store = Arc::new(MemoryBlobStore::new());
    let long_output = "x".repeat(4_000);

    // 1. Narrower child return_budget tightens parent's 2000-char budget to 300 chars.
    let runtime = SubagentRuntime::new(SubagentLimits::default()).with_return_budget(
        ReturnBudget::new(2_000).with_blob_store(blob_store.clone() as Arc<dyn BlobStore>),
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runner = CapturingRunner {
        response: long_output.clone(),
        seen_specs: seen.clone(),
    };
    let manifest = ChildContextManifest::new("narrow task").with_return_budget(300);
    let spec = ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh)
        .with_context_manifest(manifest.clone());
    let outcome = runtime
        .delegate_with_definition(
            &FixedLauncher {
                child_id: "child-narrow".to_string(),
            },
            &runner,
            spec,
            "narrow task",
            &SubagentDefinition::default(),
            1,
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(
        outcome.result.final_text.chars().count() <= 300,
        "child manifest return_budget must narrow parent budget; got {} chars",
        outcome.result.final_text.chars().count()
    );
    assert!(
        outcome.result.final_text.contains("blob:"),
        "spilled payload must keep blob receipt: {}",
        outcome.result.final_text
    );
    assert_eq!(
        seen.lock().unwrap()[0].context_manifest.as_ref(),
        Some(&manifest)
    );

    // 2. Wider child return_budget (5000) or 0 CANNOT widen parent's stricter 400-char cap.
    for attempted_cap in [5_000, 0] {
        let runtime = SubagentRuntime::new(SubagentLimits::default()).with_return_budget(
            ReturnBudget::new(400).with_blob_store(blob_store.clone() as Arc<dyn BlobStore>),
        );
        let runner = CapturingRunner {
            response: long_output.clone(),
            seen_specs: Arc::new(Mutex::new(Vec::new())),
        };
        let spec = ChildSessionSpec::new("parent-2", ChildSessionMode::Fresh)
            .with_context_manifest(
                ChildContextManifest::new("widen attempt").with_return_budget(attempted_cap),
            );
        let outcome = runtime
            .delegate_with_definition(
                &FixedLauncher {
                    child_id: format!("child-widen-{attempted_cap}"),
                },
                &runner,
                spec,
                "widen attempt",
                &SubagentDefinition::default(),
                1,
                CancellationToken::new(),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(
            outcome.result.final_text.chars().count() <= 400,
            "child cap {attempted_cap} must never widen parent's 400-char cap; got {}",
            outcome.result.final_text.chars().count()
        );
    }

    // 3. When parent is unlimited (0), child manifest return_budget still enforces its cap
    //    (verified on background delivery as well).
    let bg_runtime =
        SubagentRuntime::with_spawner(SubagentLimits::default(), Arc::new(TokioSpawner))
            .with_return_budget(
                ReturnBudget::unlimited().with_blob_store(blob_store.clone() as Arc<dyn BlobStore>),
            );
    let notifications = Arc::new(Mutex::new(Vec::<ChildNotification>::new()));
    let captured_notifications = notifications.clone();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        captured_notifications.lock().unwrap().push(notification);
    });
    let bg_runner = Arc::new(CapturingRunner {
        response: long_output,
        seen_specs: Arc::new(Mutex::new(Vec::new())),
    });
    let bg_spec = ChildSessionSpec::new("parent-bg", ChildSessionMode::Fresh)
        .with_context_manifest(ChildContextManifest::new("bg narrow").with_return_budget(350));
    bg_runtime
        .delegate_background(
            Arc::new(FixedLauncher {
                child_id: "child-bg-narrow".to_string(),
            }),
            bg_runner,
            bg_spec,
            "bg narrow",
            &SubagentDefinition::default(),
            1,
            None,
            None,
            sink,
        )
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if !notifications.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background notification timed out"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let received = notifications.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].kind, ChildNotificationKind::Completed);
    assert!(
        received[0].text.chars().count() <= 350,
        "background notification must honor child manifest return_budget; got {} chars",
        received[0].text.chars().count()
    );
    assert!(received[0].text.contains("blob:"), "{}", received[0].text);
}

#[tokio::test]
async fn scoped_blob_store_and_handle_policy_enforce_manifest_allowlist() {
    let parent_store = Arc::new(MemoryBlobStore::new());
    let authorized_parent_ref = parent_store
        .put(b"authorized parent context".to_vec())
        .await
        .unwrap();
    let secret_parent_ref = parent_store
        .put(b"secret parent context".to_vec())
        .await
        .unwrap();

    let manifest = ChildContextManifest::new("inspect authorized blob")
        .with_context_ref(ContextHandleRef::Blob(
            authorized_parent_ref.id.to_ascii_uppercase(),
        ))
        .with_context_ref(ContextHandleRef::SessionEntry("entry-allowed".to_string()));
    let policy = ScopedHandlePolicy::from_manifest(Some(&manifest));
    let scoped = ScopedBlobStore::new(parent_store.clone() as Arc<dyn BlobStore>, policy.clone());

    // Parent blob explicitly listed in context_refs is readable.
    let allowed_page = read_artifact_page(&scoped, &authorized_parent_ref.id, 0, 1024)
        .await
        .expect("authorized parent blob must be readable");
    assert_eq!(allowed_page.content, "authorized parent context");
    assert_eq!(
        scoped.len(&authorized_parent_ref).await.unwrap(),
        b"authorized parent context".len() as u64
    );

    // Unauthorized parent blob is rejected with ErrorKind::Permission on both len and read.
    let len_err = scoped
        .len(&secret_parent_ref)
        .await
        .expect_err("unauthorized parent blob len must fail closed");
    assert_eq!(len_err.kind, ErrorKind::Permission, "{len_err}");

    let read_err = scoped
        .read(&secret_parent_ref, 0, 1024)
        .await
        .expect_err("unauthorized parent blob read must fail closed");
    assert_eq!(read_err.kind, ErrorKind::Permission, "{read_err}");

    let page_err = read_artifact_page(&scoped, &secret_parent_ref.id, 0, 1024)
        .await
        .expect_err("read_artifact_page on unauthorized parent blob must fail closed");
    assert_eq!(page_err.kind, ErrorKind::Permission, "{page_err}");

    // Invalid artifact ids also fail closed with Permission.
    let invalid_ref = ArtifactRef {
        id: "not-a-sha256".to_string(),
        location: String::new(),
        bytes: 0,
        sha256: None,
    };
    let invalid_err = scoped.read(&invalid_ref, 0, 16).await.unwrap_err();
    assert_eq!(invalid_err.kind, ErrorKind::Permission, "{invalid_err}");

    // Blobs created by the child via ScopedBlobStore::put are automatically allowed.
    let child_ref = scoped.put(b"child own artifact".to_vec()).await.unwrap();
    let child_page = read_artifact_page(&scoped, &child_ref.id, 0, 1024)
        .await
        .expect("child-created blob must be readable");
    assert_eq!(child_page.content, "child own artifact");

    // Access policy predicate mirrors allowlist for both blobs and session entries.
    let predicate = policy.as_access_policy();
    assert!(predicate(&ContextHandleRef::Blob(
        authorized_parent_ref.id.clone()
    )));
    assert!(predicate(&ContextHandleRef::Blob(child_ref.id.clone())));
    assert!(!predicate(&ContextHandleRef::Blob(
        secret_parent_ref.id.clone()
    )));
    assert!(predicate(&ContextHandleRef::SessionEntry(
        "entry-allowed".to_string()
    )));
    assert!(!predicate(&ContextHandleRef::SessionEntry(
        "entry-parent-secret".to_string()
    )));

    policy.allow_handle(ContextHandleRef::SessionEntry(
        "entry-child-own".to_string(),
    ));
    assert!(predicate(&ContextHandleRef::SessionEntry(
        "entry-child-own".to_string()
    )));
}

#[test]
fn derive_child_context_keeps_unselected_deferred_tools_inactive_and_activates_selected_ones() {
    let parent_toolkit = Toolkit::new_with_origins(
        vec![
            (Arc::new(StubTool::direct("read")), ToolOrigin::Builtin),
            (
                Arc::new(StubTool::deferred("deferred_inactive", false)),
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(StubTool::deferred("deferred_parent_active", false)),
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(StubTool::deferred("deferred_default_active", true)),
                ToolOrigin::Builtin,
            ),
        ],
        Vec::new(),
    );
    // Even if the parent already activated a deferred tool in its own session,
    // a child without an explicit allowlist entry must not blindly auto-activate it.
    parent_toolkit
        .activate_tool("deferred_parent_active")
        .unwrap();

    let parent = ParentContext {
        session_id: "parent-1".to_string(),
        permission_snapshot: SubagentPermissionSnapshot::new(
            PermissionMode::new("default"),
            Vec::new(),
            false,
        ),
        toolkit: parent_toolkit,
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
    };
    let responder: Arc<dyn Tool> = Arc::new(RespondToCoordinatorTool::new(
        "child-1",
        Arc::new(|_: String| Ok(())),
    ));

    // Default definition (tools = None): unselected deferred tools stay inactive,
    // default_active deferred tools activate, and inactive deferred tools remain
    // searchable via the child toolkit.
    let child_default = derive_child_context(
        &parent,
        "child-1",
        &SubagentDefinition::default(),
        &ChildDerivationOptions::default(),
        responder.clone(),
    )
    .unwrap();
    assert!(child_default.toolkit.is_tool_active("read"));
    assert!(
        child_default
            .toolkit
            .is_tool_active("deferred_default_active"),
        "deferred tool with default_active=true must be active"
    );
    assert!(
        !child_default.toolkit.is_tool_active("deferred_inactive"),
        "unselected deferred tool must stay inactive in child toolkit"
    );
    assert!(
        !child_default
            .toolkit
            .is_tool_active("deferred_parent_active"),
        "parent-activated deferred tool not in definition.tools must stay inactive in child toolkit"
    );
    assert!(
        child_default
            .toolkit
            .all_tools()
            .iter()
            .any(|tool| tool.name() == "deferred_inactive"),
        "unselected deferred tool must remain in child catalog for tool_search"
    );
    let outcome = child_default
        .toolkit
        .search_and_activate_with_limit("deferred_inactive", 5);
    assert!(
        outcome
            .newly_active_tools
            .iter()
            .any(|name| name == "deferred_inactive"),
        "tool_search must be able to activate unselected deferred tools on demand"
    );
    assert!(child_default.toolkit.is_tool_active("deferred_inactive"));

    // Explicit definition.tools allowlist activates the listed deferred tool immediately.
    let selected_def = SubagentDefinition::named("specialist")
        .with_tools(vec!["read".to_string(), "deferred_inactive".to_string()]);
    let child_selected = derive_child_context(
        &parent,
        "child-2",
        &selected_def,
        &ChildDerivationOptions::default(),
        responder,
    )
    .unwrap();
    assert!(child_selected.toolkit.is_tool_active("read"));
    assert!(
        child_selected.toolkit.is_tool_active("deferred_inactive"),
        "deferred tool explicitly listed in definition.tools must activate immediately"
    );
    assert!(
        !child_selected
            .toolkit
            .is_tool_active("deferred_parent_active")
    );
}
