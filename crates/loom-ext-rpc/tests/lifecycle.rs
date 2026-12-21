mod common;

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use futures::executor::block_on;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, ToolContext};
use loom_ext::{
    CapabilityGrant, ExtensionContext, ExtensionHost, ExtensionId, Generation, GenerationClock,
};
use loom_ext_rpc::{
    DEFAULT_SHUTDOWN_GRACE, RpcLimits, RpcProcess, RpcProcessConfig, load_rpc_generation,
    register_rpc_extension,
};
use serde_json::json;

use common::{
    REQUIRES, execute_tool, find_tool, fixture_config, load, manifest_with_requires, process_alive,
    read_pid, run_command, standard_options, text_content, wait_until,
};

#[test]
fn cancellation_returns_promptly_sends_cancel_and_ignores_late_response() {
    let (_host, snapshot, _extension) = load("fixture-cancel", &[]);
    let sleep = find_tool(&snapshot, "sleep");
    let token = CancellationToken::new();
    let canceller_token = token.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        canceller_token.cancel();
    });
    let context = ToolContext {
        call_id: "cancel-1".to_string(),
        tool_name: "sleep".to_string(),
        cancel: token,
        updates: None,
        nested_depth: 0,
    };
    let started = Instant::now();
    let result = block_on(sleep.execute(json!({"ms": 5000}), context));
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::Cancelled));
    assert_eq!(text_content(&result), "extension tool `sleep` cancelled");
    assert!(elapsed < Duration::from_secs(1), "cancel took {elapsed:?}");

    let cancels: Vec<String> =
        serde_json::from_str(&run_command(&snapshot, "cancels", "")).unwrap();
    assert!(
        cancels.contains(&"cancel-1".to_string()),
        "child did not receive $/cancel: {cancels:?}"
    );

    let echo = find_tool(&snapshot, "echo");
    thread::sleep(Duration::from_millis(40));
    let after = execute_tool(&echo, json!({"text": "after cancel"}), "cancel-2");
    assert!(!after.is_error, "{:?}", after.error);
    assert_eq!(text_content(&after), "after cancel");
}

#[test]
fn command_cancellation_sends_cancel_and_returns_promptly() {
    let (_host, snapshot, _extension) =
        load("fixture-command-cancel", &["--init-mode", "command-sleep"]);
    let command = snapshot
        .find_command("sleep")
        .expect("sleep command should be registered");
    let token = CancellationToken::new();
    let canceller_token = token.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        canceller_token.cancel();
    });
    let context = ExtensionContext::new(
        ExtensionId::from("fixture-command-cancel"),
        Generation::ZERO,
        CapabilityGrant::default(),
        Arc::new(GenerationClock::new(Generation::ZERO)),
    )
    .with_cancel_token(token);
    let started = Instant::now();
    let error = block_on(command.handler.execute("5000", &context))
        .expect_err("cancelled command must fail");
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(error.message.contains("cancelled"), "{}", error.message);
    assert!(elapsed < Duration::from_secs(1), "cancel took {elapsed:?}");

    let cancels: Vec<String> = serde_json::from_str(&run_command(&snapshot, "cancels", ""))
        .expect("cancels command output");
    assert_eq!(
        cancels.len(),
        1,
        "child did not receive one $/cancel: {cancels:?}"
    );
    assert!(
        cancels[0].starts_with("rpc-command-sleep-"),
        "unexpected command call id: {cancels:?}"
    );
    assert_eq!(run_command(&snapshot, "ping", ""), "pong");
}

#[test]
fn command_cancellation_uses_active_tool_call_token_fallback() {
    let (_host, snapshot, _extension) = load(
        "fixture-command-active-cancel",
        &["--init-mode", "command-sleep"],
    );
    let command = snapshot
        .find_command("sleep")
        .expect("sleep command should be registered");
    let token = CancellationToken::new();
    let canceller_token = token.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        canceller_token.cancel();
    });
    let context = ExtensionContext::new(
        ExtensionId::from("fixture-command-active-cancel"),
        Generation::ZERO,
        CapabilityGrant::default(),
        Arc::new(GenerationClock::new(Generation::ZERO)),
    )
    .with_active_tool_call("nested-command-1", 0, token);
    let started = Instant::now();
    let error = block_on(command.handler.execute("5000", &context))
        .expect_err("cancelled command must fail");
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(elapsed < Duration::from_secs(1), "cancel took {elapsed:?}");
}

