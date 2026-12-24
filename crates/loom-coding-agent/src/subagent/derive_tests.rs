use super::*;
use std::path::PathBuf;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ModelParams, ModelProvider, PermissionMode, ToolContext, ToolResult,
};
use loom_providers::ModelInfo;
use loom_resources::ResourceSet;
use loom_session::FileSessionStore;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use crate::extensions::ExtensionToolSet;
use crate::permission::{CodingPermissionSnapshot, PlanModeState};
use crate::session_build::{AssembledTools, assemble_tools};

struct ExtensionTool {
    name: &'static str,
    workspace: PathBuf,
}

#[async_trait]
impl Tool for ExtensionTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "extension stub"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!(
            "extension:{}:{}",
            self.name,
            self.workspace.display()
        ))
    }
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn child_worktree_keeps_extension_tools_when_every_builtin_is_overridden() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("parent");
    let worktree = dir.path().join("child");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    let names = ["read", "write", "edit", "bash", "glob", "grep"];
    let extension_tools: Vec<(Arc<dyn Tool>, ToolOrigin)> = names
        .iter()
        .map(|name| {
            (
                Arc::new(ExtensionTool {
                    name,
                    workspace: workspace.clone(),
                }) as Arc<dyn Tool>,
                ToolOrigin::extension("test-extension"),
            )
        })
        .collect();
    let non_builtin_names = names.iter().map(|name| (*name).to_string()).collect();
    let config = crate::config::Config::default();
    let AssembledTools {
        tools,
        builtin_tool_names,
        ..
    } = assemble_tools(
        &workspace,
        ExtensionToolSet {
            tools: extension_tools,
            non_builtin_names,
        },
        &config,
    );
    assert!(builtin_tool_names.contains(BUILTIN_ORIGINS_TRACKED));
    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(FileSessionStore::new(workspace.join(".loom/sessions")));
    let root = store.create().unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let mut parent_config = crate::config::Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..crate::config::Config::default()
    };
    parent_config.models.insert(
        "test-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let parent = SubagentContext {
        workspace: workspace.clone(),
        store: store.clone(),
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config: parent_config,
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &root.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        toolkit: Toolkit::new(tools, Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names,
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(parent.clone()).unwrap();
    let child = derive_child_context(
        &host,
        &parent,
        "child-1",
        &SubagentDefinition::named("general-purpose"),
        1,
        Some(&worktree),
    )
    .unwrap();
    let write = child
        .toolkit
        .active_tools()
        .into_iter()
        .find(|tool| tool.name() == "write")
        .expect("child keeps write tool");
    let result = write.execute(json!({}), tool_ctx("write")).await;
    let text = format!("{:?}", result.content);
    assert!(
        text.contains(&format!("extension:write:{}", workspace.display())),
        "extension override must stay bound to parent workspace: {text}"
    );
    assert!(!text.contains(&worktree.display().to_string()), "{text}");
    assert!(
        !child.builtin_tool_names.contains("write"),
        "extension override must not be reclassified as built-in"
    );
}

struct DeriveCustomWireAdapter {
    provider: Arc<dyn ModelProvider>,
}

impl loom_providers::WireAdapter for DeriveCustomWireAdapter {
    fn api(&self) -> loom_providers::WireApi {
        loom_providers::WireApi::Custom("derive-wire".to_string())
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo::new(
                "derive-model",
                "derive-gw",
                loom_providers::ModelCapabilities {
                    context_window: 16_000,
                    max_output_tokens: 2_048,
                    input_modalities: vec![loom_providers::Modality::Text],
                    output_modalities: vec![loom_providers::Modality::Text],
                    tool_call: true,
                    reasoning: false,
                    prompt_caching: false,
                    structured_output: Default::default(),
                    pricing: None,
                },
            )
            .with_api(self.api()),
        ]
    }

    fn build(
        &self,
        _spec: &loom_providers::ProviderSpec,
    ) -> Result<Arc<dyn ModelProvider>, LoomError> {
        Ok(Arc::clone(&self.provider))
    }
}

#[test]
fn child_derivation_uses_custom_provider_factory_from_services() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut factory = loom_providers::ProviderFactory::builtin();
    factory.register(Arc::new(DeriveCustomWireAdapter {
        provider: Arc::new(ScriptedProvider::new(vec![])),
    }));
    let mut config = crate::config::Config {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        ..crate::config::Config::default()
    };
    config.providers.insert(
        "derive-gw".to_string(),
        crate::config::ProviderSettings {
            api: Some("derive-wire".to_string()),
            ..Default::default()
        },
    );
    let services = crate::session::SessionServices::new(
        &workspace,
        crate::session::SessionOptions::new()
            .with_provider_factory(Arc::new(factory))
            .with_session_store(Arc::new(loom_testing::MemorySessionStore::new()))
            .with_blob_store(Arc::new(loom_testing::MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new())),
    );
    let store = services.session_store();
    let root = store.create().unwrap();
    let parent = SubagentContext {
        workspace: workspace.clone(),
        store,
        services: Some(services),
        provider: Arc::new(ScriptedProvider::new(vec![])),
        provider_name: "openai".to_string(),
        model: "gpt-4o".to_string(),
        params: ModelParams::default(),
        config,
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &root.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        toolkit: Toolkit::new(
            vec![Arc::new(ExtensionTool {
                name: "write",
                workspace: workspace.clone(),
            }) as Arc<dyn Tool>],
            Vec::new(),
        ),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: HashSet::new(),
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(parent.clone()).unwrap();
    let definition = SubagentDefinition::named("worker").with_model("derive-gw/derive-model");
    let child = derive_child_context(&host, &parent, "child-derive", &definition, 1, None).unwrap();
    assert_eq!(child.provider_name, "derive-gw");
    assert_eq!(child.model, "derive-model");
    assert_eq!(child.provider.name(), "scripted");
}

#[test]
fn subagent_context_reads_live_resource_snapshot_updates() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_testing::MemorySessionStore::new());
    let root = store.create().unwrap();
    let config = crate::config::Config {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        ..crate::config::Config::default()
    };
    let handle =
        loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(ResourceSet::default()));
    let parent = SubagentContext {
        workspace: workspace.clone(),
        store,
        services: None,
        provider: Arc::new(ScriptedProvider::new(vec![])),
        provider_name: "openai".to_string(),
        model: "gpt-4o".to_string(),
        params: ModelParams::default(),
        config,
        session_id: root.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&workspace, &root.id),
        ),
        resources_snapshot: handle.clone(),
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names: HashSet::new(),
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(parent.clone()).unwrap();
    let child = derive_child_context(
        &host,
        &parent,
        "child-live-snap",
        &SubagentDefinition::named("general-purpose"),
        1,
        None,
    )
    .unwrap();
    assert!(parent.resources().skill("reloaded").is_none());
    assert!(child.resources().skill("reloaded").is_none());

    let next_set = Arc::new(ResourceSet {
        skills: vec![loom_resources::Skill::inline(
            "reloaded",
            "Reloaded skill",
            "Body",
            loom_resources::SkillOrigin::inline(loom_resources::SkillOriginScope::User, "reloaded"),
        )],
        ..ResourceSet::default()
    });
    handle.swap(Arc::new(loom_resources::ResourceSnapshot::from_resources(
        2,
        2,
        next_set,
        &loom_resources::DefaultSkillIndexRenderer,
        None,
        true,
    )));
    assert!(parent.resources().skill("reloaded").is_some());
    assert!(child.resources().skill("reloaded").is_some());
}
