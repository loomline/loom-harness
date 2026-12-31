use std::sync::Arc;

use loom_core::{
    ErrorKind, LoomError, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
    ToolAnnotations,
};
use loom_policy::{PermissionRule, ReadOnlyShellPolicy, RuleSource};
use loom_runtime::{
    MemoryGrantStore, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionGrantCache,
    SessionOptions, SessionPaths, fallback_model_info,
};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::json;

fn test_session(
    dir: &std::path::Path,
    config: RuntimeConfig,
    options: SessionOptions,
    hooks: RuntimeHooks,
) -> RuntimeSession {
    let paths = SessionPaths::new(dir.join("ws"), ".test");
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    let model = loom_runtime::ResolvedModel {
        model: "m".to_string(),
        provider: "mock".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("m", "mock"),
    };
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    RuntimeSession::new(paths, config, model, Some(provider), options, hooks).unwrap()
}

fn shell_req(mode: &str, cmd: &str, scope: Option<&str>) -> PermissionRequest {
    let mut req = PermissionRequest::new(
        "c1",
        "run_cmd",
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
fn session_grant_cache_is_live_fingerprinted_scope_isolated_and_blocks_user_once() {
    let dir = tempfile::tempdir().unwrap();
    let shared_cache = SessionGrantCache::new();
    let session = test_session(
        dir.path(),
        RuntimeConfig::default(),
        SessionOptions::default(),
        RuntimeHooks::new().with_session_grants(shared_cache.clone()),
    );
    let live_policy = session.live_permission_policy();
    let req = shell_req(PermissionMode::DEFAULT, "cargo test -p a", Some("local"));

    assert!(matches!(
        live_policy.evaluate(&req),
        PermissionDecision::Ask { .. }
    ));

    // Grant prefix rule for session under scope "local"; takes effect immediately.
    let rule = PermissionRule::new("run_cmd", PermissionDecision::allow())
        .with_command("cargo test *")
        .with_source(RuleSource::Grant);
    session.grant_session_rules(&[rule], Some("local"));
    assert_eq!(live_policy.evaluate(&req), PermissionDecision::Allow);
    assert_eq!(
        live_policy.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "cargo test -p b",
            Some("local")
        )),
        PermissionDecision::Allow
    );

    // Different execution_scope does NOT reuse the grant.
    assert!(matches!(
        live_policy.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "cargo test -p a",
            Some("sandbox:seatbelt")
        )),
        PermissionDecision::Ask { .. }
    ));

    // Dangerous command (UserOnce) is never bypassed by session grants.
    let danger_req = shell_req(PermissionMode::DEFAULT, "sudo rm -rf /", Some("local"));
    assert!(!session.grant_for_session(&danger_req, Some("local")));
    assert!(matches!(
        live_policy.evaluate(&danger_req),
        PermissionDecision::Ask { .. }
    ));

    // Changing mode updates policy_fingerprint and invalidates prior session grants.
    let old_fp = session.policy_fingerprint();
    let mut session = session;
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .unwrap();
    assert_ne!(session.policy_fingerprint(), old_fp);
    assert!(matches!(
        live_policy.evaluate(&shell_req(
            PermissionMode::ACCEPT_EDITS,
            "cargo test -p a",
            Some("local")
        )),
        PermissionDecision::Ask { .. }
    ));
}

#[test]
fn persistent_grants_publish_deny_before_write_and_allow_after_write() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryGrantStore::new());
    let mut session = test_session(
        dir.path(),
        RuntimeConfig::default(),
        SessionOptions::default()
            .with_grant_store(Arc::clone(&store) as Arc<dyn loom_runtime::GrantStore>),
        RuntimeHooks::new(),
    );
    let live_policy = session.live_permission_policy();

    // Fail disk writes: Allow must NOT publish to live policy.
    store.set_failure(Some(LoomError::new(ErrorKind::Config, "disk full")));
    let allow_rule = PermissionRule::new("run_cmd", PermissionDecision::allow())
        .with_command("cargo test *")
        .with_source(RuleSource::Grant);
    assert!(
        session
            .record_persistent_grants(std::slice::from_ref(&allow_rule))
            .is_err()
    );
    assert!(matches!(
        live_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "cargo test -p a", None)),
        PermissionDecision::Ask { .. }
    ));

    // Fail disk writes: Deny MUST still publish to live policy (fail-closed).
    let deny_rule = PermissionRule::new("run_cmd", PermissionDecision::deny("blocked"))
        .with_command("cargo publish *")
        .with_source(RuleSource::User);
    assert!(session.record_persistent_grants(&[deny_rule]).is_err());
    assert!(matches!(
        live_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "cargo publish", None)),
        PermissionDecision::Deny { .. }
    ));

    // Once disk writes succeed, Allow publishes immediately.
    store.set_failure(None);
    session.record_persistent_grants(&[allow_rule]).unwrap();
    assert_eq!(
        live_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "cargo test -p a", None)),
        PermissionDecision::Allow
    );
}

