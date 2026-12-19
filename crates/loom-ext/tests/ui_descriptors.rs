use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::*;
use serde_json::json;

mod support;
use support::*;

#[derive(Default)]
struct ResourceLog {
    declared: Vec<UiResourceDeclaration>,
    withdrawn: Vec<String>,
}

struct ResourceBroker {
    log: Mutex<ResourceLog>,
}

impl ResourceBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(ResourceLog::default()),
        })
    }
}

#[async_trait]
impl ExtensionUiBroker for ResourceBroker {
    async fn show(&self, _request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "show unused"))
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "wait unused"))
    }

    async fn declare_resource(&self, declaration: UiResourceDeclaration) -> Result<(), LoomError> {
        self.log.lock().unwrap().declared.push(declaration);
        Ok(())
    }

    async fn withdraw_resource(&self, uri: &str) -> Result<(), LoomError> {
        self.log.lock().unwrap().withdrawn.push(uri.to_string());
        Ok(())
    }
}

struct DefaultBroker;

#[async_trait]
impl ExtensionUiBroker for DefaultBroker {
    async fn show(&self, _request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "show unused"))
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "wait unused"))
    }
}

fn descriptor() -> UiDescriptor {
    UiDescriptor {
        extension: "ext".to_string(),
        id: "goal".to_string(),
        slot: UiSlot::Footer,
        text: "goal active".to_string(),
        title: Some("Goal".to_string()),
        detail: None,
        level: Some(UiDescriptorLevel::Success),
        progress: Some(UiDescriptorProgress {
            current: 1,
            total: Some(2),
        }),
        custom_type: None,
        ephemeral: false,
    }
}

fn render_descriptor() -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "card".to_string(),
        fallback_text: "card fallback".to_string(),
        title: None,
        label: None,
        accent: None,
        structured_content: Some(json!({"rows": [1, 2]})),
    }
}

fn resource() -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: "ui://ext/panel".to_string(),
        extension: "ext".to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: Some(json!({"status": "active"})),
        csp: UiCspPolicy {
            script_src: vec!["https://cdn.example.com".to_string()],
            connect_src: Vec::new(),
            style_src: Vec::new(),
            img_src: Vec::new(),
        },
        permissions: vec![UiResourcePermission::ReadSession],
    }
}

fn resource_context(
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
    broker: Option<Arc<dyn ExtensionUiBroker>>,
) -> ExtensionContext {
    let manifest = manifest_with_requires("ext", requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::standard()).unwrap();
    let context = ExtensionContext::new(ExtensionId::new("ext"), generation, grant, clock);
    match broker {
        Some(broker) => context.with_ui_broker(broker),
        None => context,
    }
}

#[test]
fn descriptor_model_roundtrips_and_validates_bounds() {
    let d = descriptor();
    let value = serde_json::to_value(&d).unwrap();
    assert_eq!(value["slot"], "footer");
    assert_eq!(value["level"], "success");
    assert_eq!(value["progress"], json!({"current": 1, "total": 2}));
    let decoded: UiDescriptor = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(decoded, d);
    validate_ui_descriptor(&d).unwrap();

    let mut unknown = value.clone();
    unknown["extra"] = json!(true);
    assert!(serde_json::from_value::<UiDescriptor>(unknown).is_err());

    let mut empty_fallback = d.clone();
    empty_fallback.text = "   ".to_string();
    let error = validate_ui_descriptor(&empty_fallback).unwrap_err();
    assert_eq!(
        error.details.unwrap()["reason"],
        REASON_INVALID_UI_DESCRIPTOR
    );

    let mut bad_progress = d.clone();
    bad_progress.progress = Some(UiDescriptorProgress {
        current: 3,
        total: Some(2),
    });
    assert!(validate_ui_descriptor(&bad_progress).is_err());

    let duplicate = vec![d.clone(), d.clone()];
    assert!(validate_ui_descriptors(&duplicate).is_err());
    validate_ui_descriptors(&[d]).unwrap();

    let r = render_descriptor();
    validate_ui_render_descriptor(&r).unwrap();
    let mut huge = r.clone();
    huge.structured_content =
        Some(json!({"blob": "x".repeat(MAX_UI_STRUCTURED_CONTENT_BYTES + 1)}));
    assert!(validate_ui_render_descriptor(&huge).is_err());
    let mut no_fallback = r.clone();
    no_fallback.fallback_text = String::new();
    assert!(validate_ui_render_descriptor(&no_fallback).is_err());
    validate_ui_render_descriptors(std::slice::from_ref(&r)).unwrap();
    assert!(validate_ui_render_descriptors(&[r.clone(), r]).is_err());
}

