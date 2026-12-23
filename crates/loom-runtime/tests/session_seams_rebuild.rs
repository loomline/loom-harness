mod extension_support;
mod seam_support;
mod session_support;

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    LoomError, PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
};
use loom_runtime::{RuntimeHooks, SimplePlanState};
use loom_testing::ScriptedProvider;

use seam_support::{RecordingRebuildHook, RecordingRebuildLog, rule, shared_log};
use session_support::{TestEnv, TestTool, bypass_config, custom_provider_config};

struct AllowBroker;

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::allow()
    }
}

#[test]
fn rebuild_hooks_run_in_registration_order_with_candidate_and_committed_views() {
    let env = TestEnv::new();
    let log = shared_log();
    let first = Arc::new(RecordingRebuildHook::new("first", log.clone()));
    let second = Arc::new(RecordingRebuildHook::new("second", log.clone()));
    let plan = SimplePlanState::shared();
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(TestTool::new("base-tool")))
        .with_plan_state(plan)
        .with_rebuild_hook(first.clone())
        .with_rebuild_hook(second.clone());
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let mut session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        hooks,
    );
    assert!(!first.before_views().is_empty());
    log.lock().unwrap().clear();
    first.clear_views();
    second.clear_views();

    session.switch_model("model-b").unwrap();
    assert_eq!(
        log.lock().unwrap().clone(),
        vec![
            "first:before".to_string(),
            "second:before".to_string(),
            "first:after".to_string(),
            "second:after".to_string(),
        ]
    );
    let before = first.before_views();
    let after = first.after_views();
    assert_eq!(before.len(), 1);
    assert_eq!(after.len(), 1);
    assert_eq!(before[0].model, "model-b");
    assert_eq!(before[0].provider, "custom");
    assert_eq!(after[0], before[0]);
    assert!(before[0].tool_names.iter().any(|tool| tool == "base-tool"));
    assert_eq!(before[0].hook_count, 0);
    assert!(before[0].middleware_count >= 1);
    assert!(!before[0].has_extension_controller);
    assert!(!before[0].has_composite_host);
    assert_eq!(second.after_views(), after);

    log.lock().unwrap().clear();
    first.clear_views();
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .unwrap();
    assert_eq!(
        first.before_views()[0].permission_mode,
        PermissionMode::DEFAULT
    );
    assert_eq!(
        first.after_views()[0].permission_mode,
        PermissionMode::DEFAULT
    );

    log.lock().unwrap().clear();
    first.clear_views();
    assert_eq!(
        session.add_permission_rules([rule("tool-a"), rule("tool-b")]),
        Ok(2)
    );
    assert_eq!(
        log.lock().unwrap().clone(),
        vec![
            "first:before".to_string(),
            "second:before".to_string(),
            "first:after".to_string(),
            "second:after".to_string(),
        ]
    );
    let view = &first.before_views()[0];
    assert_eq!(
        view.rule_tools,
        vec!["tool-a".to_string(), "tool-b".to_string()]
    );
    assert_eq!(first.after_views()[0], *view);

    log.lock().unwrap().clear();
    first.clear_views();
    session.set_plan_mode(true).unwrap();
    assert!(first.before_views()[0].plan_active);
    assert!(first.after_views()[0].plan_active);

    log.lock().unwrap().clear();
    first.clear_views();
    session
        .set_permission_broker(Some(Arc::new(AllowBroker)))
        .unwrap();
    assert_eq!(
        log.lock().unwrap().clone(),
        vec![
            "first:before".to_string(),
            "second:before".to_string(),
            "first:after".to_string(),
            "second:after".to_string(),
        ]
    );
}

#[test]
fn rebuild_rejection_rolls_back_mutators_and_skips_after_commit() {
    let env = TestEnv::new();
    let log = shared_log();
    let hook = Arc::new(RecordingRebuildHook::new("guard", log.clone()));
    let plan = SimplePlanState::shared();
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let hooks = RuntimeHooks::new()
        .with_plan_state(plan)
        .with_rebuild_hook(hook.clone());
    let mut session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        hooks,
    );
    log.lock().unwrap().clear();
    hook.clear_views();
    hook.set_reject(Some("candidate rejected"));

    let error = session.switch_model("model-b").unwrap_err();
    assert!(error.to_string().contains("candidate rejected"), "{error}");
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.config().model.as_deref(), Some("model-a"));
    assert_eq!(hook.before_views()[0].model, "model-b");
    assert!(hook.after_views().is_empty());
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["guard:before".to_string()]
    );

    log.lock().unwrap().clear();
    hook.clear_views();
    let error = session
        .set_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .unwrap_err();
    assert!(error.to_string().contains("candidate rejected"), "{error}");
    assert_eq!(session.permission_mode().as_str(), PermissionMode::BYPASS);
    assert_eq!(
        hook.before_views()[0].permission_mode,
        PermissionMode::DEFAULT
    );
    assert!(hook.after_views().is_empty());

    log.lock().unwrap().clear();
    hook.clear_views();
    let error = session.set_plan_mode(true).unwrap_err();
    assert!(error.to_string().contains("candidate rejected"), "{error}");
    assert!(!session.is_plan_mode());
    assert!(hook.before_views()[0].plan_active);
    assert!(hook.after_views().is_empty());

    hook.set_reject(None);
    session.set_plan_mode(true).unwrap();
    hook.set_reject(Some("plan rejected"));
    let error = session.set_plan_mode(false).unwrap_err();
    assert!(error.to_string().contains("plan rejected"), "{error}");
    assert!(session.is_plan_mode());

    hook.set_reject(None);
    session.set_thinking_level("high").unwrap();
    hook.set_reject(Some("thinking rejected"));
    let error = session.set_thinking_level("low").unwrap_err();
    assert!(error.to_string().contains("thinking rejected"), "{error}");
    assert_eq!(session.thinking_level(), Some("high"));
}

