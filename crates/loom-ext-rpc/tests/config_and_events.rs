mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, BusEnvelope, COMMAND_REGISTER, CONTEXT_READ,
    EVENT_SUBSCRIBE, HOOK_REGISTER, LifecycleEvent, MIDDLEWARE_REGISTER, MODEL_REQUEST,
    RuntimeAdapter, SessionStartReason, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_PROTOCOL_VERSION, RpcRuntimeAdapter};
use serde_json::{Value, json};

use common::{
    NoopRouter, STANDARD_CAPS, caps, process_alive, read_pid, run_command, v2_spec, wait_until,
};

#[tokio::test]
async fn initialize_params_and_capabilities_are_forwarded_to_child() {
    let scope = AbiExecutionScope::root("sess-42").with_host_metadata("permission_mode", "ask");
    let adapter = RpcRuntimeAdapter::new()
        .with_default_scope(scope.clone())
        .with_workspace("/tmp/loom-rpc-workspace");
    let schema = json!({
        "type": "object",
        "properties": {"greeting": {"type": "string"}},
        "required": ["greeting"],
        "additionalProperties": false
    });
    let mut spec = v2_spec("fixture-config", STANDARD_CAPS, &[]);
    spec.manifest.config_schema = Some(schema);
    spec.manifest.optional_requires =
        vec!["optional:granted".to_string(), "optional:denied".into()];
    spec.config = json!({"greeting": "hi"});

    let mut host_caps = caps(STANDARD_CAPS);
    host_caps.insert("optional:granted".to_string());

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            7,
            vec![spec],
            host_caps.clone(),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let info: Value =
        serde_json::from_str(&run_command(generation.as_ref(), "init_info", "").await).unwrap();
    assert_eq!(info["protocol_version"], json!(RPC_PROTOCOL_VERSION));
    assert_eq!(info["api_version"], json!(ABI_API_VERSION));
    assert_eq!(info["extension_id"], json!("fixture-config"));
    assert_eq!(info["generation"], json!(7));
    assert_eq!(info["config"], json!({"greeting": "hi"}));
    assert_eq!(info["workspace"], json!("/tmp/loom-rpc-workspace"));
    assert_eq!(info["preview"], json!(false));
    assert_eq!(info["scope"]["session_id"], json!("sess-42"));

    let actual_caps: BTreeSet<String> = info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let mut expected_caps = caps(STANDARD_CAPS);
    expected_caps.insert("optional:granted".to_string());
    assert_eq!(actual_caps, expected_caps);
    assert!(!actual_caps.contains("optional:denied"));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn config_validation_fails_closed_before_spawn() {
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
            "field `config_schema` must be a JSON object",
        ),
        (
            "schema-wrong-kind",
            Some(json!({"type": "string"})),
            json!({}),
            "invalid extension config schema",
        ),
    ];
    let adapter = RpcRuntimeAdapter::new();
    for (label, schema, config, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("fixture.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let mut spec = v2_spec(
            &format!("fixture-config-{label}"),
            STANDARD_CAPS,
            &["--pid-file", &pid_arg],
        );
        spec.manifest.config_schema = schema;
        spec.config = config;

        let generation = adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps(STANDARD_CAPS),
                Arc::new(NoopRouter),
            ))
            .await
            .unwrap();
        assert_eq!(generation.load_errors().len(), 1, "case {label}");
        assert!(
            generation.load_errors()[0].message.contains(expected),
            "case {label}: {}",
            generation.load_errors()[0].message
        );
        assert!(!pid_path.exists(), "case {label}: child should not spawn");
        assert!(generation.contributions().is_empty());
    }
}

