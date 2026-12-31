//! Harness-only proof tests for permission modes, opt-in read-only shell
//! classification, prefix simulation, live `SessionGrantCache`, mid-turn mode
//! switching, and branch-aware persistence (zero `loom-coding-agent` deps).

use std::sync::Arc;

use loom_app_server::BackendCapabilities;
use loom_core::{
    ApprovalMode, Message, ModelParams, PermissionDecision, PermissionMode, PermissionRequest,
    ToolAnnotations,
};
use loom_policy::{
    PermissionRule, PolicyEngine, ReadOnlyShellPolicy, RuleSource, simulate_allow_rules,
    suggest_prefix_rules_checked,
};
use loom_protocol::{PermissionModeDescriptor, PermissionModeRisk};
use loom_runtime::{
    MemoryGrantStore, ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSession,
    SessionGrantCache, SessionOptions, SessionPaths, fallback_model_info,
};
use loom_session::{EntryKind, latest_permission_mode};
use loom_testing::ScriptedProvider;
use serde_json::json;

fn make_session(
    ws: &std::path::Path,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
) -> RuntimeSession {
    std::fs::create_dir_all(ws).unwrap();
    let paths = SessionPaths::new(ws.to_path_buf(), ".secondary");
    let model = ResolvedModel {
        model: "m".into(),
        provider: "mock".into(),
        base_url: None,
        params: ModelParams::default(),
        info: fallback_model_info("m", "mock"),
    };
    RuntimeSession::new(
        paths,
        config,
        model,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap()
}

fn shell_req(mode: &str, cmd: &str, scope: Option<&str>) -> PermissionRequest {
    let mut req = PermissionRequest::new(
        "c1",
        "exec_custom",
        json!({ "command": cmd }),
        PermissionMode::new(mode),
        false,
    )
    .with_annotations(ToolAnnotations::default().with_shell_command_arg("command"));
    if let Some(scope) = scope {
        req = req.with_execution_scope(scope, None);
    }
    req
}

#[test]
fn custom_mode_descriptors_resolve_aliases_without_coding_agent() {
    let caps = BackendCapabilities::default()
        .with_permission_mode("ops-safe")
        .with_permission_mode_descriptors(vec![
            PermissionModeDescriptor {
                id: "ops-safe".into(),
                label: Some("Ops Safe".into()),
                risk: Some(PermissionModeRisk::Medium),
                aliases: vec!["safe".into(), "ops".into()],
                cycle_eligible: true,
                ..Default::default()
            },
            PermissionModeDescriptor {
                id: "ops-full".into(),
                label: Some("Ops Full".into()),
                risk: Some(PermissionModeRisk::High),
                aliases: vec!["full".into()],
                cycle_eligible: false,
                ..Default::default()
            },
        ]);

    assert_eq!(
        caps.resolve_permission_mode("SAFE").map(|d| d.id.as_str()),
        Some("ops-safe")
    );
    assert_eq!(
        caps.resolve_permission_mode("full")
            .map(|d| d.cycle_eligible),
        Some(false)
    );
    assert!(caps.allows_permission_mode("ops-safe"));
}

#[test]
fn secondary_host_opt_in_readonly_shell_guarded_user_once_and_prefix_simulation() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");

    // Disabled by default in RuntimeSession.
    let disabled_session = make_session(
        &ws,
        RuntimeConfig::default(),
        SessionOptions::default(),
        RuntimeHooks::new(),
    );
    let disabled_policy = disabled_session.live_permission_policy();
    assert!(matches!(
        disabled_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "git status", None)),
        PermissionDecision::Ask { .. }
    ));

    // Enabled opt-in on a second session.
    let enabled_session = make_session(
        &ws,
        RuntimeConfig::default(),
        SessionOptions::default(),
        RuntimeHooks::new().with_readonly_shell_classifier(ReadOnlyShellPolicy::default()),
    );
    let enabled_policy = enabled_session.live_permission_policy();
    assert_eq!(
        enabled_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "git status", None)),
        PermissionDecision::Allow
    );

    // Explicitly disabling again via without_readonly_shell_classifier keeps shell prompting.
    let re_disabled = make_session(
        &ws,
        RuntimeConfig::default(),
        SessionOptions::default(),
        RuntimeHooks::new()
            .with_readonly_shell_classifier(ReadOnlyShellPolicy::default())
            .without_readonly_shell_classifier(),
    );
    assert!(matches!(
        re_disabled.live_permission_policy().evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "git status",
            None
        )),
        PermissionDecision::Ask { .. }
    ));

    // guarded forces UserOnce on dangerous command while Deny still wins unconditionally.
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::GUARDED),
        vec![
            PermissionRule::new("exec_custom", PermissionDecision::deny("no publish"))
                .with_command("cargo publish *")
                .with_source(RuleSource::User),
        ],
    )
    .with_workspace_root(&ws)
    .with_readonly_shell_classifier(ReadOnlyShellPolicy::default());

    assert!(matches!(
        loom_core::PermissionPolicy::evaluate(
            &engine,
            &shell_req(PermissionMode::GUARDED, "cargo publish", None)
        ),
        PermissionDecision::Deny { .. }
    ));
    let danger = loom_core::PermissionPolicy::evaluate(
        &engine,
        &shell_req(PermissionMode::GUARDED, "rm -rf /", None),
    );
    assert_eq!(danger.approval_mode(), Some(ApprovalMode::UserOnce));

    // Prefix derivation + simulation honors Deny rule.
    let default_engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("exec_custom", PermissionDecision::deny("no publish"))
                .with_command("cargo publish *")
                .with_source(RuleSource::User),
        ],
    )
    .with_workspace_root(&ws)
    .with_readonly_shell_classifier(ReadOnlyShellPolicy::default());

    let test_sug = suggest_prefix_rules_checked(
        &shell_req(PermissionMode::DEFAULT, "cargo test -p mypkg", None),
        &default_engine,
        &[],
    )
    .unwrap();
    assert_eq!(test_sug.rules[0].command.as_deref(), Some("cargo test *"));
    assert!(!simulate_allow_rules(
        &default_engine,
        &[
            PermissionRule::new("exec_custom", PermissionDecision::allow())
                .with_command("cargo publish *")
        ],
        &shell_req(PermissionMode::DEFAULT, "cargo publish --dry-run", None)
    ));
}

