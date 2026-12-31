mod subagent_support;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEndReason, ModelProvider, PermissionMode};
use loom_ext::abi::{AgentKind, BackgroundWorkSummary};
use loom_session::SubagentNotificationKind;
use serde_json::json;

use subagent_support::{
    RoutingProvider, add_child_model_definition, run, test_config, tool_call,
    wait_for_notification, wait_until, worker_definition, workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn background_config() -> Config {
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    config
}

#[test]
fn main_scope_reflects_session_state() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    let mut config = test_config();
    config.permission_mode = Some("dont-ask".to_string());
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider as Arc<dyn ModelProvider>)
        .build()
        .unwrap();

    let scope = session.main_scope();
    assert_eq!(scope.session_id, session.session_id());
    assert_eq!(scope.agent_id, None);
    assert_eq!(scope.parent_session_id, None);
    assert_eq!(scope.agent_kind, AgentKind::Root);
    assert_eq!(scope.model.as_deref(), Some("test-model"));
    assert_eq!(scope.host_str("permission_mode"), Some("dont-ask"));
    assert_eq!(scope.host_bool("plan_mode"), Some(false));
    assert_eq!(scope.trigger.as_deref(), Some("user"));
    assert_eq!(scope.background_work, BackgroundWorkSummary::default());

    session.set_plan_mode(true);
    let scope = session.main_scope();
    assert!(session.is_plan_mode());
    assert_eq!(scope.host_bool("plan_mode"), Some(true));
    assert_eq!(scope.host_str("permission_mode"), Some("dont-ask"));
    session.set_plan_mode(false);
    assert!(!session.is_plan_mode());
    assert_eq!(session.main_scope().host_bool("plan_mode"), Some(false));

    session
        .set_permission_mode(PermissionMode::new("default"))
        .unwrap();
    assert_eq!(
        session.main_scope().host_str("permission_mode"),
        Some("default")
    );
    assert!(
        session
            .set_permission_mode(PermissionMode::new("ask"))
            .is_err()
    );
    assert_eq!(
        session.main_scope().host_str("permission_mode"),
        Some("default")
    );

    let old_id = session.session_id().to_string();
    let new_id = session.new_session().unwrap();
    assert_ne!(new_id, old_id);
    let scope = session.main_scope();
    assert_eq!(scope.session_id, new_id);
    assert_eq!(scope.agent_id, None);
    assert_eq!(scope.trigger.as_deref(), Some("user"));
}

#[tokio::test]
async fn background_work_summary_tracks_active_children_and_queued_notifications() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "bg task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.gate_next("child-model");
    provider.push_text("child-model", "child done");

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(
        session.background_work_summary(),
        BackgroundWorkSummary::default()
    );

    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(started, "child model request did not start");

    let summary = session.background_work_summary();
    assert_eq!(summary.active, 1);
    assert_eq!(summary.queued, 0);
    assert_eq!(session.main_scope().background_work, summary);

    provider.release_gate("child-model");
    let session_id = session.session_id().to_string();
    let store = session.store().clone();
    wait_for_notification(
        &store,
        &session_id,
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;
    let queued = wait_until(TIMEOUT, || {
        let summary = session.background_work_summary();
        summary.active == 0 && summary.queued == 1
    })
    .await;
    assert!(
        queued,
        "background summary did not settle to one queued notification"
    );

    let inputs = session.take_all_wake_inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].entry_backed);
    assert_eq!(
        session.background_work_summary(),
        BackgroundWorkSummary::default()
    );
}

#[tokio::test]
async fn dispatch_settled_without_scripting_snapshot_is_noop() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    let mut session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let pending = Arc::new(AtomicBool::new(false));
    session.set_extension_user_input_pending_flag(pending.clone());
    pending.store(true, std::sync::atomic::Ordering::SeqCst);

    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert!(session.take_extension_state_updates().is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
}