#[test]
fn permission_rule_mutations_validate_dedupe_and_rebuild_once() {
    let env = TestEnv::new();
    let log = shared_log();
    let hook = Arc::new(RecordingRebuildHook::new("guard", log.clone()));
    let mut session = env.start(
        bypass_config("model-a"),
        "model-a",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        RuntimeHooks::new().with_rebuild_hook(hook.clone()),
    );
    log.lock().unwrap().clear();
    hook.clear_views();

    assert_eq!(session.add_permission_rule(rule("  tool-a  ")), Ok(true));
    assert_eq!(session.permission_rules().len(), 1);
    assert_eq!(session.permission_rules()[0].tool, "tool-a");
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["guard:before".to_string(), "guard:after".to_string(),]
    );
    assert_eq!(
        hook.before_views()[0].rule_tools,
        vec!["tool-a".to_string()]
    );

    log.lock().unwrap().clear();
    assert_eq!(session.add_permission_rule(rule("tool-a")), Ok(false));
    assert!(log.lock().unwrap().is_empty());

    assert_eq!(
        session.add_permission_rules([
            rule("tool-b"),
            rule("tool-a"),
            rule("tool-b"),
            rule(" tool-c "),
        ]),
        Ok(2)
    );
    assert_eq!(
        session
            .permission_rules()
            .iter()
            .map(|rule| rule.tool.as_str())
            .collect::<Vec<_>>(),
        vec!["tool-a", "tool-b", "tool-c"]
    );
    assert_eq!(log.lock().unwrap().len(), 2);

    log.lock().unwrap().clear();
    let error = session.add_permission_rule(rule("   ")).unwrap_err();
    assert!(error.to_string().contains("must not be empty"), "{error}");
    let error = session
        .add_permission_rules([rule("tool-d"), rule("  ")])
        .unwrap_err();
    assert!(error.to_string().contains("must not be empty"), "{error}");
    assert_eq!(session.permission_rules().len(), 3);
    assert!(log.lock().unwrap().is_empty());

    hook.clear_views();
    hook.set_reject(Some("rules rejected"));
    let error = session
        .add_permission_rules([rule("tool-d"), rule("tool-e")])
        .unwrap_err();
    assert!(error.to_string().contains("rules rejected"), "{error}");
    assert_eq!(session.permission_rules().len(), 3);
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["guard:before".to_string()]
    );
    assert!(hook.after_views().is_empty());

    hook.set_reject(None);
    log.lock().unwrap().clear();
    assert_eq!(session.add_permission_rules([rule("tool-d")]), Ok(1));
    assert_eq!(session.permission_rules().len(), 4);
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(
        hook.before_views()
            .last()
            .unwrap()
            .rule_tools
            .last()
            .map(String::as_str),
        Some("tool-d")
    );
}

#[test]
fn permission_rules_from_config_start_the_session_and_new_rules_add_on_top() -> Result<(), LoomError>
{
    let env = TestEnv::new();
    let mut config = bypass_config("model-a");
    config.permissions = loom_runtime::PermissionsSettings {
        rules: vec![loom_runtime::PermissionRuleConfig {
            action: "allow".to_string(),
            tool: "configured".to_string(),
            command: None,
            path: None,
            workdir: None,
            argument_contains: None,
            reason: None,
        }],
    };
    let mut session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        RuntimeHooks::new(),
    );
    assert_eq!(
        session
            .permission_rules()
            .iter()
            .map(|rule| rule.tool.as_str())
            .collect::<Vec<_>>(),
        vec!["configured"]
    );
    assert_eq!(session.add_permission_rule(rule("added")), Ok(true));
    assert_eq!(
        session
            .permission_rules()
            .iter()
            .map(|rule| rule.tool.as_str())
            .collect::<Vec<_>>(),
        vec!["configured", "added"]
    );
    Ok(())
}

#[allow(dead_code)]
fn _keep_log_type(_: RecordingRebuildLog) {}
