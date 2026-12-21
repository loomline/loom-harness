mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures::executor::block_on;
use loom_core::ErrorKind;
use loom_ext::{
    AgentKind, COMMAND_REGISTER, CapabilitySet, EVENT_SUBSCRIBE, EXTENSION_API_VERSION,
    ExecutionScope, ExtensionEvent, ExtensionHost, HostCapabilities, SessionStartReason,
    TOOL_REGISTER, dispatch_event, notify_event,
};
use loom_ext_rpc::{RpcExtensionOptions, load_rpc_generation};
use serde_json::json;

use common::{
    REQUIRES, execute_tool, find_tool, fixture_config, load, manifest_with_requires,
    options_with_requires, process_alive, read_pid, run_command, standard_options, text_content,
    wait_until,
};

#[test]
fn initialize_params_and_capabilities_are_forwarded_to_child() {
    let host = ExtensionHost::default();
    let requires = [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        EVENT_SUBSCRIBE,
        loom_ext::SESSION_WRITE,
    ];
    let manifest = manifest_with_requires("fixture-config", &requires);
    let scope = ExecutionScope {
        session_id: "sess-42".to_string(),
        agent_id: "agent-1".to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("model-x".to_string()),
        trigger: Some("session_start".to_string()),
        background_work: Default::default(),
        host: BTreeMap::from([("permission_mode".to_string(), json!("ask"))]),
    };
    let schema = json!({
        "type": "object",
        "properties": {"greeting": {"type": "string"}},
        "required": ["greeting"],
        "additionalProperties": false
    });
    let options = RpcExtensionOptions::new(manifest.clone(), fixture_config(&[]))
        .with_config_schema(schema)
        .with_config(json!({"greeting": "hi"}))
        .with_workspace("/tmp/loom-rpc-workspace")
        .with_session_id("sess-42")
        .with_scope(scope.clone());
    let extension = block_on(load_rpc_generation(&host, options)).unwrap();
    let snapshot = host.current();

    let info: serde_json::Value =
        serde_json::from_str(&run_command(&snapshot, "info", "")).unwrap();
    assert_eq!(info["protocol_version"], json!(1));
    assert_eq!(info["api_version"], json!(EXTENSION_API_VERSION));
    assert_eq!(info["extension_id"], json!("fixture-config"));
    assert_eq!(info["generation"], json!(snapshot.generation().get()));
    assert_eq!(info["config"], json!({"greeting": "hi"}));
    assert_eq!(info["workspace"], json!("/tmp/loom-rpc-workspace"));
    assert_eq!(info["session_id"], json!("sess-42"));
    assert_eq!(info["scope"], serde_json::to_value(&scope).unwrap());

    let capabilities: Vec<String> =
        serde_json::from_str(&run_command(&snapshot, "capabilities", "")).unwrap();
    let expected: BTreeSet<String> = requires.iter().map(|s| s.to_string()).collect();
    let actual: BTreeSet<String> = capabilities.into_iter().collect();
    assert_eq!(actual, expected);
    assert!(!actual.contains("skill:register"));
    assert_eq!(extension.generation(), snapshot.generation());
}

