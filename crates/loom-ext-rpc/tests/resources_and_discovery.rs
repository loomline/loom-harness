mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::ErrorKind;
use loom_ext::abi::{
    AbiExecutionScope, COMMAND_REGISTER, CallLease, HOOK_REGISTER, RESOURCE_REGISTER, ResourceKind,
    RuntimeAdapter, SKILL_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER,
};
use loom_ext_rpc::RpcRuntimeAdapter;
use serde_json::{Value, json};

use common::{
    NoopRouter, caps, process_alive, read_pid, run_command, v2_spec, v2_spec_with_limits,
    wait_until,
};

#[tokio::test]
async fn static_resources_pack_skill_metadata_prompt_template_and_theme() {
    let required = &[SKILL_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER];
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec(
        "rpc-resources-full",
        required,
        &["--v2-init-mode", "resources-full"],
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(required),
            Arc::new(NoopRouter),
        ))
        .await
        .expect("load_generation should succeed");
    assert!(
        generation.load_errors().is_empty(),
        "unexpected load errors: {:?}",
        generation.load_errors()
    );

    let resources: Vec<_> = generation.contributions().resources().collect();
    assert_eq!(resources.len(), 4, "expected skill, 2 prompts, and theme");

    let skill = resources
        .iter()
        .find(|r| r.name == "rpc-review")
        .expect("rpc-review skill registered");
    assert_eq!(skill.kind, ResourceKind::Skill);
    assert_eq!(
        skill.content.as_deref(),
        Some("# Review Instructions\nCheck every diff carefully.")
    );
    assert_eq!(
        skill.metadata["description"],
        json!("Review pull requests via RPC")
    );
    assert_eq!(skill.metadata["license"], json!("MIT"));
    assert_eq!(skill.metadata["compatibility"], json!("Requires git 2.x"));
    assert_eq!(
        skill.metadata["metadata"],
        json!({ "author": "rpc-team", "version": "1.2" })
    );
    assert_eq!(
        skill.metadata["allowed-tools"],
        json!(["read_file", "grep"])
    );
    assert_eq!(skill.metadata["disable-model-invocation"], json!(false));
    assert_eq!(skill.metadata["disable-slash-command"], json!(true));
    assert_eq!(
        skill.metadata["virtual_resources"],
        json!({
            "references/checklist.md": "# Checklist\n- Tests\n- Types",
            "scripts/check.sh": "echo ok"
        })
    );
    assert_eq!(skill.metadata["x-team"], json!("platform"));

    let prompt = resources
        .iter()
        .find(|r| r.name == "rpc-summary")
        .expect("rpc-summary prompt registered");
    assert_eq!(prompt.kind, ResourceKind::Prompt);
    assert_eq!(prompt.content.as_deref(), Some("Summarize: {{input}}"));
    assert_eq!(
        prompt.metadata["description"],
        json!("Summarize the active thread")
    );

    let alias_prompt = resources
        .iter()
        .find(|r| r.name == "rpc-template-alias")
        .expect("template alias prompt registered");
    assert_eq!(alias_prompt.kind, ResourceKind::Prompt);
    assert_eq!(alias_prompt.content.as_deref(), Some("Template body"));
    assert_eq!(
        alias_prompt.metadata["description"],
        json!("Prompt declared with template alias")
    );

    let theme = resources
        .iter()
        .find(|r| r.name == "rpc-ocean")
        .expect("rpc-ocean theme registered");
    assert_eq!(theme.kind, ResourceKind::Theme);
    assert_eq!(theme.metadata["description"], json!("Ocean color theme"));
    assert_eq!(theme.metadata["palette"]["accent"], json!("#0077cc"));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn static_resources_accept_umbrella_capability_and_direct_metadata_envelope() {
    let required = &[RESOURCE_REGISTER];
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec(
        "rpc-resources-umbrella",
        required,
        &["--v2-init-mode", "resources-direct-metadata"],
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(required),
            Arc::new(NoopRouter),
        ))
        .await
        .expect("load_generation should succeed");
    assert!(
        generation.load_errors().is_empty(),
        "unexpected load errors: {:?}",
        generation.load_errors()
    );

    let resources: Vec<_> = generation.contributions().resources().collect();
    assert_eq!(resources.len(), 3);

    let skill = resources
        .iter()
        .find(|r| r.name == "direct-meta-skill")
        .expect("direct-meta-skill registered");
    assert_eq!(skill.kind, ResourceKind::Skill);
    assert_eq!(
        skill.metadata["description"],
        json!("Skill using direct metadata object")
    );
    assert_eq!(skill.metadata["license"], json!("Apache-2.0"));
    assert_eq!(skill.metadata["compatibility"], json!("Any OS"));
    assert_eq!(skill.metadata["metadata"], json!({ "owner": "platform" }));
    assert_eq!(skill.metadata["allowed-tools"], json!("read_file grep"));
    assert_eq!(skill.metadata["disable-model-invocation"], json!(true));
    assert_eq!(skill.metadata["disable-slash-command"], json!(false));
    assert_eq!(
        skill.metadata["virtual_resources"],
        json!({ "references/guide.md": "# Guide" })
    );

    let prompt = resources
        .iter()
        .find(|r| r.name == "direct-meta-prompt")
        .expect("direct-meta-prompt registered");
    assert_eq!(prompt.kind, ResourceKind::Prompt);
    assert_eq!(
        prompt.metadata["description"],
        json!("Direct prompt description")
    );

    let theme = resources
        .iter()
        .find(|r| r.name == "direct-meta-theme")
        .expect("direct-meta-theme registered");
    assert_eq!(theme.kind, ResourceKind::Theme);
    assert_eq!(theme.metadata["description"], json!("Direct theme"));
    assert_eq!(theme.metadata["accent"], json!("teal"));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn static_resources_fail_closed_when_required_capability_is_missing() {
    let cases = [
        (
            "skill",
            "resources-skill-only",
            &[TEMPLATE_REGISTER, THEME_REGISTER][..],
            SKILL_REGISTER,
        ),
        (
            "prompt",
            "resources-prompt-only",
            &[SKILL_REGISTER, THEME_REGISTER][..],
            TEMPLATE_REGISTER,
        ),
        (
            "theme",
            "resources-theme-only",
            &[SKILL_REGISTER, TEMPLATE_REGISTER][..],
            THEME_REGISTER,
        ),
    ];

    let adapter = RpcRuntimeAdapter::new();
    for (label, mode, granted, expected_missing) in cases {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("cap.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let spec = v2_spec(
            &format!("rpc-missing-cap-{label}"),
            granted,
            &["--v2-init-mode", mode, "--pid-file", &pid_arg],
        );

        let generation = adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps(granted),
                Arc::new(NoopRouter),
            ))
            .await
            .unwrap();
        assert_eq!(
            generation.load_errors().len(),
            1,
            "case {label}: expected load error"
        );
        assert!(
            generation.load_errors()[0]
                .message
                .contains(expected_missing),
            "case {label}: unexpected error: {}",
            generation.load_errors()[0].message
        );
        assert!(
            generation.contributions().is_empty(),
            "case {label}: unauthorized resource must not be admitted"
        );
        let pid = read_pid(&pid_path)
            .await
            .expect("child spawned before handshake validation");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)).await,
            "case {label}: child process must be reaped"
        );
    }
}

