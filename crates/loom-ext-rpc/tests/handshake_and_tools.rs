mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::{ErrorKind, ErrorPhase, ExecutionMode, ToolExposure, ToolScope, ToolUpdateSender};
use loom_ext::abi::{ExtensionOrigin, RuntimeAdapter};
use loom_ext_rpc::RpcRuntimeAdapter;
use serde_json::json;

use common::{
    NoopRouter, STANDARD_CAPS, caps, find_tool, load, process_alive, read_pid, run_command,
    text_content, tool_context, tool_context_with_updates, v2_spec_with_limits, wait_until,
};

#[tokio::test]
async fn handshake_registers_typed_tools_commands_and_origins() {
    let (_adapter, generation) = load("fixture-handshake", &[]).await;
    assert_eq!(generation.generation(), 1);

    let echo = find_tool(generation.as_ref(), "echo");
    assert_eq!(echo.description(), "Echo text");
    assert_eq!(echo.parameters()["type"], "object");
    assert_eq!(echo.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(echo.timeout(), Some(Duration::from_millis(5000)));
    assert!(echo.is_read_only());
    assert!(echo.is_concurrency_safe());
    assert_eq!(echo.scope(), ToolScope::All);
    assert_eq!(echo.exposure(), ToolExposure::Direct);
    assert_eq!(echo.namespace(), Some("fixture"));
    assert!(echo.default_active());
    assert!(echo.annotations().read_only_hint);
    assert!(!echo.annotations().destructive_hint);

    let sleep = find_tool(generation.as_ref(), "sleep");
    assert_eq!(sleep.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(sleep.timeout(), None);
    assert!(!sleep.is_read_only());
    assert!(sleep.is_concurrency_safe());
    assert_eq!(sleep.scope(), ToolScope::All);
    assert_eq!(sleep.exposure(), ToolExposure::Direct);
    assert_eq!(sleep.namespace(), None);
    assert!(sleep.default_active());

    let fail = find_tool(generation.as_ref(), "fail");
    assert_eq!(fail.execution_mode(), ExecutionMode::Sequential);
    assert!(!fail.is_read_only());
    assert!(!fail.is_concurrency_safe());
    assert_eq!(fail.scope(), ToolScope::Main);
    assert_eq!(fail.exposure(), ToolExposure::Deferred);
    assert_eq!(fail.namespace(), Some("fixture"));
    assert!(!fail.default_active());
    assert!(fail.annotations().destructive_hint);
    assert!(!fail.annotations().read_only_hint);

    let crash = find_tool(generation.as_ref(), "crash");
    assert_eq!(crash.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(crash.timeout(), None);

    let origin = generation
        .contributions()
        .tools()
        .find(|entry| entry.tool.name() == "echo")
        .map(|entry| entry.origin.clone())
        .expect("echo origin");
    assert_eq!(origin, ExtensionOrigin::extension("fixture-handshake"));

    let ping = generation
        .contributions()
        .commands()
        .find(|c| c.spec().name == "ping")
        .expect("ping command");
    assert_eq!(ping.spec().description.as_deref(), Some("Return pong"));

    assert_eq!(run_command(generation.as_ref(), "ping", "").await, "pong");
    assert_eq!(
        run_command(generation.as_ref(), "ping", "hello").await,
        "pong:hello"
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn read_only_descriptor_without_annotations_derives_read_only_hint() {
    let (_adapter, generation) = load(
        "fixture-read-only-annotations",
        &["--init-mode", "read-only-tool"],
    )
    .await;
    let readonly = find_tool(generation.as_ref(), "readonly_probe");
    assert!(readonly.is_read_only());
    assert!(readonly.annotations().read_only_hint);
    assert!(!readonly.annotations().destructive_hint);

    let writable = find_tool(generation.as_ref(), "write_probe");
    assert!(!writable.is_read_only());
    assert!(!writable.annotations().read_only_hint);

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn tool_success_returns_text_blocks_and_structured_output() {
    let (_adapter, generation) = load("fixture-tool-success", &[]).await;
    let echo = find_tool(generation.as_ref(), "echo");

    let result = echo
        .execute(json!({"text": "hello"}), tool_context("call-1"))
        .await;
    assert!(!result.is_error);
    assert!(result.error.is_none());
    assert_eq!(result.content.len(), 1);
    assert_eq!(text_content(&result), "hello");
    assert_eq!(
        result.structured_output().unwrap()["args"],
        json!({"text": "hello"})
    );

    let result = echo
        .execute(
            json!({"text": "block", "blocks": true}),
            tool_context("call-2"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_content(&result), "block");
    assert_eq!(
        result.structured_output().unwrap()["args"],
        json!({"text": "block", "blocks": true})
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn tool_error_result_and_progress_updates_are_mapped() {
    let (_adapter, generation) = load("fixture-tool-error", &[]).await;
    let fail = find_tool(generation.as_ref(), "fail");
    let result = fail.execute(json!({}), tool_context("fail-1")).await;
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::ToolError));
    assert_eq!(result.error.as_ref().unwrap().message, "fixture failure");
    assert_eq!(text_content(&result), "fixture failure");

    let sleep = find_tool(generation.as_ref(), "sleep");
    let (sender, mut receiver) = futures::channel::mpsc::unbounded();
    let result = sleep
        .execute(
            json!({"ms": 80}),
            tool_context_with_updates("sleep-1", ToolUpdateSender::new(sender)),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_content(&result), "slept 80ms");

    let mut updates = Vec::new();
    while let Ok(update) = receiver.try_recv() {
        updates.push(update);
    }
    assert!(!updates.is_empty(), "expected progress updates");
    for update in updates {
        assert!(
            update["call_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("sleep-1-")),
            "expected sleep-1-* call_id, got {:?}",
            update["call_id"]
        );
        assert_eq!(update["phase"], json!("sleeping"));
        assert!(update["elapsed_ms"].is_u64());
    }

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn concurrent_tool_calls_run_in_parallel_and_route_progress_by_call_id() {
    let (_adapter, generation) = load("fixture-parallel", &[]).await;
    let sleep = find_tool(generation.as_ref(), "sleep");
    let first = Arc::clone(&sleep);
    let second = Arc::clone(&sleep);
    let (sender_one, mut receiver_one) = futures::channel::mpsc::unbounded();
    let (sender_two, mut receiver_two) = futures::channel::mpsc::unbounded();
    let started = Instant::now();
    let (result_one, result_two) = tokio::join!(
        first.execute(
            json!({"ms": 150}),
            tool_context_with_updates("parallel-1", ToolUpdateSender::new(sender_one)),
        ),
        second.execute(
            json!({"ms": 150}),
            tool_context_with_updates("parallel-2", ToolUpdateSender::new(sender_two)),
        ),
    );
    let elapsed = started.elapsed();
    assert!(!result_one.is_error, "{:?}", result_one.error);
    assert!(!result_two.is_error, "{:?}", result_two.error);
    assert!(
        elapsed < Duration::from_millis(290),
        "two 150ms calls should overlap, took {elapsed:?}"
    );

    let mut updates_one = Vec::new();
    while let Ok(update) = receiver_one.try_recv() {
        updates_one.push(update);
    }
    let mut updates_two = Vec::new();
    while let Ok(update) = receiver_two.try_recv() {
        updates_two.push(update);
    }
    assert!(!updates_one.is_empty());
    assert!(!updates_two.is_empty());
    assert!(updates_one.iter().all(|update| {
        update["call_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("parallel-1-"))
    }));
    assert!(updates_two.iter().all(|update| {
        update["call_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("parallel-2-"))
    }));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn request_timeout_returns_timeout_and_process_stays_usable() {
    let adapter = RpcRuntimeAdapter::new();
    let limits = json!({
        "max_message_bytes": 1024 * 1024,
        "request_timeout_ms": 120,
        "startup_timeout_ms": 5000,
        "shutdown_grace_ms": 300,
        "max_stderr_line_bytes": 4096
    });
    let spec = v2_spec_with_limits("fixture-timeout", STANDARD_CAPS, &[], limits);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(STANDARD_CAPS),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(generation.load_errors().is_empty());

    let sleep = find_tool(generation.as_ref(), "sleep");
    let started = Instant::now();
    let result = sleep
        .execute(json!({"ms": 3000}), tool_context("timeout-1"))
        .await;
    let elapsed = started.elapsed();
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::Timeout));
    assert!(
        result
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("timed out after 120 ms")
    );
    assert!(elapsed < Duration::from_secs(1), "timeout took {elapsed:?}");

    let cancels: Vec<String> =
        serde_json::from_str(&run_command(generation.as_ref(), "cancels", "").await).unwrap();
    assert!(
        cancels.iter().any(|id| id.starts_with("timeout-1-")),
        "child did not receive $/cancel: {cancels:?}"
    );

    let echo = find_tool(generation.as_ref(), "echo");
    let after = echo
        .execute(json!({"text": "still alive"}), tool_context("timeout-2"))
        .await;
    assert!(!after.is_error, "{:?}", after.error);
    assert_eq!(text_content(&after), "still alive");

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn child_crash_fails_pending_and_subsequent_calls_and_reaps_process() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("crash.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let (_adapter, generation) = load("fixture-crash", &["--pid-file", &pid_arg]).await;
    let pid = read_pid(&pid_path).await.expect("child pid recorded");

    let crash = find_tool(generation.as_ref(), "crash");
    let result = crash.execute(json!({}), tool_context("crash-1")).await;
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::Upstream));
    let error = result.error.as_ref().unwrap();
    assert!(
        error.message.contains("extension process exited"),
        "unexpected error: {}",
        error.message
    );
    assert_eq!(error.phase, Some(ErrorPhase::Transport));

    let echo = find_tool(generation.as_ref(), "echo");
    let after = echo
        .execute(json!({"text": "after"}), tool_context("crash-2"))
        .await;
    assert!(after.is_error);
    assert!(
        after
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("extension process exited"),
        "unexpected error: {:?}",
        after.error
    );
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn malformed_tool_response_fails_closed_and_reaps() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("malformed.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let (_adapter, generation) = load(
        "fixture-tool-malformed",
        &["--tool-mode", "malformed", "--pid-file", &pid_arg],
    )
    .await;
    let pid = read_pid(&pid_path).await.expect("child pid recorded");

    let echo = find_tool(generation.as_ref(), "echo");
    let first = echo
        .execute(json!({"text": "one"}), tool_context("proto-1"))
        .await;
    assert!(first.is_error);
    assert_eq!(first.error_kind_of(), Some(ErrorKind::Upstream));
    let error = first.error.as_ref().unwrap();
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(
        error.message.contains("invalid JSON-RPC message"),
        "{}",
        error.message
    );

    let second = echo
        .execute(json!({"text": "two"}), tool_context("proto-2"))
        .await;
    assert!(second.is_error);
    assert!(
        second
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("invalid JSON-RPC message")
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
}

#[tokio::test]
async fn unknown_response_id_is_ignored_without_closing_transport() {
    let (_adapter, generation) = load("fixture-tool-wrong-id", &["--tool-mode", "wrong-id"]).await;
    let echo = find_tool(generation.as_ref(), "echo");
    let first = echo
        .execute(json!({"text": "survives"}), tool_context("wid-1"))
        .await;
    assert!(!first.is_error, "{:?}", first.error);
    assert_eq!(text_content(&first), "survives");

    let second = echo
        .execute(json!({"text": "still-healthy"}), tool_context("wid-2"))
        .await;
    assert!(!second.is_error, "{:?}", second.error);
    assert_eq!(text_content(&second), "still-healthy");

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}