#[test]
fn config_validation_fails_closed_before_spawn() {
    let valid_schema = json!({
        "type": "object",
        "properties": {"greeting": {"type": "string"}},
        "required": ["greeting"],
        "additionalProperties": false
    });
    let cases = [
        (
            "no-schema",
            None,
            json!({"greeting": "hi"}),
            "without a config schema",
        ),
        (
            "wrong-type",
            Some(valid_schema.clone()),
            json!({"greeting": 42}),
            "invalid extension config",
        ),
        (
            "unknown-key",
            Some(valid_schema.clone()),
            json!({"greeting": "hi", "extra": true}),
            "invalid extension config",
        ),
        (
            "schema-not-object",
            Some(json!("not a schema")),
            json!({}),
            "invalid extension config schema",
        ),
        (
            "schema-wrong-kind",
            Some(json!({"type": "string"})),
            json!({}),
            "invalid extension config schema",
        ),
    ];
    for (label, schema, config, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("fixture.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let host = ExtensionHost::default();
        let mut options = RpcExtensionOptions::new(
            manifest_with_requires(&format!("fixture-config-{label}"), &REQUIRES),
            fixture_config(&["--pid-file", &pid_arg]),
        )
        .with_config(config);
        if let Some(schema) = schema {
            options = options.with_config_schema(schema);
        }
        let error = block_on(load_rpc_generation(&host, options))
            .expect_err(&format!("{label} should fail"));
        assert_eq!(
            error.kind,
            ErrorKind::Config,
            "case {label}: {}",
            error.message
        );
        assert!(
            error.message.contains(expected),
            "case {label}: {}",
            error.message
        );
        assert!(!pid_path.exists(), "case {label}: child should not spawn");
        assert!(host.current().extensions().is_empty());
    }
}

#[test]
fn invalid_manifest_and_incompatible_api_version_fail_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("invalid-name.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::default();
    let error = block_on(load_rpc_generation(
        &host,
        RpcExtensionOptions::new(
            manifest_with_requires("bad name", &REQUIRES),
            fixture_config(&["--pid-file", &pid_arg]),
        ),
    ))
    .expect_err("invalid manifest name must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(!pid_path.exists());

    let pid_path = dir.path().join("api-version.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let mut manifest = manifest_with_requires("fixture-api-version", &REQUIRES);
    manifest.api_version = Some("2".to_string());
    let error = block_on(load_rpc_generation(
        &host,
        RpcExtensionOptions::new(manifest, fixture_config(&["--pid-file", &pid_arg])),
    ))
    .expect_err("incompatible api version must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("extension API"));
    assert!(!pid_path.exists());
    assert!(host.current().extensions().is_empty());
}

#[test]
fn manifest_requirement_unsupported_by_host_capabilities_fails_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("capability.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let restricted = HostCapabilities::from_set(
        CapabilitySet::from_tokens([TOOL_REGISTER, EVENT_SUBSCRIBE]).unwrap(),
    );
    let host = ExtensionHost::default();
    let options = standard_options("fixture-host-capability", &["--pid-file", &pid_arg])
        .with_host_capabilities(restricted);
    let error = block_on(load_rpc_generation(&host, options))
        .expect_err("unsupported requirement must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("command:register"));
    assert!(!pid_path.exists());
    assert!(host.current().extensions().is_empty());
}

#[test]
fn host_capabilities_are_negotiated_when_options_do_not_override() {
    let requires = [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        EVENT_SUBSCRIBE,
        "feature:scripting",
    ];
    let host = ExtensionHost::new(HostCapabilities::standard().with_features(["scripting"]));
    let options = options_with_requires("fixture-host-negotiated", &requires, &[]);
    let extension = block_on(load_rpc_generation(&host, options)).unwrap();
    let snapshot = host.current();
    let capabilities: Vec<String> =
        serde_json::from_str(&run_command(&snapshot, "capabilities", "")).unwrap();
    let expected: BTreeSet<String> = requires.iter().map(|s| s.to_string()).collect();
    let actual: BTreeSet<String> = capabilities.into_iter().collect();
    assert_eq!(actual, expected);
    assert_eq!(extension.generation(), snapshot.generation());
}

#[test]
fn explicit_host_capabilities_override_host_negotiation_before_spawn() {
    let requires = [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        EVENT_SUBSCRIBE,
        "feature:scripting",
    ];
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("override.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::new(HostCapabilities::standard().with_features(["scripting"]));
    let options = options_with_requires(
        "fixture-host-override",
        &requires,
        &["--pid-file", &pid_arg],
    )
    .with_host_capabilities(HostCapabilities::standard());
    let error = block_on(load_rpc_generation(&host, options))
        .expect_err("explicit restricted capabilities must override host capabilities");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("feature:scripting"));
    assert!(!pid_path.exists(), "child should not spawn");
    assert!(host.current().extensions().is_empty());
}

#[test]
fn missing_manifest_capability_for_advertised_commands_fails_closed_and_reaps() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("permission.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let host = ExtensionHost::default();
    let error = block_on(load_rpc_generation(
        &host,
        options_with_requires(
            "fixture-missing-grant",
            &[TOOL_REGISTER],
            &["--pid-file", &pid_arg],
        ),
    ))
    .expect_err("missing command capability must fail");
    assert_eq!(error.kind, ErrorKind::Permission);
    assert!(
        error.message.contains("command:register"),
        "unexpected error: {}",
        error.message
    );
    let pid = read_pid(&pid_path).expect("child spawned before handshake failed");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)));
    assert!(host.current().extensions().is_empty());
}

#[test]
fn events_are_dispatched_to_child_and_stale_generation_callbacks_fail() {
    let (_host, snapshot, _extension) = load("fixture-events", &[]);
    let start = ExtensionEvent::ToolCallStart {
        tool_call_id: "tc-1".to_string(),
        tool_name: "echo".to_string(),
        arguments: json!({"text": "hi"}),
    };
    let end = ExtensionEvent::ToolCallEnd {
        tool_call_id: "tc-1".to_string(),
        tool_name: "echo".to_string(),
        is_error: false,
    };
    let session = ExtensionEvent::SessionStart {
        reason: SessionStartReason::Initial,
        session_id: Some("sess-1".to_string()),
        scope: None,
    };
    block_on(notify_event(&snapshot, &start)).unwrap();
    block_on(notify_event(&snapshot, &end)).unwrap();
    block_on(notify_event(&snapshot, &session)).unwrap();
    let events: serde_json::Value =
        serde_json::from_str(&run_command(&snapshot, "events", "")).unwrap();
    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["kind"], json!("tool_call_start"));
    assert_eq!(events[0]["event"]["type"], json!("tool_call_start"));
    assert_eq!(events[0]["event"]["tool_call_id"], json!("tc-1"));
    assert_eq!(events[0]["event"]["arguments"], json!({"text": "hi"}));
    assert_eq!(events[1]["kind"], json!("tool_call_end"));
    assert_eq!(events[1]["event"]["is_error"], json!(false));
    assert_eq!(events[2]["kind"], json!("session_start"));
    assert_eq!(events[2]["event"]["reason"], json!("initial"));
}

