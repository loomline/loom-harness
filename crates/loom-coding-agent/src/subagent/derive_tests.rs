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
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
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
        scoped_contributions: None,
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
                    ..Default::default()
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
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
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
        scoped_contributions: None,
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
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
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
        scoped_contributions: None,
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

#[tokio::test]
async fn child_derivation_preserves_extension_provided_skill_tool_override() {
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
    let mut builtin_tool_names = HashSet::new();
    builtin_tool_names.insert("read".to_string());
    let parent_toolkit = Toolkit::new_with_origins(
        vec![
            (
                Arc::new(crate::tools::ReadTool::new(workspace.clone())) as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(ExtensionTool {
                    name: "skill",
                    workspace: workspace.clone(),
                }) as Arc<dyn Tool>,
                ToolOrigin::extension("custom-skills-ext"),
            ),
        ],
        Vec::new(),
    );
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
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: parent_toolkit,
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
        model_info: None,
        builtin_tool_names,
        extension_hooks: HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(parent.clone()).unwrap();
    let child = derive_child_context(
        &host,
        &parent,
        "child-ext-skill",
        &SubagentDefinition::named("general-purpose"),
        1,
        None,
    )
    .unwrap();
    assert_eq!(
        child.toolkit.origin_of("skill"),
        Some(ToolOrigin::extension("custom-skills-ext"))
    );
    let skill = child
        .toolkit
        .active_tools()
        .into_iter()
        .find(|tool| tool.name() == "skill")
        .expect("extension skill tool present");
    let res = skill.execute(json!({}), tool_ctx("skill")).await;
    assert!(
        format!("{:?}", res.content).contains("extension:skill:"),
        "extension skill override must be preserved verbatim: {:?}",
        res.content
    );
}

#[test]
fn inline_pinned_provenance_does_not_inherit_live_registry_origin_path() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    let agents_dir = config_dir.join("agents");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(agents_dir.join("local-skill")).unwrap();
    std::fs::write(
        agents_dir.join("local-skill/SKILL.md"),
        "---\nname: local-skill\ndescription: co-located with file agent\n---\nLOCAL_BODY\n",
    )
    .unwrap();
    std::fs::write(
        agents_dir.join("shared.md"),
        "---\nname: shared\ndescription: file agent\n---\nFile body.\n",
    )
    .unwrap();

    let services = crate::session::SessionServices::new(
        &workspace,
        crate::session::SessionOptions::new()
            .with_config_dir(&config_dir)
            .with_session_store(Arc::new(loom_testing::MemorySessionStore::new()))
            .with_blob_store(Arc::new(loom_testing::MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new())),
    );
    let store = services.session_store();
    let root = store.create().unwrap();
    let config = crate::config::Config {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        trust_project: false,
        ..crate::config::Config::default()
    };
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
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(
            vec![Arc::new(crate::tools::ReadTool::new(workspace.clone())) as Arc<dyn Tool>],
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
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(parent.clone()).unwrap();
    assert!(
        host.resolve_loaded_definition("shared")
            .and_then(|l| l.origin_path)
            .is_some(),
        "live registry has file-backed `shared`"
    );

    // Pinned inline provenance (source = Some(Global), origin_path = None) MUST NOT
    // borrow the same-named live registry file's origin_path.
    let definition = SubagentDefinition::named("shared").with_dependencies(
        loom_subagent::SubagentDependencies {
            skills: vec!["./local-skill/SKILL.md".to_string()],
            ..Default::default()
        },
    );
    let inline_provenance = DefinitionProvenance {
        origin_path: None,
        source: Some(loom_subagent::DefinitionSource::Global),
    };
    let err = derive_child_context_with_provenance(
        &host,
        &parent,
        "child-inline",
        &definition,
        1,
        None,
        &inline_provenance,
    )
    .err()
    .expect("inline provenance must not inherit live registry file origin_path");
    assert!(
        err.message.to_ascii_lowercase().contains("untrusted")
            || err
                .message
                .to_ascii_lowercase()
                .contains("could not be read"),
        "unexpected error: {}",
        err.message
    );
}

#[test]
fn apply_context_budget_ceiling_clamps_keep_recent_tokens_including_zero_input_budget() {
    use loom_session::CompactionConfig;

    let mut tiny = CompactionConfig::new(200_000);
    assert_eq!(tiny.keep_recent_tokens, 20_000);
    crate::subagent::derive_runtime::apply_context_budget_ceiling(&mut tiny, Some(1));
    assert_eq!(tiny.context_window, 1);
    assert_eq!(tiny.input_budget(), 0);
    assert_eq!(
        tiny.keep_recent_tokens, 1,
        "keep_recent_tokens must be clamped to 1 even when input_budget() == 0"
    );

    let mut narrowed = CompactionConfig::new(200_000).with_max_output_tokens(Some(16_384));
    crate::subagent::derive_runtime::apply_context_budget_ceiling(&mut narrowed, Some(2_800));
    assert_eq!(narrowed.context_window, 2_800);
    assert_eq!(
        narrowed.max_output_tokens, None,
        "catalog/model max_output_tokens larger than narrowed context_budget must fall back to reserve_ratio"
    );
    assert_eq!(narrowed.input_budget(), 2_240);
    assert_eq!(narrowed.keep_recent_tokens, 1_120);

    let mut disabled_keep = CompactionConfig::new(200_000);
    disabled_keep.keep_recent_tokens = 0;
    crate::subagent::derive_runtime::apply_context_budget_ceiling(&mut disabled_keep, Some(2_800));
    assert_eq!(disabled_keep.context_window, 2_800);
    assert_eq!(disabled_keep.keep_recent_tokens, 0);
}

