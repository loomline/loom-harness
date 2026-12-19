use std::collections::BTreeMap;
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

struct RecordingDescriptorSink {
    descriptors: Mutex<Vec<(String, Generation, UiDescriptor)>>,
    removed: Mutex<Vec<(String, Generation, String)>>,
    render: Mutex<Vec<(String, Generation, UiRenderDescriptor)>>,
    render_removed: Mutex<Vec<(String, Generation, UiRenderKind, String)>>,
    cleared: Mutex<Vec<(String, Generation)>>,
    fail: Mutex<Option<LoomError>>,
}

impl RecordingDescriptorSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            descriptors: Mutex::new(Vec::new()),
            removed: Mutex::new(Vec::new()),
            render: Mutex::new(Vec::new()),
            render_removed: Mutex::new(Vec::new()),
            cleared: Mutex::new(Vec::new()),
            fail: Mutex::new(None),
        })
    }

    fn check(&self) -> Result<(), LoomError> {
        if let Some(error) = self.fail.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(())
    }
}

impl UiDescriptorSink for RecordingDescriptorSink {
    fn set_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiDescriptor,
    ) -> Result<(), LoomError> {
        self.check()?;
        self.descriptors
            .lock()
            .unwrap()
            .push((extension.to_string(), generation, descriptor));
        Ok(())
    }

    fn remove_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        id: &str,
    ) -> Result<bool, LoomError> {
        self.check()?;
        self.removed
            .lock()
            .unwrap()
            .push((extension.to_string(), generation, id.to_string()));
        Ok(true)
    }

    fn set_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError> {
        self.check()?;
        self.render
            .lock()
            .unwrap()
            .push((extension.to_string(), generation, descriptor));
        Ok(())
    }

    fn remove_render_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, LoomError> {
        self.check()?;
        self.render_removed.lock().unwrap().push((
            extension.to_string(),
            generation,
            kind,
            custom_type.to_string(),
        ));
        Ok(false)
    }

    fn clear(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.check()?;
        self.cleared
            .lock()
            .unwrap()
            .push((extension.to_string(), generation));
        Ok(())
    }
}

fn sink_context(
    requires: &[&str],
    sink: Option<Arc<dyn UiDescriptorSink>>,
) -> (Arc<GenerationClock>, ExtensionContext) {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let manifest = manifest_with_requires("ext", requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::standard()).unwrap();
    let context = ExtensionContext::new(
        ExtensionId::new("ext"),
        Generation::new(1),
        grant,
        Arc::clone(&clock),
    );
    let context = match sink {
        Some(sink) => context.with_ui_descriptor_sink(sink),
        None => context,
    };
    (clock, context)
}

#[test]
fn context_stamps_validates_and_delegates_descriptor_operations() {
    let sink = RecordingDescriptorSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let (_, context) = sink_context(&[UI_REQUEST], Some(sink_dyn));

    let mut spoofed = descriptor();
    spoofed.extension = "other".to_string();
    context.set_ui_descriptor(spoofed).unwrap();
    let recorded = sink.descriptors.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "ext");
    assert_eq!(recorded[0].1, Generation::new(1));
    assert_eq!(recorded[0].2.extension, "ext");

    let mut invalid = descriptor();
    invalid.progress = Some(UiDescriptorProgress {
        current: 3,
        total: Some(2),
    });
    let error = context.set_ui_descriptor(invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.details.unwrap()["reason"],
        REASON_INVALID_UI_DESCRIPTOR
    );
    assert_eq!(sink.descriptors.lock().unwrap().len(), 1);

    assert!(context.remove_ui_descriptor("goal").unwrap());
    assert_eq!(
        sink.removed.lock().unwrap().as_slice(),
        &[("ext".to_string(), Generation::new(1), "goal".to_string())]
    );
    let error = context.remove_ui_descriptor("").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(sink.removed.lock().unwrap().len(), 1);

    let mut render = render_descriptor();
    render.extension = "spoofed".to_string();
    context.set_ui_render_descriptor(render).unwrap();
    let render_recorded = sink.render.lock().unwrap().clone();
    assert_eq!(render_recorded.len(), 1);
    assert_eq!(render_recorded[0].0, "ext");
    assert_eq!(render_recorded[0].2.extension, "ext");

    let mut invalid_render = render_descriptor();
    invalid_render.fallback_text = String::new();
    let error = context
        .set_ui_render_descriptor(invalid_render)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(sink.render.lock().unwrap().len(), 1);

    assert!(
        !context
            .remove_ui_render_descriptor(UiRenderKind::Message, "card")
            .unwrap()
    );
    assert_eq!(
        sink.render_removed.lock().unwrap().as_slice(),
        &[(
            "ext".to_string(),
            Generation::new(1),
            UiRenderKind::Message,
            "card".to_string()
        )]
    );
    assert!(
        context
            .remove_ui_render_descriptor(UiRenderKind::Message, "bad type")
            .is_err()
    );

    context.clear_ui_descriptors().unwrap();
    assert_eq!(
        sink.cleared.lock().unwrap().as_slice(),
        &[("ext".to_string(), Generation::new(1))]
    );
}