#[test]
fn stale_generation_tool_command_and_event_fail_with_stale_error() {
    let host = ExtensionHost::default();
    let first = block_on(load_rpc_generation(
        &host,
        standard_options("fixture-stale-first", &[]),
    ))
    .unwrap();
    let old_snapshot = host.current();
    let old_echo = find_tool(&old_snapshot, "echo");
    let second = block_on(load_rpc_generation(
        &host,
        standard_options("fixture-stale-second", &[]),
    ))
    .unwrap();
    let new_snapshot = host.current();
    assert!(new_snapshot.generation() > old_snapshot.generation());
    assert_ne!(first.generation(), second.generation());

    let result = execute_tool(&old_echo, json!({"text": "stale"}), "stale-1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    let error = result.error.as_ref().unwrap();
    assert!(
        error.message.contains("stale extension generation"),
        "unexpected error: {}",
        error.message
    );

    let error =
        block_on(old_snapshot.run_command("ping", "")).expect_err("stale command must fail");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));

    let error = block_on(dispatch_event(
        &old_snapshot,
        &ExtensionEvent::SessionStart {
            reason: SessionStartReason::Initial,
            session_id: None,
            scope: None,
        },
    ))
    .expect_err("stale event handler must fail");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));

    let fresh = find_tool(&new_snapshot, "echo");
    let result = execute_tool(&fresh, json!({"text": "fresh"}), "fresh-1");
    assert!(!result.is_error, "{:?}", result.error);
    assert_eq!(text_content(&result), "fresh");
}
