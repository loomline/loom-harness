mod session_support;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Message, ModelEvent, Role, ToolContext,
};
use loom_resources::{
    DefaultSkillIndexRenderer, PromptTemplate, ResourceSet, ResourceSnapshot, ResourceSource,
    Skill, SkillOrigin, SkillOriginScope,
};
use loom_runtime::{ContextReport, ContextReportObserver, EpochSwitchReason, RuntimeHooks};
use loom_session::MicroCompactionConfig;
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

struct RecordingObserver(Arc<Mutex<Vec<ContextReport>>>);

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.0.lock().unwrap().push(report.clone());
    }
}

#[tokio::test]
async fn set_context_report_observer_after_microcompaction_preserves_observer_state() {
    let env = TestEnv::new();
    let long_body = format!("OBSERVER STATE BODY {}", "z".repeat(400));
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
        // Turn 2: clock advanced -> microcompaction clears cache -> full reload.
        tool_call_turn("call-2", "skill", json!({"name": "deploy"})),
        assistant_text("reloaded turn 2"),
        // Turn 3: after set_context_report_observer in the same epoch -> must stay deduplicated.
        tool_call_turn("call-3", "skill", json!({"name": "deploy"})),
        assistant_text("deduped turn 3"),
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

    // Turn 1: full body loaded into cache.
    assert_eq!(
        session
            .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    // Advance clock past idle TTL so Turn 2 triggers Microcompact (epoch 2).
    *clock_now.lock().unwrap() += Duration::from_secs(120);
    assert_eq!(
        session
            .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let turn2_report = session.last_context_report().expect("turn 2 report");
    let microcompact_epoch = turn2_report.context_epoch;
    assert!(turn2_report.microcompacted_count > 0);
    let requests = provider.requests();
    let turn2_tool = blocks_text(&requests[3].messages.last().unwrap().content);
    assert!(
        turn2_tool.contains("OBSERVER STATE BODY"),
        "expected full reload after microcompaction: {turn2_tool}"
    );
    assert_eq!(session.skill_load_cache().len(), 1);

    // Replace host observer AFTER microcompaction within the same epoch.
    let later_reports = Arc::new(Mutex::new(Vec::new()));
    session.set_context_report_observer(Some(Arc::new(RecordingObserver(Arc::clone(
        &later_reports,
    )))));

    // Turn 3: frozen overrides replay in the same epoch (microcompacted_count > 0,
    // epoch_switch_reason == None). The preserved observer instance must NOT reset
    // its state or spuriously clear SkillLoadCache.
    assert_eq!(
        session
            .run_turn("turn 3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let observed = later_reports.lock().unwrap().clone();
    assert!(
        !observed.is_empty(),
        "new host observer must receive reports"
    );
    assert_eq!(observed[0].context_epoch, microcompact_epoch);
    assert_eq!(observed[0].epoch_switch_reason, None);
    assert!(observed[0].microcompacted_count > 0);
    assert_ne!(
        observed[0].epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );

    let requests = provider.requests();
    let turn3_tool = blocks_text(&requests[5].messages.last().unwrap().content);
    assert!(
        turn3_tool.contains("already loaded in this session"),
        "replacing host observer must not reset skill cache observer state: {turn3_tool}"
    );
}

#[tokio::test]
async fn swap_resource_snapshot_updates_commands_and_skill_tool_consistently() {
    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "alpha",
        "Initial skill",
        "ALPHA BODY",
    );

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let mut session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new(),
    );
    let tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be registered");

    // 1. Direct swap via ResourceSnapshotHandle updates command_infos,
    // protocol_command_infos, run_command, and SkillTool without split-brain.
    let swapped_set = Arc::new(ResourceSet {
        skills: vec![Skill::inline(
            "beta",
            "Swapped skill",
            "BETA BODY $1",
            SkillOrigin::inline(SkillOriginScope::User, "beta"),
        )],
        templates: vec![PromptTemplate {
            name: "greet".to_string(),
            description: Some("Greeting template".to_string()),
            body: "Hello $1".to_string(),
            source: ResourceSource::User,
            path: "prompts/greet.md".into(),
            filter_scope: None,
        }],
        ..ResourceSet::default()
    });
    let handle = session.resource_snapshot_handle();
    handle.swap(Arc::new(ResourceSnapshot::from_resources(
        2,
        2,
        swapped_set,
        &DefaultSkillIndexRenderer,
        None,
        true,
    )));

    let cmds = session.command_infos();
    assert!(cmds.iter().any(|c| c.name == "skill:beta"), "{cmds:?}");
    assert!(cmds.iter().any(|c| c.name == "greet"), "{cmds:?}");
    assert!(!cmds.iter().any(|c| c.name == "skill:alpha"), "{cmds:?}");

    let proto_cmds = session.protocol_command_infos();
    assert!(
        proto_cmds.iter().any(|c| c.name == "skill:beta"),
        "{proto_cmds:?}"
    );
    assert!(
        !proto_cmds.iter().any(|c| c.name == "skill:alpha"),
        "{proto_cmds:?}"
    );

    let beta_cmd = session.run_command("skill:beta", "world").await.unwrap();
    assert!(beta_cmd.contains("BETA BODY world"), "{beta_cmd}");
    assert!(session.run_command("skill:alpha", "").await.is_err());
    assert_eq!(
        session.run_command("greet", "world").await.unwrap(),
        "Hello world"
    );

    let tool_out = tool
        .execute(
            json!({"name": "beta", "args": "live"}),
            ToolContext::default(),
        )
        .await;
    assert!(!tool_out.is_error, "{:?}", tool_out.content);
    assert!(blocks_text(&tool_out.content).contains("BETA BODY live"));

    // 2. Session-level swap_resource_snapshot also keeps session.resources() synchronized.
    let third_set = Arc::new(ResourceSet {
        skills: vec![Skill::inline(
            "gamma",
            "Third skill",
            "GAMMA BODY",
            SkillOrigin::inline(SkillOriginScope::User, "gamma"),
        )],
        ..ResourceSet::default()
    });
    let prev = session.swap_resource_snapshot(Arc::new(ResourceSnapshot::from_resources(
        3,
        3,
        third_set,
        &DefaultSkillIndexRenderer,
        None,
        true,
    )));
    assert_eq!(prev.generation, 2);
    assert_eq!(session.resource_snapshot().generation, 3);
    assert!(session.resources().skill("gamma").is_some());
    assert!(session.resources().skill("beta").is_none());
    let gamma_cmd = session.run_command("skill:gamma", "").await.unwrap();
    assert!(gamma_cmd.contains("GAMMA BODY"), "{gamma_cmd}");
}

#[cfg(feature = "extensions")]
#[tokio::test]
async fn rejected_reload_before_commit_never_exposes_candidate_snapshot_to_live_handle() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use loom_core::LoomError;
    use loom_ext::abi::{
        AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
    };
    use loom_ext_host::{NativeExtension, StaticRustAdapter};
    use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
    use loom_runtime::session::{RebuildHook, RebuildView};

    struct NoopExtension;

    impl NativeExtension for NoopExtension {
        fn id(&self) -> &str {
            "noop-ext"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("noop-ext")
        }

        fn manifest(&self) -> AbiManifest {
            let mut manifest = AbiManifest::minimal("noop-ext", "0.1.0");
            manifest.runtime = Some("native".to_string());
            manifest
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            Ok(ExtensionContribution::new("noop-ext", self.origin()))
        }
    }

    #[derive(Default)]
    struct HookAudit {
        candidate_gen: u64,
        candidate_has_beta: bool,
        live_gen: u64,
        live_has_beta: bool,
    }

    struct RejectingRebuildHook {
        reject: Arc<AtomicBool>,
        live_handle: Arc<Mutex<Option<loom_resources::ResourceSnapshotHandle>>>,
        audit: Arc<Mutex<HookAudit>>,
    }

    impl RebuildHook for RejectingRebuildHook {
        fn before_commit(&self, view: &RebuildView<'_>) -> Result<(), LoomError> {
            if !self.reject.load(Ordering::SeqCst) {
                return Ok(());
            }
            let live = self
                .live_handle
                .lock()
                .unwrap()
                .clone()
                .expect("live handle bound");
            let mut audit = self.audit.lock().unwrap();
            audit.candidate_gen = view.resource_snapshot.generation();
            audit.candidate_has_beta = view.resource_snapshot.resources().skill("beta").is_some();
            audit.live_gen = live.generation();
            audit.live_has_beta = live.resources().skill("beta").is_some();
            Err(LoomError::config("reject candidate reload"))
        }
    }

    let env = TestEnv::new();
    write_skill(
        &env.config_dir.join("skills"),
        "alpha",
        "Initial skill",
        "ALPHA BODY",
    );

    let ext = Arc::new(NoopExtension);
    let spec_item = ExtensionLoadSpec {
        id: "noop-ext".to_string(),
        origin: ExtensionOrigin::extension("noop-ext"),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec_item])));

    let reject = Arc::new(AtomicBool::new(false));
    let live_handle_slot = Arc::new(Mutex::new(None));
    let audit = Arc::new(Mutex::new(HookAudit::default()));

    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());

    let resolved = env.resolved(&config, "model-a");
    let options = env.options().with_extension_host(Some(host_spec));
    let hooks = RuntimeHooks::new().with_rebuild_hook(Arc::new(RejectingRebuildHook {
        reject: Arc::clone(&reject),
        live_handle: Arc::clone(&live_handle_slot),
        audit: Arc::clone(&audit),
    }));

    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap();
    let live_handle = session.resource_snapshot_handle();
    *live_handle_slot.lock().unwrap() = Some(live_handle.clone());
    assert_eq!(live_handle.generation(), 1);

    let tool_before = session
        .tools()
        .iter()
        .find(|t| t.name() == "skill")
        .cloned()
        .expect("SkillTool must be registered");

    // Add a new skill on disk and reject the reload in before_commit.
    write_skill(
        &env.config_dir.join("skills"),
        "beta",
        "Candidate skill",
        "BETA CANDIDATE BODY",
    );
    reject.store(true, Ordering::SeqCst);

    let err = session
        .try_reload_extensions()
        .expect_err("before_commit rejection must fail reload");
    assert!(err.message.contains("reject candidate reload"), "{err}");

    {
        let observed = audit.lock().unwrap();
        assert_eq!(observed.candidate_gen, 2);
        assert!(observed.candidate_has_beta);
        assert_eq!(
            observed.live_gen, 1,
            "live handle must not be mutated before before_commit succeeds"
        );
        assert!(
            !observed.live_has_beta,
            "concurrent readers must never observe rejected candidate snapshot"
        );
    }

    // Live session and SkillTool remain untouched at generation 1.
    assert_eq!(session.resource_snapshot().generation, 1);
    assert!(session.resources().skill("beta").is_none());
    let beta_rejected = tool_before
        .execute(json!({"name": "beta"}), ToolContext::default())
        .await;
    assert!(beta_rejected.is_error);

    // Allow commit: live handle advances to generation 2 and existing/new SkillTool observe beta.
    reject.store(false, Ordering::SeqCst);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(session.resource_snapshot().generation, 2);
    assert!(session.resources().skill("beta").is_some());

    let beta_committed = tool_before
        .execute(json!({"name": "beta"}), ToolContext::default())
        .await;
    assert!(!beta_committed.is_error, "{:?}", beta_committed.content);
    assert!(blocks_text(&beta_committed.content).contains("BETA CANDIDATE BODY"));

    // Repeating reload when extensions reload but resources did not change
    // must NOT bump the resource snapshot generation.
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(session.resource_snapshot().generation, 2);
}
