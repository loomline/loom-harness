use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_client::{AppClient, ClientConfig, ClientError, ClientEvent, connect_stream};
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, ExtensionUiBroker, ExtensionUiRequest,
    ServerConfig, SessionBackend, SessionOwnershipRegistry, SteerSink, serve,
};
use loom_artifacts::FileBlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker,
};
use loom_protocol::ui::{
    ExtensionUiAction, ExtensionUiResponse, UiAction, UiActionStyle, UiDocument, UiNode,
};
use loom_protocol::ui_descriptors::{
    REASON_INVALID_UI_RESOURCE, UiCspPolicy, UiResourceDeclaration, UiResourceMessage,
};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tokio::time::timeout;

struct DummySteer;
impl SteerSink for DummySteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

struct ResourceBackend {
    session_id: String,
    store: Arc<FileSessionStore>,
    broker: Arc<Mutex<Option<Arc<dyn ExtensionUiBroker>>>>,
    resource: UiResourceDeclaration,
    rpc_calls: Arc<Mutex<Vec<(String, Value)>>>,
    handled_messages: Arc<Mutex<Vec<(String, UiResourceMessage)>>>,
}

#[async_trait]
impl SessionBackend for ResourceBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        None
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn extension_facet(&self) -> Option<&dyn loom_app_server::ExtensionFacet> {
        Some(self)
    }

    fn extension_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ExtensionFacet> {
        Some(self)
    }

    fn ui_facet(&self) -> Option<&dyn loom_app_server::UiFacet> {
        Some(self)
    }

    fn ui_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::UiFacet> {
        Some(self)
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(DummySteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[async_trait]
impl loom_app_server::UiFacet for ResourceBackend {
    fn set_extension_ui_broker(&mut self, broker: Option<Arc<dyn ExtensionUiBroker>>) {
        *self.broker.lock().unwrap() = broker;
    }

    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        vec![self.resource.clone()]
    }

    async fn handle_ui_resource_message(
        &mut self,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(bool, Option<UiResourceMessage>), LoomError> {
        self.handled_messages
            .lock()
            .unwrap()
            .push((uri.to_string(), message.clone()));
        let response = message
            .id
            .map(|id| UiResourceMessage::result(id, json!({ "handled": true })));
        Ok((true, response))
    }
}

#[async_trait]
impl loom_app_server::ExtensionFacet for ResourceBackend {
    async fn call_extension_rpc(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, LoomError> {
        self.rpc_calls
            .lock()
            .unwrap()
            .push((method.to_string(), params.clone()));
        if method == "ext/owner-ext/ping" {
            return Ok(json!({ "pong": params["value"] }));
        }
        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unexpected rpc: {method}"),
        ))
    }
}

async fn connect_client(
    blob_store: Arc<FileBlobStore>,
    ownership: Arc<SessionOwnershipRegistry>,
    factory: BackendFactory,
    client_config: ClientConfig,
) -> (AppClient, loom_app_client::EventStream) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let config = ServerConfig::new(blob_store)
        .with_ownership(ownership)
        .with_capabilities(BackendCapabilities::default());
    tokio::spawn(async move {
        let _ = serve(read, write, config, factory).await;
    });
    connect_stream(client_io, client_config)
        .await
        .expect("connect")
}