#[test]
fn explicit_shutdown_closes_stdin_exits_zero_and_is_idempotent() {
    let (host, _snapshot, extension) = load("fixture-shutdown", &[]);
    let process = extension.process();
    let pid = extension.pid();
    assert!(process_alive(pid));
    extension.shutdown();
    assert!(extension.has_exited());
    assert_eq!(extension.exit_code(), Some(0));
    assert!(!process_alive(pid));
    extension.shutdown();
    assert!(extension.has_exited());
    drop(extension);
    assert!(process.has_exited());
    drop(process);
    drop(host);
}

#[test]
fn drop_kills_child_that_ignores_shutdown_after_grace_and_reaps() {
    let (_host, _snapshot, extension) = load("fixture-ignore-shutdown", &["--ignore-shutdown"]);
    let process = extension.process();
    let pid = extension.pid();
    assert!(process_alive(pid));
    let started = Instant::now();
    drop(extension);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= DEFAULT_SHUTDOWN_GRACE.saturating_sub(Duration::from_millis(50)),
        "shutdown grace was not honored: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "shutdown took too long: {elapsed:?}"
    );
    assert!(process.has_exited());
    let exit = process.exit_status().expect("exit status recorded");
    assert!(!exit.success);
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
    drop(process);
}

#[test]
fn drop_closes_stdin_and_leaves_no_child_behind() {
    let (_host, _snapshot, extension) = load("fixture-drop", &[]);
    let process = extension.process();
    let pid = extension.pid();
    assert!(process_alive(pid));
    drop(extension);
    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(0));
    assert!(!process_alive(pid));
    drop(process);
}

#[test]
fn shutdown_grace_starts_after_stdin_is_closed() {
    // The child stalls 500 ms before reading stdin and then takes 1200 ms to
    // exit after EOF. A frame larger than the pipe buffer keeps the writer
    // thread blocked until the child drains it, so stdin closes only after the
    // stall. The 1500 ms grace covers the exit delay from that point, but not
    // from the moment shutdown was requested.
    let grace = Duration::from_millis(1500);
    let limits = RpcLimits {
        shutdown_grace: grace,
        ..RpcLimits::default()
    };
    let process = RpcProcess::spawn(
        fixture_config(&["--stdin-stall-ms", "500", "--shutdown-delay-ms", "1200"]),
        limits,
    )
    .unwrap();
    let pid = process.pid();
    process
        .notify(
            "event",
            json!({
                "kind": "session_start",
                "event": {"type": "session_start"},
                "padding": "x".repeat(256 * 1024),
            }),
        )
        .unwrap();
    // Give the writer thread time to block on the unread frame.
    thread::sleep(Duration::from_millis(50));
    process.shutdown();
    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(0));
    assert!(!process_alive(pid));
}

#[test]
fn default_shutdown_grace_waits_for_slow_child_exit() {
    let process = RpcProcess::spawn(
        fixture_config(&["--shutdown-delay-ms", "400"]),
        RpcLimits::default(),
    )
    .unwrap();
    let pid = process.pid();
    let started = Instant::now();
    process.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(350),
        "child exit delay was not honored: {elapsed:?}"
    );
    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(0));
    assert!(!process_alive(pid));
}

#[test]
fn startup_error_response_fails_closed_without_publishing_generation() {
    let host = ExtensionHost::default();
    let error = block_on(load_rpc_generation(
        &host,
        standard_options("fixture-init-fail", &["--init-mode", "fail"]),
    ))
    .expect_err("initialize error must fail load");
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("initialize"));
    assert!(error.message.contains("init failed"));
    let snapshot = host.current();
    assert!(snapshot.extensions().is_empty());
    assert!(snapshot.tools().is_empty());
    assert!(snapshot.command_infos().is_empty());
}