#[test]
fn mid_turn_mode_switch_persists_and_restores_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let paths = SessionPaths::new(dir.path().join("ws"), ".test");
    std::fs::create_dir_all(dir.path().join("ws")).unwrap();
    let mut session = test_session(
        dir.path(),
        RuntimeConfig::default(),
        SessionOptions::default(),
        RuntimeHooks::new().with_readonly_shell_classifier(ReadOnlyShellPolicy::default()),
    );
    let session_id = session.session_id().to_string();
    let live_policy = session.live_permission_policy();
    let write_req = shell_req(PermissionMode::DEFAULT, "mkdir -p out", None);

    // default asks for mutating command, allows read-only shell (opt-in classifier).
    assert!(matches!(
        live_policy.evaluate(&write_req),
        PermissionDecision::Ask { .. }
    ));
    assert_eq!(
        live_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "git status", None)),
        PermissionDecision::Allow
    );

    // Live switch to guarded immediately allows in-workspace command via same handle.
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::GUARDED))
        .unwrap();
    assert_eq!(live_policy.evaluate(&write_req), PermissionDecision::Allow);

    // Verify EntryKind::PermissionMode was persisted.
    let loaded = session.load_session().unwrap();
    assert!(loaded.entries.iter().any(|e| matches!(
        &e.kind,
        EntryKind::PermissionMode { mode } if mode == "guarded"
    )));
    drop(session);

    // Resume restores `guarded` instead of resetting to config default `default`.
    let model = loom_runtime::ResolvedModel {
        model: "m".to_string(),
        provider: "mock".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("m", "mock"),
    };
    let resumed = RuntimeSession::resume(
        paths,
        RuntimeConfig::default(),
        model,
        &session_id,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::default(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(resumed.permission_mode().as_str(), PermissionMode::GUARDED);
}

#[test]
fn unrelated_session_grant_never_bypasses_explicit_ask_rules() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let cache = SessionGrantCache::new();
    let unrelated = PermissionRule::new("run_cmd", PermissionDecision::allow())
        .with_command("cargo test *")
        .with_source(RuleSource::Grant);
    cache.insert_rule(unrelated, Some("local"), "fp-1");

    // Mutating command with explicit Ask rule under guarded and accept-edits modes.
    for mode in [PermissionMode::GUARDED, PermissionMode::ACCEPT_EDITS] {
        let mut policy = loom_policy::PolicyEngine::with_rules(
            PermissionMode::new(mode),
            vec![
                PermissionRule::new("run_cmd", PermissionDecision::ask("manual review"))
                    .with_command("cargo publish *")
                    .with_source(RuleSource::User),
            ],
        )
        .with_workspace_root(&ws);
        let req = shell_req(mode, "cargo publish --dry-run", Some("local"));
        assert!(matches!(
            policy.evaluate(&req),
            PermissionDecision::Ask { .. }
        ));
        assert!(
            !cache.allows_with_scope(&req, &policy, Some("local"), Some(&ws), &[], "fp-1"),
            "unrelated session grant must not satisfy explicit Ask rule in {mode} mode"
        );
        // Same for a file-edit tool under accept-edits.
        let edit_req = PermissionRequest::new(
            "c-edit",
            "write_file",
            json!({ "path": "Cargo.toml" }),
            PermissionMode::new(mode),
            false,
        )
        .with_annotations(
            ToolAnnotations::default()
                .with_file_edit_hint(true)
                .with_path_arg("path"),
        )
        .with_execution_scope("local", None);
        policy = policy.with_rule(
            PermissionRule::new("write_file", PermissionDecision::ask("confirm edit"))
                .with_path("Cargo.toml")
                .with_source(RuleSource::User),
        );
        assert!(
            !cache.allows_with_scope(&edit_req, &policy, Some("local"), Some(&ws), &[], "fp-1"),
            "unrelated session grant must not satisfy explicit Ask edit rule in {mode} mode"
        );
    }

    // Read-only tool with explicit Ask rule under default mode.
    let ro_req = PermissionRequest::new(
        "c-ro",
        "read_file",
        json!({ "path": ".env" }),
        PermissionMode::new(PermissionMode::DEFAULT),
        true,
    )
    .with_annotations(ToolAnnotations::default().with_path_arg("path"))
    .with_execution_scope("local", None);
    let ro_policy = loom_policy::PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("read_file", PermissionDecision::ask("confirm secret read"))
                .with_path(".env")
                .with_source(RuleSource::User),
        ],
    )
    .with_workspace_root(&ws);
    assert!(
        !cache.allows_with_scope(&ro_req, &ro_policy, Some("local"), Some(&ws), &[], "fp-1"),
        "unrelated session grant must not satisfy explicit Ask rule on read-only tool"
    );
}

