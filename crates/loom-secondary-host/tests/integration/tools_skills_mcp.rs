//! Secondary-host proof for composable Skills and MCP wiring via
//! `loom-embed` and `loom-runtime` with zero `loom-coding-agent` dependency:
//! - enabling skills against a non-empty disk + extension skill fixture
//!   auto-registers `SkillTool`, injects `# Skills` into `ModelRequest.system`,
//!   serves `/skill:<name>`, and deduplicates repeat calls via `SkillLoadCache`,
//! - replacing `SkillIndexRenderer`, `SkillBodyReader`, `SkillLoadCache`, or
//!   `SkillTool` overrides S0 rendering, body reading, and caching end-to-end,
//! - disabling skills via `EmbeddingBuilder::without_skills()` against the
//!   same non-empty fixture produces zero `SkillTool`, zero `# Skills`, zero
//!   `/skill:*` commands, and zero disk skill parsing (invalid `SKILL.md` is
//!   never parsed).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, ContentBlock, LoomError, Message, ModelEvent, PromptSection, Role, Tool,
    ToolContext, ToolResult,
};
use loom_embed::{
    BoundedSkillLoadCache, EmbeddingBuilder, McpSettings, RuntimeConfig, RuntimeHooks, Skill,
    SkillBodyReader, SkillCacheKey, SkillIndexRenderer, SkillLoadCache, SkillsMetadataRender,
    SkillsRuntimeConfig,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, AbiResourceDiscoveryHook, ExtensionContribution,
    ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostCapabilities, HostServiceRouter,
    ResourceContribution, ResourceKind, SKILL_REGISTER, TEMPLATE_REGISTER,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_providers::ModelCatalog;
use loom_runtime::PromptParts;
use loom_runtime::mcp::{McpServerConfig, McpServerState};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn tool_call_turn(call_id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::new(
        Role::Assistant,
        vec![ContentBlock::tool_call(call_id, name, args)],
    ))]
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            ContentBlock::ToolResult { content, .. } => Some(blocks_text(content)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

struct SecondarySkillDiscoveryHook {
    include_invalid_skill: bool,
}

#[async_trait]
impl AbiResourceDiscoveryHook for SecondarySkillDiscoveryHook {
    async fn discover(
        &self,
        _context: Value,
        _scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        let mut skills = vec![json!({
            "name": "hook-guide",
            "description": "Discovery hook guidance for secondary hosts",
            "body": "HOOK SKILL BODY for $1",
            "metadata": { "version": 1.0, "active": true }
        })];
        if self.include_invalid_skill {
            skills.push(json!({
                "name": "broken-hook-skill",
                "description": "Invalid hook skill",
                "body": "bad",
                "disable-model-invocation": "not-a-bool"
            }));
        }
        Ok(json!({
            "skills": skills,
            "prompts": [
                { "name": "hook-ping", "body": "hook-pong $1" }
            ]
        }))
    }
}

struct SkillContributingExtension {
    id: String,
    skill_name: String,
    skill_description: String,
    skill_body: String,
    include_invalid_hook_skill: bool,
}

impl SkillContributingExtension {
    fn new(
        id: &str,
        skill_name: &str,
        skill_description: &str,
        skill_body: &str,
        include_invalid_hook_skill: bool,
    ) -> Self {
        Self {
            id: id.to_string(),
            skill_name: skill_name.to_string(),
            skill_description: skill_description.to_string(),
            skill_body: skill_body.to_string(),
            include_invalid_hook_skill,
        }
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal(&self.id, "0.1.0");
        manifest.runtime = Some("native".to_string());
        manifest.requires = vec![
            SKILL_REGISTER.to_string(),
            TEMPLATE_REGISTER.to_string(),
            HOOK_REGISTER.to_string(),
        ];
        manifest
    }
}

impl NativeExtension for SkillContributingExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        self.origin()
    }

    fn manifest(&self) -> AbiManifest {
        self.manifest()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(&self.id, self.origin());
        contribution.resources.push(ResourceContribution {
            kind: ResourceKind::Skill,
            name: self.skill_name.clone(),
            path: None,
            content: Some(self.skill_body.clone()),
            metadata: json!({
                "description": self.skill_description,
            }),
        });
        contribution
            .resource_discovery_hooks
            .push(Arc::new(SecondarySkillDiscoveryHook {
                include_invalid_skill: self.include_invalid_hook_skill,
            }));
        Ok(contribution)
    }
}

struct NonEmptySkillsFixture {
    _dir: TempDir,
    workspace: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    composite_host: Arc<CompositeExtensionHost>,
}