#[test]
fn startup_exit_fails_closed_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("fixture.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::default();
    let error = block_on(load_rpc_generation(
        &host,
        standard_options(
            "fixture-init-exit",
            &["--init-mode", "exit", "--pid-file", &pid_arg],
        ),
    ))
    .expect_err("early child exit must fail load");
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert!(
        error.message.contains("extension process exited"),
        "unexpected error: {}",
        error.message
    );
    let pid = read_pid(&pid_path).expect("fixture pid file");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
    assert!(host.current().extensions().is_empty());
}

#[test]
fn startup_timeout_fails_closed_cleans_child_and_rejects_late_response() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("fixture.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::default();
    let options = standard_options(
        "fixture-init-hang",
        &["--init-mode", "hang", "--pid-file", &pid_arg],
    )
    .with_startup_timeout(Duration::from_millis(120));
    let started = Instant::now();
    let error =
        block_on(load_rpc_generation(&host, options)).expect_err("hanging init must time out");
    let elapsed = started.elapsed();
    assert_eq!(error.kind, ErrorKind::Timeout);
    assert!(error.message.contains("initialize"));
    assert!(error.message.contains("timed out"));
    assert!(elapsed < Duration::from_secs(1), "timeout took {elapsed:?}");
    let pid = read_pid(&pid_path).expect("fixture pid file");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
    assert!(host.current().extensions().is_empty());
}

#[test]
fn startup_malformed_and_wrong_id_responses_fail_closed_and_cleanup() {
    for (mode, expected) in [
        ("malformed", "invalid JSON-RPC message"),
        ("wrong-id", "unexpected JSON-RPC response id"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("fixture.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let host = ExtensionHost::default();
        let error = block_on(load_rpc_generation(
            &host,
            standard_options(
                &format!("fixture-init-{mode}"),
                &["--init-mode", mode, "--pid-file", &pid_arg],
            ),
        ))
        .expect_err("protocol violation must fail load");
        assert_eq!(error.kind, ErrorKind::Upstream, "mode {mode}");
        assert_eq!(error.phase, Some(ErrorPhase::Protocol), "mode {mode}");
        assert!(
            error.message.contains(expected),
            "mode {mode}: {}",
            error.message
        );
        let pid = read_pid(&pid_path).expect("fixture pid file");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)),
            "mode {mode}: child not reaped"
        );
        assert!(host.current().extensions().is_empty());
    }
}

#[test]
fn startup_invalid_initialize_result_is_rejected_and_cleaned_up() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("fixture.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::default();
    let error = block_on(load_rpc_generation(
        &host,
        standard_options(
            "fixture-init-invalid",
            &["--init-mode", "invalid-result", "--pid-file", &pid_arg],
        ),
    ))
    .expect_err("invalid initialize result must fail load");
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("invalid initialize result"));
    let pid = read_pid(&pid_path).expect("fixture pid file");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
    assert!(host.current().extensions().is_empty());
}

#[test]
fn startup_rejects_mismatched_negotiated_protocol_or_api_version() {
    for (mode, expected) in [
        ("protocol-mismatch", "unsupported protocol version 2"),
        ("api-mismatch", "unsupported extension API version 2"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("fixture.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let host = ExtensionHost::default();
        let error = block_on(load_rpc_generation(
            &host,
            standard_options(
                &format!("fixture-init-{mode}"),
                &["--init-mode", mode, "--pid-file", &pid_arg],
            ),
        ))
        .expect_err("mismatched negotiated version must fail load");
        assert_eq!(error.kind, ErrorKind::Upstream, "mode {mode}");
        assert_eq!(error.phase, Some(ErrorPhase::Protocol), "mode {mode}");
        assert!(
            error.message.contains("invalid initialize result"),
            "mode {mode}: {}",
            error.message
        );
        assert!(
            error.message.contains(expected),
            "mode {mode}: {}",
            error.message
        );
        let pid = read_pid(&pid_path).expect("fixture pid file");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)),
            "mode {mode}: child not reaped"
        );
        assert!(host.current().extensions().is_empty());
    }
}

