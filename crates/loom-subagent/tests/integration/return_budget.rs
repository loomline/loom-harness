use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::{Artifact, BlobStore};
use loom_core::{AgentInput, ArtifactRef, CancellationToken, ContentBlock, ErrorKind, LoomError};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_subagent::{
    ChildAgentRunner, ChildFinalizeContext, ChildNotification, ChildNotificationKind,
    ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS, ReturnBudget, SubAgentEvent,
    SubagentLimits, SubagentNotifications, SubagentProgress, SubagentRuntime, TaskSpawner,
    bound_subagent_payload, notification_sink, status_event_sink,
};
use loom_testing::MemoryBlobStore;

struct FixedLauncher {
    child_id: String,
}

impl FixedLauncher {
    fn new(child_id: impl Into<String>) -> Self {
        Self {
            child_id: child_id.into(),
        }
    }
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

fn input_text(input: &AgentInput) -> String {
    input
        .to_user_message()
        .content
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect()
}

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct FixedRunner {
    outcome: Mutex<Option<Result<ChildRunResult, LoomError>>>,
    finalizer_diff: Option<String>,
}

impl FixedRunner {
    fn ok(final_text: String, diff_summary: Option<String>) -> Self {
        Self {
            outcome: Mutex::new(Some(Ok(
                ChildRunResult::new(final_text).with_diff_summary(diff_summary)
            ))),
            finalizer_diff: None,
        }
    }

    fn err(error: LoomError, finalizer_diff: Option<String>) -> Self {
        Self {
            outcome: Mutex::new(Some(Err(error))),
            finalizer_diff,
        }
    }
}

#[async_trait]
impl ChildAgentRunner for FixedRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.outcome
            .lock()
            .unwrap()
            .take()
            .expect("scripted outcome available")
    }

    fn finalize_child(&self, _context: ChildFinalizeContext<'_>) -> Option<String> {
        self.finalizer_diff.clone()
    }
}

fn extract_blob_id(text: &str) -> Option<String> {
    let start = text.find("blob:")? + "blob:".len();
    let id: String = text[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_hexdigit())
        .collect();
    (id.len() == 64).then_some(id)
}

async fn read_spilled_artifact_text(store: &MemoryBlobStore, blob_id: &str) -> String {
    let artifact_ref = ArtifactRef {
        id: blob_id.to_string(),
        location: format!("memory://{blob_id}"),
        bytes: 0,
        sha256: Some(blob_id.to_string()),
    };
    let len = store.len(&artifact_ref).await.expect("blob exists") as usize;
    let bytes = store
        .read(&artifact_ref, 0, len)
        .await
        .expect("blob readable");
    let artifact: Artifact = serde_json::from_slice(&bytes).expect("valid Artifact JSON");
    artifact
        .content
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect()
}

fn make_50k_report() -> String {
    let mut text = String::from("HEAD_MARKER: executive summary of investigation\n");
    for idx in 0..1_000 {
        text.push_str(&format!(
            "line {idx:04}: detailed finding payload padding 0123456789abcdef\n"
        ));
    }
    text.push_str("TAIL_MARKER: final conclusion verified\n");
    assert!(text.chars().count() > 50_000);
    text
}

fn make_200k_diff() -> String {
    let mut diff = String::from("diff --git a/src/lib.rs b/src/lib.rs\n");
    for idx in 0..3_200 {
        diff.push_str(&format!(
            "+fn generated_diff_line_{idx:04}() {{ /* padding 0123456789abcdef0123456789 */ }}\n"
        ));
    }
    diff.push_str("+fn DIFF_TAIL_SENTINEL() {}\n");
    assert!(diff.chars().count() > 200_000);
    diff
}

fn make_50k_error_trace() -> String {
    let mut trace = String::new();
    for idx in 0..1_000 {
        trace.push_str(&format!(
            "stack frame {idx:04}: intermediate trace noise 0123456789abcdef\n"
        ));
    }
    trace.push_str("FATAL ROOT CAUSE: assertion failed at parser.rs:429 (expected token EOF)\n");
    assert!(trace.chars().count() > 50_000);
    trace
}