#[tokio::test]
async fn prepare_child_handle_scope_retries_blob_grant_persistence_after_transient_append_error() {
    use loom_session::{EntryKind, Session, SessionEntry, SessionSummary};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailOnceAppendStore {
        inner: Arc<dyn SessionStore>,
        fail_next: AtomicBool,
    }

    impl SessionStore for FailOnceAppendStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<Session, LoomError> {
            self.inner.load(id)
        }
        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }
        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "transient append failure",
                ));
            }
            self.inner.append(id, kind)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(&self, id: &str, entry_id: &loom_session::EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }
        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let backing_store: Arc<dyn SessionStore> = Arc::new(loom_testing::MemorySessionStore::new());
    let child_session = backing_store.create().unwrap();
    let flaky_store: Arc<dyn SessionStore> = Arc::new(FailOnceAppendStore {
        inner: Arc::clone(&backing_store),
        fail_next: AtomicBool::new(true),
    });

    let parent = SubagentContext {
        workspace: ws.clone(),
        store: Arc::clone(&flaky_store),
        services: None,
        provider: Arc::new(ScriptedProvider::new(vec![])),
        provider_name: "openai".to_string(),
        model: "test".to_string(),
        params: ModelParams::default(),
        config: crate::config::Config::default(),
        session_id: "root".to_string(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&ws, "root"),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::default(),
        skill_allowlist: None,
        skill_tool_excluded: false,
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
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let (_policy, scoped_store) =
        prepare_child_handle_scope(&parent, &child_session.id, &ws, None, false);

    // First put fails to persist blob_grant transiently.
    let artifact1 = scoped_store.put(b"retry-payload".to_vec()).await.unwrap();
    // Second put of the same content must retry and persist blob_grant.
    let artifact2 = scoped_store.put(b"retry-payload".to_vec()).await.unwrap();
    assert_eq!(artifact1.id, artifact2.id);

    // Resume scope must now authorize the blob from the persisted blob_grant entry.
    let (resumed_policy, _) =
        prepare_child_handle_scope(&parent, &child_session.id, &ws, None, true);
    assert!(
        resumed_policy.is_allowed(&loom_artifacts::ContextHandleRef::Blob(artifact1.id)),
        "transient append failure must not permanently suppress blob_grant persistence"
    );
}

#[tokio::test]
async fn derived_child_context_holds_single_scoped_lease_and_revokes_on_drop() {
    use loom_ext::abi::{
        ABI_API_VERSION, AbiManifest, ExtensionContribution, ExtensionOrigin, HostServiceRouter,
        TOOL_REGISTER,
    };
    use loom_ext_host::{
        CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
    };

    struct LeaseProbeExt;

    #[async_trait::async_trait]
    impl NativeExtension for LeaseProbeExt {
        fn id(&self) -> &str {
            "child-lease-ext"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("child-lease-ext")
        }

        fn manifest(&self) -> AbiManifest {
            let mut manifest = AbiManifest::minimal("child-lease-ext", "0.1.0");
            manifest.runtime = Some("native".to_string());
            manifest.api_version = ABI_API_VERSION;
            manifest.requires = vec![TOOL_REGISTER.to_string()];
            manifest
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            Ok(ExtensionContribution::new("child-lease-ext", self.origin()))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(LeaseProbeExt)));
    let ext_host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter.clone())
            .with_capability(TOOL_REGISTER)
            .build(),
    );
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    ext_host
        .load(&source, AbiExecutionScope::root("root-lease"))
        .await
        .unwrap();
    assert_eq!(ext_host.router().leases().len(), 0);

    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(loom_testing::MemorySessionStore::new());
    let root_session = store.create().unwrap();
    let child_session = store.create().unwrap();
    let parent = SubagentContext {
        workspace: ws.clone(),
        services: None,
        store,
        provider: Arc::new(ScriptedProvider::new(vec![])),
        provider_name: "test".to_string(),
        model: "test".to_string(),
        params: ModelParams::default(),
        config: crate::config::Config::default(),
        session_id: root_session.id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(&ws, &root_session.id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::default(),
        skill_allowlist: None,
        skill_tool_excluded: false,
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
        extension_set: Some(Arc::clone(&ext_host)),
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    };
    let host = SubagentHost::new(parent.clone()).unwrap();
    let definition = SubagentDefinition::named("worker");
    let (handle_policy, scoped_blob_store) =
        prepare_child_handle_scope(&parent, &child_session.id, &ws, None, false);
    let derived = derive_child_context_for_run(
        &host,
        &parent,
        &child_session.id,
        &definition,
        1,
        ChildDerivationInputs {
            worktree_path: None,
            provenance: &DefinitionProvenance::default(),
            handle_policy: &handle_policy,
            scoped_blob_store: &scoped_blob_store,
            child_tools_config: None,
            model_override: None,
        },
    )
    .unwrap();
    assert!(derived.context.scoped_contributions.is_some());
    assert_eq!(
        ext_host.router().leases().len(),
        1,
        "child derivation must mint a single guarded lease (not two)"
    );
    drop(derived);
    assert_eq!(
        ext_host.router().leases().len(),
        0,
        "child lease must be revoked when DerivedChildRun drops"
    );
}