#[cfg(feature = "app-server")]
#[test]
fn runtime_approval_recorder_delegates_session_grant_invalidation_to_live_policy() {
    use loom_app_server::SessionBackend;
    use loom_core::{GrantScope, PendingInteraction};
    use loom_runtime::RuntimeSessionBackend;

    let dir = tempfile::tempdir().unwrap();
    let session = test_session(
        dir.path(),
        RuntimeConfig::default(),
        SessionOptions::default(),
        RuntimeHooks::new(),
    );
    let live_policy = session.live_permission_policy();
    let backend = RuntimeSessionBackend::new(session);
    let recorder = backend
        .approval_recorder()
        .expect("runtime backend provides approval recorder");

    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-1",
        "run_cmd",
        json!({ "command": "cargo test -p a" }),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_shell_command_arg("command"))
    .with_execution_scope(Some("local".to_string()), None);

    let remembered = recorder
        .remember_tool_approval_with_scope(
            &interaction,
            &GrantScope::Session {
                key: "Command prefix: cargo test *".to_string(),
            },
        )
        .unwrap();

    let req_local = shell_req(PermissionMode::DEFAULT, "cargo test -p a", Some("local"));
    // Noop remembered matcher ensures broker never bypasses RuntimePermissionPolicy.
    assert!(!remembered.matches(&req_local));
    assert_eq!(live_policy.evaluate(&req_local), PermissionDecision::Allow);

    // Different execution_scope is not allowed.
    let req_sandbox = shell_req(PermissionMode::DEFAULT, "cargo test -p a", Some("sandbox"));
    assert!(matches!(
        live_policy.evaluate(&req_sandbox),
        PermissionDecision::Ask { .. }
    ));

    // Mode change invalidates the session grant via policy_fingerprint.
    let switch = backend.permission_mode_switch_handle().unwrap();
    switch
        .set_permission_mode(PermissionMode::ACCEPT_EDITS)
        .unwrap();
    assert!(matches!(
        live_policy.evaluate(&shell_req(
            PermissionMode::ACCEPT_EDITS,
            "cargo test -p a",
            Some("local")
        )),
        PermissionDecision::Ask { .. }
    ));
}

#[cfg(feature = "app-server")]
#[test]
fn rebuild_syncs_live_permission_mode_and_concurrent_switch_failure_preserves_committed_mode() {
    use loom_app_server::SessionBackend;
    use loom_runtime::RuntimeSessionBackend;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    struct FlakyStore {
        inner: Arc<dyn loom_session::SessionStore>,
        fail_next_mode: Arc<Mutex<Option<String>>>,
        delay_first: Arc<AtomicBool>,
    }

    impl loom_session::SessionStore for FlakyStore {
        fn create(&self) -> Result<loom_session::Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<loom_session::Session, LoomError> {
            self.inner.load(id)
        }
        fn append(
            &self,
            id: &str,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, LoomError> {
            if let EntryKind::PermissionMode { ref mode } = kind {
                if self.delay_first.swap(false, Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                if self.fail_next_mode.lock().unwrap().as_deref() == Some(mode.as_str()) {
                    *self.fail_next_mode.lock().unwrap() = None;
                    return Err(LoomError::new(ErrorKind::Config, "append failed"));
                }
            }
            self.inner.append(id, kind)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(
            &self,
            id: &str,
            entry_id: &loom_session::EntryId,
        ) -> Result<loom_session::Session, LoomError> {
            self.inner.fork(id, entry_id)
        }
        fn list(&self) -> Result<Vec<loom_session::SessionSummary>, LoomError> {
            self.inner.list()
        }
        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
    }

    let fail_next = Arc::new(Mutex::new(Some("bypass".to_string())));
    let inner_store: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_testing::MemorySessionStore::new());
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(FlakyStore {
        inner: inner_store,
        fail_next_mode: Arc::clone(&fail_next),
        delay_first: Arc::new(AtomicBool::new(false)),
    });
    let paths = SessionPaths::new(ws, ".test");
    let model = loom_runtime::ResolvedModel {
        model: "m".to_string(),
        provider: "mock".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("m", "mock"),
    };
    let session = RuntimeSession::new(
        paths,
        RuntimeConfig::default(),
        model,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::default().with_session_store(store),
        RuntimeHooks::new(),
    )
    .unwrap();
    let live_policy = session.live_permission_policy();
    let backend = RuntimeSessionBackend::new(session);
    let handle = backend.permission_mode_switch_handle().unwrap();

    // First switch succeeds: default -> guarded.
    handle.set_permission_mode("guarded").unwrap();
    // Second switch fails on append: guarded -> bypass rolls back to guarded.
    assert!(handle.set_permission_mode("bypass").is_err());
    let mut session = backend.into_session();
    assert_eq!(session.live_permission_mode().as_str(), "guarded");
    // Rebuilding agent must sync self.permission_mode from live mode instead of reverting to default.
    session.rebuild_agent().unwrap();
    assert_eq!(session.permission_mode().as_str(), "guarded");
    assert_eq!(
        live_policy.evaluate(&shell_req(PermissionMode::DEFAULT, "mkdir foo", None)),
        PermissionDecision::Allow
    );

    // Concurrent switches: failing append on one thread never clobbers a committed switch on another.
    let fail_concurrent = Arc::new(Mutex::new(Some("accept-edits".to_string())));
    let inner2: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_testing::MemorySessionStore::new());
    let store2: Arc<dyn loom_session::SessionStore> = Arc::new(FlakyStore {
        inner: inner2,
        fail_next_mode: Arc::clone(&fail_concurrent),
        delay_first: Arc::new(AtomicBool::new(true)),
    });
    let paths2 = SessionPaths::new(dir.path().join("ws2"), ".test");
    std::fs::create_dir_all(dir.path().join("ws2")).unwrap();
    let model2 = loom_runtime::ResolvedModel {
        model: "m".to_string(),
        provider: "mock".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info("m", "mock"),
    };
    let session2 = RuntimeSession::new(
        paths2,
        RuntimeConfig::default(),
        model2,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::default().with_session_store(store2),
        RuntimeHooks::new(),
    )
    .unwrap();
    let backend2 = RuntimeSessionBackend::new(session2);
    let h1 = backend2.permission_mode_switch_handle().unwrap();
    let h2 = backend2.permission_mode_switch_handle().unwrap();
    let t1 = std::thread::spawn(move || h1.set_permission_mode("accept-edits"));
    let t2 = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(10));
        h2.set_permission_mode("guarded")
    });
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    assert!(r1.is_err());
    assert_eq!(r2.unwrap(), "guarded");
    assert_eq!(
        backend2.session().live_permission_mode().as_str(),
        "guarded"
    );
}

