mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::{ApprovalRecorder, RememberedApproval, SessionBackend};
use loom_core::{
    ErrorKind, LoomError, PendingInteraction, PermissionDecision, PermissionMode, PermissionRequest,
};
use loom_runtime::{
    AsyncShutdownHook, PermissionOverlayFn, RuntimeHooks, RuntimeSession, RuntimeSessionBackend,
    SessionAttachContext, SessionContribution, SessionContributor,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use support::{HostEnv, host_config};

struct SecondaryRecorder {
    inner: Arc<dyn ApprovalRecorder>,
    blocked_reason: String,
}

impl ApprovalRecorder for SecondaryRecorder {
    fn remember_tool_approval(
        &self,
        _interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        Err(LoomError::new(
            ErrorKind::Permission,
            self.blocked_reason.clone(),
        ))
    }

    fn always_allow_unavailable_reason(&self, interaction: &PendingInteraction) -> Option<String> {
        Some(self.blocked_reason.clone())
            .or_else(|| self.inner.always_allow_unavailable_reason(interaction))
    }
}

struct SecondaryAsyncShutdown {
    label: String,
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl AsyncShutdownHook for SecondaryAsyncShutdown {
    async fn shutdown(&self) {
        self.events.lock().unwrap().push(self.label.clone());
    }
}

struct SecondaryContributor {
    events: Arc<Mutex<Vec<String>>>,
    captured_slot: Arc<Mutex<Option<loom_runtime::UserInputSlot>>>,
}

#[async_trait]
impl SessionContributor for SecondaryContributor {
    async fn attach(
        &self,
        ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError> {
        self.events.lock().unwrap().push(format!(
            "attach:parent={}",
            ctx.parent_session_id.unwrap_or("none")
        ));
        *self.captured_slot.lock().unwrap() = Some(Arc::clone(&ctx.user_input_slot));
        let events = self.events.clone();
        Ok(SessionContribution::new()
            .with_permission_overlay(Arc::new(PermissionOverlayFn::new(
                |req: &PermissionRequest, base: PermissionDecision, _has_rule: bool| {
                    if req.tool_name == "forbidden-tool" {
                        PermissionDecision::deny("secondary contributor denied")
                    } else {
                        base
                    }
                },
            )))
            .with_approval_recorder_wrapper(Arc::new(|inner| {
                Arc::new(SecondaryRecorder {
                    inner,
                    blocked_reason: "always-allow disabled by secondary contributor".to_string(),
                })
            }))
            .with_async_shutdown_hook(Arc::new(SecondaryAsyncShutdown {
                label: "secondary-shutdown".to_string(),
                events,
            })))
    }
}

struct DummyUserInputBroker;

#[async_trait]
impl loom_core::UserInputBroker for DummyUserInputBroker {
    async fn request_user_input(&self, _prompt: &str) -> Result<String, LoomError> {
        Ok("ok".to_string())
    }
}

#[tokio::test]
async fn secondary_host_composes_overlays_approval_wrapper_and_async_contributor() {
    let env = HostEnv::new();
    let cfg = host_config("host-model", Some("dont-ask"));
    let resolved = env.resolved(&cfg, "host-model");
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured_slot = Arc::new(Mutex::new(None));
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));

    let hooks = RuntimeHooks::new()
        .with_async_shutdown_timeout(Duration::from_secs(2))
        .with_permission_overlay(Arc::new(PermissionOverlayFn::new(
            |req: &PermissionRequest, base: PermissionDecision, _has_rule: bool| {
                if req.tool_name == "host-exempt" || req.tool_name == "forbidden-tool" {
                    PermissionDecision::allow()
                } else {
                    base
                }
            },
        )))
        .add_session_contributor(Arc::new(SecondaryContributor {
            events: events.clone(),
            captured_slot: captured_slot.clone(),
        }));

    let mut session = RuntimeSession::new_async(
        env.paths(),
        cfg,
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .await
    .unwrap();
    let slot = captured_slot.lock().unwrap().clone().unwrap();
    assert!(slot.lock().unwrap().is_none());
    let broker = Arc::new(DummyUserInputBroker);
    session.set_user_input_broker(Some(broker));
    assert!(
        slot.lock().unwrap().is_some(),
        "contributor must receive the exact UserInputSlot shared with RuntimeSession"
    );

    let policy = session.live_permission_policy();
    let exempt = PermissionRequest::new(
        "1",
        "host-exempt",
        json!({}),
        PermissionMode::new(PermissionMode::DONT_ASK),
        false,
    );
    assert!(matches!(
        policy.evaluate(&exempt),
        PermissionDecision::Allow
    ));

    let forbidden = PermissionRequest::new(
        "2",
        "forbidden-tool",
        json!({}),
        PermissionMode::new(PermissionMode::DONT_ASK),
        false,
    );
    assert!(policy.evaluate(&forbidden).is_denied());

    let mut backend = RuntimeSessionBackend::new(session);
    let recorder = backend.approval_recorder().unwrap();
    let interaction = PendingInteraction::tool_approval("i1", "c1", "host-exempt", json!({}), None);
    assert_eq!(
        recorder
            .always_allow_unavailable_reason(&interaction)
            .as_deref(),
        Some("always-allow disabled by secondary contributor")
    );

    backend.shutdown().await;
    drop(backend);
    assert_eq!(
        *events.lock().unwrap(),
        vec!["attach:parent=none", "secondary-shutdown"]
    );
}