#[tokio::test]
async fn bidirectional_resource_message_filters_by_ui_resources_and_rejects_cross_extension() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FileSessionStore::new(temp.path().join("sessions")));
    let blobs = Arc::new(FileBlobStore::for_dir(temp.path().join("blobs")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let resource = UiResourceDeclaration {
        uri: "ui://owner-ext/panel".to_string(),
        extension: "owner-ext".to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: None,
        csp: UiCspPolicy::default(),
        permissions: Vec::new(),
    };
    let rpc_calls = Arc::new(Mutex::new(Vec::new()));
    let handled_messages = Arc::new(Mutex::new(Vec::new()));
    let broker_slot: Arc<Mutex<Option<Arc<dyn ExtensionUiBroker>>>> = Arc::new(Mutex::new(None));

    let factory: BackendFactory = {
        let store = Arc::clone(&store);
        let resource = resource.clone();
        let rpc_calls = Arc::clone(&rpc_calls);
        let handled_messages = Arc::clone(&handled_messages);
        let broker_slot = Arc::clone(&broker_slot);
        Arc::new(move |req: BackendRequest| {
            let session_id = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(ResourceBackend {
                session_id,
                store: Arc::clone(&store),
                broker: Arc::clone(&broker_slot),
                resource: resource.clone(),
                rpc_calls: Arc::clone(&rpc_calls),
                handled_messages: Arc::clone(&handled_messages),
            }))
        })
    };

    let (client_res, mut events_res) = connect_client(
        Arc::clone(&blobs),
        Arc::clone(&ownership),
        Arc::clone(&factory),
        ClientConfig::new("test-client", "0.1.0")
            .with_rich_ui(true)
            .with_ui_resources(true),
    )
    .await;
    client_res.initialize().await.expect("init rich client");

    let (client_plain, mut events_plain) = connect_client(
        Arc::clone(&blobs),
        Arc::clone(&ownership),
        Arc::clone(&factory),
        ClientConfig::new("test-client", "0.1.0")
            .with_rich_ui(true)
            .with_ui_resources(false),
    )
    .await;
    client_plain.initialize().await.expect("init plain client");

    let session_id = client_res.session_create(None).await.unwrap().session_id;
    let _ = client_res
        .session_subscribe(&session_id, None)
        .await
        .unwrap();
    let _ = client_plain
        .session_subscribe(&session_id, None)
        .await
        .unwrap();

    let broker = broker_slot
        .lock()
        .unwrap()
        .clone()
        .expect("broker installed");
    broker
        .declare_ui_resource(resource.clone())
        .await
        .expect("declare resource");

    // Client -> Server: same-extension ext/<owner>/* succeeds and returns result.
    let ok_res = client_res
        .extension_ui_resource_message(
            &session_id,
            "ui://owner-ext/panel",
            UiResourceMessage::request(1, "ext/owner-ext/ping", Some(json!({ "value": 7 }))),
        )
        .await
        .expect("same-extension call succeeds");
    assert!(ok_res.delivered);
    assert_eq!(
        ok_res.response,
        Some(UiResourceMessage::result(json!(1), json!({ "pong": 7 })))
    );

    // Client -> Server: cross-extension ext/<other>/* is strictly rejected.
    let cross_err = client_res
        .extension_ui_resource_message(
            &session_id,
            "ui://owner-ext/panel",
            UiResourceMessage::request(2, "ext/other-ext/steal", Some(json!({}))),
        )
        .await
        .expect_err("cross-extension call must fail");
    match cross_err {
        ClientError::Rpc(rpc) => {
            assert_eq!(
                rpc.data
                    .as_ref()
                    .and_then(|d| d.details.as_ref())
                    .and_then(|det| det.get("reason"))
                    .and_then(Value::as_str),
                Some(REASON_INVALID_UI_RESOURCE)
            );
        }
        other => panic!("expected RPC error, got {other:?}"),
    }
    assert_eq!(rpc_calls.lock().unwrap().len(), 1);

    // Client -> Server: standard ui/initialize reaches backend handler.
    let init_res = client_res
        .extension_ui_resource_message(
            &session_id,
            "ui://owner-ext/panel",
            UiResourceMessage::request(3, "ui/initialize", Some(json!({}))),
        )
        .await
        .expect("ui/initialize succeeds");
    assert!(init_res.delivered);
    assert_eq!(handled_messages.lock().unwrap().len(), 1);

    // Server -> Client: notification delivered ONLY to client_res (ui_resources=true).
    let outbound =
        UiResourceMessage::notification("ui/notifications/refresh", Some(json!({ "tick": 1 })));
    broker
        .send_ui_resource_message("owner-ext", "ui://owner-ext/panel", outbound.clone())
        .await
        .expect("send resource notification");

    let got_res = timeout(Duration::from_secs(2), async {
        loop {
            match events_res.recv().await.expect("event") {
                ClientEvent::ExtensionUiResourceMessage(params) => break params,
                _ => continue,
            }
        }
    })
    .await
    .expect("ui_resources client must receive notification");
    assert_eq!(got_res.session_id, session_id);
    assert_eq!(got_res.uri, "ui://owner-ext/panel");
    assert_eq!(got_res.message, outbound);

    let plain_got = timeout(Duration::from_millis(200), async {
        loop {
            match events_plain.recv().await {
                Some(ClientEvent::ExtensionUiResourceMessage(params)) => break Some(params),
                Some(_) => continue,
                None => break None,
            }
        }
    })
    .await;
    assert!(
        plain_got.is_err(),
        "plain client without ui_resources must not receive resource message, got {plain_got:?}"
    );
}