#[tokio::test]
async fn shared_session_grants_mid_turn_switch_and_branch_aware_mode_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let shared_grants = SessionGrantCache::new();
    let grant_store = Arc::new(MemoryGrantStore::new());
    let mut session = make_session(
        &ws,
        RuntimeConfig::default(),
        SessionOptions::default().with_grant_store(grant_store),
        RuntimeHooks::new().with_session_grants(shared_grants.clone()),
    );
    let live_policy = session.live_permission_policy();
    let session_id = session.session_id().to_string();
    let store = session.store();

    // Seed branch root message, then switch mode to `accept-edits` on branch A.
    let root = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .unwrap();
    let branch_a_leaf = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::assistant_text("branch-a"),
            },
        )
        .unwrap();

    // Grant prefix rule on shared cache; immediately visible on live_policy and fingerprinted.
    let rule = PermissionRule::new("exec_custom", PermissionDecision::allow())
        .with_command("cargo test *")
        .with_source(RuleSource::Grant);
    session.grant_session_rules(&[rule], Some("sandbox:a"));
    assert_eq!(
        live_policy.evaluate(&shell_req(
            PermissionMode::ACCEPT_EDITS,
            "cargo test -p x",
            Some("sandbox:a")
        )),
        PermissionDecision::Allow
    );
    assert!(matches!(
        live_policy.evaluate(&shell_req(
            PermissionMode::ACCEPT_EDITS,
            "cargo test -p x",
            Some("sandbox:b")
        )),
        PermissionDecision::Ask { .. }
    ));

    let accept_edits_fp = session.policy_fingerprint();

    // Switch back to root -> config default `default` restored; old grant invalidated by fingerprint.
    session.switch_leaf(&root.id, false).await.unwrap();
    assert_eq!(session.permission_mode().as_str(), PermissionMode::DEFAULT);
    assert_ne!(session.policy_fingerprint(), accept_edits_fp);
    assert!(matches!(
        live_policy.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "cargo test -p x",
            Some("sandbox:a")
        )),
        PermissionDecision::Ask { .. }
    ));

    // Switch to `guarded` on branch B -> persists mode and still forces UserOnce on dangerous commands.
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::GUARDED))
        .unwrap();
    assert_eq!(
        latest_permission_mode(&store.load(&session_id).unwrap())
            .unwrap()
            .as_deref(),
        Some(PermissionMode::GUARDED)
    );
    assert_ne!(session.policy_fingerprint(), accept_edits_fp);
    assert!(matches!(
        live_policy.evaluate(&shell_req(
            PermissionMode::GUARDED,
            "rm -rf /",
            Some("sandbox:a")
        )),
        PermissionDecision::Ask {
            approval_mode: ApprovalMode::UserOnce,
            ..
        }
    ));

    // Switch back to branch A -> restores `accept-edits` instead of branch B's `guarded`.
    session.switch_leaf(&branch_a_leaf.id, false).await.unwrap();
    assert_eq!(
        session.permission_mode().as_str(),
        PermissionMode::ACCEPT_EDITS
    );
}
