mod session_support;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, LoomError, Message, ModelEvent, PromptSection,
    Role, ToolContext,
};
use loom_resources::{
    BoundedSkillLoadCache, ResourceDiagnosticCode, Skill, SkillBodyReader, SkillCacheKey,
    SkillIndexRenderer, SkillLoadCache, SkillsMetadataRender,
};
use loom_runtime::{PromptParts, RuntimeHooks, SkillsRuntimeConfig};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, custom_provider_config};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
    write_file(
        &root.join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    );
}

fn tool_call_turn(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ModelEvent> {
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

struct PrefixIndexRenderer {
    prefix: String,
    degraded: usize,
}

impl SkillIndexRenderer for PrefixIndexRenderer {
    fn render(&self, skills: &[Skill], _max_bytes: Option<usize>) -> SkillsMetadataRender {
        let names: Vec<&str> = skills
            .iter()
            .filter(|s| !s.disable_model_invocation)
            .map(|s| s.name.as_str())
            .collect();
        if names.is_empty() {
            return SkillsMetadataRender {
                body: None,
                included_count: 0,
                degraded_count: 0,
                omitted_count: 0,
                total_bytes: 0,
            };
        }
        let body = format!("{}: {}", self.prefix, names.join(" | "));
        let total_bytes = body.len();
        SkillsMetadataRender {
            body: Some(body),
            included_count: names.len(),
            degraded_count: self.degraded,
            omitted_count: 0,
            total_bytes,
        }
    }
}

struct CustomPrefixBodyReader {
    tag: String,
    calls: AtomicUsize,
}

impl CustomPrefixBodyReader {
    fn new(tag: &str) -> Self {
        Self {
            tag: tag.to_string(),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SkillBodyReader for CustomPrefixBodyReader {
    async fn read_verified_body(&self, skill: &Skill) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(format!("[{}] body for {} ($1)", self.tag, skill.name))
    }
}

struct CountingLoadCache {
    inner: BoundedSkillLoadCache,
    hits: AtomicUsize,
    records: AtomicUsize,
}

impl CountingLoadCache {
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

impl SkillLoadCache for CountingLoadCache {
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
async fn runtime_auto_registers_skill_tool_injects_s0_and_deduplicates_across_model_switch() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "deploy",
        "Deploy release artifacts",
        "Run the deployment checklist carefully.",
    );

    let mut config = custom_provider_config("openai", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("call-1", "skill", json!({"name": "deploy"})),
        assistant_text("loaded first time"),
        tool_call_turn("call-2", "skill", json!({"name": "deploy"})),
        assistant_text("loaded second time"),
    ]));

    let hooks = RuntimeHooks::new().with_prompt_parts(PromptParts::new().with_role(
        PromptSection::new("role", "Role", "Generic secondary host role."),
    ));

    let mut session = env.start(config, "model-a", Some(provider.clone()), hooks);
    assert!(session.toolkit().origin_of("skill").is_some());
    assert!(
        session.system_prompt().render().contains("# Skills"),
        "default prompt must auto-inject # Skills when SkillTool is active"
    );
    assert!(
        session
            .system_prompt()
            .render()
            .contains("- deploy: Deploy release artifacts")
    );

    // First turn invokes SkillTool and populates the session SkillLoadCache.
    let end = session
        .run_turn("load deploy", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(end, AgentEndReason::Completed);
    assert_eq!(session.skill_load_cache().len(), 1);

    let requests = provider.requests();
    let system_first = requests[0].system.as_deref().unwrap();
    assert!(system_first.contains("# Skills"), "{system_first}");
    assert!(system_first.contains("deploy"), "{system_first}");
    let first_tool_result = blocks_text(&requests[1].messages.last().unwrap().content);
    assert!(
        first_tool_result.contains("Run the deployment checklist carefully."),
        "{first_tool_result}"
    );

    // Switch model (forces rebuild_agent); session SkillLoadCache must survive.
    session.switch_model("model-b").unwrap();
    assert_eq!(session.skill_load_cache().len(), 1);

    // Second turn invokes SkillTool again; it must hit the preserved cache.
    let end2 = session
        .run_turn("load deploy again", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(end2, AgentEndReason::Completed);
    let requests = provider.requests();
    let second_tool_result = blocks_text(&requests[3].messages.last().unwrap().content);
    assert!(
        second_tool_result.contains("already loaded in this session"),
        "rebuild_agent across switch_model must preserve SkillLoadCache: {second_tool_result}"
    );
}

#[test]
fn runtime_omits_s0_skills_section_when_skill_tool_is_filtered_or_not_registered() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "review",
        "Review code changes",
        "Check diffs thoroughly.",
    );

    // Case 1: `"skill"` disabled via RuntimeConfig::disabled_tools.
    let mut disabled_tool_config = custom_provider_config("openai", "anthropic", &["model-a"]);
    disabled_tool_config.model = Some("model-a".to_string());
    disabled_tool_config.disabled_tools = vec!["skill".to_string()];
    let session = env.start(
        disabled_tool_config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new(),
    );
    assert!(session.toolkit().origin_of("skill").is_none());
    assert!(
        !session.system_prompt().render().contains("# Skills"),
        "must not expose # Skills when SkillTool is filtered out"
    );

    // Case 2: `auto_register_tool = false` without host registering `"skill"`.
    let mut normal_config = custom_provider_config("openai", "anthropic", &["model-a"]);
    normal_config.model = Some("model-a".to_string());
    let hooks = RuntimeHooks::new()
        .with_skills_config(SkillsRuntimeConfig::enabled().with_auto_register_tool(false));
    let session_no_tool = env.start(
        normal_config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        hooks,
    );
    assert!(session_no_tool.toolkit().origin_of("skill").is_none());
    assert!(
        !session_no_tool
            .system_prompt()
            .render()
            .contains("# Skills"),
        "must not expose # Skills when no skill tool is in the toolkit"
    );
}

#[tokio::test]
async fn runtime_uses_injected_renderer_body_reader_and_cache_strategies() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "audit",
        "Audit workspace security",
        "Disk body should be bypassed by injected reader.",
    );

    let renderer = Arc::new(PrefixIndexRenderer {
        prefix: "CUSTOM-INDEX".to_string(),
        degraded: 1,
    });
    let reader = Arc::new(CustomPrefixBodyReader::new("REMOTE"));
    let cache = Arc::new(CountingLoadCache::new());

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let hooks = RuntimeHooks::new()
        .with_skill_index_renderer(renderer)
        .with_skill_body_reader(reader.clone())
        .with_skill_load_cache(cache.clone())
        .with_skills_metadata_max_bytes(Some(1024));

    let mut session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        hooks,
    );

    // Custom renderer drives both S0 prompt and resource_diagnostics.
    let prompt_text = session.system_prompt().render();
    assert!(prompt_text.contains("CUSTOM-INDEX: audit"), "{prompt_text}");
    let diags = session.resource_diagnostics();
    assert!(
        diags
            .iter()
            .any(|diag| diag.code == ResourceDiagnosticCode::MetadataTruncated),
        "resource_diagnostics must observe injected SkillIndexRenderer: {diags:?}"
    );

    // Custom body reader + custom cache drive SkillTool execution.
    let tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be auto-registered");
    let first = tool
        .execute(
            json!({"name": "audit", "args": "prod"}),
            ToolContext::default(),
        )
        .await;
    assert!(!first.is_error);
    let first_text = blocks_text(&first.content);
    assert!(
        first_text.contains("[REMOTE] body for audit (prod)"),
        "{first_text}"
    );
    assert_eq!(cache.records(), 1);
    assert_eq!(cache.hits(), 0);

    let second = tool
        .execute(
            json!({"name": "audit", "args": "prod"}),
            ToolContext::default(),
        )
        .await;
    assert!(!second.is_error);
    let second_text = blocks_text(&second.content);
    assert!(
        second_text.contains("already loaded in this session"),
        "{second_text}"
    );
    assert_eq!(cache.hits(), 1);

    // Custom body reader also drives `/skill:<name>` command expansion.
    let cmd_out = session.run_command("skill:audit", "staging").await.unwrap();
    assert!(cmd_out.contains("[REMOTE] body for audit (staging)"));
    assert!(reader.calls() >= 3);
}