#[tokio::test]
async fn foreground_delegate_bounds_50k_report_and_200k_diff_and_spills_to_blob_store() {
    let report = make_50k_report();
    let diff = make_200k_diff();
    let blob_store = Arc::new(MemoryBlobStore::new());
    let runtime =
        SubagentRuntime::new(SubagentLimits::default()).with_blob_store(blob_store.clone());
    let launcher = FixedLauncher::new("child-fg-1");
    let runner = FixedRunner::ok(report.clone(), Some(diff.clone()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();

    let outcome = runtime
        .delegate(
            &launcher,
            &runner,
            ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh),
            "analyze repository",
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::new(
                None,
                Some(&move |event| recorded.lock().unwrap().push(event)),
            ),
        )
        .await
        .expect("foreground delegation succeeds");

    assert_eq!(outcome.child_session_id, "child-fg-1");
    assert!(
        outcome.result.final_text.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS,
        "foreground return was {} chars",
        outcome.result.final_text.chars().count()
    );
    assert!(
        outcome.result.diff_summary.is_none(),
        "oversized combined diff must be folded into bounded return + spilled blob"
    );
    assert!(outcome.result.final_text.contains("HEAD_MARKER:"));
    assert!(outcome.result.final_text.contains("DIFF_TAIL_SENTINEL"));

    let blob_id = extract_blob_id(&outcome.result.final_text).expect("intact blob:<sha256> handle");
    let spilled = read_spilled_artifact_text(&blob_store, &blob_id).await;
    assert!(spilled.contains(&report));
    assert!(spilled.contains(&diff));

    // SubAgentEvent::Completed summary must also be bounded.
    let completed_summary = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            SubAgentEvent::Completed { summary, .. } => summary.clone(),
            _ => None,
        })
        .expect("completed event emitted");
    assert!(completed_summary.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS);
}