#[tokio::test]
async fn invalid_manifest_and_incompatible_api_version_fail_before_spawn() {
    let adapter = RpcRuntimeAdapter::new();
    let dir = tempfile::tempdir().unwrap();

    let pid_path = dir.path().join("invalid-name.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let spec = v2_spec("bad name", STANDARD_CAPS, &["--pid-file", &pid_arg]);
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
    assert!(!pid_path.exists());
    assert!(generation.contributions().is_empty());

    let pid_path = dir.path().join("api-version.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let mut spec = v2_spec(
        "fixture-api-version",
        STANDARD_CAPS,
        &["--pid-file", &pid_arg],
    );
    spec.manifest.api_version = ABI_API_VERSION + 1;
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
    assert!(
        generation.load_errors()[0]
            .message
            .contains("requires extension API =2"),
        "{}",
        generation.load_errors()[0].message
    );
    assert!(!pid_path.exists());
    assert!(generation.contributions().is_empty());
}

#[tokio::test]
async fn missing_or_unconsented_capability_fails_before_spawn() {
    let adapter = RpcRuntimeAdapter::new();
    let dir = tempfile::tempdir().unwrap();

    // Missing host capability.
    let pid_path = dir.path().join("missing-cap.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let spec = v2_spec(
        "fixture-missing-cap",
        &[TOOL_REGISTER, COMMAND_REGISTER],
        &["--pid-file", &pid_arg],
    );
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(&[TOOL_REGISTER]),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    assert!(
        generation.load_errors()[0]
            .message
            .contains(COMMAND_REGISTER)
    );
    assert!(!pid_path.exists());

    // Unconsented required capability.
    let pid_path = dir.path().join("unconsented.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let mut spec = v2_spec(
        "fixture-unconsented",
        &[TOOL_REGISTER, COMMAND_REGISTER],
        &["--pid-file", &pid_arg],
    );
    spec.consented_capabilities = Some(caps(&[TOOL_REGISTER]));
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
    assert!(
        generation.load_errors()[0]
            .message
            .contains("unconsented capability")
    );
    assert!(!pid_path.exists());
}

#[tokio::test]
async fn missing_capability_for_advertised_contributions_fails_closed_and_reaps() {
    let cases = [
        (
            "command",
            &[
                TOOL_REGISTER,
                EVENT_SUBSCRIBE,
                HOOK_REGISTER,
                MIDDLEWARE_REGISTER,
            ][..],
            COMMAND_REGISTER,
        ),
        (
            "hook",
            &[
                TOOL_REGISTER,
                COMMAND_REGISTER,
                EVENT_SUBSCRIBE,
                MIDDLEWARE_REGISTER,
            ][..],
            HOOK_REGISTER,
        ),
        (
            "middleware",
            &[
                TOOL_REGISTER,
                COMMAND_REGISTER,
                EVENT_SUBSCRIBE,
                HOOK_REGISTER,
            ][..],
            MIDDLEWARE_REGISTER,
        ),
        (
            "event",
            &[
                TOOL_REGISTER,
                COMMAND_REGISTER,
                HOOK_REGISTER,
                MIDDLEWARE_REGISTER,
                CONTEXT_READ,
                TOOL_INTERCEPT,
                MODEL_REQUEST,
            ][..],
            EVENT_SUBSCRIBE,
        ),
        (
            "tool",
            &[
                COMMAND_REGISTER,
                EVENT_SUBSCRIBE,
                HOOK_REGISTER,
                MIDDLEWARE_REGISTER,
            ][..],
            TOOL_REGISTER,
        ),
    ];
    let adapter = RpcRuntimeAdapter::new();
    for (label, requires, missing) in cases {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("perm.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let spec = v2_spec(
            &format!("fixture-missing-{label}"),
            requires,
            &["--pid-file", &pid_arg],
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
        assert_eq!(generation.load_errors().len(), 1, "case {label}");
        assert!(
            generation.load_errors()[0].message.contains(missing),
            "case {label}: {}",
            generation.load_errors()[0].message
        );
        let pid = read_pid(&pid_path)
            .await
            .expect("child spawned before handshake validation");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)).await,
            "case {label}: child not reaped"
        );
        assert!(generation.contributions().is_empty());
    }
}

#[tokio::test]
async fn lifecycle_and_bus_events_are_dispatched_with_topic_filtering() {
    let scope = AbiExecutionScope::root("sess-events");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope.clone());
    let spec = v2_spec("fixture-events", STANDARD_CAPS, &[]);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            3,
            vec![spec],
            caps(STANDARD_CAPS),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(generation.load_errors().is_empty());

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                session_id: Some(scope.session_id.clone()),
            },
            scope.clone(),
        ))
        .await
        .unwrap();
    generation
        .dispatch_bus(loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
            topic: "test.topic".to_string(),
            payload: json!({"msg": "delivered"}),
            sender: "peer".to_string(),
            generation: 3,
            scope: scope.clone(),
        }))
        .await
        .unwrap();
    generation
        .dispatch_bus(loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
            topic: "other.topic".to_string(),
            payload: json!({"msg": "filtered"}),
            sender: "peer".to_string(),
            generation: 3,
            scope,
        }))
        .await
        .unwrap();

    let lifecycle: Value =
        serde_json::from_str(&run_command(generation.as_ref(), "lifecycle", "").await).unwrap();
    assert_eq!(lifecycle.as_array().unwrap().len(), 1);
    assert_eq!(lifecycle[0]["event"]["event"], json!("session_start"));

    let bus: Value =
        serde_json::from_str(&run_command(generation.as_ref(), "bus", "").await).unwrap();
    assert_eq!(bus.as_array().unwrap().len(), 1);
    assert_eq!(bus[0]["topic"], json!("test.topic"));
    assert_eq!(bus[0]["payload"], json!({"msg": "delivered"}));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}