impl NonEmptySkillsFixture {
    async fn create(include_broken_disk_skill: bool) -> Self {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("config");
        fs::create_dir_all(&workspace).unwrap();

        // Valid disk skill in user config_dir.
        write_file(
            &config_dir.join("skills/disk-guide/SKILL.md"),
            "---\nname: disk-guide\ndescription: Disk guidance for secondary hosts\n---\nDISK SKILL BODY for $1\n",
        );
        // Optional intentionally broken SKILL.md to prove zero disk skill
        // parsing when skills are disabled.
        if include_broken_disk_skill {
            write_file(
                &config_dir.join("skills/broken-skill/SKILL.md"),
                "---\nname: [unclosed yaml\n---\nbroken\n",
            );
        }
        // Non-skill prompt template that must keep loading even when skills are disabled.
        write_file(&config_dir.join("prompts/ping.md"), "pong $1");

        // Extension skill + discovery hook contributed via StaticRustAdapter + CompositeExtensionHost.
        let ext = Arc::new(SkillContributingExtension::new(
            "secondary-skills-ext",
            "ext-guide",
            "Extension guidance for secondary hosts",
            "EXTENSION SKILL BODY for $1",
            include_broken_disk_skill,
        ));
        let manifest = ext.manifest();
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
        let host_caps = HostCapabilities::standard();
        let composite_host = Arc::new(
            CompositeExtensionHost::builder()
                .with_adapter(adapter)
                .with_capabilities(host_caps.tokens().iter().map(str::to_string))
                .build(),
        );
        let spec = ExtensionLoadSpec {
            id: "secondary-skills-ext".to_string(),
            origin: ExtensionOrigin::extension("secondary-skills-ext"),
            manifest,
            root_dir: None,
            config: json!({}),
            consented_capabilities: None,
        };
        let source = InMemoryExtensionSource::new(vec![spec]);
        let report = composite_host
            .load(&source, AbiExecutionScope::root("init"))
            .await
            .unwrap();
        assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);

        Self {
            _dir: dir,
            workspace,
            config_dir,
            composite_host,
        }
    }

    fn base_config() -> RuntimeConfig {
        RuntimeConfig {
            model: Some("gpt-4o-mini".to_string()),
            permission_mode: Some("bypass".to_string()),
            ..RuntimeConfig::default()
        }
    }

    fn builder(&self, provider: Arc<ScriptedProvider>) -> EmbeddingBuilder {
        EmbeddingBuilder::new(&self.workspace)
            .with_state_dir_name(".secondary-host")
            .with_config_dir(&self.config_dir)
            .with_config(Self::base_config())
            .with_model_catalog(ModelCatalog::builtin())
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_composite_host(Arc::clone(&self.composite_host))
            .with_provider(provider)
            .with_hooks(
                RuntimeHooks::new().with_prompt_parts(PromptParts::new().with_role(
                    PromptSection::new("role", "Role", "Secondary host assistant."),
                )),
            )
    }
}

struct CustomSkillReaderTool;

#[async_trait]
impl Tool for CustomSkillReaderTool {
    fn name(&self) -> &str {
        "custom_skill_reader"
    }

    fn description(&self) -> &str {
        "Host-supplied replacement skill reader"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("custom-reader-result")
    }
}

struct BannerSkillIndexRenderer;

impl SkillIndexRenderer for BannerSkillIndexRenderer {
    fn render(&self, skills: &[Skill], _max_bytes: Option<usize>) -> SkillsMetadataRender {
        let mut names: Vec<&str> = skills
            .iter()
            .filter(|s| !s.disable_model_invocation)
            .map(|s| s.name.as_str())
            .collect();
        names.sort_unstable();
        if names.is_empty() {
            return SkillsMetadataRender {
                body: None,
                included_count: 0,
                degraded_count: 0,
                omitted_count: 0,
                total_bytes: 0,
            };
        }
        let body = format!("HOST-SKILL-CATALOG: [{}]", names.join(", "));
        let total_bytes = body.len();
        SkillsMetadataRender {
            body: Some(body),
            included_count: names.len(),
            degraded_count: 0,
            omitted_count: 0,
            total_bytes,
        }
    }
}

struct InjectedBodyReader {
    calls: AtomicUsize,
}

impl InjectedBodyReader {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SkillBodyReader for InjectedBodyReader {
    async fn read_verified_body(&self, skill: &Skill) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(format!("INJECTED-BODY({}) arg=$1", skill.name))
    }
}