#[test]
fn persistent_grants_reload_across_sessions_and_config_reload_preserves_session_mode() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryGrantStore::new());
    let grant_store: Arc<dyn loom_runtime::GrantStore> = store.clone();
    let mut first = test_session(
        dir.path(),
        RuntimeConfig::default(),
        SessionOptions::default().with_grant_store(grant_store.clone()),
        RuntimeHooks::new(),
    );
    let allow_rule = PermissionRule::new("run_cmd", PermissionDecision::allow())
        .with_command("cargo test *")
        .with_source(RuleSource::Grant);
    first
        .record_persistent_grants(std::slice::from_ref(&allow_rule))
        .unwrap();
    drop(first);

    let mut reloaded = test_session(
        dir.path(),
        RuntimeConfig::default(),
        SessionOptions::default().with_grant_store(grant_store),
        RuntimeHooks::new(),
    );
    let live = reloaded.live_permission_policy();
    let req = shell_req(PermissionMode::DEFAULT, "cargo test -p a", None);
    assert_eq!(
        live.evaluate(&req),
        PermissionDecision::Allow,
        "persisted grant must reload on a new session"
    );
    assert!(reloaded.permission_rules().contains(&allow_rule));

    // Session-selected mode survives a config reload that does not change
    // `permission_mode`, and persisted grants stay merged into live rules.
    reloaded
        .set_permission_mode(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .unwrap();
    let stable_config = RuntimeConfig {
        model: Some("gpt-4.1".to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    };
    reloaded
        .apply_runtime_config(stable_config.clone())
        .unwrap();
    assert_eq!(
        reloaded.live_permission_mode().as_str(),
        PermissionMode::ACCEPT_EDITS
    );
    assert!(reloaded.permission_rules().contains(&allow_rule));
    assert_eq!(live.evaluate(&req), PermissionDecision::Allow);

    // An explicit config mode change still applies and is persisted on the branch.
    let mut next_config = stable_config;
    next_config.permission_mode = Some(PermissionMode::DONT_ASK.to_string());
    reloaded.apply_runtime_config(next_config).unwrap();
    assert_eq!(
        reloaded.live_permission_mode().as_str(),
        PermissionMode::DONT_ASK
    );
    let loaded = reloaded.load_session().unwrap();
    assert_eq!(
        loom_session::latest_permission_mode(&loaded)
            .unwrap()
            .as_deref(),
        Some(PermissionMode::DONT_ASK)
    );
}
