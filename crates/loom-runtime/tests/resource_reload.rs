mod session_support;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    Role, ToolGroup,
};
use loom_layout::WorkspaceLayout;
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction};
use loom_resources::{
    DefaultResourceLoader, ResourceDiagnosticSeverity, ResourceFilterSet, ResourceLoadRequest,
    ResourceLoader, ResourceSet,
};
use loom_runtime::session::{RebuildHook, RebuildView};
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, CommandSpec, EpochSwitchReason, ResourceReloadPolicy,
    RuntimeCommandHandler, RuntimeHooks, RuntimeSession, SkillsRuntimeConfig,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, TestTool, bypass_config};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(root: &Path, name: &str, frontmatter_extra: &str, description: &str, body: &str) {
    let extra = if frontmatter_extra.is_empty() {
        String::new()
    } else {
        format!("{frontmatter_extra}\n")
    };
    write_file(
        &root.join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n{extra}---\n{body}\n"),
    );
}

fn tool_call_turn(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::new(
        Role::Assistant,
        vec![ContentBlock::tool_call(call_id, name, args)],
    ))]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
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

struct ToggleableResourceLoader {
    fail_message: Arc<Mutex<Option<String>>>,
    inner: DefaultResourceLoader,
}

impl ToggleableResourceLoader {
    fn new(fail_message: Arc<Mutex<Option<String>>>) -> Self {
        Self {
            fail_message,
            inner: DefaultResourceLoader::new(),
        }
    }
}

impl ResourceLoader for ToggleableResourceLoader {
    fn load(&self, layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet {
        self.inner.load(layout, project_trusted)
    }

    fn load_with_filters(
        &self,
        layout: &WorkspaceLayout,
        project_trusted: bool,
        filters: &ResourceFilterSet,
    ) -> ResourceSet {
        self.inner
            .load_with_filters(layout, project_trusted, filters)
    }

    fn load_request(&self, request: &ResourceLoadRequest<'_>) -> Result<ResourceSet, LoomError> {
        if let Some(message) = self.fail_message.lock().unwrap().clone() {
            return Err(LoomError::new(ErrorKind::Config, message));
        }
        self.inner.load_request(request)
    }
}

struct ToggleableRebuildHook {
    fail_commit: Arc<AtomicBool>,
}

impl RebuildHook for ToggleableRebuildHook {
    fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), LoomError> {
        if self.fail_commit.load(Ordering::Acquire) {
            return Err(LoomError::new(
                ErrorKind::Config,
                "rebuild rejected before commit",
            ));
        }
        Ok(())
    }
}

struct ReloadCommandHandler;

#[async_trait]
impl RuntimeCommandHandler for ReloadCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        _args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let report = ctx.reload_resources()?;
        Ok(CommandExecutionOutcome::new(format!(
            "gen={} added={:?} updated={:?} removed={:?} invalid={:?}",
            report.generation, report.added, report.updated, report.removed, report.invalid
        )))
    }
}

#[tokio::test]
async fn extensionless_reload_reports_added_updated_removed_and_invalid_skill_diffs() {
    let env = TestEnv::new();
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "alpha", "", "Alpha initial", "ALPHA BODY");
    write_skill(&skills_root, "gamma", "", "Gamma initial", "GAMMA BODY");

    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let reload_cmd = CommandInfo {
        name: "skills-reload".to_string(),
        description: "Reload skills".to_string(),
        kind: CommandKind::Builtin,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    };
    let hooks = RuntimeHooks::new().with_command_spec(CommandSpec::handler(
        reload_cmd,
        Arc::new(ReloadCommandHandler),
    ));
    let options = env.options().without_extensions();

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap();
    assert_eq!(session.resource_snapshot().generation, 1);

    // Mutate disk skills: update alpha, add beta, remove gamma, and add an invalid skill.
    write_skill(&skills_root, "alpha", "", "Alpha updated", "ALPHA BODY");
    write_skill(&skills_root, "beta", "", "Beta new", "BETA BODY");
    fs::remove_dir_all(skills_root.join("gamma")).unwrap();
    write_file(
        &skills_root.join("broken").join("SKILL.md"),
        "---\nname: [unterminated\n---\nBROKEN BODY\n",
    );

    let report = session.reload_resources().unwrap();
    assert_eq!(report.added, vec!["beta"]);
    assert_eq!(report.updated, vec!["alpha"]);
    assert_eq!(report.removed, vec!["gamma"]);
    assert_eq!(report.invalid, vec!["broken"]);
    assert_eq!(report.generation, 2);
    assert!(report.model_index_changed);
    assert!(report.commands_changed);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diag| diag.severity == ResourceDiagnosticSeverity::Error)
    );

    // Verify CommandContext::reload_resources works through CommandRegistry.
    fs::remove_dir_all(skills_root.join("broken")).unwrap();
    write_skill(&skills_root, "delta", "", "Delta via command", "DELTA BODY");
    let outcome = session
        .run_command_outcome("skills-reload", "")
        .await
        .unwrap();
    assert!(
        outcome.output.contains("gen=3") && outcome.output.contains("added=[\"delta\"]"),
        "unexpected command output: {}",
        outcome.output
    );
}