#[test]
fn client_capability_and_resource_validation_fail_closed() {
    let legacy = parse_client_ui_capabilities(Some(&json!({"extension_ui": true}))).unwrap();
    assert_eq!(legacy.slots, UiCapabilitySlot::ALL.into_iter().collect());
    assert!(!legacy.supports_resources());
    let object = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": {
            "slots": ["footer", "render"],
            "rich_ui": true,
            "ui_resources": true,
            "unknown": "ignored"
        }
    })))
    .unwrap();
    assert!(object.supports_slot(UiSlot::Footer));
    assert!(!object.supports_slot(UiSlot::Toast));
    assert!(object.supports_render());
    assert!(object.supports_resources());
    assert!(
        parse_client_ui_capabilities(Some(&json!({"extension_ui": {"slots": ["nope"]}}))).is_err()
    );

    let r = resource();
    validate_ui_resource_declaration(&r).unwrap();
    validate_ui_resources(std::slice::from_ref(&r)).unwrap();
    let mut wrong_authority = r.clone();
    wrong_authority.uri = "ui://other/panel".to_string();
    let error = validate_ui_resource_declaration(&wrong_authority).unwrap_err();
    assert_eq!(error.details.unwrap()["reason"], REASON_INVALID_UI_RESOURCE);
    let mut wildcard = r.clone();
    wildcard.csp.script_src = vec!["*".to_string()];
    assert!(validate_ui_resource_declaration(&wildcard).is_err());

    let message = UiResourceMessage::request(1, "tools/call", Some(json!({"name": "echo"})));
    validate_ui_resource_message(&message).unwrap();
    assert!(
        validate_ui_resource_message(&UiResourceMessage::request(1, "shell/exec", None)).is_err()
    );
}

#[test]
fn ui_resource_capability_is_required_and_broker_defaults_fail_closed() {
    assert!(STANDARD_CAPABILITIES.contains(&UI_RESOURCE));
    futures::executor::block_on(async {
        let broker = ResourceBroker::new();
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let context = resource_context(
            Generation::new(1),
            Arc::new(GenerationClock::new(Generation::new(1))),
            &[UI_REQUEST],
            Some(broker_dyn),
        );
        let error = context.declare_ui_resource(resource()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains("ui:resource"), "{}", error.message);
        assert!(broker.log.lock().unwrap().declared.is_empty());

        let default_context = resource_context(
            Generation::new(1),
            Arc::new(GenerationClock::new(Generation::new(1))),
            &[UI_RESOURCE],
            Some(Arc::new(DefaultBroker)),
        );
        for error in [
            default_context
                .declare_ui_resource(resource())
                .await
                .unwrap_err(),
            default_context
                .withdraw_ui_resource("ui://ext/panel")
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
            assert_eq!(error.details.unwrap()["reason"], REASON_UI_UNSUPPORTED);
        }

        let no_broker = resource_context(
            Generation::new(1),
            Arc::new(GenerationClock::new(Generation::new(1))),
            &[UI_RESOURCE],
            None,
        );
        let error = no_broker.declare_ui_resource(resource()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no UI broker"), "{}", error.message);
    });
}

#[test]
fn extension_context_declares_and_withdraws_owned_resources() {
    futures::executor::block_on(async {
        let broker = ResourceBroker::new();
        let broker_dyn: Arc<dyn ExtensionUiBroker> = broker.clone();
        let clock = Arc::new(GenerationClock::new(Generation::new(2)));
        let context = resource_context(
            Generation::new(2),
            Arc::clone(&clock),
            &[UI_RESOURCE],
            Some(broker_dyn),
        );

        context.declare_ui_resource(resource()).await.unwrap();
        context
            .withdraw_ui_resource("ui://ext/panel")
            .await
            .unwrap();
        assert_eq!(broker.log.lock().unwrap().declared, vec![resource()]);
        assert_eq!(
            broker.log.lock().unwrap().withdrawn,
            vec!["ui://ext/panel".to_string()]
        );

        let mut wrong_extension = resource();
        wrong_extension.extension = "other".to_string();
        wrong_extension.uri = "ui://other/panel".to_string();
        let error = context
            .declare_ui_resource(wrong_extension)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);

        let mut invalid = resource();
        invalid.uri = "https://ext/panel".to_string();
        let error = context.declare_ui_resource(invalid).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert_eq!(error.details.unwrap()["reason"], REASON_INVALID_UI_RESOURCE);

        let _generation3 = clock.begin_generation();
        let error = context.declare_ui_resource(resource()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
        let error = context
            .withdraw_ui_resource("ui://ext/panel")
            .await
            .unwrap_err();
        assert!(error.message.contains("stale extension generation"));
    });
}