#[tokio::test]
async fn static_resources_reject_empty_name_and_invalid_or_oversized_virtual_resources() {
    let cases = [
        ("empty-name", "resources-empty-name", "must not be empty"),
        (
            "oversized-entries",
            "resources-oversized-entries",
            "exceeds maximum of 64 entries",
        ),
        (
            "oversized-bytes",
            "resources-oversized-bytes",
            "exceeds maximum size of 65536 bytes",
        ),
        ("bad-key", "resources-bad-virtual-key", "path traversal"),
    ];

    let required = &[SKILL_REGISTER];
    let adapter = RpcRuntimeAdapter::new();
    for (label, mode, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("invalid.pid");
        let pid_arg = pid_path.to_string_lossy().into_owned();
        let spec = v2_spec(
            &format!("rpc-invalid-resource-{label}"),
            required,
            &["--v2-init-mode", mode, "--pid-file", &pid_arg],
        );

        let generation = adapter
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps(required),
                Arc::new(NoopRouter),
            ))
            .await
            .unwrap();
        assert_eq!(
            generation.load_errors().len(),
            1,
            "case {label}: expected load error"
        );
        assert!(
            generation.load_errors()[0].message.contains(expected),
            "case {label}: expected `{expected}`, got `{}`",
            generation.load_errors()[0].message
        );
        assert!(generation.contributions().is_empty());
        let pid = read_pid(&pid_path)
            .await
            .expect("child spawned before handshake validation");
        assert!(
            wait_until(Duration::from_secs(2), || !process_alive(pid)).await,
            "case {label}: child process must be reaped"
        );
    }
}