#[tokio::test]
async fn fatal_loader_error_and_rebuild_rejection_preserve_snapshot_generation_and_cache() {
    let env = TestEnv::new();
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "alpha", "", "Alpha initial", "ALPHA BODY");

    let fail_message = Arc::new(Mutex::new(None));
    let loader = Arc::new(ToggleableResourceLoader::new(Arc::clone(&fail_message)));
    let fail_commit = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("call-1", "skill", json!({"name": "alpha"})),
        assistant_text("loaded alpha"),
    ]));

    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let options = env
        .options()
        .without_extensions()
        .with_resource_loader(loader);
    let hooks = RuntimeHooks::new().with_rebuild_hook(Arc::new(ToggleableRebuildHook {
        fail_commit: Arc::clone(&fail_commit),
    }));

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();

    // Populate skill_load_cache.
    assert_eq!(
        session
            .run_turn("load alpha", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.skill_load_cache().len(), 1);
    let prev_snapshot = session.resource_snapshot();

    // Fatal loader error must leave snapshot, generation, and cache untouched.
    *fail_message.lock().unwrap() = Some("manifest corrupted".to_string());
    let err = session
        .reload_resources()
        .expect_err("fatal loader error must fail reload_resources");
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("manifest corrupted"));
    assert_eq!(
        session.resource_snapshot().generation,
        prev_snapshot.generation
    );
    assert_eq!(
        session.resource_snapshot().resources,
        prev_snapshot.resources
    );
    assert_eq!(session.skill_load_cache().len(), 1);

    // Clear loader error, edit description, and fail rebuild_hook::before_commit.
    *fail_message.lock().unwrap() = None;
    write_skill(&skills_root, "alpha", "", "Alpha changed", "ALPHA BODY");
    fail_commit.store(true, Ordering::Release);

    let err = session
        .reload_resources()
        .expect_err("before_commit failure must roll back reload_resources");
    assert!(err.message.contains("rebuild rejected before commit"));
    assert_eq!(
        session.resource_snapshot().generation,
        prev_snapshot.generation
    );
    assert_eq!(
        session.resources().skills[0].description,
        "Alpha initial",
        "snapshot must not swap before before_commit succeeds"
    );
    assert_eq!(session.skill_load_cache().len(), 1);
}