struct SpySkillLoadCache {
    inner: BoundedSkillLoadCache,
    hits: AtomicUsize,
    records: AtomicUsize,
}

impl SpySkillLoadCache {
    fn new() -> Self {
        Self {
            inner: BoundedSkillLoadCache::new(),
            hits: AtomicUsize::new(0),
            records: AtomicUsize::new(0),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn records(&self) -> usize {
        self.records.load(Ordering::SeqCst)
    }
}

impl SkillLoadCache for SpySkillLoadCache {
    fn contains(&self, key: &SkillCacheKey) -> bool {
        let hit = self.inner.contains(key);
        if hit {
            self.hits.fetch_add(1, Ordering::SeqCst);
        }
        hit
    }

    fn record(&self, key: SkillCacheKey) {
        self.records.fetch_add(1, Ordering::SeqCst);
        self.inner.record(key);
    }

    fn clear(&self) {
        self.inner.clear();
    }

    fn len(&self) -> usize {
        self.inner.len()
    }
}

#[tokio::test]
async fn secondary_host_enables_skills_auto_tool_s0_index_commands_and_dedup() {
    let fixture = NonEmptySkillsFixture::create(false).await;
    let mcp_settings = McpSettings {
        servers: BTreeMap::from([(
            "demo".to_string(),
            McpServerConfig::url("https://demo.example/mcp"),
        )]),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn(
            "call-1",
            "skill",
            json!({"name": "disk-guide", "args": "alpha"}),
        ),
        assistant_text("first load complete"),
        tool_call_turn(
            "call-2",
            "skill",
            json!({"name": "disk-guide", "args": "alpha"}),
        ),
        assistant_text("second load deduplicated"),
    ]));

    let mut session = fixture
        .builder(provider.clone())
        .with_mcp_settings(mcp_settings)
        .build_session()
        .unwrap();

    // MCP configured and SkillTool auto-registered without manual wiring.
    assert!(session.session().mcp_manager().is_some());
    assert_eq!(session.session().mcp_statuses().len(), 1);
    assert_eq!(
        session.session().mcp_statuses()[0].state,
        McpServerState::Idle
    );
    assert!(session.session().toolkit().origin_of("skill").is_some());

    // Slash commands expose both disk and extension skills.
    let disk_cmd = session
        .session_mut()
        .run_command("skill:disk-guide", "cli-arg")
        .await
        .unwrap();
    assert!(
        disk_cmd.contains("DISK SKILL BODY for cli-arg"),
        "{disk_cmd}"
    );
    let ext_cmd = session
        .session_mut()
        .run_command("skill:ext-guide", "ext-arg")
        .await
        .unwrap();
    assert!(
        ext_cmd.contains("EXTENSION SKILL BODY for ext-arg"),
        "{ext_cmd}"
    );

