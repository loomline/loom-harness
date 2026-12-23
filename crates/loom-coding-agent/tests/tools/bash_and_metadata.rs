use super::*;

#[tokio::test]
async fn bash_echoes_stdout() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(json!({"command": "echo hello"}), ctx("bash"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "hello");
}

#[tokio::test]
async fn bash_reports_nonzero_exit() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(json!({"command": "echo boom; exit 3"}), ctx("bash"))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("boom"), "got: {text}");
    assert!(text.contains("(exit code 3)"), "got: {text}");
}

#[tokio::test]
async fn bash_captures_stderr_after_stdout() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(json!({"command": "echo out; echo err >&2"}), ctx("bash"))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "out\nerr");
}

#[tokio::test]
async fn bash_rejects_zero_timeout() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let start = Instant::now();
    let result = tool
        .execute(json!({"command": "sleep 5", "timeout": 0}), ctx("bash"))
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("greater than 0"), "got: {text}");
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn bash_rejects_timeout_above_maximum_without_running_command() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(
            json!({"command": "echo ran > marker.txt", "timeout": 2_147_484u64}),
            ctx("bash"),
        )
        .await;
    assert!(result.is_error, "{result:?}");
    let text = text_of(&result);
    assert!(text.contains("maximum"), "got: {text}");
    assert!(
        !dir.path().join("marker.txt").exists(),
        "command must not run when timeout is invalid"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timeout_kills_descendant_process_group() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(
            json!({
                "command": "sh -c 'sleep 30 & echo $! > child.pid; wait'",
                "timeout": 1
            }),
            ctx("bash"),
        )
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("timed out"), "got: {text}");

    let pid: i32 = fs::read_to_string(dir.path().join("child.pid"))
        .expect("child pid file")
        .trim()
        .parse()
        .expect("numeric pid");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            panic!("descendant process {pid} survived the timeout");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn bash_cancelled_token_aborts_quickly() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let context = ctx("bash");
    context.cancel.cancel();
    let start = Instant::now();
    let result = tool.execute(json!({"command": "sleep 5"}), context).await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("cancelled"), "got: {text}");
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn bash_runs_in_workspace_root() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("marker.txt"), "yes").unwrap();
    let tool = BashTool::new(dir.path());
    let result = tool
        .execute(
            json!({"command": "test -f marker.txt && echo yes"}),
            ctx("bash"),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "yes");
}

#[test]
fn builtin_tools_have_expected_names_modes_and_specs() {
    let plan = PlanModeState::new("/tmp/loom-workspace", "test-session");
    let tools = builtin_tools("/tmp/loom-workspace", plan);
    assert_eq!(tools.len(), 8);
    let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(
        names,
        [
            "read",
            "write",
            "edit",
            "bash",
            "glob",
            "grep",
            "enter_plan_mode",
            "exit_plan_mode"
        ]
    );
    let expected_modes = [
        ExecutionMode::Parallel,
        ExecutionMode::Sequential,
        ExecutionMode::Sequential,
        ExecutionMode::Sequential,
        ExecutionMode::Parallel,
        ExecutionMode::Parallel,
        ExecutionMode::Sequential,
        ExecutionMode::Sequential,
    ];
    let expected_required = [
        json!(["path"]),
        json!(["path", "content"]),
        json!(["path"]),
        json!(["command"]),
        json!(["pattern"]),
        json!(["pattern"]),
        serde_json::Value::Null,
        json!(["plan"]),
    ];
    for ((tool, mode), required) in tools.iter().zip(expected_modes).zip(expected_required) {
        let spec = tool.spec();
        assert_eq!(tool.execution_mode(), mode, "tool {}", tool.name());
        assert_eq!(spec.execution_mode, mode, "tool {}", tool.name());
        assert_eq!(spec.timeout, None, "tool {}", tool.name());
        assert!(!spec.description.is_empty(), "tool {}", tool.name());
        assert!(spec.parameters.is_object(), "tool {}", tool.name());
        assert_eq!(spec.parameters["type"], "object", "tool {}", tool.name());
        assert!(
            spec.parameters["properties"].is_object(),
            "tool {}",
            tool.name()
        );
        if !required.is_null() {
            assert_eq!(
                spec.parameters["required"],
                required,
                "tool {}",
                tool.name()
            );
        }
    }
    assert!(tools[6].is_read_only());
    assert!(!tools[7].is_read_only());
}

#[test]
fn builtin_tools_declare_read_only_and_concurrency_safety() {
    let plan = PlanModeState::new("/tmp/loom-workspace", "test-session");
    let tools = builtin_tools("/tmp/loom-workspace", plan);
    let by_name = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
    };
    for name in ["read", "glob", "grep"] {
        assert!(by_name(name).is_read_only(), "{name} must be read-only");
        assert!(
            by_name(name).is_concurrency_safe(),
            "{name} must be concurrency-safe"
        );
    }
    for name in ["write", "edit", "bash"] {
        assert!(
            !by_name(name).is_read_only(),
            "{name} must not be read-only"
        );
        assert!(
            !by_name(name).is_concurrency_safe(),
            "{name} must not be concurrency-safe"
        );
    }
    for name in ["read", "glob", "grep", "enter_plan_mode"] {
        assert!(
            by_name(name).annotations().read_only_hint,
            "{name} must declare read_only_hint"
        );
        assert!(
            !by_name(name).annotations().file_edit_hint,
            "{name} must not declare file_edit_hint"
        );
    }
    for name in ["write", "edit", "exit_plan_mode"] {
        assert!(
            by_name(name).annotations().file_edit_hint,
            "{name} must declare file_edit_hint"
        );
        assert!(
            !by_name(name).annotations().read_only_hint,
            "{name} must not declare read_only_hint"
        );
    }
    assert_eq!(
        by_name("bash").annotations().shell_command_arg.as_deref(),
        Some("command")
    );
    for name in [
        "write",
        "edit",
        "read",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
    ] {
        assert_eq!(
            by_name(name).annotations().shell_command_arg,
            None,
            "{name} must not declare shell_command_arg"
        );
    }
}
