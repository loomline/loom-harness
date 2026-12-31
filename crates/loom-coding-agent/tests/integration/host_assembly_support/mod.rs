use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_coding_agent::config::{self, Config, ModelOverride};
use loom_coding_agent::host::CodingHostSession;
use loom_coding_agent::session::SessionOptions;
use loom_core::{
    ContentBlock, LoomError, Message, ModelEvent, PermissionMode, PermissionRequest, Role,
    ToolAnnotations,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HostCapabilities, HostServiceRouter, STANDARD_CAPABILITIES,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::{
    ExtensionHostSpec, ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::TempDir;

pub struct Fixture {
    pub dir: TempDir,
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub store: Arc<MemorySessionStore>,
    pub blob: Arc<MemoryBlobStore>,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        Self {
            dir,
            workspace,
            config_dir,
            store: Arc::new(MemorySessionStore::new()),
            blob: Arc::new(MemoryBlobStore::new()),
        }
    }

    pub fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .with_blob_store(self.blob.clone())
            .with_config_dir(&self.config_dir)
    }

    pub fn resolved(&self, config: &Config) -> config::ResolvedModel {
        let catalog = config::build_catalog(config);
        config::resolve_model_with_env(config, &catalog, &|_| None).unwrap()
    }
}

pub fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Default::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(32_000),
            max_output_tokens: Some(4_000),
            ..Default::default()
        },
    );
    config
}

pub fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

pub fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

pub fn tool_results(session: &CodingHostSession) -> Vec<(String, bool, String)> {
    session
        .project()
        .unwrap()
        .into_iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .into_iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some((tool_call_id, is_error, text))
            }
            _ => None,
        })
        .collect()
}

#[allow(dead_code)]
pub fn request(
    tool_name: &str,
    arguments: serde_json::Value,
    is_read_only: bool,
    annotations: ToolAnnotations,
) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool_name,
        arguments,
        PermissionMode::new("default"),
        is_read_only,
    )
    .with_annotations(annotations)
}

#[derive(Clone, Debug)]
pub struct CapturedSourceContext {
    pub extension_configs: BTreeMap<String, serde_json::Value>,
    pub package_dirs: Vec<PathBuf>,
    pub capabilities: HostCapabilities,
}

struct RecordingExt;

#[async_trait::async_trait]
impl NativeExtension for RecordingExt {
    fn id(&self) -> &str {
        "recording"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("recording")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "recording".to_string(),
            name: "recording".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: STANDARD_CAPABILITIES
                .iter()
                .map(|token| (*token).to_string())
                .collect(),
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new("recording", self.origin()))
    }
}

pub struct RecordingSource {
    specs: Vec<ExtensionLoadSpec>,
    contexts: Mutex<Vec<CapturedSourceContext>>,
}

impl RecordingSource {
    pub fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self {
            specs,
            contexts: Mutex::new(Vec::new()),
        }
    }

    pub fn captured(&self) -> Vec<CapturedSourceContext> {
        self.contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[async_trait::async_trait]
impl RuntimeExtensionSource for RecordingSource {
    async fn discover(
        &self,
        ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        self.contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedSourceContext {
                extension_configs: ctx.extension_configs.clone(),
                package_dirs: ctx.package_dirs.clone(),
                capabilities: ctx.host_capabilities.clone(),
            });
        Ok(ExtensionSourceOutput::new(self.specs.clone()))
    }
}

pub fn recording_extension_spec() -> (ExtensionHostSpec, Arc<RecordingSource>) {
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(RecordingExt)));
    let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
    let spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(source.clone());
    (spec, source)
}