#[cfg(feature = "extensions")]
#[tokio::test]
async fn fatal_discovery_hook_error_preserves_snapshot_while_invalid_item_records_diff() {
    use loom_ext::abi::{
        ABI_API_VERSION, AbiExecutionScope, AbiManifest, AbiResourceDiscoveryHook,
        ExtensionContribution, ExtensionOrigin, HostServiceRouter,
    };
    use loom_ext_host::{NativeExtension, StaticRustAdapter};
    use loom_runtime::{ExtensionHostSpec, InMemoryRuntimeSource};

    enum HookMode {
        Healthy,
        FatalError,
        InvalidItem,
    }

    struct ToggleDiscoveryHook {
        mode: Arc<Mutex<HookMode>>,
    }

    #[async_trait]
    impl AbiResourceDiscoveryHook for ToggleDiscoveryHook {
        async fn discover(
            &self,
            _context: serde_json::Value,
            _scope: &AbiExecutionScope,
        ) -> Result<serde_json::Value, LoomError> {
            match *self.mode.lock().unwrap() {
                HookMode::Healthy => Ok(json!({
                    "skills": [{
                        "name": "hook-skill",
                        "description": "Provided by hook",
                        "body": "HOOK BODY"
                    }]
                })),
                HookMode::FatalError => Err(LoomError::new(
                    ErrorKind::Internal,
                    "discovery hook fatal failure",
                )),
                HookMode::InvalidItem => Ok(json!({
                    "skills": [
                        {
                            "name": "hook-skill",
                            "description": "Provided by hook",
                            "body": "HOOK BODY"
                        },
                        {
                            "name": "hook-bad",
                            "description": "",
                            "body": "Empty description"
                        }
                    ]
                })),
            }
        }
    }

    struct DiscoveryExt {
        mode: Arc<Mutex<HookMode>>,
    }

    #[async_trait]
    impl NativeExtension for DiscoveryExt {
        fn id(&self) -> &str {
            "discovery-ext"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("discovery-ext")
        }

        fn manifest(&self) -> AbiManifest {
            AbiManifest {
                id: "discovery-ext".to_string(),
                name: "discovery-ext".to_string(),
                version: "0.1.0".to_string(),
                api_version: ABI_API_VERSION,
                runtime: Some("native".to_string()),
                requires: vec!["hook:register".to_string(), "skill:register".to_string()],
                ..AbiManifest::default()
            }
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contrib = ExtensionContribution::new(self.id(), self.origin());
            contrib
                .resource_discovery_hooks
                .push(Arc::new(ToggleDiscoveryHook {
                    mode: Arc::clone(&self.mode),
                }));
            Ok(contrib)
        }
    }

    let env = TestEnv::new();
    let mode = Arc::new(Mutex::new(HookMode::Healthy));
    let adapter = Arc::new(
        StaticRustAdapter::new().with_extension(Arc::new(DiscoveryExt {
            mode: Arc::clone(&mode),
        })),
    );
    let source = Arc::new(InMemoryRuntimeSource::new(adapter.extension_specs()));
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(source);

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("call-1", "skill", json!({"name": "hook-skill"})),
        assistant_text("loaded hook skill"),
    ]));
    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let options = env.options().with_extension_host_spec(host_spec);
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("load hook skill", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.skill_load_cache().len(), 1);
    let prev_gen = session.resource_snapshot().generation;

    // Fatal hook error aborts reload and preserves previous snapshot & cache.
    *mode.lock().unwrap() = HookMode::FatalError;
    let err = session
        .reload_resources()
        .expect_err("fatal discovery hook error must abort reload");
    assert!(err.message.contains("discovery hook fatal failure"));
    assert_eq!(session.resource_snapshot().generation, prev_gen);
    assert_eq!(session.resources().skills.len(), 1);
    assert_eq!(session.skill_load_cache().len(), 1);

    // Per-item invalid contribution inside Ok(DiscoveredResources) commits and reports invalid diff.
    *mode.lock().unwrap() = HookMode::InvalidItem;
    let report = session
        .reload_resources()
        .expect("per-item invalid skill must not fail reload");
    assert_eq!(report.invalid, vec!["hook-bad"]);
    assert!(report.added.is_empty());
    assert!(report.updated.is_empty());
    assert!(report.removed.is_empty());
    assert!(!report.model_index_changed);
    assert_eq!(report.generation, prev_gen + 1);
}