    // First model turn sees real # Skills in ModelRequest.system and loads skill body.
    assert_eq!(
        session.run_prompt("use disk-guide").await.unwrap(),
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let system = requests[0].system.as_deref().unwrap();
    assert!(system.contains("# Skills"), "{system}");
    assert!(system.contains("- disk-guide: Disk guidance"), "{system}");
    assert!(
        system.contains("- ext-guide: Extension guidance"),
        "{system}"
    );
    assert!(
        requests[0].tools.iter().any(|t| t.name == "skill"),
        "ModelRequest.tools must include auto-registered SkillTool"
    );
    let first_result = blocks_text(&requests[1].messages.last().unwrap().content);
    assert!(
        first_result.contains("DISK SKILL BODY for alpha"),
        "{first_result}"
    );
    assert_eq!(session.skill_load_cache().len(), 1);

    // Model switch rebuilds agent without wiping SkillLoadCache.
    session.switch_model("claude-sonnet-4-5").unwrap();
    assert_eq!(session.skill_load_cache().len(), 1);

    // Repeat SkillTool call hits the preserved deduplication cache.
    assert_eq!(
        session.run_prompt("use disk-guide again").await.unwrap(),
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let second_result = blocks_text(&requests[3].messages.last().unwrap().content);
    assert!(
        second_result.contains("already loaded in this session"),
        "expected deduplicated response after rebuild: {second_result}"
    );
}

#[tokio::test]
async fn secondary_host_replaces_skill_renderer_body_reader_cache_and_tool() {
    let fixture = NonEmptySkillsFixture::create(false).await;
    let body_reader = Arc::new(InjectedBodyReader::new());
    let load_cache = Arc::new(SpySkillLoadCache::new());

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn(
            "call-1",
            "skill",
            json!({"name": "ext-guide", "args": "staging"}),
        ),
        assistant_text("first"),
        tool_call_turn(
            "call-2",
            "skill",
            json!({"name": "ext-guide", "args": "staging"}),
        ),
        assistant_text("second"),
    ]));

    let mut session = fixture
        .builder(provider.clone())
        .with_skill_index_renderer(Arc::new(BannerSkillIndexRenderer))
        .with_skill_body_reader(body_reader.clone())
        .with_skill_load_cache(load_cache.clone())
        .build_session()
        .unwrap();

    assert_eq!(
        session.run_prompt("load ext-guide").await.unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(
        session.run_prompt("load ext-guide repeat").await.unwrap(),
        AgentEndReason::Completed
    );

    let requests = provider.requests();
    let system = requests[0].system.as_deref().unwrap();
    assert!(
        system.contains("HOST-SKILL-CATALOG: [disk-guide, ext-guide, hook-guide]"),
        "custom SkillIndexRenderer must override S0 # Skills: {system}"
    );
    let first_tool_out = blocks_text(&requests[1].messages.last().unwrap().content);
    assert!(
        first_tool_out.contains("INJECTED-BODY(ext-guide) arg=staging"),
        "custom SkillBodyReader must serve SkillTool body: {first_tool_out}"
    );
    let second_tool_out = blocks_text(&requests[3].messages.last().unwrap().content);
    assert!(
        second_tool_out.contains("already loaded in this session"),
        "custom SkillLoadCache must deduplicate repeat call: {second_tool_out}"
    );
    assert_eq!(load_cache.records(), 1);
    assert_eq!(load_cache.hits(), 1);

    // Custom SkillBodyReader also drives `/skill:<name>`.
    let slash_out = session
        .session_mut()
        .run_command("skill:disk-guide", "from-slash")
        .await
        .unwrap();
    assert!(
        slash_out.contains("INJECTED-BODY(disk-guide) arg=from-slash"),
        "{slash_out}"
    );
    assert!(body_reader.calls() >= 3);

    // Host can also replace SkillTool outright with its own tool while disabling
    // auto-registration (and MCP omitted).
    let replacement_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut replaced = fixture
        .builder(replacement_provider.clone())
        .with_hooks(
            RuntimeHooks::new()
                .with_base_tools(vec![Arc::new(CustomSkillReaderTool) as Arc<dyn Tool>])
                .with_skills_config(SkillsRuntimeConfig::enabled().with_auto_register_tool(false)),
        )
        .build_session()
        .unwrap();

    assert!(replaced.session().mcp_manager().is_none());
    assert!(replaced.session().toolkit().origin_of("skill").is_none());
    assert!(
        replaced
            .session()
            .toolkit()
            .origin_of("custom_skill_reader")
            .is_some()
    );
    replaced.run_prompt("check prompt").await.unwrap();
    let replaced_requests = replacement_provider.requests();
    let replaced_system = replaced_requests[0].system.as_deref().unwrap_or_default();
    assert!(
        !replaced_system.contains("# Skills"),
        "S0 must not advertise # Skills when built-in skill tool is absent: {replaced_system}"
    );
}