#[tokio::test]
async fn runtime_without_skills_skips_disk_parsing_tool_s0_commands_and_diagnostics() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "deploy",
        "Deploy release artifacts",
        "Deployment body.",
    );
    // Intentionally broken SKILL.md that would produce a parse error if disk
    // skill scanning ran.
    write_file(
        &env.config_dir.join("skills/malformed/SKILL.md"),
        "---\nname: [broken yaml\n---\nbody\n",
    );
    // Prompt template should still load cleanly even when skills are disabled.
    write_file(&env.config_dir.join("prompts/hello.md"), "Hello $1");

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let hooks = RuntimeHooks::new()
        .without_skills()
        .with_skills_metadata_max_bytes(Some(1));

    let mut session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        hooks,
    );

    assert!(session.resources().skills.is_empty());
    assert!(
        session.resources().errors.is_empty(),
        "malformed SKILL.md must not be parsed when skills are disabled: {:?}",
        session.resources().errors
    );
    assert!(
        session.resource_diagnostics().is_empty(),
        "no skill diagnostics expected when disabled: {:?}",
        session.resource_diagnostics()
    );
    assert_eq!(session.resources().templates.len(), 1);
    assert!(session.toolkit().origin_of("skill").is_none());
    assert!(!session.system_prompt().render().contains("# Skills"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name.starts_with("skill:"))
    );
    assert!(
        !session
            .protocol_command_infos()
            .iter()
            .any(|cmd| cmd.name.starts_with("skill:"))
    );
    assert!(session.run_command("skill:deploy", "").await.is_err());
    assert!(session.run_command("deploy", "").await.is_err());
    assert_eq!(
        session.run_command("hello", "world").await.unwrap(),
        "Hello world"
    );
}