#[tokio::test]
async fn reload_epoch_invariants_for_description_body_slash_only_and_budget_omitted() {
    let env = TestEnv::new();
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "alpha", "", "Alpha description", "BODY ONE");
    write_skill(
        &skills_root,
        "slash-only",
        "disable-model-invocation: true",
        "Slash only initial",
        "SLASH BODY",
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: initial request + load alpha.
        tool_call_turn("c1", "skill", json!({"name": "alpha"})),
        assistant_text("t1"),
        // Turn 2: after body-only edit (no reload needed) -> no epoch switch, reads new body.
        tool_call_turn("c2", "skill", json!({"name": "alpha"})),
        assistant_text("t2"),
        // Turn 3: latch bumped catalog_generation > 1.
        assistant_text("t3"),
        // Turn 4: after slash-only edit + reload_resources (with catalog_generation > 1) -> no epoch switch!
        assistant_text("t4"),
        // Turn 5: after alpha description edit + reload_resources -> SystemPromptChanged epoch bump!
        assistant_text("t5"),
    ]));

    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(TestTool::new("deferred_probe").read_only()))
        .with_tool_groups(vec![ToolGroup::new(
            "extra",
            "Extra deferred tools",
            vec!["deferred_probe".to_string()],
            false,
        )]);
    let options = env.options().without_extensions();

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::clone(&provider) as Arc<dyn loom_core::ModelProvider>),
        options,
        hooks,
    )
    .unwrap();

    // Turn 1: establish initial context epoch.
    session
        .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let epoch_after_t1 = session.context_epoch();

    // Body-only edit on alpha: no reload needed, SkillTool reads updated body, no epoch bump.
    write_skill(&skills_root, "alpha", "", "Alpha description", "BODY TWO");
    session
        .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.context_epoch(), epoch_after_t1);
    let requests = provider.requests();
    let t2_tool_result = blocks_text(&requests[3].messages.last().unwrap().content);
    assert!(
        t2_tool_result.contains("BODY TWO"),
        "body-only edit must be visible without reload: {t2_tool_result}"
    );

    // Bump DynamicCatalog::catalog_generation > 1 and latch it in Turn 3 so any
    // spurious rebuild_agent() resetting catalog_generation to 1 would fire ToolSchemaChanged!
    let mut toolkit = session.toolkit().clone();
    let bumped_gen = toolkit.bump_catalog_generation();
    assert!(bumped_gen > 1);
    assert_eq!(session.toolkit().catalog_generation(), bumped_gen);

    session
        .run_turn("turn 3", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let epoch_after_t3 = session.context_epoch();
    assert_eq!(session.toolkit().catalog_generation(), bumped_gen);

    // Edit slash-only skill (disable-model-invocation: true) and toggle disable-slash-command.
    write_skill(
        &skills_root,
        "slash-only",
        "disable-model-invocation: true\ndisable-slash-command: true",
        "Slash only updated",
        "SLASH BODY",
    );
    let slash_report = session.reload_resources().unwrap();
    assert_eq!(slash_report.updated, vec!["slash-only"]);
    assert!(
        !slash_report.model_index_changed,
        "slash-only edit must not change model index"
    );
    assert!(slash_report.commands_changed);
    assert_eq!(
        session.toolkit().catalog_generation(),
        bumped_gen,
        "reload without model_index_changed must not rebuild agent or reset catalog_generation"
    );

    session
        .run_turn("turn 4", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let t4_report = session.last_context_report().unwrap();
    assert_eq!(
        session.context_epoch(),
        epoch_after_t3,
        "slash-only reload must not bump epoch: {t4_report:?}"
    );
    assert_eq!(t4_report.epoch_switch_reason, None);

    // Edit alpha's description -> model_index_changed == true -> next turn bumps SystemPromptChanged.
    write_skill(
        &skills_root,
        "alpha",
        "",
        "Alpha NEW model-visible description",
        "BODY TWO",
    );
    let desc_report = session.reload_resources().unwrap();
    assert_eq!(desc_report.updated, vec!["alpha"]);
    assert!(desc_report.model_index_changed);

    session
        .run_turn("turn 5", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let t5_report = session.last_context_report().unwrap();
    assert_eq!(
        t5_report.epoch_switch_reason,
        Some(EpochSwitchReason::SystemPromptChanged)
    );
    assert!(session.context_epoch() > epoch_after_t3);
}

#[tokio::test]
async fn reload_budget_omitted_skill_edit_preserves_catalog_generation_and_epoch() {
    let env = TestEnv::new();
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "a", "", "Short alpha", "BODY A");
    write_skill(
        &skills_root,
        "omega-omitted-very-long-skill-name-exceeding-budget",
        "",
        "Initial omitted description",
        "OMEGA BODY",
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("t1"),
        assistant_text("t2"),
    ]));
    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    // Budget fits `- a` + omission footer, forcing the long-named skill to be omitted.
    let hooks = RuntimeHooks::new().with_skills_metadata_max_bytes(Some(120));
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::clone(&provider) as Arc<dyn loom_core::ModelProvider>),
        env.options().without_extensions(),
        hooks,
    )
    .unwrap();

    let render = session.render_skills_metadata();
    assert!(
        render.omitted_count >= 1,
        "expected long-named skill to be omitted under tight budget: {render:?}"
    );
    assert!(
        !render
            .body
            .as_deref()
            .unwrap_or("")
            .contains("omega-omitted-very-long-skill-name-exceeding-budget")
    );

    // Bump DynamicCatalog::catalog_generation > 1 and latch in Turn 1.
    let mut toolkit = session.toolkit().clone();
    let bumped_gen = toolkit.bump_catalog_generation();
    assert!(bumped_gen > 1);
    session
        .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let epoch_after_t1 = session.context_epoch();

    // Edit the budget-omitted skill's description -> S0 render is unchanged -> no rebuild, no epoch.
    write_skill(
        &skills_root,
        "omega-omitted-very-long-skill-name-exceeding-budget",
        "",
        "Updated omitted description",
        "OMEGA BODY",
    );
    let report = session.reload_resources().unwrap();
    assert_eq!(
        report.updated,
        vec!["omega-omitted-very-long-skill-name-exceeding-budget"]
    );
    assert!(!report.model_index_changed);
    assert_eq!(
        session.toolkit().catalog_generation(),
        bumped_gen,
        "budget-omitted reload must preserve catalog_generation > 1"
    );

    session
        .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let t2_report = session.last_context_report().unwrap();
    assert_eq!(session.context_epoch(), epoch_after_t1);
    assert_eq!(t2_report.epoch_switch_reason, None);
}

