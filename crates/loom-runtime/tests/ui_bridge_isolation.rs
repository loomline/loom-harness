//! Negative isolation tests for `RuntimeUiBrokerBridge` handle ownership.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker, ExtensionUiHandle as HostHandle, ExtensionUiRequest as HostRequest,
};
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{AbiExecutionScope, ServiceError, UiBrokerBackend};
use loom_runtime::RuntimeUiBrokerBridge;
use loom_ui_contract::{ExtensionUiAction, ExtensionUiResponse, UiDocument, UiNode};

struct RecordingHostBroker {
    update_called: AtomicBool,
    close_called: AtomicBool,
    wait_called: AtomicBool,
}

impl RecordingHostBroker {
    fn new() -> Self {
        Self {
            update_called: AtomicBool::new(false),
            close_called: AtomicBool::new(false),
            wait_called: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl ExtensionUiBroker for RecordingHostBroker {
    async fn show(&self, request: HostRequest) -> Result<HostHandle, LoomError> {
        Ok(HostHandle {
            request_id: "req-42".to_string(),
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(&self, _handle: &HostHandle, _document: UiDocument) -> Result<(), LoomError> {
        self.update_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn close(&self, _handle: &HostHandle, _reason: Option<String>) -> Result<(), LoomError> {
        self.close_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn wait(&self, _handle: &HostHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.wait_called.store(true, Ordering::SeqCst);
        Ok(ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            action_id: None,
            values: Default::default(),
        })
    }
}

fn sample_doc() -> UiDocument {
    UiDocument {
        title: Some("Prompt".to_string()),
        body: vec![UiNode::Text {
            text: "hi".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    }
}

#[tokio::test]
async fn ui_bridge_rejects_cross_session_cross_extension_and_cross_generation_handles() {
    let host = Arc::new(RecordingHostBroker::new());
    let slot = Arc::new(Mutex::new(Some(
        Arc::clone(&host) as Arc<dyn ExtensionUiBroker>
    )));
    let bridge = RuntimeUiBrokerBridge::new(slot);

    let owner_scope = AbiExecutionScope::root("session-a");
    let handle = bridge
        .show(
            &owner_scope,
            "ext-a",
            loom_ui_contract::ExtensionUiRequest {
                extension: "ext-a".to_string(),
                generation: 1,
                document: sample_doc(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("owner show succeeds");

    // Cross-session spoofed calls must fail without touching host or evicting owner tracking.
    let other_session = AbiExecutionScope::root("session-b");
    assert!(matches!(
        bridge
            .update(&other_session, "ext-a", &handle, sample_doc())
            .await,
        Err(ServiceError::OwnershipViolation(_))
    ));
    assert!(matches!(
        bridge.close(&other_session, "ext-a", &handle, None).await,
        Err(ServiceError::OwnershipViolation(_))
    ));
    assert!(matches!(
        bridge
            .wait(&other_session, "ext-a", &handle, CancellationToken::new())
            .await,
        Err(ServiceError::OwnershipViolation(_))
    ));

    // Cross-extension spoofed calls must fail.
    assert!(matches!(
        bridge
            .update(&owner_scope, "ext-b", &handle, sample_doc())
            .await,
        Err(ServiceError::OwnershipViolation(_))
    ));
    assert!(matches!(
        bridge.close(&owner_scope, "ext-b", &handle, None).await,
        Err(ServiceError::OwnershipViolation(_))
    ));
    assert!(matches!(
        bridge
            .wait(&owner_scope, "ext-b", &handle, CancellationToken::new())
            .await,
        Err(ServiceError::OwnershipViolation(_))
    ));

    // Cross-generation spoofed handle must fail.
    let mut wrong_gen = handle.clone();
    wrong_gen.generation = 2;
    assert!(matches!(
        bridge
            .update(&owner_scope, "ext-a", &wrong_gen, sample_doc())
            .await,
        Err(ServiceError::OwnershipViolation(_))
    ));
    assert!(matches!(
        bridge.close(&owner_scope, "ext-a", &wrong_gen, None).await,
        Err(ServiceError::OwnershipViolation(_))
    ));
    assert!(matches!(
        bridge
            .wait(&owner_scope, "ext-a", &wrong_gen, CancellationToken::new())
            .await,
        Err(ServiceError::OwnershipViolation(_))
    ));

    assert!(!host.update_called.load(Ordering::SeqCst));
    assert!(!host.close_called.load(Ordering::SeqCst));
    assert!(!host.wait_called.load(Ordering::SeqCst));

    // Real owner tracking is still intact and succeeds.
    bridge
        .update(&owner_scope, "ext-a", &handle, sample_doc())
        .await
        .expect("owner update succeeds");
    assert!(host.update_called.load(Ordering::SeqCst));
    bridge
        .close(&owner_scope, "ext-a", &handle, Some("done".to_string()))
        .await
        .expect("owner close succeeds");
    assert!(host.close_called.load(Ordering::SeqCst));
}