struct MixedDiagnosticsResourceLoader;

impl loom_resources::ResourceLoader for MixedDiagnosticsResourceLoader {
    fn load(
        &self,
        _layout: &loom_layout::WorkspaceLayout,
        _project_trusted: bool,
    ) -> loom_resources::ResourceSet {
        let mut set = loom_resources::ResourceSet::default();
        set.skills.push(Skill::inline(
            "custom-skill",
            "Custom loader skill",
            "Body",
            loom_resources::SkillOrigin::inline(
                loom_resources::SkillOriginScope::User,
                "custom-skill",
            ),
        ));
        let skill_path = std::path::PathBuf::from("skills/broken/SKILL.md");
        let skill_msg = "invalid skill frontmatter".to_string();
        set.errors.push(loom_resources::ResourceError::new(
            skill_path.clone(),
            skill_msg.clone(),
        ));
        set.diagnostics
            .push(loom_resources::ResourceDiagnostic::parse_error(
                loom_resources::ResourceKind::Skill,
                Some("broken".to_string()),
                skill_path,
                skill_msg,
            ));

        let prompt_path = std::path::PathBuf::from("prompts/broken.md");
        let prompt_msg = "invalid prompt frontmatter".to_string();
        set.errors.push(loom_resources::ResourceError::new(
            prompt_path.clone(),
            prompt_msg.clone(),
        ));
        set.diagnostics
            .push(loom_resources::ResourceDiagnostic::parse_error(
                loom_resources::ResourceKind::Prompt,
                Some("broken".to_string()),
                prompt_path,
                prompt_msg,
            ));
        set
    }
}

#[test]
fn runtime_without_skills_strips_custom_loader_skill_diagnostics_without_resurrection() {
    let env = TestEnv::new();
    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let resolved = env.resolved(&config, "model-a");
    let options = env
        .options()
        .with_resource_loader(Arc::new(MixedDiagnosticsResourceLoader));
    let session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new().without_skills(),
    )
    .unwrap();

    assert!(session.resources().skills.is_empty());
    let diags = session.resource_diagnostics();
    assert_eq!(
        diags.len(),
        1,
        "stripped skill errors must not resurrect as Other diagnostics: {diags:?}"
    );
    assert_eq!(diags[0].kind, Some(loom_resources::ResourceKind::Prompt));
    assert_eq!(diags[0].code, ResourceDiagnosticCode::ParseError);
}

