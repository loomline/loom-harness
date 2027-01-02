use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, HostServiceRouter, SERVICE_UI, ServiceCall, ServiceError, UI_REQUEST,
    UiBrokerBackend,
};
use loom_ext_host::{ScopedServiceRouter, ScopedUiService};
use loom_ui_contract::{
    ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDocument, UiNode,
    UiResourceDeclaration, UiResourceMessage,
};
use serde_json::json;
use tokio::sync::Notify;

struct TrackingBroker {
    declare_entered: Arc<Notify>,
    allow_declare_finish: Arc<Notify>,
    withdrawn: Arc<std::sync::Mutex<Vec<String>>>,
    update_called: Arc<AtomicBool>,
    close_called: Arc<AtomicBool>,
    wait_called: Arc<AtomicBool>,
}

impl TrackingBroker {
    fn new() -> Self {
        Self {
            declare_entered: Arc::new(Notify::new()),
            allow_declare_finish: Arc::new(Notify::new()),
            withdrawn: Arc::new(std::sync::Mutex::new(Vec::new())),
            update_called: Arc::new(AtomicBool::new(false)),
            close_called: Arc::new(AtomicBool::new(false)),
            wait_called: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl UiBrokerBackend for TrackingBroker {
    async fn show(
        &self,
        _scope: &AbiExecutionScope,
        extension_id: &str,
        request: ExtensionUiRequest,
        _cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError> {
        Ok(ExtensionUiHandle {
            request_id: "req-1".to_string(),
            extension: extension_id.to_string(),
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), ServiceError> {
        self.update_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn close(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), ServiceError> {
        self.close_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn wait(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &ExtensionUiHandle,
        _cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError> {
        self.wait_called.store(true, Ordering::SeqCst);
        Ok(ExtensionUiResponse {
            action: loom_ui_contract::ExtensionUiAction::Submitted,
            action_id: None,
            values: Default::default(),
        })
    }

    async fn declare_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        self.declare_entered.notify_one();
        self.allow_declare_finish.notified().await;
        Ok(())
    }

    async fn withdraw_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        uri: &str,
    ) -> Result<(), ServiceError> {
        self.withdrawn.lock().unwrap().push(uri.to_string());
        Ok(())
    }

    async fn send_resource_message(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _generation: u64,
        _uri: &str,
        _message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        Ok(())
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
async fn ui_handler_rejects_cross_extension_and_cross_generation_handles() {
    let broker = Arc::new(TrackingBroker::new());
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(broker.clone());
    let router = ScopedServiceRouter::new();
    router.register_service(ui);

    let mut grants = HashMap::new();
    grants.insert(
        "ext-a".to_string(),
        BTreeSet::from([UI_REQUEST.to_string()]),
    );
    grants.insert(
        "ext-b".to_string(),
        BTreeSet::from([UI_REQUEST.to_string()]),
    );
    router.sync_generation(1, grants.clone());

    let foreign_ext_handle = ExtensionUiHandle {
        request_id: "req-1".to_string(),
        extension: "ext-a".to_string(),
        generation: 1,
    };
    for method in ["update", "close", "wait"] {
        let params = match method {
            "update" => json!({ "handle": foreign_ext_handle, "document": sample_doc() }),
            "close" => json!({ "handle": foreign_ext_handle, "reason": "spoof" }),
            _ => json!({ "handle": foreign_ext_handle }),
        };
        let err = router
            .invoke(ServiceCall::new(
                "ext-b",
                1,
                AbiExecutionScope::root("s1"),
                CancellationToken::new(),
                SERVICE_UI,
                method,
                params,
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::OwnershipViolation(_)),
            "method={method} err={err:?}"
        );
    }

    // Same extension with a stale handle generation is also rejected.
    let stale_handle = ExtensionUiHandle {
        request_id: "req-1".to_string(),
        extension: "ext-a".to_string(),
        generation: 0,
    };
    for method in ["update", "close", "wait"] {
        let params = match method {
            "update" => json!({ "handle": stale_handle, "document": sample_doc() }),
            "close" => json!({ "handle": stale_handle, "reason": "stale" }),
            _ => json!({ "handle": stale_handle }),
        };
        let err = router
            .invoke(ServiceCall::new(
                "ext-a",
                1,
                AbiExecutionScope::root("s1"),
                CancellationToken::new(),
                SERVICE_UI,
                method,
                params,
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ServiceError::OwnershipViolation(_)),
            "method={method} err={err:?}"
        );
    }

    assert!(!broker.update_called.load(Ordering::SeqCst));
    assert!(!broker.close_called.load(Ordering::SeqCst));
    assert!(!broker.wait_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn declare_resource_rejects_and_withdraws_when_generation_commits_mid_flight() {
    let broker = Arc::new(TrackingBroker::new());
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(broker.clone());
    ui.commit_generation(1);

    let router = ScopedServiceRouter::new();
    router.register_service(Arc::clone(&ui) as Arc<dyn loom_ext::abi::ServiceHandler>);
    let mut grants = HashMap::new();
    grants.insert(
        "ext-a".to_string(),
        BTreeSet::from([loom_ext::abi::UI_RESOURCE.to_string()]),
    );
    router.sync_generation(1, grants);

    let declare_task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            loom_ext::abi::ServiceHandler::invoke(
                ui.as_ref(),
                ServiceCall::new(
                    "ext-a",
                    1,
                    AbiExecutionScope::root("s1"),
                    CancellationToken::new(),
                    SERVICE_UI,
                    "declare_resource",
                    json!({
                        "uri": "ui://ext-a/panel",
                        "extension": "ext-a",
                        "fallback_text": "panel",
                    }),
                ),
            )
            .await
        }
    });

    broker.declare_entered.notified().await;
    // Commit generation 2 while generation 1's broker declare is suspended.
    ui.commit_generation(2);
    broker.allow_declare_finish.notify_one();

    let err = declare_task.await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            ServiceError::StaleGeneration {
                expected: 2,
                actual: 1
            }
        ),
        "expected StaleGeneration, got {err:?}"
    );
    assert!(ui.resources_for_session("s1").is_empty());
    assert_eq!(
        *broker.withdrawn.lock().unwrap(),
        vec!["ui://ext-a/panel".to_string()]
    );
}

#[tokio::test]
async fn declare_resource_stale_rollback_preserves_newer_generation_live_resource() {
    struct GatedFirstBroker {
        first_entered: Arc<Notify>,
        allow_first_finish: Arc<Notify>,
        first_seen: AtomicBool,
        withdrawn: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl UiBrokerBackend for GatedFirstBroker {
        async fn show(
            &self,
            _scope: &AbiExecutionScope,
            extension_id: &str,
            request: ExtensionUiRequest,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiHandle, ServiceError> {
            Ok(ExtensionUiHandle {
                request_id: "req-1".to_string(),
                extension: extension_id.to_string(),
                generation: request.generation,
            })
        }
        async fn update(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _document: UiDocument,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn close(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _reason: Option<String>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn wait(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiResponse, ServiceError> {
            Ok(ExtensionUiResponse {
                action: loom_ui_contract::ExtensionUiAction::Submitted,
                action_id: None,
                values: Default::default(),
            })
        }
        async fn declare_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _declaration: UiResourceDeclaration,
        ) -> Result<(), ServiceError> {
            if !self.first_seen.swap(true, Ordering::SeqCst) {
                self.first_entered.notify_one();
                self.allow_first_finish.notified().await;
            }
            Ok(())
        }
        async fn withdraw_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            uri: &str,
        ) -> Result<(), ServiceError> {
            self.withdrawn.lock().unwrap().push(uri.to_string());
            Ok(())
        }
    }

    let broker = Arc::new(GatedFirstBroker {
        first_entered: Arc::new(Notify::new()),
        allow_first_finish: Arc::new(Notify::new()),
        first_seen: AtomicBool::new(false),
        withdrawn: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(Arc::clone(&broker) as Arc<dyn UiBrokerBackend>);
    ui.commit_generation(1);

    let gen1_task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            loom_ext::abi::ServiceHandler::invoke(
                ui.as_ref(),
                ServiceCall::new(
                    "ext-a",
                    1,
                    AbiExecutionScope::root("s1"),
                    CancellationToken::new(),
                    SERVICE_UI,
                    "declare_resource",
                    json!({
                        "uri": "ui://ext-a/panel",
                        "extension": "ext-a",
                        "fallback_text": "gen1",
                    }),
                ),
            )
            .await
        }
    });

    broker.first_entered.notified().await;
    // Commit generation 2 and declare the same URI under generation 2 before gen 1 resumes.
    ui.commit_generation(2);
    loom_ext::abi::ServiceHandler::invoke(
        ui.as_ref(),
        ServiceCall::new(
            "ext-a",
            2,
            AbiExecutionScope::root("s1"),
            CancellationToken::new(),
            SERVICE_UI,
            "declare_resource",
            json!({
                "uri": "ui://ext-a/panel",
                "extension": "ext-a",
                "fallback_text": "gen2",
            }),
        ),
    )
    .await
    .expect("gen 2 declare should succeed");

    broker.allow_first_finish.notify_one();
    let err = gen1_task.await.unwrap().unwrap_err();
    assert!(matches!(
        err,
        ServiceError::StaleGeneration {
            expected: 2,
            actual: 1
        }
    ));
    // Gen 1's rollback must NOT withdraw Gen 2's live resource from the broker.
    assert!(
        broker.withdrawn.lock().unwrap().is_empty(),
        "stale rollback withdrew gen 2 resource: {:?}",
        broker.withdrawn.lock().unwrap()
    );
    let live = ui.resources_for_session("s1");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].fallback_text, "gen2");
}

#[tokio::test]
async fn declare_resource_post_await_validation_failure_withdraws_from_broker() {
    struct GatedOverflowBroker {
        gate_uri: String,
        entered: Arc<Notify>,
        allow_finish: Arc<Notify>,
        withdrawn: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl UiBrokerBackend for GatedOverflowBroker {
        async fn show(
            &self,
            _scope: &AbiExecutionScope,
            extension_id: &str,
            request: ExtensionUiRequest,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiHandle, ServiceError> {
            Ok(ExtensionUiHandle {
                request_id: "req-1".to_string(),
                extension: extension_id.to_string(),
                generation: request.generation,
            })
        }
        async fn update(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _document: UiDocument,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn close(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _reason: Option<String>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn wait(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiResponse, ServiceError> {
            Ok(ExtensionUiResponse {
                action: loom_ui_contract::ExtensionUiAction::Submitted,
                action_id: None,
                values: Default::default(),
            })
        }
        async fn declare_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            declaration: UiResourceDeclaration,
        ) -> Result<(), ServiceError> {
            if declaration.uri == self.gate_uri {
                self.entered.notify_one();
                self.allow_finish.notified().await;
            }
            Ok(())
        }
        async fn withdraw_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            uri: &str,
        ) -> Result<(), ServiceError> {
            self.withdrawn.lock().unwrap().push(uri.to_string());
            Ok(())
        }
    }

    let broker = Arc::new(GatedOverflowBroker {
        gate_uri: "ui://ext-a/overflow".to_string(),
        entered: Arc::new(Notify::new()),
        allow_finish: Arc::new(Notify::new()),
        withdrawn: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(Arc::clone(&broker) as Arc<dyn UiBrokerBackend>);
    ui.commit_generation(1);

    // Fill up to MAX_UI_RESOURCES - 1.
    for idx in 0..(loom_ui_contract::MAX_UI_RESOURCES - 1) {
        loom_ext::abi::ServiceHandler::invoke(
            ui.as_ref(),
            ServiceCall::new(
                "ext-a",
                1,
                AbiExecutionScope::root("s1"),
                CancellationToken::new(),
                SERVICE_UI,
                "declare_resource",
                json!({
                    "uri": format!("ui://ext-a/r{idx}"),
                    "extension": "ext-a",
                    "fallback_text": "ok",
                }),
            ),
        )
        .await
        .expect("pre-fill declare should succeed");
    }

    // Start gated declare that passes pre-check at MAX_UI_RESOURCES - 1.
    let overflow_task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            loom_ext::abi::ServiceHandler::invoke(
                ui.as_ref(),
                ServiceCall::new(
                    "ext-a",
                    1,
                    AbiExecutionScope::root("s1"),
                    CancellationToken::new(),
                    SERVICE_UI,
                    "declare_resource",
                    json!({
                        "uri": "ui://ext-a/overflow",
                        "extension": "ext-a",
                        "fallback_text": "overflow",
                    }),
                ),
            )
            .await
        }
    });

    broker.entered.notified().await;
    // Fill the final slot before overflow_task resumes.
    loom_ext::abi::ServiceHandler::invoke(
        ui.as_ref(),
        ServiceCall::new(
            "ext-a",
            1,
            AbiExecutionScope::root("s1"),
            CancellationToken::new(),
            SERVICE_UI,
            "declare_resource",
            json!({
                "uri": "ui://ext-a/last",
                "extension": "ext-a",
                "fallback_text": "last",
            }),
        ),
    )
    .await
    .expect("final slot declare should succeed");

    broker.allow_finish.notify_one();
    let err = overflow_task.await.unwrap().unwrap_err();
    assert!(
        matches!(err, ServiceError::InvalidParams(_)),
        "expected InvalidParams on overflow, got {err:?}"
    );
    assert_eq!(
        *broker.withdrawn.lock().unwrap(),
        vec!["ui://ext-a/overflow".to_string()],
        "post-await validation failure must withdraw leaked resource from broker"
    );
    assert_eq!(
        ui.resources_for_session("s1").len(),
        loom_ui_contract::MAX_UI_RESOURCES
    );
}

#[tokio::test]
async fn apply_broker_plan_withdraws_orphaned_resource_on_stale_generation() {
    let broker = Arc::new(TrackingBroker::new());
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(Arc::clone(&broker) as Arc<dyn UiBrokerBackend>);

    let scope = AbiExecutionScope::root("s-plan-stale");
    ui.stage_generation(1);
    loom_ext::abi::ServiceHandler::invoke(
        ui.as_ref(),
        ServiceCall::new(
            "ext-a",
            1,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "declare_resource",
            json!({
                "uri": "ui://ext-a/staged",
                "extension": "ext-a",
                "fallback_text": "staged",
            }),
        ),
    )
    .await
    .expect("staging resource should succeed");

    let plan = ui.commit_generation_store(1);
    assert_eq!(ui.active_generation(), 1);

    let apply_task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            ui.apply_broker_plan(plan).await;
        }
    });

    broker.declare_entered.notified().await;
    // Advance active generation while generation 1's broker declaration is in flight.
    ui.commit_generation(2);
    broker.allow_declare_finish.notify_one();
    apply_task.await.unwrap();

    assert!(ui.resources_for_session("s-plan-stale").is_empty());
    assert_eq!(
        *broker.withdrawn.lock().unwrap(),
        vec!["ui://ext-a/staged".to_string()],
        "apply_broker_plan must withdraw broker-declared resource rejected for stale generation"
    );
}

#[tokio::test]
async fn apply_broker_plan_withdraws_orphaned_resource_on_post_await_validation_failure() {
    let broker = Arc::new(TrackingBroker::new());
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(Arc::clone(&broker) as Arc<dyn UiBrokerBackend>);

    let scope = AbiExecutionScope::root("s-plan-overflow");
    ui.stage_generation(1);
    loom_ext::abi::ServiceHandler::invoke(
        ui.as_ref(),
        ServiceCall::new(
            "ext-a",
            1,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "declare_resource",
            json!({
                "uri": "ui://ext-a/overflow",
                "extension": "ext-a",
                "fallback_text": "overflow",
            }),
        ),
    )
    .await
    .expect("staging overflow resource should succeed");

    let plan = ui.commit_generation_store(1);
    let apply_task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            ui.apply_broker_plan(plan).await;
        }
    });

    broker.declare_entered.notified().await;

    // Switch broker to non-blocking so we can fill MAX_UI_RESOURCES before apply_task resumes.
    struct ImmediateBroker;
    #[async_trait]
    impl UiBrokerBackend for ImmediateBroker {
        async fn show(
            &self,
            _scope: &AbiExecutionScope,
            extension_id: &str,
            request: ExtensionUiRequest,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiHandle, ServiceError> {
            Ok(ExtensionUiHandle {
                request_id: "r".to_string(),
                extension: extension_id.to_string(),
                generation: request.generation,
            })
        }
        async fn update(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _document: UiDocument,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn close(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _reason: Option<String>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn wait(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiResponse, ServiceError> {
            Ok(ExtensionUiResponse {
                action: loom_ui_contract::ExtensionUiAction::Submitted,
                action_id: None,
                values: Default::default(),
            })
        }
        async fn declare_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _declaration: UiResourceDeclaration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn withdraw_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _uri: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }
    ui.set_broker(Arc::new(ImmediateBroker));
    for i in 0..loom_ui_contract::MAX_UI_RESOURCES {
        loom_ext::abi::ServiceHandler::invoke(
            ui.as_ref(),
            ServiceCall::new(
                "ext-a",
                1,
                scope.clone(),
                CancellationToken::new(),
                SERVICE_UI,
                "declare_resource",
                json!({
                    "uri": format!("ui://ext-a/r{i}"),
                    "extension": "ext-a",
                    "fallback_text": format!("r{i}"),
                }),
            ),
        )
        .await
        .expect("fill declare should succeed");
    }

    broker.allow_declare_finish.notify_one();
    apply_task.await.unwrap();

    assert_eq!(
        *broker.withdrawn.lock().unwrap(),
        vec!["ui://ext-a/overflow".to_string()],
        "apply_broker_plan must withdraw resource rejected by post-await validation"
    );
    assert_eq!(
        ui.resources_for_session("s-plan-overflow").len(),
        loom_ui_contract::MAX_UI_RESOURCES
    );
}