#[tokio::test]
async fn secondary_host_disables_skills_against_non_empty_disk_and_extension_fixture() {
    // Same non-empty fixture WITH an intentionally broken SKILL.md on disk
    // plus a loaded extension contributing an inline skill.
    let fixture = NonEmptySkillsFixture::create(true).await;
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("done")]));

    let mut session = fixture
        .builder(provider.clone())
        .without_skills()
        .build_session()
        .unwrap();

    // Zero MCP managers and zero SkillTool.
    assert!(session.session().mcp_manager().is_none());
    assert!(session.session().mcp_statuses().is_empty());
    assert!(session.session().toolkit().origin_of("skill").is_none());

    // Zero skills loaded and zero disk skill parsing errors/diagnostics
    // (the malformed SKILL.md was never parsed), while prompt templates still load.
    assert!(session.resources().skills.is_empty());
    assert!(
        session.resources().errors.is_empty(),
        "malformed SKILL.md must not be parsed when skills are disabled: {:?}",
        session.resources().errors
    );
    assert!(
        session.session().resource_diagnostics().is_empty(),
        "expected zero skill diagnostics when disabled: {:?}",
        session.session().resource_diagnostics()
    );
    assert_eq!(session.resources().templates.len(), 2);

    // Zero /skill:* commands in both command_infos and protocol_command_infos,
    // and running /skill:<name> or bare skill name fails.
    assert!(
        !session
            .session()
            .command_infos()
            .iter()
            .any(|cmd| cmd.name.starts_with("skill:"))
    );
    assert!(
        !session
            .session()
            .protocol_command_infos()
            .iter()
            .any(|cmd| cmd.name.starts_with("skill:"))
    );
    assert!(
        session
            .session_mut()
            .run_command("skill:disk-guide", "")
            .await
            .is_err()
    );
    assert!(
        session
            .session_mut()
            .run_command("skill:ext-guide", "")
            .await
            .is_err()
    );
    assert!(
        session
            .session_mut()
            .run_command("skill:hook-guide", "")
            .await
            .is_err()
    );
    assert!(
        session
            .session_mut()
            .run_command("disk-guide", "")
            .await
            .is_err()
    );
    assert_eq!(
        session
            .session_mut()
            .run_command("ping", "ok")
            .await
            .unwrap(),
        "pong ok"
    );
    assert_eq!(
        session
            .session_mut()
            .run_command("hook-ping", "ok")
            .await
            .unwrap(),
        "hook-pong ok"
    );

    // Real model request contains zero # Skills section and zero `skill` tool.
    assert_eq!(
        session.run_prompt("hello").await.unwrap(),
        AgentEndReason::Completed
    );
    let request = &provider.requests()[0];
    let system = request.system.as_deref().unwrap_or_default();
    assert!(!system.contains("# Skills"), "{system}");
    assert!(!system.contains("disk-guide"), "{system}");
    assert!(!system.contains("ext-guide"), "{system}");
    assert!(!system.contains("hook-guide"), "{system}");
    assert!(!request.tools.iter().any(|t| t.name == "skill"));
}

struct FailingRequestResourceLoader;

impl loom_embed::ResourceLoader for FailingRequestResourceLoader {
    fn load(
        &self,
        _layout: &loom_layout::WorkspaceLayout,
        _project_trusted: bool,
    ) -> loom_embed::ResourceSet {
        loom_embed::ResourceSet::default()
    }

    fn load_request(
        &self,
        _request: &loom_embed::ResourceLoadRequest<'_>,
    ) -> Result<loom_embed::ResourceSet, LoomError> {
        Err(LoomError::new(
            loom_embed::ErrorKind::Config,
            "secondary host manifest load failed",
        ))
    }
}

#[tokio::test]
async fn secondary_host_exposes_resource_snapshot_and_surfaces_fallible_loader_errors() {
    let fixture = NonEmptySkillsFixture::create(false).await;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = fixture.builder(provider.clone()).build_session().unwrap();

    let snapshot = session.resource_snapshot();
    assert_eq!(snapshot.generation, 1);
    assert!(snapshot.has_model_invocable_skills);
    assert_eq!(snapshot.model_index_digest.len(), 64);

    // Swapping the session's live ResourceSnapshotHandle immediately updates
    // the auto-registered SkillTool without rebuilding the session.
    let tool = session
        .session()
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be registered");
    let handle = session.resource_snapshot_handle();
    let replacement = Arc::new(loom_embed::ResourceSet {
        skills: vec![Skill::inline(
            "swapped-guide",
            "Swapped secondary skill",
            "SWAPPED BODY",
            loom_embed::SkillOrigin::inline(loom_embed::SkillOriginScope::User, "swapped-guide"),
        )],
        ..loom_embed::ResourceSet::default()
    });
    handle.swap(Arc::new(loom_embed::ResourceSnapshot::from_resources(
        2,
        2,
        replacement,
        &loom_embed::DefaultSkillIndexRenderer,
        None,
        true,
    )));
    assert_eq!(session.resource_snapshot().generation, 2);

    let swapped_out = tool
        .execute(json!({"name": "swapped-guide"}), ToolContext::default())
        .await;
    assert!(!swapped_out.is_error, "{:?}", swapped_out.content);
    assert!(blocks_text(&swapped_out.content).contains("SWAPPED BODY"));

    // Custom fallible ResourceLoader::load_request propagates errors through build_session.
    let err = match fixture
        .builder(provider)
        .with_resource_loader(Arc::new(FailingRequestResourceLoader))
        .build_session()
    {
        Ok(_) => panic!("fallible load_request error must fail build_session"),
        Err(err) => err,
    };
    assert_eq!(err.kind, loom_embed::ErrorKind::Config);
    assert!(
        err.message.contains("secondary host manifest load failed"),
        "{err}"
    );
}
