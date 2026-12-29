//! Regression tests proving Defect #7 (mid-turn live permission inheritance
//! into subagent snapshots) is closed in `loom-coding-agent`.

use std::sync::Arc;

use loom_coding_agent::permission::{CodingPermissionSnapshot, PlanModeState};
use loom_core::{
    ApprovalMode, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
    ToolAnnotations,
};
use loom_policy::{PermissionRule, ReadOnlyShellPolicy, RuleSource};
use loom_runtime::{
    MemoryGrantStore, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionGrantCache,
    SessionOptions, SessionPaths, fallback_model_info,
};
use loom_testing::ScriptedProvider;
use serde_json::json;

fn make_session(
    ws: &std::path::Path,
    grant_store: Arc<MemoryGrantStore>,
    shared_grants: SessionGrantCache,
) -> RuntimeSession {
    std::fs::create_dir_all(ws).unwrap();
    let paths = SessionPaths::new(ws.to_path_buf(), ".test-loom");
    let model = loom_runtime::ResolvedModel {
        model: "m".to_string(),
        provider: "mock".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("m", "mock"),
    };
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    RuntimeSession::new(
        paths,
        RuntimeConfig::default(),
        model,
        Some(provider),
        SessionOptions::default(),
        RuntimeHooks::new()
            .with_readonly_shell_classifier(ReadOnlyShellPolicy::default())
            .with_grant_store(grant_store)
            .with_session_grants(shared_grants),
    )
    .unwrap()
}

fn shell_req(mode: &str, cmd: &str, scope: Option<&str>) -> PermissionRequest {
    let mut req = PermissionRequest::new(
        "c1",
        "bash",
        json!({ "command": cmd }),
        PermissionMode::new(mode),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_shell_command_arg("command"));
    if let Some(s) = scope {
        req = req.with_execution_scope(s, None);
    }
    req
}

