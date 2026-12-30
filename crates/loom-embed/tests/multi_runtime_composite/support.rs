use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEvent, ContentBlock, LoomError, Tool, ToolAnnotations, ToolContext, ToolResult,
};
use loom_embed::{MemoryApiKeyStore, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, BusEnvelope, COMMAND_REGISTER, EVENT_PUBLISH,
    EVENT_SUBSCRIBE, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
    STATE_WRITE, ServiceCall, ServiceError, ServiceHandler, TOOL_REGISTER, ToolContribution,
    UI_REQUEST,
};
use loom_ext_host::NativeExtension;
use loom_ext_rpc::RPC_RUNTIME_KIND;
use serde_json::{Value, json};

pub(crate) const VOICE_TTS_SERVICE: &str = "voice.tts";
pub(crate) const VOICE_SPEAK_CAP: &str = "voice:speak";
pub(crate) const VOICE_TRIGGER_SLOT: &str = "voice_triggers";

pub(crate) fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "composite-model",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

pub(crate) fn base_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("composite-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    }
}

pub(crate) fn memory_keys() -> Arc<MemoryApiKeyStore> {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "offline-key");
    keys
}

type SpokenRecord = (String, u64, String, String);

pub(crate) struct VoiceTtsService {
    spoken: Arc<Mutex<Vec<SpokenRecord>>>,
}

impl VoiceTtsService {
    pub(crate) fn new() -> Self {
        Self {
            spoken: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn calls(&self) -> Vec<SpokenRecord> {
        self.spoken.lock().unwrap().clone()
    }
}

#[async_trait]
impl ServiceHandler for VoiceTtsService {
    fn service_name(&self) -> &str {
        VOICE_TTS_SERVICE
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(VOICE_SPEAK_CAP)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let text = call
            .params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.spoken.lock().unwrap().push((
            call.extension_id.clone(),
            call.generation,
            call.scope.session_id.clone(),
            text.clone(),
        ));
        Ok(json!({
            "spoken": text,
            "extension_id": call.extension_id,
            "generation": call.generation,
            "session_id": call.scope.session_id,
        }))
    }
}

pub(crate) struct GatedStubService {
    pub(crate) name: &'static str,
    pub(crate) capability_by_method: Vec<(&'static str, &'static str)>,
}

#[async_trait]
impl ServiceHandler for GatedStubService {
    fn service_name(&self) -> &str {
        self.name
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        self.capability_by_method
            .iter()
            .find(|(m, _)| *m == method)
            .map(|(_, cap)| *cap)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true, "service": call.service, "method": call.method }))
    }
}

struct NativeSpeakTool {
    extension_id: String,
    generation: u64,
    scope: AbiExecutionScope,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl Tool for NativeSpeakTool {
    fn name(&self) -> &str {
        "native_speak"
    }

    fn description(&self) -> &str {
        "Speak via host voice.tts from native Rust"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        })
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let call = ServiceCall {
            extension_id: self.extension_id.clone(),
            generation: self.generation,
            scope: self.scope.clone(),
            cancel: ctx.cancel,
            service: VOICE_TTS_SERVICE.to_string(),
            method: "speak".to_string(),
            params: args,
            lease: None,
        };
        match self.router.invoke(call).await {
            Ok(val) => ToolResult::text(val.to_string()),
            Err(err) => ToolResult::error(err.to_string()),
        }
    }
}

pub(crate) struct NativeVoiceExt {
    pub(crate) scope: AbiExecutionScope,
    pub(crate) bus_events: Arc<Mutex<Vec<BusEnvelope>>>,
}

#[async_trait]
impl NativeExtension for NativeVoiceExt {
    fn id(&self) -> &str {
        "native-voice"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("native-voice")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "native-voice".to_string(),
            name: "native-voice".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            runtime_config: json!({}),
            entry: None,
            description: Some("Native Rust voice extension".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                VOICE_SPEAK_CAP.to_string(),
            ],
            optional_requires: vec!["event:publish".to_string()],
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(1, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new("native-voice", self.origin());
        contribution.tools.push(ToolContribution::new(
            self.origin(),
            Arc::new(NativeSpeakTool {
                extension_id: "native-voice".to_string(),
                generation,
                scope: self.scope.clone(),
                router,
            }),
        ));
        contribution.push_custom_slot(
            VOICE_TRIGGER_SLOT,
            json!({ "phrase": "hey loom native", "source": "native" }),
        );
        Ok(contribution)
    }

    async fn on_bus(
        &self,
        envelope: BusEnvelope,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.bus_events.lock().unwrap().push(envelope);
        Ok(())
    }
}

pub(crate) fn loom_hello_spec() -> ExtensionLoadSpec {
    let root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extensions/examples/loom-hello");
    assert!(
        root.join("main.lua").is_file(),
        "expected shipped loom-hello example at {}",
        root.display()
    );
    ExtensionLoadSpec {
        id: "loom-hello".to_string(),
        origin: ExtensionOrigin::extension("loom-hello"),
        manifest: AbiManifest {
            id: "loom-hello".to_string(),
            name: "loom-hello".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some("main.lua".to_string()),
            description: Some("Shipped loom-hello example".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                COMMAND_REGISTER.to_string(),
                STATE_WRITE.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                EVENT_PUBLISH.to_string(),
                UI_REQUEST.to_string(),
            ],
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(root),
        config: json!({}),
        consented_capabilities: None,
    }
}

pub(crate) fn lua_spec(
    id: &str,
    dir: &Path,
    script: &str,
    requires: Vec<&str>,
) -> ExtensionLoadSpec {
    let ext_dir = dir.join(id);
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("main.lua"), script).unwrap();
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            runtime_config: json!({}),
            entry: Some("main.lua".to_string()),
            description: None,
            requires: requires.into_iter().map(str::to_string).collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: json!({}),
        consented_capabilities: None,
    }
}

pub(crate) fn rpc_spec(script_path: &Path, bus_log: &Path) -> ExtensionLoadSpec {
    let mut env = BTreeMap::new();
    env.insert(
        "LOOM_TEST_BUS_LOG".to_string(),
        bus_log.to_string_lossy().into_owned(),
    );
    ExtensionLoadSpec {
        id: "rpc-voice".to_string(),
        origin: ExtensionOrigin::extension("rpc-voice"),
        manifest: AbiManifest {
            id: "rpc-voice".to_string(),
            name: "rpc-voice".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": ["python3", "-u", script_path.to_string_lossy()],
                "env": env,
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 1000,
                    "max_stderr_line_bytes": 4096
                }
            }),
            entry: None,
            description: Some("RPC voice plugin".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                EVENT_SUBSCRIBE.to_string(),
                VOICE_SPEAK_CAP.to_string(),
            ],
            optional_requires: vec![
                "turn:request".to_string(),
                "ui:request".to_string(),
                "ui:descriptor".to_string(),
                "ui:resource".to_string(),
                "event:publish".to_string(),
            ],
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

pub(crate) fn find_tool_result(events: &[AgentEvent], name: &str) -> (bool, String) {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error,
                ..
            } if tool_name == name => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                Some((*is_error, text))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing ToolExecutionEnd for `{name}`"))
}
