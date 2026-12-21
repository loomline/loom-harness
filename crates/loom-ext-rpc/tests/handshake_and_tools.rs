mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::executor::block_on;
use loom_core::{
    ErrorKind, ErrorPhase, ExecutionMode, ToolExposure, ToolOrigin, ToolScope, ToolUpdateSender,
};
use loom_ext::{EXTENSION_API_VERSION, EventKind, ExtensionHost};
use loom_ext_rpc::{RPC_PROTOCOL_VERSION, load_rpc_generation};
use serde_json::json;

use common::{
    execute_tool, find_tool, load, process_alive, run_command, standard_options, text_content,
    tool_context_with_updates, wait_until,
};

#[test]
fn handshake_registers_typed_tools_commands_events_and_origins() {
    let (_host, snapshot, extension) = load("fixture-handshake", &[]);
    assert_eq!(extension.extension_id().as_str(), "fixture-handshake");
    assert_eq!(extension.generation(), snapshot.generation());
    assert_eq!(extension.extension_id().as_str(), "fixture-handshake");
    assert_eq!(extension.initialize_result().tools.len(), 4);
    assert_eq!(extension.initialize_result().commands.len(), 5);
    assert_eq!(
        extension.initialize_result().protocol_version,
        Some(RPC_PROTOCOL_VERSION)
    );
    assert_eq!(
        extension.initialize_result().api_version,
        Some(EXTENSION_API_VERSION)
    );
    assert_eq!(extension.registrations().len(), 4 + 5 + 4);

    let echo = find_tool(&snapshot, "echo");
    assert_eq!(echo.description(), "Echo text and arguments");
    assert_eq!(echo.parameters()["type"], "object");
    assert_eq!(echo.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(echo.timeout(), Some(Duration::from_millis(5000)));
    assert!(echo.is_read_only());
    assert!(echo.is_concurrency_safe());
    assert_eq!(echo.scope(), ToolScope::All);
    assert_eq!(echo.exposure(), ToolExposure::Direct);
    assert_eq!(echo.namespace(), Some("fixture"));
    assert!(echo.default_active());
    let annotations = echo.annotations();
    assert!(annotations.read_only_hint);
    assert!(!annotations.destructive_hint);

    let sleep = find_tool(&snapshot, "sleep");
    assert_eq!(sleep.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(sleep.timeout(), None);
    assert!(!sleep.is_read_only());
    assert!(sleep.is_concurrency_safe());
    assert_eq!(sleep.scope(), ToolScope::All);
    assert_eq!(sleep.exposure(), ToolExposure::Direct);
    assert_eq!(sleep.namespace(), None);
    assert!(sleep.default_active());

    let fail = find_tool(&snapshot, "fail");
    assert_eq!(fail.execution_mode(), ExecutionMode::Sequential);
    assert!(!fail.is_read_only());
    assert!(!fail.is_concurrency_safe());
    assert_eq!(fail.scope(), ToolScope::Main);
    assert_eq!(fail.exposure(), ToolExposure::Deferred);
    assert_eq!(fail.namespace(), Some("fixture"));
    assert!(!fail.default_active());
    let annotations = fail.annotations();
    assert!(annotations.destructive_hint);
    assert!(!annotations.read_only_hint);

    let crash = find_tool(&snapshot, "crash");
    assert_eq!(crash.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(crash.timeout(), None);
    assert!(crash.is_concurrency_safe());

    let origin = snapshot
        .tools_with_origins()
        .into_iter()
        .find(|(tool, _)| tool.name() == "echo")
        .map(|(_, origin)| origin)
        .expect("echo origin");
    assert_eq!(
        origin,
        ToolOrigin::Extension("fixture-handshake".to_string())
    );

    let mut command_names: Vec<String> = snapshot
        .command_infos()
        .into_iter()
        .map(|info| info.name)
        .collect();
    command_names.sort();
    assert_eq!(
        command_names,
        vec!["cancels", "capabilities", "events", "info", "ping"]
    );
    let command_infos = snapshot.command_infos();
    let ping = command_infos
        .iter()
        .find(|info| info.name == "ping")
        .unwrap();
    assert_eq!(ping.description, "Return pong");

    for kind in [
        EventKind::AgentSettled,
        EventKind::SessionStart,
        EventKind::ToolCallStart,
        EventKind::ToolCallEnd,
    ] {
        assert_eq!(
            snapshot.event_handlers(kind).len(),
            1,
            "missing event handler for {kind}"
        );
    }
    assert!(snapshot.event_handlers(EventKind::TurnStart).is_empty());

    assert_eq!(run_command(&snapshot, "ping", ""), "pong");
    assert_eq!(run_command(&snapshot, "ping", "hello"), "pong:hello");
    assert!(!extension.has_exited());
}

#[test]
fn read_only_descriptor_without_annotations_derives_read_only_hint() {
    let (_host, snapshot, _extension) = load(
        "fixture-read-only-annotations",
        &["--init-mode", "read-only-tool"],
    );
    let readonly = find_tool(&snapshot, "readonly_probe");
    assert!(readonly.is_read_only());
    let annotations = readonly.annotations();
    assert!(annotations.read_only_hint);
    assert!(!annotations.destructive_hint);

    let writable = find_tool(&snapshot, "write_probe");
    assert!(!writable.is_read_only());
    assert!(!writable.annotations().read_only_hint);
}

#[test]
fn tool_success_returns_text_blocks_and_structured_output() {
    let (_host, snapshot, _extension) = load("fixture-tool-success", &[]);
    let echo = find_tool(&snapshot, "echo");

    let result = execute_tool(&echo, json!({"text": "hello"}), "call-1");
    assert!(!result.is_error);
    assert!(result.error.is_none());
    assert_eq!(result.content.len(), 1);
    assert_eq!(text_content(&result), "hello");
    assert_eq!(
        result.structured_output(),
        Some(&json!({"text": "hello", "arguments": {"text": "hello"}}))
    );

    let result = execute_tool(&echo, json!({"text": "block", "blocks": true}), "call-2");
    assert!(!result.is_error);
    assert_eq!(text_content(&result), "block");
    assert_eq!(
        result.structured_output(),
        Some(&json!({"text": "block", "arguments": {"text": "block", "blocks": true}}))
    );
}

#[test]
fn tool_error_result_and_progress_updates_are_mapped() {
    let (_host, snapshot, _extension) = load("fixture-tool-error", &[]);
    let fail = find_tool(&snapshot, "fail");
    let result = execute_tool(&fail, json!({}), "fail-1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::ToolError));
    let error = result.error.as_ref().unwrap();
    assert_eq!(error.message, "fixture failure");
    assert_eq!(text_content(&result), "fixture failure");

    let sleep = find_tool(&snapshot, "sleep");
    let (sender, mut receiver) = futures::channel::mpsc::unbounded();
    let context = tool_context_with_updates("sleep-1", ToolUpdateSender::new(sender));
    let result = block_on(sleep.execute(json!({"ms": 80}), context));
    assert!(!result.is_error);
    assert_eq!(text_content(&result), "slept 80ms");
    assert_eq!(result.structured_output(), Some(&json!({"slept_ms": 80})));

    let mut updates = Vec::new();
    while let Ok(update) = receiver.try_recv() {
        updates.push(update);
    }
    assert!(!updates.is_empty(), "expected progress updates");
    for update in updates {
        assert_eq!(update["call_id"], json!("sleep-1"));
        assert_eq!(update["phase"], json!("sleeping"));
        assert!(update["elapsed_ms"].is_u64());
    }
}

#[test]
fn concurrent_tool_calls_run_in_parallel_and_route_progress_by_call_id() {
    let (_host, snapshot, _extension) = load("fixture-parallel", &[]);
    let sleep = find_tool(&snapshot, "sleep");
    let first = Arc::clone(&sleep);
    let second = Arc::clone(&sleep);
    let (sender_one, mut receiver_one) = futures::channel::mpsc::unbounded();
    let (sender_two, mut receiver_two) = futures::channel::mpsc::unbounded();
    let started = Instant::now();
    let (result_one, result_two) = block_on(async {
        let one = first.execute(
            json!({"ms": 150}),
            tool_context_with_updates("parallel-1", ToolUpdateSender::new(sender_one)),
        );
        let two = second.execute(
            json!({"ms": 150}),
            tool_context_with_updates("parallel-2", ToolUpdateSender::new(sender_two)),
        );
        futures::join!(one, two)
    });
    let elapsed = started.elapsed();
    assert!(!result_one.is_error, "{:?}", result_one.error);
    assert!(!result_two.is_error, "{:?}", result_two.error);
    assert_eq!(
        result_one.structured_output(),
        Some(&json!({"slept_ms": 150}))
    );
    assert_eq!(
        result_two.structured_output(),
        Some(&json!({"slept_ms": 150}))
    );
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
    assert!(
        updates_one
            .iter()
            .all(|update| update["call_id"] == json!("parallel-1"))
    );
    assert!(
        updates_two
            .iter()
            .all(|update| update["call_id"] == json!("parallel-2"))
    );
}

#[test]
fn request_timeout_returns_timeout_and_process_stays_usable() {
    let host = ExtensionHost::default();
    let options =
        standard_options("fixture-timeout", &[]).with_request_timeout(Duration::from_millis(120));
    let extension = block_on(load_rpc_generation(&host, options)).unwrap();
    let snapshot = host.current();
    let sleep = find_tool(&snapshot, "sleep");
    let started = Instant::now();
    let result = execute_tool(&sleep, json!({"ms": 3000}), "timeout-1");
    let elapsed = started.elapsed();
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::Timeout));
    let error = result.error.as_ref().unwrap();
    assert!(error.message.contains("timed out after 120 ms"));
    assert!(text_content(&result).contains("timed out"));
    assert!(elapsed < Duration::from_secs(1), "timeout took {elapsed:?}");

    let cancels = run_command(&snapshot, "cancels", "");
    let cancels: Vec<String> = serde_json::from_str(&cancels).unwrap();
    assert!(cancels.contains(&"timeout-1".to_string()));

    let echo = find_tool(&snapshot, "echo");
    let after = execute_tool(&echo, json!({"text": "still alive"}), "timeout-2");
    assert!(!after.is_error, "{:?}", after.error);
    assert_eq!(text_content(&after), "still alive");
    drop(extension);
}

#[test]
fn child_crash_fails_pending_and_subsequent_calls_and_reaps_process() {
    let (_host, snapshot, extension) = load("fixture-crash", &[]);
    let pid = extension.pid();
    let process = extension.process();
    let crash = find_tool(&snapshot, "crash");
    let result = execute_tool(&crash, json!({}), "crash-1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::Upstream));
    let error = result.error.as_ref().unwrap();
    assert!(
        error.message.contains("extension process exited"),
        "unexpected error: {}",
        error.message
    );
    assert_eq!(error.phase, Some(ErrorPhase::Transport));

    let echo = find_tool(&snapshot, "echo");
    let after = execute_tool(&echo, json!({"text": "after"}), "crash-2");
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
    assert!(wait_until(Duration::from_secs(2), || extension.has_exited()));
    assert_eq!(extension.exit_code(), Some(7));
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
    assert!(process.has_exited());
    drop(process);
    drop(extension);
}

#[test]
fn malformed_and_wrong_id_tool_responses_fail_closed() {
    for (mode, expected) in [
        ("malformed", "invalid JSON-RPC message"),
        ("wrong-id", "unexpected JSON-RPC response id"),
    ] {
        let args = ["--tool-mode", mode];
        let (_host, snapshot, extension) = load(&format!("fixture-tool-{mode}"), &args);
        let process = extension.process();
        let pid = extension.pid();
        let echo = find_tool(&snapshot, "echo");
        let first = execute_tool(&echo, json!({"text": "one"}), "protocol-1");
        assert!(first.is_error, "mode {mode}");
        assert_eq!(
            first.error_kind_of(),
            Some(ErrorKind::Upstream),
            "mode {mode}"
        );
        let error = first.error.as_ref().unwrap();
        assert_eq!(error.phase, Some(ErrorPhase::Protocol), "mode {mode}");
        assert!(
            error.message.contains(expected),
            "mode {mode}: {}",
            error.message
        );
        let second = execute_tool(&echo, json!({"text": "two"}), "protocol-2");
        assert!(second.is_error, "mode {mode}");
        assert!(
            second.error.as_ref().unwrap().message.contains(expected),
            "mode {mode}: {:?}",
            second.error
        );
        drop(extension);
        assert!(wait_until(Duration::from_secs(2), || process.has_exited()));
        assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
        drop(process);
    }
}