#[tokio::test]
async fn resolve_validates_action_id_and_multi_select_against_document() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(FileSessionStore::new(temp.path().join("sessions")));
    let blobs = Arc::new(FileBlobStore::for_dir(temp.path().join("blobs")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let broker_slot: Arc<Mutex<Option<Arc<dyn ExtensionUiBroker>>>> = Arc::new(Mutex::new(None));
    let factory: BackendFactory = {
        let store = Arc::clone(&store);
        let broker_slot = Arc::clone(&broker_slot);
        Arc::new(move |req: BackendRequest| {
            let session_id = match req.session_id {
                Some(id) => id,
                None => store.create()?.id,
            };
            Ok(Box::new(ResourceBackend {
                session_id,
                store: Arc::clone(&store),
                broker: Arc::clone(&broker_slot),
                resource: UiResourceDeclaration {
                    uri: "ui://owner-ext/panel".to_string(),
                    extension: "owner-ext".to_string(),
                    title: None,
                    fallback_text: "fallback".to_string(),
                    structured_content: None,
                    csp: UiCspPolicy::default(),
                    permissions: Vec::new(),
                },
                rpc_calls: Arc::new(Mutex::new(Vec::new())),
                handled_messages: Arc::new(Mutex::new(Vec::new())),
            }))
        })
    };

    let (client, _events) = connect_client(
        blobs,
        ownership,
        factory,
        ClientConfig::new("test-client", "0.1.0").with_extension_ui(true),
    )
    .await;
    client.initialize().await.unwrap();
    let session_id = client.session_create(None).await.unwrap().session_id;
    let _ = client.session_subscribe(&session_id, None).await.unwrap();
    let broker = broker_slot.lock().unwrap().clone().unwrap();

    let handle = broker
        .show(ExtensionUiRequest {
            session_id: session_id.clone(),
            extension: "owner-ext".to_string(),
            generation: 1,
            document: UiDocument {
                title: Some("Deploy".to_string()),
                body: vec![UiNode::MultiSelect {
                    id: "regions".to_string(),
                    label: "Regions".to_string(),
                    options: vec!["us".into(), "eu".into()],
                    default: vec!["us".into()],
                }],
                actions: vec![UiAction {
                    id: "ship".to_string(),
                    label: "Ship".to_string(),
                    style: UiActionStyle::Primary,
                }],
            },
        })
        .await
        .unwrap();

    let mut good_values = BTreeMap::new();
    good_values.insert("regions".to_string(), json!(["us", "eu"]));
    assert!(
        client
            .extension_ui_resolve_with_action_id(
                &session_id,
                &handle.request_id,
                ExtensionUiAction::Submitted,
                Some("wrong".to_string()),
                good_values.clone(),
            )
            .await
            .is_err()
    );

    let mut bad_values = BTreeMap::new();
    bad_values.insert("regions".to_string(), json!(["ap"]));
    assert!(
        client
            .extension_ui_resolve_with_action_id(
                &session_id,
                &handle.request_id,
                ExtensionUiAction::Submitted,
                Some("ship".to_string()),
                bad_values,
            )
            .await
            .is_err()
    );

    let wait_task = tokio::spawn({
        let broker = Arc::clone(&broker);
        let handle = handle.clone();
        async move { broker.wait(&handle).await }
    });
    let resolved = client
        .extension_ui_resolve_with_action_id(
            &session_id,
            &handle.request_id,
            ExtensionUiAction::Submitted,
            Some("ship".to_string()),
            good_values.clone(),
        )
        .await
        .unwrap();
    assert!(resolved.resolved);
    let response = wait_task.await.unwrap().unwrap();
    assert_eq!(
        response,
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            action_id: Some("ship".to_string()),
            values: good_values,
        }
    );
}