#[test]
fn context_descriptor_operations_fail_closed_on_capability_staleness_and_sink() {
    let sink = RecordingDescriptorSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let (_, no_capability) = sink_context(&[], Some(sink_dyn));
    for error in [
        no_capability.set_ui_descriptor(descriptor()).unwrap_err(),
        no_capability.remove_ui_descriptor("goal").unwrap_err(),
        no_capability
            .set_ui_render_descriptor(render_descriptor())
            .unwrap_err(),
        no_capability
            .remove_ui_render_descriptor(UiRenderKind::Message, "card")
            .unwrap_err(),
        no_capability.clear_ui_descriptors().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains("ui:request"), "{}", error.message);
    }
    assert!(sink.descriptors.lock().unwrap().is_empty());
    assert!(sink.cleared.lock().unwrap().is_empty());

    let (clock, stale_context) = sink_context(&[UI_REQUEST], Some(sink.clone()));
    let _next = clock.begin_generation();
    for error in [
        stale_context.set_ui_descriptor(descriptor()).unwrap_err(),
        stale_context.remove_ui_descriptor("goal").unwrap_err(),
        stale_context
            .set_ui_render_descriptor(render_descriptor())
            .unwrap_err(),
        stale_context
            .remove_ui_render_descriptor(UiRenderKind::Message, "card")
            .unwrap_err(),
        stale_context.clear_ui_descriptors().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
    assert!(sink.descriptors.lock().unwrap().is_empty());

    let (_, no_sink) = sink_context(&[UI_REQUEST], None);
    for error in [
        no_sink.set_ui_descriptor(descriptor()).unwrap_err(),
        no_sink.remove_ui_descriptor("goal").unwrap_err(),
        no_sink
            .set_ui_render_descriptor(render_descriptor())
            .unwrap_err(),
        no_sink
            .remove_ui_render_descriptor(UiRenderKind::Message, "card")
            .unwrap_err(),
        no_sink.clear_ui_descriptors().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("no UI descriptor sink"),
            "{}",
            error.message
        );
    }

    let failing_sink = RecordingDescriptorSink::new();
    *failing_sink.fail.lock().unwrap() = Some(LoomError::new(ErrorKind::Internal, "sink down"));
    let failing_dyn: Arc<dyn UiDescriptorSink> = failing_sink;
    let (_, failing) = sink_context(&[UI_REQUEST], Some(failing_dyn));
    let error = failing.set_ui_descriptor(descriptor()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("sink down"));
}

#[test]
fn scoped_context_keeps_owner_and_sink_identity() {
    let sink = RecordingDescriptorSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let (_, context) = sink_context(&[UI_REQUEST], Some(sink_dyn));
    let scope = ExecutionScope {
        session_id: "sess".to_string(),
        agent_id: "agent".to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: None,
        trigger: None,
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    };
    let scoped = context.scoped(scope);
    assert_eq!(scoped.extension_id(), context.extension_id());
    assert_eq!(scoped.generation(), context.generation());
    assert!(scoped.ui_descriptor_sink().is_some());
    scoped.set_ui_descriptor(descriptor()).unwrap();
    let recorded = sink.descriptors.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "ext");
    assert_eq!(recorded[0].2.extension, "ext");
    assert!(format!("{scoped:?}").contains("has_ui_descriptor_sink: true"));
}

#[test]
fn extension_host_attaches_descriptor_sink_to_builder_contexts() {
    let sink = RecordingDescriptorSink::new();
    let sink_dyn: Arc<dyn UiDescriptorSink> = sink.clone();
    let host = ExtensionHost::new(HostCapabilities::standard()).with_ui_descriptor_sink(sink_dyn);
    assert!(host.ui_descriptor_sink().is_some());
    assert!(format!("{host:?}").contains("has_ui_descriptor_sink: true"));
    let mut builder = host.begin_generation();
    let api = builder
        .begin_extension("ext", manifest_with_requires("ext", &[UI_REQUEST]))
        .unwrap();
    assert!(api.context().ui_descriptor_sink().is_some());
    api.context().set_ui_descriptor(descriptor()).unwrap();
    api.context().clear_ui_descriptors().unwrap();
    let snapshot = builder.finish();
    host.publish(snapshot).unwrap();
    let recorded = sink.descriptors.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "ext");
    assert_eq!(sink.cleared.lock().unwrap().len(), 1);
}