#[tokio::test]
async fn reload_clears_skill_load_cache_only_on_catalog_change() {
    let env = TestEnv::new();
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "alpha", "", "Alpha initial", "ALPHA BODY");

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("c1", "skill", json!({"name": "alpha"})),
        assistant_text("loaded"),
    ]));
    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options().without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();

    session
        .run_turn("load alpha", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(session.skill_load_cache().len(), 1);
    let gen1 = session.resource_snapshot().generation;

    // No-op reload preserves cache and generation.
    let noop = session.reload_resources().unwrap();
    assert!(noop.added.is_empty() && noop.updated.is_empty() && noop.removed.is_empty());
    assert_eq!(noop.generation, gen1);
    assert_eq!(
        session.skill_load_cache().len(),
        1,
        "no-op reload must preserve skill_load_cache"
    );

    // Adding an unrelated malformed skill updates diagnostics and generation
    // without wiping skill_load_cache for unchanged valid skills.
    write_file(
        &skills_root.join("broken").join("SKILL.md"),
        "---\nname: [broken\n---\nBROKEN\n",
    );
    let diag_only = session.reload_resources().unwrap();
    assert!(
        diag_only.added.is_empty() && diag_only.updated.is_empty() && diag_only.removed.is_empty()
    );
    assert_eq!(diag_only.invalid, vec!["broken"]);
    assert_eq!(diag_only.generation, gen1 + 1);
    assert!(!diag_only.model_index_changed);
    assert_eq!(
        session.skill_load_cache().len(),
        1,
        "diagnostics-only reload must preserve skill_load_cache"
    );

    // Catalog change clears skill_load_cache.
    fs::remove_dir_all(skills_root.join("broken")).unwrap();
    write_skill(&skills_root, "alpha", "", "Alpha updated", "ALPHA BODY");
    let changed = session.reload_resources().unwrap();
    assert_eq!(changed.updated, vec!["alpha"]);
    assert_eq!(changed.generation, gen1 + 2);
    assert_eq!(
        session.skill_load_cache().len(),
        0,
        "catalog change must clear skill_load_cache"
    );
}