struct StubCompactionHandler;

#[async_trait]
impl loom_compaction::CompactionHandler for StubCompactionHandler {
    async fn compact(
        &self,
        _request: loom_compaction::CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        Ok(Some(Vec::new()))
    }
}

#[tokio::test]
async fn skill_load_cache_clears_on_reset_switch_branch_fork_and_compaction() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "deploy",
        "Deploy release artifacts",
        "FULL DEPLOYMENT CHECKLIST",
    );

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("first reply"),
        assistant_text("second reply"),
        assistant_text("fork summary"),
    ]));
    let hooks = RuntimeHooks::new().with_compaction_handler(Arc::new(StubCompactionHandler));
    let mut session = env.start(config, "model-a", Some(provider), hooks);

    let invoke_skill = |session: &loom_runtime::RuntimeSession| {
        let tool = session
            .tools()
            .iter()
            .find(|t| t.name() == "skill")
            .cloned()
            .expect("SkillTool must be registered");
        async move {
            let res = tool
                .execute(json!({"name": "deploy"}), ToolContext::default())
                .await;
            assert!(!res.is_error, "{:?}", res.content);
            blocks_text(&res.content)
        }
    };

    // Initial load populates cache; repeat deduplicates.
    let first = invoke_skill(&session).await;
    assert!(first.contains("FULL DEPLOYMENT CHECKLIST"), "{first}");
    let dup = invoke_skill(&session).await;
    assert!(dup.contains("already loaded in this session"), "{dup}");
    assert_eq!(session.skill_load_cache().len(), 1);

    // 1. reset_to_new_session clears cache.
    let first_session_id = session.session_id().to_string();
    let second_session_id = session.reset_to_new_session().unwrap();
    assert_ne!(first_session_id, second_session_id);
    assert_eq!(session.skill_load_cache().len(), 0);
    let after_reset = invoke_skill(&session).await;
    assert!(
        after_reset.contains("FULL DEPLOYMENT CHECKLIST"),
        "expected full body after reset_to_new_session: {after_reset}"
    );

    // 2. switch_session clears cache.
    session.switch_session(&first_session_id).await.unwrap();
    assert_eq!(session.skill_load_cache().len(), 0);
    let after_switch = invoke_skill(&session).await;
    assert!(
        after_switch.contains("FULL DEPLOYMENT CHECKLIST"),
        "expected full body after switch_session: {after_switch}"
    );

    // Populate two entries so we can switch_leaf and fork cleanly.
    session
        .run_turn("hello one", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let first_leaf = session
        .load_session()
        .unwrap()
        .leaf
        .expect("leaf after first turn");
    session
        .run_turn("hello two", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    // 3. switch_leaf clears cache.
    let _ = invoke_skill(&session).await;
    assert_eq!(session.skill_load_cache().len(), 1);
    session.switch_leaf(&first_leaf, false).await.unwrap();
    assert_eq!(session.skill_load_cache().len(), 0);
    let after_branch = invoke_skill(&session).await;
    assert!(
        after_branch.contains("FULL DEPLOYMENT CHECKLIST"),
        "expected full body after switch_leaf: {after_branch}"
    );

    // 4. fork clears cache.
    assert_eq!(session.skill_load_cache().len(), 1);
    session.fork(&first_leaf).await.unwrap();
    assert_eq!(session.skill_load_cache().len(), 0);
    let after_fork = invoke_skill(&session).await;
    assert!(
        after_fork.contains("FULL DEPLOYMENT CHECKLIST"),
        "expected full body after fork: {after_fork}"
    );

    // 5. compact clears cache.
    assert_eq!(session.skill_load_cache().len(), 1);
    let _ = session.compact(true).await.unwrap();
    assert_eq!(session.skill_load_cache().len(), 0);
    let after_compact = invoke_skill(&session).await;
    assert!(
        after_compact.contains("FULL DEPLOYMENT CHECKLIST"),
        "expected full body after compact: {after_compact}"
    );
}

#[cfg(feature = "extensions")]
mod extension_skill_capability_and_override_tests {
    use super::*;
    use loom_core::{Tool, ToolOrigin, ToolResult};
    use loom_ext::abi::{
        AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
        ToolContribution,
    };
    use loom_ext_host::{NativeExtension, StaticRustAdapter};
    use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
    use loom_runtime::tools::ToolOverlayPolicy;

    struct CustomExtSkillTool;

    #[async_trait]
    impl Tool for CustomExtSkillTool {
        fn name(&self) -> &str {
            "skill"
        }

        fn description(&self) -> &str {
            "Extension-provided skill tool"
        }

        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("FROM-EXTENSION-SKILL-TOOL")
        }
    }

    struct SkillRequiringAndOverridingExtension {
        id: String,
        requires_skill_tool: bool,
        contributes_skill_tool: bool,
    }

    impl NativeExtension for SkillRequiringAndOverridingExtension {
        fn id(&self) -> &str {
            &self.id
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension(&self.id)
        }

        fn manifest(&self) -> AbiManifest {
            let mut manifest = AbiManifest::minimal(&self.id, "0.1.0");
            manifest.runtime = Some("native".to_string());
            if self.requires_skill_tool {
                manifest.requires.push("tool:skill".to_string());
            }
            if self.contributes_skill_tool {
                manifest.requires.push("tool:register".to_string());
            }
            manifest
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contribution = ExtensionContribution::new(&self.id, self.origin());
            if self.contributes_skill_tool {
                contribution.tools.push(ToolContribution::new(
                    self.origin(),
                    Arc::new(CustomExtSkillTool),
                ));
            }
            Ok(contribution)
        }
    }

    struct NoReplaceBaseToolPolicy;

    impl ToolOverlayPolicy for NoReplaceBaseToolPolicy {
        fn allow_replace_base(&self, _name: &str, _origin: &ToolOrigin) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn host_capabilities_advertise_auto_skill_tool_and_allow_extension_skill_override() {
        let env = TestEnv::new();
        write_skill(
            &env.config_dir.join("skills"),
            "deploy",
            "Deploy release artifacts",
            "Deploy body.",
        );

        let ext = Arc::new(SkillRequiringAndOverridingExtension {
            id: "skill-ext".to_string(),
            requires_skill_tool: true,
            contributes_skill_tool: true,
        });
        let manifest = ext.manifest();
        let spec_item = ExtensionLoadSpec {
            id: "skill-ext".to_string(),
            origin: ExtensionOrigin::extension("skill-ext"),
            manifest,
            root_dir: None,
            config: json!({}),
            consented_capabilities: None,
        };
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
        let host_spec = ExtensionHostSpec::new()
            .with_adapter(adapter)
            .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec_item])));

        let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
        config.model = Some("model-a".to_string());
        config.permission_mode = Some("bypass".to_string());

        let resolved = env.resolved(&config, "model-a");
        let options = env.options().with_extension_host(Some(host_spec));
        let hooks = RuntimeHooks::new().with_tool_policy(Arc::new(NoReplaceBaseToolPolicy));

        let mut session = loom_runtime::RuntimeSession::new(
            env.paths(),
            config,
            resolved,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            options,
            hooks,
        )
        .unwrap();

        let ext_errors = session.take_extension_errors();
        assert!(
            ext_errors.is_empty(),
            "extension requiring tool:skill must load when auto_register_tool is active: {ext_errors:?}"
        );

        // Extension's `"skill"` tool must win over auto-registered SkillTool even when
        // allow_replace_base == false, because the host did not supply `"skill"` in base_tools.
        assert_eq!(
            session.toolkit().origin_of("skill"),
            Some(ToolOrigin::Extension("skill-ext".to_string()))
        );
        let tool = session
            .tools()
            .iter()
            .find(|t| t.name() == "skill")
            .cloned()
            .expect("extension skill tool must be active");
        let output = tool.execute(json!({}), ToolContext::default()).await;
        assert_eq!(blocks_text(&output.content), "FROM-EXTENSION-SKILL-TOOL");
    }
}

