use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, ErrorKind, ToolContext};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, CommandContext, ExtensionLoadSpec,
    ExtensionOrigin, RuntimeAdapter,
};
use loom_ext_rpc::{DEFAULT_SHUTDOWN_GRACE, RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};

use crate::common::{
    NoopRouter, STANDARD_CAPS, caps, find_tool, load, process_alive, read_pid, run_command,
    text_content, tool_context, v2_spec, v2_spec_with_limits, wait_until,
};

#[tokio::test]
async fn cancellation_returns_promptly_sends_cancel_and_stays_usable() {
    let (_adapter, generation) = load("fixture-cancel", &[]).await;
    let sleep = find_tool(generation.as_ref(), "sleep");
    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        canceller.cancel();
    });
    let started = Instant::now();
    let result = sleep
        .execute(
            json!({"ms": 5000}),
            ToolContext {
                call_id: "cancel-1".to_string(),
                tool_name: "sleep".to_string(),
                cancel: token,
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    let elapsed = started.elapsed();
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::Cancelled));
    assert_eq!(text_content(&result), "extension tool `sleep` cancelled");
    assert!(elapsed < Duration::from_secs(1), "cancel took {elapsed:?}");

    let cancels: Vec<String> =
        serde_json::from_str(&run_command(generation.as_ref(), "cancels", "").await).unwrap();
    assert!(
        cancels.iter().any(|id| id.starts_with("cancel-1-")),
        "child did not receive $/cancel: {cancels:?}"
    );

    let echo = find_tool(generation.as_ref(), "echo");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let after = echo
        .execute(json!({"text": "after cancel"}), tool_context("cancel-2"))
        .await;
    assert!(!after.is_error, "{:?}", after.error);
    assert_eq!(text_content(&after), "after cancel");

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn command_cancellation_sends_cancel_and_returns_promptly() {
    let (_adapter, generation) = load("fixture-command-cancel", &[]).await;
    let command = generation
        .contributions()
        .commands()
        .find(|c| c.spec().name == "sleep")
        .expect("sleep command should be registered")
        .clone();
    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        canceller.cancel();
    });
    let started = Instant::now();
    let error = command
        .execute(
            "5000",
            CommandContext {
                scope: AbiExecutionScope::root("test-sess"),
                cancel: token,
            },
        )
        .await
        .expect_err("cancelled command must fail");
    let elapsed = started.elapsed();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(elapsed < Duration::from_secs(1), "cancel took {elapsed:?}");

    let cancels: Vec<String> =
        serde_json::from_str(&run_command(generation.as_ref(), "cancels", "").await).unwrap();
    assert_eq!(cancels.len(), 1, "expected one $/cancel: {cancels:?}");
    assert!(
        cancels[0].starts_with("rpc-abi-cmd-sleep-"),
        "unexpected command call id: {cancels:?}"
    );
    assert_eq!(run_command(generation.as_ref(), "ping", "").await, "pong");

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn explicit_shutdown_exits_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("shutdown.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let (_adapter, generation) = load("fixture-shutdown", &["--pid-file", &pid_arg]).await;
    let pid = read_pid(&pid_path).await.expect("child pid recorded");
    assert!(process_alive(pid));

    generation.shutdown(DEFAULT_SHUTDOWN_GRACE).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
    // Second shutdown is a safe no-op.
    generation.shutdown(DEFAULT_SHUTDOWN_GRACE).await.unwrap();
}

#[tokio::test]
async fn shutdown_kills_child_that_ignores_shutdown_after_grace_and_reaps() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("ignore.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let (_adapter, generation) = load(
        "fixture-ignore-shutdown",
        &["--ignore-shutdown", "--pid-file", &pid_arg],
    )
    .await;
    let pid = read_pid(&pid_path).await.expect("child pid recorded");
    assert!(process_alive(pid));

    let grace = Duration::from_millis(300);
    let started = Instant::now();
    generation.shutdown(grace).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= grace.saturating_sub(Duration::from_millis(50)),
        "shutdown grace was not honored: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "shutdown took too long: {elapsed:?}"
    );
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
}

#[tokio::test]
async fn drop_without_shutdown_leaves_no_child_behind() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("drop.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let (_adapter, generation) = load("fixture-drop", &["--pid-file", &pid_arg]).await;
    let pid = read_pid(&pid_path).await.expect("child pid recorded");
    assert!(process_alive(pid));

    drop(generation);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && process_alive(pid) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_alive(pid),
        "child should be terminated and reaped after drop"
    );
}

#[tokio::test]
async fn shutdown_grace_waits_for_slow_child_exit() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("delay.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let (_adapter, generation) = load(
        "fixture-delay",
        &["--shutdown-delay-ms", "400", "--pid-file", &pid_arg],
    )
    .await;
    let pid = read_pid(&pid_path).await.expect("child pid recorded");

    let started = Instant::now();
    generation.shutdown(DEFAULT_SHUTDOWN_GRACE).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(350),
        "child exit delay was not honored: {elapsed:?}"
    );
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
}

#[tokio::test]
async fn startup_error_response_fails_closed_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("init-fail.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec(
        "fixture-init-fail",
        STANDARD_CAPS,
        &["--init-mode", "fail", "--pid-file", &pid_arg],
    );
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(STANDARD_CAPS),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    let msg = &generation.load_errors()[0].message;
    assert!(msg.contains("initialize"), "{msg}");
    assert!(msg.contains("init failed"), "{msg}");
    let pid = read_pid(&pid_path).await.expect("child pid recorded");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
    assert!(generation.contributions().is_empty());
}