#[tokio::test]
async fn before_turn_policy_and_dirty_flag_reload_before_turn_and_continue_on_fatal_error() {
    let env = TestEnv::new();
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "alpha", "", "Alpha initial", "ALPHA BODY");

    let fail_message = Arc::new(Mutex::new(None));
    let loader = Arc::new(ToggleableResourceLoader::new(Arc::clone(&fail_message)));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("turn 1"),
        assistant_text("turn 2"),
        assistant_text("turn 3"),
        assistant_text("turn 4"),
    ]));

    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let hooks = RuntimeHooks::new().with_skills_config(
        SkillsRuntimeConfig::enabled().with_reload_policy(ResourceReloadPolicy::BeforeTurn),
    );
    let options = env
        .options()
        .without_extensions()
        .with_resource_loader(loader);

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::clone(&provider) as Arc<dyn loom_core::ModelProvider>),
        options,
        hooks,
    )
    .unwrap();

    // Turn 1: initial snapshot.
    assert_eq!(
        session
            .run_turn("t1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let gen_after_t1 = session.resource_snapshot().generation;

    // Update skill on disk; BeforeTurn policy automatically reloads before Turn 2.
    write_skill(&skills_root, "alpha", "", "Alpha reloaded", "ALPHA BODY");
    assert_eq!(
        session
            .run_turn("t2", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.resource_snapshot().generation, gen_after_t1 + 1);
    assert_eq!(session.resources().skills[0].description, "Alpha reloaded");
    let gen_after_t2 = session.resource_snapshot().generation;

    // Trigger fatal loader failure: Turn 3 must retain old snapshot, surface warning diagnostic,
    // and still complete normally!
    *fail_message.lock().unwrap() = Some("disk loader offline".to_string());
    assert_eq!(
        session
            .run_turn("t3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.resource_snapshot().generation, gen_after_t2);
    assert_eq!(session.resources().skills[0].description, "Alpha reloaded");
    assert!(session.resource_diagnostics().iter().any(|diag| {
        diag.severity == ResourceDiagnosticSeverity::Warning
            && diag.message.contains("disk loader offline")
    }));

    // Recover loader: Turn 4 clears the warning diagnostic on next successful reload.
    *fail_message.lock().unwrap() = None;
    assert_eq!(
        session
            .run_turn("t4", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert!(!session.resource_diagnostics().iter().any(|diag| {
        diag.severity == ResourceDiagnosticSeverity::Warning
            && diag.message.contains("disk loader offline")
    }));

    // Verify dirty flag handle works under Manual policy too.
    let env2 = TestEnv::new();
    let skills_root2 = env2.config_dir.join("skills");
    write_skill(&skills_root2, "alpha", "", "Manual initial", "BODY");
    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("manual turn")]));
    let config2 = bypass_config("model-a");
    let resolved2 = env2.resolved(&config2, "model-a");
    let mut manual_session = RuntimeSession::new(
        env2.paths(),
        config2,
        resolved2,
        Some(provider2),
        env2.options().without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();
    let dirty_handle = manual_session.resources_dirty_handle();
    write_skill(&skills_root2, "alpha", "", "Manual watcher update", "BODY");
    dirty_handle.store(true, Ordering::Release);
    assert!(manual_session.is_resources_dirty());
    assert_eq!(
        manual_session
            .run_turn("watcher turn", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert!(!manual_session.is_resources_dirty());
    assert_eq!(
        manual_session.resources().skills[0].description,
        "Manual watcher update"
    );
}

#[test]
fn dirty_flag_survives_concurrent_watcher_write_and_failed_reload() {
    struct ConcurrentWatcherLoader {
        dirty_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
        set_dirty_once: Arc<AtomicBool>,
        fail: Arc<AtomicBool>,
        inner: DefaultResourceLoader,
    }

    impl ResourceLoader for ConcurrentWatcherLoader {
        fn load(&self, layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet {
            self.inner.load(layout, project_trusted)
        }

        fn load_with_filters(
            &self,
            layout: &WorkspaceLayout,
            project_trusted: bool,
            filters: &ResourceFilterSet,
        ) -> ResourceSet {
            self.inner
                .load_with_filters(layout, project_trusted, filters)
        }

        fn load_request(
            &self,
            request: &ResourceLoadRequest<'_>,
        ) -> Result<ResourceSet, LoomError> {
            if self.set_dirty_once.swap(false, Ordering::AcqRel)
                && let Some(flag) = self.dirty_slot.lock().unwrap().as_ref()
            {
                flag.store(true, Ordering::Release);
            }
            if self.fail.load(Ordering::Acquire) {
                return Err(LoomError::new(ErrorKind::Config, "simulated reload error"));
            }
            self.inner.load_request(request)
        }
    }

    let env = TestEnv::new();
    let dirty_slot = Arc::new(Mutex::new(None));
    let set_dirty_once = Arc::new(AtomicBool::new(false));
    let fail = Arc::new(AtomicBool::new(false));
    let loader = Arc::new(ConcurrentWatcherLoader {
        dirty_slot: Arc::clone(&dirty_slot),
        set_dirty_once: Arc::clone(&set_dirty_once),
        fail: Arc::clone(&fail),
        inner: DefaultResourceLoader::new(),
    });

    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options()
            .without_extensions()
            .with_resource_loader(loader),
        RuntimeHooks::new(),
    )
    .unwrap();
    *dirty_slot.lock().unwrap() = Some(session.resources_dirty_handle());

    // A watcher setting the dirty flag mid-reload must not be overwritten on success.
    session.mark_resources_dirty();
    set_dirty_once.store(true, Ordering::Release);
    session.reload_resources().unwrap();
    assert!(
        session.is_resources_dirty(),
        "concurrent watcher dirty write during reload must survive completion"
    );

    // A failed reload must restore the dirty flag that was set before reload started.
    fail.store(true, Ordering::Release);
    assert!(session.reload_resources().is_err());
    assert!(
        session.is_resources_dirty(),
        "failed reload must preserve prior dirty state"
    );
}

#[test]
fn reload_resources_with_skills_disabled_skips_skill_io_and_reloads_templates() {
    struct LoadSkillsObserverLoader {
        observed_load_skills: Arc<Mutex<Vec<bool>>>,
        inner: DefaultResourceLoader,
    }

    impl ResourceLoader for LoadSkillsObserverLoader {
        fn load(&self, layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet {
            self.inner.load(layout, project_trusted)
        }

        fn load_with_filters(
            &self,
            layout: &WorkspaceLayout,
            project_trusted: bool,
            filters: &ResourceFilterSet,
        ) -> ResourceSet {
            self.inner
                .load_with_filters(layout, project_trusted, filters)
        }

        fn load_request(
            &self,
            request: &ResourceLoadRequest<'_>,
        ) -> Result<ResourceSet, LoomError> {
            self.observed_load_skills
                .lock()
                .unwrap()
                .push(request.load_skills);
            self.inner.load_request(request)
        }
    }

    let env = TestEnv::new();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let loader = Arc::new(LoadSkillsObserverLoader {
        observed_load_skills: Arc::clone(&observed),
        inner: DefaultResourceLoader::new(),
    });
    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let hooks = RuntimeHooks::new().with_skills_config(SkillsRuntimeConfig::disabled());
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options()
            .without_extensions()
            .with_resource_loader(loader),
        hooks,
    )
    .unwrap();

    // Add both valid and malformed skills plus a prompt template on disk.
    let skills_root = env.config_dir.join("skills");
    write_skill(&skills_root, "ignored", "", "Ignored skill", "IGNORED BODY");
    write_file(
        &skills_root.join("broken").join("SKILL.md"),
        "---\nname: [broken\n---\nBAD\n",
    );
    write_file(
        &env.config_dir.join("prompts").join("review.md"),
        "---\ndescription: Review diff\n---\nReview the staged changes.\n",
    );

    let report = session.reload_resources().unwrap();
    assert_eq!(*observed.lock().unwrap(), vec![false, false]);
    assert!(report.added.is_empty());
    assert!(report.updated.is_empty());
    assert!(report.removed.is_empty());
    assert!(report.invalid.is_empty());
    assert!(report.diagnostics.is_empty());
    assert!(!report.model_index_changed);
    assert!(report.commands_changed);
    assert!(session.resources().skills.is_empty());
    assert!(
        session
            .command_infos()
            .iter()
            .any(|cmd| cmd.name == "review")
    );
}

#[cfg(feature = "app-server")]
#[tokio::test]
async fn runtime_session_backend_rejects_reload_resources_when_subagent_is_active() {
    use loom_app_server::SessionBackend;
    use loom_runtime::RuntimeSessionBackend;

    let env = TestEnv::new();
    let config = bypass_config("model-a");
    let resolved = env.resolved(&config, "model-a");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options().without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();

    let active_subagents = Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let counter_ref = Arc::clone(&active_subagents);
    let mut backend = RuntimeSessionBackend::new(session)
        .with_active_subagents_counter(Arc::new(move |_| counter_ref.load(Ordering::Acquire)));
    let session_id = backend.session_id();

    let err = backend
        .reload_resources(&session_id)
        .await
        .expect_err("active subagent must block direct backend reload_resources");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("busy"), "unexpected error: {err}");

    active_subagents.store(0, Ordering::Release);
    let result = backend
        .reload_resources(&session_id)
        .await
        .expect("idle backend must allow reload_resources");
    assert_eq!(result.generation, 1);
}