#[test]
fn subagent_snapshot_inherits_mid_turn_session_and_persistent_grants_and_live_mode() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let grant_store = Arc::new(MemoryGrantStore::new());
    let shared_grants = SessionGrantCache::new();
    let mut session = make_session(&ws, grant_store, shared_grants);
    let plan = PlanModeState::new(&ws, session.session_id());

    let parent_snapshot = CodingPermissionSnapshot::new(
        session.live_permission_mode(),
        session.permission_rules().to_vec(),
        plan.clone(),
    )
    .with_workspace_root(&ws)
    .with_live_source(session.live_permission_source());
    let static_snapshot = CodingPermissionSnapshot::new(
        session.live_permission_mode(),
        session.permission_rules().to_vec(),
        plan,
    )
    .with_workspace_root(&ws);

    // Initially `default` asks for `cargo test -p pkg`.
    let test_req_local = shell_req(PermissionMode::DEFAULT, "cargo test -p pkg", Some("local"));
    assert!(matches!(
        parent_snapshot
            .narrowed_by_mode(None)
            .evaluate(&test_req_local),
        PermissionDecision::Ask { .. }
    ));

    // 1. Mid-turn Session grant is immediately honored by a newly spawned
    //    subagent without waiting for the next `run_turn`.
    let session_rule = PermissionRule::new("bash", PermissionDecision::allow())
        .with_command("cargo test *")
        .with_source(RuleSource::Grant);
    session.grant_session_rules(&[session_rule], Some("local"));

    let child_same_mode = parent_snapshot.narrowed_by_mode(None);
    assert_eq!(
        child_same_mode.evaluate(&test_req_local),
        PermissionDecision::Allow
    );
    // Without `live_source`, a pre-turn static snapshot misses the mid-turn grant.
    assert!(matches!(
        static_snapshot
            .narrowed_by_mode(None)
            .evaluate(&test_req_local),
        PermissionDecision::Ask { .. }
    ));

    // Scope isolation still holds for the subagent.
    assert!(matches!(
        child_same_mode.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "cargo test -p pkg",
            Some("sandbox:other")
        )),
        PermissionDecision::Ask { .. }
    ));

    // A Session grant never widens a `dont-ask` child (fail-closed `Deny`).
    let child_dont_ask =
        parent_snapshot.narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::DONT_ASK)));
    assert!(matches!(
        child_dont_ask.evaluate(&test_req_local),
        PermissionDecision::Deny { .. }
    ));

    // Dangerous command (`UserOnce`) is never bypassed by the Session grant.
    let danger_req = shell_req(PermissionMode::DEFAULT, "rm -rf /", Some("local"));
    assert!(matches!(
        child_same_mode.evaluate(&danger_req),
        PermissionDecision::Ask {
            approval_mode: ApprovalMode::UserOnce,
            ..
        }
    ));

    // 2. Mid-turn Persistent grant is immediately honored by newly spawned
    //    subagents including a `dont-ask` child (explicit Allow beats fallback).
    let persist_rule = PermissionRule::new("bash", PermissionDecision::allow())
        .with_command("cargo check *")
        .with_source(RuleSource::User);
    session.record_persistent_grants(&[persist_rule]).unwrap();

    let check_req = shell_req(
        PermissionMode::DEFAULT,
        "cargo check --workspace",
        Some("local"),
    );
    assert_eq!(
        parent_snapshot.narrowed_by_mode(None).evaluate(&check_req),
        PermissionDecision::Allow
    );
    assert_eq!(
        parent_snapshot
            .narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::DONT_ASK)))
            .evaluate(&check_req),
        PermissionDecision::Allow
    );

    // 3. Mid-turn Deny rule immediately overrides prior grants on subagents.
    let deny_rule = PermissionRule::new("bash", PermissionDecision::deny("blocked mid-turn"))
        .with_command("cargo check *")
        .with_source(RuleSource::User);
    session.record_persistent_grants(&[deny_rule]).unwrap();
    assert!(matches!(
        parent_snapshot.narrowed_by_mode(None).evaluate(&check_req),
        PermissionDecision::Deny { .. }
    ));

    // 4. Mid-turn mode switch (`default` -> `guarded`) updates child effective
    //    mode immediately, changes policy fingerprint, and prevents child
    //    `bypass` definitions from widening.
    let fp_before = session.policy_fingerprint();
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::GUARDED))
        .unwrap();
    assert_ne!(session.policy_fingerprint(), fp_before);
    let child_bypass_req =
        parent_snapshot.narrowed_by_mode(Some(&PermissionMode::new(PermissionMode::BYPASS)));
    assert_eq!(
        child_bypass_req.effective_mode().as_str(),
        PermissionMode::GUARDED
    );
    assert_eq!(child_bypass_req.mode().as_str(), PermissionMode::GUARDED);
    assert!(matches!(
        child_bypass_req.evaluate(&danger_req),
        PermissionDecision::Ask {
            approval_mode: ApprovalMode::UserOnce,
            ..
        }
    ));
}

#[test]
fn subagent_snapshot_preserves_explicit_ask_under_live_bypass_parent() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let grant_store = Arc::new(MemoryGrantStore::new());
    let shared_grants = SessionGrantCache::new();
    let mut session = make_session(&ws, grant_store, shared_grants);
    let ask_rule = PermissionRule::new("bash", PermissionDecision::ask("manual approval"))
        .with_command("cargo publish *")
        .with_source(RuleSource::User);
    session.record_persistent_grants(&[ask_rule]).unwrap();
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::BYPASS))
        .unwrap();

    let plan = PlanModeState::new(&ws, session.session_id());
    let parent_snapshot = CodingPermissionSnapshot::new(
        session.live_permission_mode(),
        session.permission_rules().to_vec(),
        plan,
    )
    .with_workspace_root(&ws)
    .with_live_source(session.live_permission_source());

    let child = parent_snapshot.narrowed_by_mode(None);
    let publish_req = shell_req(
        PermissionMode::BYPASS,
        "cargo publish --dry-run",
        Some("local"),
    );
    assert!(
        matches!(child.evaluate(&publish_req), PermissionDecision::Ask { .. }),
        "explicit Ask rule under a live bypass parent must stay Ask in derived subagent"
    );
}