#[tokio::test]
async fn startup_exit_fails_closed_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("init-exit.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec(
        "fixture-init-exit",
        STANDARD_CAPS,
        &["--init-mode", "exit", "--pid-file", &pid_arg],
    );
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(STANDARD_CAPS),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    let msg = &generation.load_errors()[0].message;
    assert!(msg.contains("extension process exited"), "{msg}");
    let pid = read_pid(&pid_path).await.expect("child pid recorded");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
    assert!(generation.contributions().is_empty());
}

#[tokio::test]
async fn startup_timeout_fails_closed_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("init-hang.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let adapter = RpcRuntimeAdapter::new();
    let limits = json!({
        "max_message_bytes": 1024 * 1024,
        "request_timeout_ms": 5000,
        "startup_timeout_ms": 120,
        "shutdown_grace_ms": 300,
        "max_stderr_line_bytes": 4096
    });
    let spec = v2_spec_with_limits(
        "fixture-init-hang",
        STANDARD_CAPS,
        &["--init-mode", "hang", "--pid-file", &pid_arg],
        limits,
    );
    let started = Instant::now();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(STANDARD_CAPS),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(generation.load_errors().len(), 1);
    let msg = &generation.load_errors()[0].message;
    assert!(msg.contains("initialize"), "{msg}");
    assert!(msg.contains("timed out"), "{msg}");
    assert!(elapsed < Duration::from_secs(1), "timeout took {elapsed:?}");
    let pid = read_pid(&pid_path).await.expect("child pid recorded");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
    assert!(generation.contributions().is_empty());
}

#[tokio::test]
async fn startup_malformed_and_invalid_results_fail_closed_and_reap() {
    let cases = [
        ("malformed", "invalid JSON-RPC message"),
        ("invalid-result", "invalid initialize result"),
        ("protocol-mismatch", "unsupported protocol version 2"),
        ("api-mismatch", "unsupported ABI api_version 2"),
        ("unsupported-hook", "unsupported RPC hook"),
        ("invalid-tool", "name` must not be empty"),
        ("invalid-command", "must be non-empty without a leading `/`"),
    ];
    let adapter = RpcRuntimeAdapter::new();
    for (mode, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("init.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let spec = v2_spec(
            &format!("fixture-init-{mode}"),
            STANDARD_CAPS,
            &["--init-mode", mode, "--pid-file", &pid_arg],
        );
        let generation = adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps(STANDARD_CAPS),
                Arc::new(NoopRouter),
            ))
            .await
            .unwrap();
        assert_eq!(generation.load_errors().len(), 1, "mode {mode}");
        assert!(
            generation.load_errors()[0].message.contains(expected),
            "mode {mode}: {}",
            generation.load_errors()[0].message
        );
        let pid = read_pid(&pid_path).await.expect("child pid recorded");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)).await,
            "mode {mode}: child not reaped"
        );
        assert!(generation.contributions().is_empty());
    }
}

#[tokio::test]
async fn spawn_rejects_empty_command_and_missing_binary() {
    let adapter = RpcRuntimeAdapter::new();
    for (id, command) in [
        ("empty-cmd", json!(["   "])),
        (
            "missing-bin",
            json!(["/definitely/not/a/loom-rpc-fixture-binary"]),
        ),
    ] {
        let spec = ExtensionLoadSpec {
            id: id.to_string(),
            origin: ExtensionOrigin::extension(id),
            manifest: AbiManifest {
                id: id.to_string(),
                name: id.to_string(),
                version: "0.1.0".to_string(),
                api_version: ABI_API_VERSION,
                runtime: Some(RPC_RUNTIME_KIND.to_string()),
                runtime_config: json!({ "command": command }),
                ..AbiManifest::default()
            },
            root_dir: None,
            config: Value::Null,
            consented_capabilities: None,
        };
        let generation = adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps(STANDARD_CAPS),
                Arc::new(NoopRouter),
            ))
            .await
            .unwrap();
        assert_eq!(generation.load_errors().len(), 1, "case {id}");
        assert!(generation.contributions().is_empty());
    }
}

#[tokio::test]
async fn evict_extensions_removes_entry_and_shuts_down_child_transport() {
    let dir = tempfile::tempdir().unwrap();
    let pid_a_path = dir.path().join("evict-a.pid");
    let pid_b_path = dir.path().join("evict-b.pid");
    let pid_a_arg = pid_a_path.to_string_lossy().into_owned();
    let pid_b_arg = pid_b_path.to_string_lossy().into_owned();

    let adapter = RpcRuntimeAdapter::new();
    let spec_a = v2_spec("fixture-keep", STANDARD_CAPS, &["--pid-file", &pid_a_arg]);
    let spec_b = v2_spec("fixture-evict", STANDARD_CAPS, &["--pid-file", &pid_b_arg]);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec_a, spec_b],
            caps(STANDARD_CAPS),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let pid_a = read_pid(&pid_a_path).await.expect("pid a recorded");
    let pid_b = read_pid(&pid_b_path).await.expect("pid b recorded");
    assert!(process_alive(pid_a));
    assert!(process_alive(pid_b));

    let evicted = std::collections::BTreeSet::from(["fixture-evict".to_string()]);
    generation
        .evict_extensions(&evicted, Duration::from_secs(1))
        .await
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || !process_alive(pid_b)).await,
        "evicted RPC child process must exit"
    );
    assert!(process_alive(pid_a), "retained RPC child must stay alive");

    let scoped = generation.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
        AbiExecutionScope::root("sess-evict"),
    ));
    let ids: Vec<&str> = scoped
        .entries
        .iter()
        .map(|entry| entry.extension_id.as_str())
        .collect();
    assert_eq!(ids, vec!["fixture-keep"]);

    generation.shutdown(DEFAULT_SHUTDOWN_GRACE).await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid_a)).await);
}