#[test]
fn startup_rejects_unknown_events_hooks_and_invalid_descriptors() {
    for (mode, expected) in [
        ("unknown-event", "unknown event kind"),
        ("hooks", "hook descriptors are not supported"),
        ("invalid-tool", "name` must not be empty"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("fixture.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let host = ExtensionHost::default();
        let error = block_on(load_rpc_generation(
            &host,
            standard_options(
                &format!("fixture-init-{mode}"),
                &["--init-mode", mode, "--pid-file", &pid_arg],
            ),
        ))
        .expect_err("invalid initialize descriptors must fail load");
        assert_eq!(error.kind, ErrorKind::Upstream, "mode {mode}");
        assert_eq!(error.phase, Some(ErrorPhase::Protocol), "mode {mode}");
        assert!(
            error.message.contains(expected),
            "mode {mode}: {}",
            error.message
        );
        let pid = read_pid(&pid_path).expect("fixture pid file");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)),
            "mode {mode}: child not reaped"
        );
        assert!(host.current().extensions().is_empty());
    }
}

#[test]
fn low_level_rpc_process_supports_requests_notifications_and_shutdown() {
    let process = RpcProcess::spawn(fixture_config(&[]), RpcLimits::default()).unwrap();
    let pid = process.pid();
    let timeout = Duration::from_secs(2);
    let initialize = block_on(process.request(
        "initialize",
        json!({
            "protocol_version": 1,
            "api_version": 1,
            "extension_id": "fixture-low-level",
            "generation": 1,
            "capabilities": [],
            "config": null,
            "workspace": "/tmp"
        }),
        timeout,
    ))
    .unwrap();
    assert_eq!(initialize["tools"].as_array().unwrap().len(), 4);

    let echo = block_on(process.request(
        "tool/call",
        json!({
            "call_id": "low-1",
            "tool_name": "echo",
            "arguments": {"text": "raw"}
        }),
        timeout,
    ))
    .unwrap();
    assert_eq!(echo["content"], json!("raw"));
    assert_eq!(echo["structured_output"]["text"], json!("raw"));

    process
        .notify(
            "event",
            json!({
                "kind": "session_start",
                "event": {"type": "session_start", "reason": "initial"}
            }),
        )
        .unwrap();
    let events = block_on(process.request(
        "command/call",
        json!({"command": "events", "args": ""}),
        timeout,
    ))
    .unwrap();
    let events: serde_json::Value =
        serde_json::from_str(events["output"].as_str().unwrap()).unwrap();
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["kind"], json!("session_start"));

    let missing = block_on(process.request("unknown/method", json!({}), timeout));
    let error = missing.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("-32601"));

    process.shutdown();
    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(0));
    assert!(!process_alive(pid));
}

#[test]
fn spawn_rejects_empty_command_and_missing_binary() {
    let error = RpcProcess::spawn(RpcProcessConfig::new("   "), RpcLimits::default()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);

    let error = RpcProcess::spawn(
        RpcProcessConfig::new("/definitely/not/a/loom-rpc-fixture-binary"),
        RpcLimits::default(),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

#[test]
fn register_rejects_mismatched_extension_id_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("fixture.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let manifest = manifest_with_requires("fixture-id", &REQUIRES);
    let mut api = builder
        .begin_extension("builder-id", manifest.clone())
        .unwrap();
    let options =
        loom_ext_rpc::RpcExtensionOptions::new(manifest, fixture_config(&["--pid-file", &pid_arg]))
            .with_extension_id("requested-id");
    let error = block_on(register_rpc_extension(&mut api, options))
        .expect_err("mismatched extension id must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("does not match"));
    assert!(!pid_path.exists());
}