#[tokio::test]
async fn microcompaction_clears_skill_load_cache_and_subsequent_frozen_replays_preserve_it() {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use loom_runtime::{ContextReport, ContextReportObserver, EpochSwitchReason};
    use loom_session::MicroCompactionConfig;

    let env = TestEnv::new();
    let long_body = format!("MICROCOMPACT FULL BODY {}", "x".repeat(400));
    write_skill(
        &env.config_dir.join("skills"),
        "deploy",
        "Deploy release artifacts",
        &long_body,
    );

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: initial full load.
        tool_call_turn("call-1", "skill", json!({"name": "deploy"})),
        assistant_text("loaded turn 1"),
        // Turn 2: same epoch, no idle TTL elapsed -> deduplicated.
        tool_call_turn("call-2", "skill", json!({"name": "deploy"})),
        assistant_text("deduped turn 2"),
        // Turn 3: clock advanced past idle TTL -> microcompaction clears cache -> full load.
        tool_call_turn("call-3", "skill", json!({"name": "deploy"})),
        assistant_text("reloaded turn 3"),
        // Turn 4: same microcompact epoch (frozen overrides replayed) -> deduplicated again.
        tool_call_turn("call-4", "skill", json!({"name": "deploy"})),
        assistant_text("deduped turn 4"),
    ]));

    let clock_now = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock_now);
    let hooks = RuntimeHooks::new()
        .with_microcompact_config(MicroCompactionConfig {
            keep_turns: 0,
            keep_batches: 0,
            max_tool_result_chars: 16,
            min_savings_tokens: 1,
            protect_errors: true,
            ..MicroCompactionConfig::default()
        })
        .with_idle_cache_ttl(Some(Duration::from_secs(60)))
        .with_projector_clock(Arc::new(move || *clock_reader.lock().unwrap()));

    let mut session = env.start(config, "model-a", Some(provider.clone()), hooks);

    struct RecordingObserver(Arc<Mutex<Vec<ContextReport>>>);
    impl ContextReportObserver for RecordingObserver {
        fn on_report(&self, report: &ContextReport) {
            self.0.lock().unwrap().push(report.clone());
        }
    }
    let reports = Arc::new(Mutex::new(Vec::new()));
    // Replacing the host observer must preserve internal skill-cache invalidation.
    session.set_context_report_observer(Some(Arc::new(RecordingObserver(Arc::clone(&reports)))));

    // Turn 1: full skill body returned.
    assert_eq!(
        session
            .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let turn1_tool = blocks_text(&requests[1].messages.last().unwrap().content);
    assert!(
        turn1_tool.contains("MICROCOMPACT FULL BODY"),
        "{turn1_tool}"
    );

    // Turn 2: deduplicated within the same epoch.
    assert_eq!(
        session
            .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let turn2_tool = blocks_text(&requests[3].messages.last().unwrap().content);
    assert!(
        turn2_tool.contains("already loaded in this session"),
        "expected dedup before microcompaction: {turn2_tool}"
    );

    // Advance projector clock past idle_cache_ttl so Turn 3 triggers Microcompact.
    *clock_now.lock().unwrap() += Duration::from_secs(120);
    assert_eq!(
        session
            .run_turn("turn 3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let observed = reports.lock().unwrap().clone();
    assert!(
        observed.iter().any(|report| {
            report.epoch_switch_reason == Some(EpochSwitchReason::Microcompact)
                && report.microcompacted_count > 0
        }),
        "expected a Microcompact report with microcompacted_count > 0: {observed:?}"
    );
    let requests = provider.requests();
    let turn3_tool = blocks_text(&requests[5].messages.last().unwrap().content);
    assert!(
        turn3_tool.contains("MICROCOMPACT FULL BODY"),
        "microcompaction must automatically invalidate SkillLoadCache: {turn3_tool}"
    );

    // Turn 4: still inside the same Microcompact epoch (frozen overrides replayed
    // with microcompacted_count > 0 and epoch_switch_reason == None); cache must NOT
    // be cleared again so the newly reloaded skill deduplicates cleanly.
    assert_eq!(
        session
            .run_turn("turn 4", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    let turn4_tool = blocks_text(&requests[7].messages.last().unwrap().content);
    assert!(
        turn4_tool.contains("already loaded in this session"),
        "frozen override replay must not clear SkillLoadCache: {turn4_tool}"
    );
}

#[tokio::test]
async fn compaction_end_event_clears_skill_load_cache_with_custom_identity_projector() {
    use std::sync::atomic::AtomicBool;

    use loom_core::{
        CompactionOutcome, CompactionTrigger, IdentityRequestProjector, Middleware,
        MiddlewareContext, ModelRequest, ModelStream, Next,
    };

    struct EmitCompactionEndOnce(AtomicBool);

    #[async_trait]
    impl Middleware for EmitCompactionEndOnce {
        async fn model_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            request: ModelRequest,
            next: Next<ModelRequest, ModelStream>,
        ) -> ModelStream {
            use futures::StreamExt;

            let emit = !self.0.swap(true, Ordering::SeqCst);
            let inner = next.call(request).await.unwrap();
            if !emit {
                return inner;
            }
            let event = ModelEvent::CompactionEnd {
                trigger: CompactionTrigger::Manual,
                outcome: CompactionOutcome::Compacted,
                error: None,
            };
            Box::pin(futures::stream::once(async move { event }).chain(inner))
        }
    }

    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "deploy",
        "Deploy release artifacts",
        "COMPACTION BACKSTOP BODY",
    );

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("compacted")]));
    let hooks = RuntimeHooks::new()
        .with_request_projector(Arc::new(IdentityRequestProjector))
        .with_extra_middleware(Arc::new(EmitCompactionEndOnce(AtomicBool::new(false))));
    let mut session = env.start(config, "model-a", Some(provider), hooks);

    let tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be registered");
    let first = tool
        .execute(json!({"name": "deploy"}), ToolContext::default())
        .await;
    assert!(blocks_text(&first.content).contains("COMPACTION BACKSTOP BODY"));
    assert_eq!(session.skill_load_cache().len(), 1);

    assert_eq!(
        session
            .run_turn(
                "trigger compaction event",
                CancellationToken::new(),
                &mut |_| {}
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(
        session.skill_load_cache().len(),
        0,
        "AgentEvent::CompactionEnd(Compacted) must clear SkillLoadCache even with custom projector"
    );
}

#[tokio::test]
async fn live_resource_snapshot_swap_updates_auto_registered_skill_tool() {
    use loom_resources::{
        DefaultSkillIndexRenderer, ResourceSet, ResourceSnapshot, SkillOrigin, SkillOriginScope,
    };

    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "alpha",
        "Initial skill",
        "ALPHA ORIGINAL BODY",
    );

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new(),
    );
    assert_eq!(session.resource_snapshot().generation, 1);

    let tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be auto-registered");

    let handle = session.resource_snapshot_handle();
    let next_set = Arc::new(ResourceSet {
        skills: vec![Skill::inline(
            "beta",
            "Reloaded skill",
            "BETA LIVE BODY",
            SkillOrigin::inline(SkillOriginScope::User, "beta"),
        )],
        ..ResourceSet::default()
    });
    let next_snapshot = Arc::new(ResourceSnapshot::from_resources(
        2,
        2,
        next_set,
        &DefaultSkillIndexRenderer,
        None,
        true,
    ));
    handle.swap(next_snapshot);
    assert_eq!(session.resource_snapshot().generation, 2);

    let beta = tool
        .execute(json!({"name": "beta"}), ToolContext::default())
        .await;
    assert!(!beta.is_error, "{:?}", beta.content);
    assert!(blocks_text(&beta.content).contains("BETA LIVE BODY"));

    let alpha = tool
        .execute(json!({"name": "alpha"}), ToolContext::default())
        .await;
    assert!(alpha.is_error);
    assert_eq!(blocks_text(&alpha.content), "unknown skill: alpha");
}