#[tokio::test]
async fn resource_discovery_hook_forwards_context_scope_and_lease_and_validates_response() {
    let required = &[HOOK_REGISTER, COMMAND_REGISTER];
    let scope = AbiExecutionScope::root("sess-discover");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope.clone());
    let spec = v2_spec(
        "rpc-resource-discovery",
        required,
        &["--v2-init-mode", "resource-discovery"],
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            2,
            vec![spec],
            caps(required),
            Arc::new(NoopRouter),
        ))
        .await
        .expect("load_generation should succeed");
    assert!(
        generation.load_errors().is_empty(),
        "unexpected load errors: {:?}",
        generation.load_errors()
    );
    assert_eq!(
        generation
            .contributions()
            .resource_discovery_hooks()
            .count(),
        1
    );
    assert_eq!(
        generation.contributions().hooks().count(),
        0,
        "declaring only resource_discovery should not register an unused core Hook"
    );

    let hook = generation
        .contributions()
        .resource_discovery_hooks()
        .next()
        .expect("discovery hook registered")
        .clone();
    let discovered = hook
        .discover(
            json!({ "workspace": "/tmp/ws", "skills_enabled": true }),
            &scope,
        )
        .await
        .expect("discover should succeed");
    assert_eq!(
        discovered["skills"][0]["name"],
        json!("discovered-rpc-skill")
    );
    assert_eq!(
        discovered["skills"][0]["description"],
        json!("Discovered for /tmp/ws in sess-discover")
    );
    assert_eq!(
        discovered["templates"][0]["name"],
        json!("discovered-template")
    );
    assert_eq!(discovered["prompts"][0]["name"], json!("discovered-prompt"));
    assert_eq!(discovered["themes"][0]["name"], json!("discovered-theme"));
    assert_eq!(discovered["themes"][0]["data"]["saw_lease"], json!(false));

    // Null response normalizes cleanly to an empty discovery object.
    let empty = hook
        .discover(json!({ "return_null": true }), &scope)
        .await
        .expect("null response should normalize to empty object");
    assert!(empty.is_object());

    // Non-object response fails closed.
    let err = hook
        .discover(json!({ "return_invalid": true }), &scope)
        .await
        .expect_err("non-object response must fail closed");
    assert_eq!(err.kind, ErrorKind::Upstream);

    // Leased scoped contributions propagate scope and call lease.
    let leased_scope = AbiExecutionScope::root("sess-leased");
    let leased = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(leased_scope.clone())
            .with_lease("rpc-resource-discovery", CallLease::new("lease-rd-1")),
    );
    let leased_hook = leased
        .resource_discovery_hooks()
        .next()
        .expect("leased discovery hook")
        .clone();
    let leased_res = leased_hook
        .discover(json!({ "workspace": "/tmp/leased" }), &leased_scope)
        .await
        .expect("leased discover should succeed");
    assert_eq!(
        leased_res["skills"][0]["description"],
        json!("Discovered for /tmp/leased in sess-leased")
    );
    assert_eq!(leased_res["themes"][0]["data"]["saw_lease"], json!(true));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn resource_discovery_hook_fails_closed_without_hook_register_capability() {
    let granted = &[SKILL_REGISTER, COMMAND_REGISTER];
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("no-hook-cap.pid");
    let pid_arg = pid_path.to_string_lossy().into_owned();
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec(
        "rpc-discovery-no-cap",
        granted,
        &[
            "--v2-init-mode",
            "resource-discovery",
            "--pid-file",
            &pid_arg,
        ],
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(granted),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    assert!(
        generation.load_errors()[0].message.contains(HOOK_REGISTER),
        "unexpected error: {}",
        generation.load_errors()[0].message
    );
    assert!(generation.contributions().is_empty());

    let pid = read_pid(&pid_path)
        .await
        .expect("child spawned before handshake validation");
    assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
}

#[tokio::test]
async fn resource_discovery_coexists_with_core_hooks() {
    let required = &[HOOK_REGISTER];
    let scope = AbiExecutionScope::root("sess-coexist");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope.clone());
    let spec = v2_spec(
        "rpc-discovery-coexist",
        required,
        &["--v2-init-mode", "resource-discovery-and-core-hook"],
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(required),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    assert_eq!(generation.contributions().hooks().count(), 1);
    assert_eq!(
        generation
            .contributions()
            .resource_discovery_hooks()
            .count(),
        1
    );

    let hook = generation
        .contributions()
        .resource_discovery_hooks()
        .next()
        .unwrap()
        .clone();
    let discovered = hook
        .discover(json!({ "workspace": "/tmp/coexist" }), &scope)
        .await
        .unwrap();
    assert_eq!(
        discovered["skills"][0]["name"],
        json!("discovered-rpc-skill")
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn resource_discovery_hook_respects_timeout_and_sends_cancel_notification() {
    let required = &[HOOK_REGISTER, COMMAND_REGISTER];
    let scope = AbiExecutionScope::root("sess-timeout");
    let adapter = RpcRuntimeAdapter::new().with_default_scope(scope.clone());
    let limits = json!({
        "max_message_bytes": 1024 * 1024,
        "request_timeout_ms": 150,
        "startup_timeout_ms": 5000,
        "shutdown_grace_ms": 300,
        "max_stderr_line_bytes": 4096
    });
    let spec = v2_spec_with_limits(
        "rpc-discovery-timeout",
        required,
        &["--v2-init-mode", "resource-discovery"],
        limits,
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(required),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let hook = generation
        .contributions()
        .resource_discovery_hooks()
        .next()
        .unwrap()
        .clone();

    // Request timeout returns ErrorKind::Timeout and sends $/cancel.
    let started = Instant::now();
    let err = hook
        .discover(json!({ "sleep_ms": 5000 }), &scope)
        .await
        .expect_err("slow discovery must time out");
    assert_eq!(err.kind, ErrorKind::Timeout);
    assert!(started.elapsed() < Duration::from_secs(1));

    // Caller-side future cancellation (drop) also sends $/cancel promptly.
    let drop_res = tokio::time::timeout(
        Duration::from_millis(50),
        hook.discover(json!({ "sleep_ms": 5000 }), &scope),
    )
    .await;
    assert!(drop_res.is_err(), "outer timeout should cancel future");

    tokio::time::sleep(Duration::from_millis(40)).await;
    let cancels: Vec<String> =
        serde_json::from_str(&run_command(generation.as_ref(), "cancels", "").await).unwrap();
    assert!(
        cancels
            .iter()
            .filter(|id| id.starts_with("rpc-abi-hook-resource_discovery-"))
            .count()
            >= 2,
        "expected $/cancel for both timeout and dropped future, got {cancels:?}"
    );

    // Transport stays healthy for subsequent discovery requests.
    let healthy: Value = hook
        .discover(json!({ "workspace": "/tmp/after-cancel" }), &scope)
        .await
        .expect("transport should remain healthy after cancellation");
    assert_eq!(healthy["skills"][0]["name"], json!("discovered-rpc-skill"));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn preview_collects_static_resources_and_discovery_hook_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let res_pid = dir.path().join("preview-res.pid");
    let res_pid_arg = res_pid.to_string_lossy().into_owned();
    let disc_pid = dir.path().join("preview-disc.pid");
    let disc_pid_arg = disc_pid.to_string_lossy().into_owned();

    let all_caps = &[
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        THEME_REGISTER,
        HOOK_REGISTER,
        COMMAND_REGISTER,
    ];
    let adapter = RpcRuntimeAdapter::new();
    let specs = vec![
        v2_spec(
            "preview-static-res",
            &[SKILL_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER],
            &[
                "--v2-init-mode",
                "resources-full",
                "--pid-file",
                &res_pid_arg,
            ],
        ),
        v2_spec(
            "preview-discovery",
            &[HOOK_REGISTER, COMMAND_REGISTER],
            &[
                "--v2-init-mode",
                "resource-discovery",
                "--pid-file",
                &disc_pid_arg,
            ],
        ),
    ];

    let preview = adapter.preview(&specs, &caps(all_caps)).await.unwrap();
    assert!(!preview.has_errors(), "{:?}", preview.load_errors);
    assert_eq!(preview.contributions.resources().count(), 4);
    assert_eq!(preview.contributions.resource_discovery_hooks().count(), 1);

    for pid_path in [&res_pid, &disc_pid] {
        let pid = read_pid(pid_path).await.expect("preview pid recorded");
        assert!(wait_until(Duration::from_secs(2), || !process_alive(pid)).await);
    }
}

#[tokio::test]
async fn concurrent_scoped_resource_discovery_hooks_use_distinct_call_ids_and_isolated_scopes() {
    let required = &[HOOK_REGISTER, COMMAND_REGISTER];
    let adapter = RpcRuntimeAdapter::new();
    let spec = v2_spec(
        "rpc-discovery-concurrent",
        required,
        &["--v2-init-mode", "resource-discovery"],
    );

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(required),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let scope_a = AbiExecutionScope::root("sess-alpha");
    let scope_b = AbiExecutionScope::root("sess-beta");
    let scoped_a = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(scope_a.clone())
            .with_lease("rpc-discovery-concurrent", CallLease::new("lease-a")),
    );
    let scoped_b = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(scope_b.clone())
            .with_lease("rpc-discovery-concurrent", CallLease::new("lease-b")),
    );

    let hook_a = scoped_a
        .resource_discovery_hooks()
        .next()
        .expect("hook_a")
        .clone();
    let hook_b = scoped_b
        .resource_discovery_hooks()
        .next()
        .expect("hook_b")
        .clone();

    let (res_a, res_b) = tokio::join!(
        hook_a.discover(json!({ "workspace": "/tmp/a", "delay_ms": 60 }), &scope_a),
        hook_b.discover(json!({ "workspace": "/tmp/b", "delay_ms": 60 }), &scope_b),
    );
    let val_a = res_a.expect("hook_a discover should succeed");
    let val_b = res_b.expect("hook_b discover should succeed");

    let call_id_a = val_a["themes"][0]["data"]["call_id"]
        .as_str()
        .expect("call_id_a");
    let call_id_b = val_b["themes"][0]["data"]["call_id"]
        .as_str()
        .expect("call_id_b");
    assert_ne!(
        call_id_a, call_id_b,
        "concurrent scoped hooks must allocate distinct call_ids"
    );
    assert_eq!(
        val_a["themes"][0]["data"]["session_id"],
        json!("sess-alpha")
    );
    assert_eq!(val_b["themes"][0]["data"]["session_id"], json!("sess-beta"));
    assert_eq!(val_a["themes"][0]["data"]["saw_lease"], json!(true));
    assert_eq!(val_b["themes"][0]["data"]["saw_lease"], json!(true));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}