#[tokio::test]
async fn background_notification_bounds_50k_report_and_200k_diff_without_double_spilling() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent = store.create().unwrap().id;
    let blob_store = Arc::new(MemoryBlobStore::new());

    let notifications =
        SubagentNotifications::new(store.clone()).with_blob_store(blob_store.clone());
    notifications.set_owner(parent.clone());
    let sink = notification_sink(notifications.clone(), parent.clone());

    let runtime = SubagentRuntime::with_spawner(SubagentLimits::default(), Arc::new(TokioSpawner))
        .with_blob_store(blob_store.clone());
    let report = make_50k_report();
    let diff = make_200k_diff();
    let launcher = Arc::new(FixedLauncher::new("child-bg-1"));
    let runner = Arc::new(FixedRunner::ok(report.clone(), Some(diff.clone())));

    let handle = runtime
        .delegate_background(
            launcher,
            runner,
            ChildSessionSpec::new(parent.clone(), ChildSessionMode::Fresh),
            "background analysis",
            loom_subagent::ChildTarget::new(
                &loom_subagent::SubagentDefinition::named("subagent"),
                1,
            ),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .expect("background delegation starts");
    assert_eq!(handle.child_session_id, "child-bg-1");

    for _ in 0..100 {
        if notifications.pending_wake_count() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let wakes = notifications.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    let framed = input_text(&wakes[0].input);
    let framed = framed.as_str();
    assert!(
        framed.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS,
        "framed background notification was {} chars",
        framed.chars().count()
    );
    assert!(framed.contains("HEAD_MARKER:"));
    assert!(framed.contains("DIFF_TAIL_SENTINEL"));

    let blob_id = extract_blob_id(framed).expect("intact blob:<sha256> handle");
    let spilled = read_spilled_artifact_text(&blob_store, &blob_id).await;
    assert!(spilled.contains(&report));
    assert!(spilled.contains(&diff));

    let persisted_text = store
        .load(&parent)
        .unwrap()
        .entries
        .into_iter()
        .find_map(|entry| match entry.kind {
            EntryKind::SubagentNotification { text, .. } => Some(text),
            _ => None,
        })
        .expect("persisted notification entry");
    assert!(persisted_text.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS);
    assert_eq!(extract_blob_id(&persisted_text), Some(blob_id));
}

#[tokio::test]
async fn failure_notification_preserves_trailing_root_cause_child_id_and_spills_200k_diff() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent = store.create().unwrap().id;
    let blob_store = Arc::new(MemoryBlobStore::new());

    let notifications =
        SubagentNotifications::new(store.clone()).with_blob_store(blob_store.clone());
    notifications.set_owner(parent.clone());
    let sink = notification_sink(notifications.clone(), parent.clone());

    let runtime = SubagentRuntime::with_spawner(SubagentLimits::default(), Arc::new(TokioSpawner))
        .with_blob_store(blob_store.clone());
    let error_trace = make_50k_error_trace();
    let diff = make_200k_diff();
    let launcher = Arc::new(FixedLauncher::new("child-fail-99"));
    let runner = Arc::new(FixedRunner::err(
        LoomError::new(ErrorKind::ToolError, error_trace.clone()),
        Some(diff.clone()),
    ));
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();

    runtime
        .delegate_background(
            launcher,
            runner,
            ChildSessionSpec::new(parent.clone(), ChildSessionMode::Fresh),
            "failing background task",
            loom_subagent::ChildTarget::new(
                &loom_subagent::SubagentDefinition::named("subagent"),
                1,
            ),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(Arc::new(
                move |event| recorded.lock().unwrap().push(event),
            ))),
        )
        .await
        .expect("background delegation starts");

    for _ in 0..100 {
        if notifications.pending_wake_count() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let wakes = notifications.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    let framed = input_text(&wakes[0].input);
    let framed = framed.as_str();
    assert!(
        framed.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS,
        "failure notification was {} chars",
        framed.chars().count()
    );
    assert!(
        framed.contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429"),
        "trailing root cause must be preserved over 200K diff: {framed}"
    );
    assert!(
        framed.contains("child-fail-99"),
        "child_session_id must be preserved in failure notification"
    );

    let blob_id = extract_blob_id(framed).expect("intact blob:<sha256> handle");
    let spilled = read_spilled_artifact_text(&blob_store, &blob_id).await;
    assert!(spilled.contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429"));
    assert!(spilled.contains(&diff));

    // SubAgentEvent::Failed must also be bounded and retain root cause + child id.
    let failed_error = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            SubAgentEvent::Failed { error, .. } => Some(error.clone()),
            _ => None,
        })
        .expect("failed event emitted");
    assert!(failed_error.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS);
    assert!(failed_error.contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429"));
    assert!(failed_error.contains("child-fail-99"));

    // status_event_sink also bounds direct oversized Failed events.
    let status_sink = status_event_sink(store.clone(), parent.clone());
    status_sink(SubAgentEvent::failed("child-direct-fail", error_trace));
    let status_error = store
        .load(&parent)
        .unwrap()
        .entries
        .into_iter()
        .rev()
        .find_map(|entry| match entry.kind {
            EntryKind::Custom {
                namespace: Some(ns),
                data,
            } if ns == "subagent" && data["status"] == "failed" => {
                data["error"].as_str().map(str::to_string)
            }
            _ => None,
        })
        .expect("status failed record");
    assert!(status_error.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS);
    assert!(status_error.contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429"));
    assert!(status_error.contains("child-direct-fail"));
}

#[tokio::test]
async fn return_budget_supports_secondary_host_override_disable_and_no_blob_store() {
    let report = make_50k_report();

    // Custom smaller cap without BlobStore keeps truncation notice within cap.
    let small = bound_subagent_payload(&report, "child-1", "test", false, 500, None).await;
    assert!(small.truncated);
    assert!(small.artifact.is_none());
    assert!(small.text.chars().count() <= 500);
    assert!(small.text.contains("[subagent output truncated:"));

    // Budget == 0 disables capping completely for secondary hosts.
    let unlimited = ReturnBudget::unlimited();
    let unbounded =
        bound_subagent_payload(&report, "child-1", "test", false, unlimited.max_chars, None).await;
    assert!(!unbounded.truncated);
    assert_eq!(unbounded.text, report);

    // Direct notification_sink call also enforces custom cap.
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let parent = store.create().unwrap().id;
    let blob_store = Arc::new(MemoryBlobStore::new());
    let notifications = SubagentNotifications::new(store.clone())
        .with_return_budget(ReturnBudget::new(800).with_blob_store(blob_store.clone()));
    notifications.set_owner(parent.clone());
    let sink = notification_sink(notifications.clone(), parent.clone());
    sink(ChildNotification {
        child_session_id: "child-custom".to_string(),
        kind: ChildNotificationKind::Completed,
        text: report,
        definition: Some("worker".to_string()),
        diff_summary: Some(make_200k_diff()),
    });
    let wakes = notifications.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    let framed = input_text(&wakes[0].input);
    let framed = framed.as_str();
    assert!(
        framed.chars().count() <= 800,
        "custom cap 800 violated: {} chars",
        framed.chars().count()
    );
    assert!(extract_blob_id(framed).is_some());
}

#[tokio::test]
async fn foreground_failure_bounds_50k_error_and_200k_diff_and_preserves_root_cause() {
    let error_trace = make_50k_error_trace();
    let diff = make_200k_diff();
    let blob_store = Arc::new(MemoryBlobStore::new());
    let runtime =
        SubagentRuntime::new(SubagentLimits::default()).with_blob_store(blob_store.clone());
    let launcher = FixedLauncher::new("child-fg-fail");
    let runner = FixedRunner::err(
        LoomError::new(ErrorKind::ToolError, error_trace),
        Some(diff.clone()),
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();

    let err = runtime
        .delegate(
            &launcher,
            &runner,
            ChildSessionSpec::new("parent-fg", ChildSessionMode::Fresh),
            "failing foreground task",
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::new(
                None,
                Some(&move |event| recorded.lock().unwrap().push(event)),
            ),
        )
        .await
        .expect_err("foreground delegation fails");

    assert!(
        err.message.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS,
        "foreground error was {} chars",
        err.message.chars().count()
    );
    assert!(
        err.message
            .contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429")
    );
    assert!(err.message.contains("child-fg-fail"));
    let blob_id = extract_blob_id(&err.message).expect("intact blob:<sha256> handle");
    let spilled = read_spilled_artifact_text(&blob_store, &blob_id).await;
    assert!(spilled.contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429"));
    assert!(spilled.contains(&diff));

    let failed_event = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            SubAgentEvent::Failed { error, .. } => Some(error.clone()),
            _ => None,
        })
        .expect("failed event emitted");
    assert!(failed_event.chars().count() <= DEFAULT_SUBAGENT_RETURN_BUDGET_CHARS);
    assert!(failed_event.contains("FATAL ROOT CAUSE: assertion failed at parser.rs:429"));
    assert!(failed_event.contains("child-fg-fail"));
}

#[test]
fn fit_spilled_subagent_payload_preserves_short_cleaned_preview_and_handles_multibyte_utf8() {
    let artifact = ArtifactRef {
        id: "a".repeat(64),
        location: format!("blob:{}", "a".repeat(64)),
        bytes: 12_345,
        sha256: Some("a".repeat(64)),
    };
    let receipt = format!(
        "\n[subagent output truncated: original 12000 chars; full output stored as blob:{} (12345 bytes)]",
        artifact.id
    );
    // Combined payload exceeds budget_chars (320) because of the inner receipt,
    // but once the duplicate inner receipt is stripped, the remaining preview
    // ("short-body-unique-marker") is strictly <= preview_budget and must NOT be
    // duplicated or get a spurious `[middle omitted]` marker.
    let body = "short-body-unique-marker";
    let payload_with_receipt = format!("{body}{receipt}{receipt}");
    let fitted = loom_subagent::fit_spilled_subagent_payload(
        &payload_with_receipt,
        "child-1",
        false,
        320,
        &artifact,
        12_000,
    );
    assert!(fitted.truncated);
    assert!(fitted.text.chars().count() <= 320, "{}", fitted.text);
    assert!(
        !fitted.text.contains("[middle omitted]"),
        "short cleaned preview <= preview_budget must not insert middle-omitted marker: {}",
        fitted.text
    );
    assert_eq!(
        fitted.text.matches("short-body-unique-marker").count(),
        1,
        "short cleaned preview must not duplicate content: {}",
        fitted.text
    );
    assert!(fitted.text.contains(&format!("blob:{}", artifact.id)));

    // Multibyte UTF-8 characters (CJK + emoji) must stay within budget without panicking.
    let utf8_payload = format!("前缀-{}😀🚀-后缀", "中文内容".repeat(200));
    let fitted_utf8 = loom_subagent::fit_spilled_subagent_payload(
        &utf8_payload,
        "child-utf8",
        false,
        240,
        &artifact,
        12_000,
    );
    assert!(fitted_utf8.truncated);
    assert!(
        fitted_utf8.text.chars().count() <= 240,
        "utf8 fitted text was {} chars",
        fitted_utf8.text.chars().count()
    );
    assert!(fitted_utf8.text.contains(&format!("blob:{}", artifact.id)));
}
