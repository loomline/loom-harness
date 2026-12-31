use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, HookEvent, LoomError,
    Message, Middleware, ModelEvent, PromptSection, Role, StopReason, SystemPrompt, Tool,
    ToolCallPayload, ToolContext, ToolGate, ToolResult,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiCommand, AbiManifest, CommandContext, CommandOutcome,
    ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, NamedMiddleware,
    RichCommandSpec, STANDARD_CAPABILITIES, ToolContribution,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::{
    ExtensionHostSpec, ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), source).unwrap();
}

fn tool_script(tool_name: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{tool_name}",
  description = "Workspace extension tool",
  schema = {{ type = "object", properties = {{}} }},
  execute = function() return "{tool_name}" end,
}}
"#
    )
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

struct InjectTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for InjectTool {
    fn name(&self) -> &str {
        "injected_tool"
    }

    fn description(&self) -> &str {
        "Tool supplied by a custom extension host"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text("injected result")
    }
}

struct InjectHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for InjectHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before:{}", call.tool_name));
        Ok(ToolGate::Allow)
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _event: &HookEvent,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("event".to_string());
        Ok(())
    }
}

struct InjectMiddleware {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for InjectMiddleware {
    async fn system_prompt(
        &self,
        _ctx: &loom_core::MiddlewareContext<'_>,
        mut prompt: SystemPrompt,
        next: loom_core::Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        self.log.lock().unwrap().push("system_prompt".to_string());
        prompt
            .sections
            .push(PromptSection::new("injected", "Injected", "marker"));
        next.call(prompt).await?
    }
}

struct FakeCommand;

#[async_trait]
impl AbiCommand for FakeCommand {
    fn spec(&self) -> RichCommandSpec {
        let mut spec = RichCommandSpec::new("injected_command");
        spec.description = Some("Command supplied by a custom extension host".to_string());
        spec
    }

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        Ok(CommandOutcome {
            output: Some(format!(
                "fake:injected_command:{args}:{}",
                ctx.scope.session_id
            )),
            output_mode: None,
        })
    }
}

struct FakeExtension {
    tool_calls: Arc<AtomicUsize>,
    hook_log: Arc<Mutex<Vec<String>>>,
    middleware_log: Arc<Mutex<Vec<String>>>,
}

impl FakeExtension {
    fn new() -> Self {
        Self {
            tool_calls: Arc::new(AtomicUsize::new(0)),
            hook_log: Arc::new(Mutex::new(Vec::new())),
            middleware_log: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl NativeExtension for FakeExtension {
    fn id(&self) -> &str {
        "fake_host"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("fake_host")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "fake_host".to_string(),
            name: "fake_host".to_string(),
            version: "0.1.0".to_string(),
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
        let mut contrib = ExtensionContribution::new("fake_host", self.origin());
        contrib.tools.push(ToolContribution::new(
            self.origin(),
            Arc::new(InjectTool {
                calls: self.tool_calls.clone(),
            }),
        ));
        contrib
            .hooks
            .push(loom_ext::abi::HookContribution::for_points(
                [
                    loom_core::HookPoint::ToolBefore,
                    loom_core::HookPoint::RunStart,
                    loom_core::HookPoint::TurnStart,
                    loom_core::HookPoint::TurnEnd,
                    loom_core::HookPoint::RunEnd,
                    loom_core::HookPoint::RunSettled,
                    loom_core::HookPoint::ToolStart,
                    loom_core::HookPoint::ToolEnd,
                    loom_core::HookPoint::ModelCallStart,
                    loom_core::HookPoint::ModelCallEnd,
                ],
                Arc::new(InjectHook {
                    log: self.hook_log.clone(),
                }),
            ));
        contrib.middlewares.push(NamedMiddleware::for_points(
            "inject_middleware",
            [loom_core::MiddlewarePoint::SystemPrompt],
            Arc::new(InjectMiddleware {
                log: self.middleware_log.clone(),
            }),
        ));
        contrib.commands.push(Arc::new(FakeCommand));
        Ok(contrib)
    }
}

#[derive(Clone, Debug)]
struct CapturedSourceContext {
    extension_configs: BTreeMap<String, Value>,
    package_dirs: Vec<PathBuf>,
}

struct RecordingSource {
    specs: Vec<ExtensionLoadSpec>,
    contexts: Mutex<Vec<CapturedSourceContext>>,
}

impl RecordingSource {
    fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self {
            specs,
            contexts: Mutex::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<CapturedSourceContext> {
        self.contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[async_trait]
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
            });
        Ok(ExtensionSourceOutput::new(self.specs.clone()))
    }
}

fn fake_extension_spec() -> (ExtensionHostSpec, Arc<FakeExtension>, Arc<RecordingSource>) {
    let ext = Arc::new(FakeExtension::new());
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext.clone()));
    let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
    let spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(source.clone());
    (spec, ext, source)
}

#[tokio::test]
async fn custom_factory_exposes_tool_hook_middleware_and_command_in_session() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let mut config = test_config();
    config
        .extensions
        .insert("fake".to_string(), json!({"enabled": true}));
    let explicit_package = config_dir.join("packages/explicit/1.0.0");
    fs::create_dir_all(&explicit_package).unwrap();
    fs::write(
        explicit_package.join("manifest.toml"),
        "name = \"explicit\"\nversion = \"1.0.0\"\napi_version = \"1\"\nentry = \"main.lua\"\n",
    )
    .unwrap();
    fs::write(explicit_package.join("main.lua"), "-- explicit package").unwrap();
    let digest = loom_packages::package_tree_digest(&explicit_package).unwrap();
    let mut lockfile = loom_packages::Lockfile::default();
    lockfile.upsert(loom_packages::LockedPackage {
        name: "explicit".to_string(),
        version: "1.0.0".to_string(),
        source: "local:explicit".to_string(),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("explicit/1.0.0".to_string()),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&config_dir.join("packages.lock")).unwrap();

    let (spec, ext, source) = fake_extension_spec();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-1", "injected_tool", json!({})),
        assistant_text("done"),
    ]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .with_extension_host_spec(spec);
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(options)
        .build()
        .unwrap();

    assert!(session.services().extension_host_spec().is_some());
    assert!(tool_names(&session).contains(&"injected_tool".to_string()));
    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 1);
    assert!(
        infos
            .iter()
            .any(|info| info.name == "fake_host" && info.version == "0.1.0"),
        "{infos:?}"
    );
    assert!(
        session
            .command_infos()
            .iter()
            .any(|command| command.name == "injected_command"),
        "{:?}",
        session.command_infos()
    );
    let output = session
        .run_command("injected_command", "arg")
        .await
        .unwrap();
    assert!(output.starts_with("fake:injected_command:arg:"), "{output}");

    let contexts = source.captured();
    assert!(!contexts.is_empty());
    let captured = &contexts[0];
    assert_eq!(
        captured.extension_configs.get("fake"),
        Some(&json!({"enabled": true}))
    );
    assert_eq!(
        captured.package_dirs,
        vec![explicit_package.clone()],
        "custom host must receive explicit package dirs only"
    );
    assert!(
        !captured
            .package_dirs
            .iter()
            .any(|dir| dir.starts_with(config_dir.join("bundled"))),
        "custom host received bundled goal package dirs: {:?}",
        captured.package_dirs
    );
    assert!(
        !config_dir.join("bundled").exists(),
        "custom host session must not materialize the bundled goal"
    );
    assert!(!tool_names(&session).contains(&"get_goal".to_string()));

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            "hello",
            CancellationToken::new(),
            &mut |event: &AgentEvent| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == "injected_tool")));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert!(
        first.tools.iter().any(|tool| tool.name == "injected_tool"),
        "{:?}",
        first.tools
    );
    let system = first.system.as_deref().unwrap_or_default();
    assert!(system.contains("Injected"), "{system}");
    assert!(system.contains("marker"), "{system}");
    assert!(!ext.middleware_log.lock().unwrap().is_empty());
    assert!(
        ext.hook_log
            .lock()
            .unwrap()
            .contains(&"before:injected_tool".to_string())
    );
    assert_eq!(ext.tool_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_extensions_skips_workspace_extensions_bundled_goal_and_completes_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(config_dir.join("extensions")).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    fs::write(
        config_dir.join("extensions/user.lua"),
        tool_script("user_tool"),
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("ok"),
        assistant_text("second"),
    ]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .without_extensions();
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(options)
        .build()
        .unwrap();

    assert!(session.services().extension_host_spec().is_none());
    assert!(
        session
            .services()
            .extension_host_spec_for(session.config())
            .is_none()
    );
    let names = tool_names(&session);
    assert!(!names.contains(&"workspace_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"user_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"get_goal".to_string()), "{names:?}");
    assert!(!names.contains(&"create_goal".to_string()), "{names:?}");
    assert!(!names.contains(&"update_goal".to_string()), "{names:?}");
    let (_, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "loom-goal"));
    assert!(!infos.iter().any(|info| info.name == "ws"));
    assert!(!config_dir.join("bundled").exists());
    assert!(!session.reload_extensions());
    assert!(
        !config_dir.join("bundled").exists(),
        "reload with extensions disabled must not materialize the bundled goal"
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "workspace_tool")
    );
    assert!(!requests[0].tools.iter().any(|tool| tool.name == "get_goal"));

    let names = tool_names(&session);
    assert!(!names.contains(&"workspace_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"get_goal".to_string()), "{names:?}");
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn default_host_loads_workspace_extensions_and_bundled_goal() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir);
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(options)
        .build()
        .unwrap();

    assert!(session.services().extension_host_spec().is_some());
    let names = tool_names(&session);
    for expected in ["workspace_tool", "get_goal", "create_goal", "update_goal"] {
        assert!(
            names.contains(&expected.to_string()),
            "missing {expected}: {names:?}"
        );
    }
    let (generation, infos) = session.extension_infos();
    assert!(generation > 0);
    assert!(
        infos.iter().any(|info| info.name == "loom-goal"),
        "{infos:?}"
    );
    let bundled = config_dir.join("bundled/loom-goal/0.1.0");
    assert!(bundled.join("manifest.toml").is_file());
    assert!(bundled.join("config.schema.json").is_file());
    assert_eq!(
        fs::read_to_string(bundled.join("main.lua")).unwrap(),
        include_str!("../../../../extensions/loom-goal/main.lua")
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(!provider.requests().is_empty());
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn host_wide_disabled_config_skips_workspace_user_and_bundled_extensions() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(config_dir.join("extensions")).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    fs::write(
        config_dir.join("extensions/user.lua"),
        tool_script("user_tool"),
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    config.extensions_enabled = Some(false);

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir);
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(options)
        .build()
        .unwrap();

    assert!(
        session
            .services()
            .extension_host_spec_for(session.config())
            .is_none()
    );
    let names = tool_names(&session);
    for hidden in [
        "workspace_tool",
        "user_tool",
        "get_goal",
        "create_goal",
        "update_goal",
    ] {
        assert!(
            !names.contains(&hidden.to_string()),
            "host-wide disable loaded `{hidden}`: {names:?}"
        );
    }
    let (_, infos) = session.extension_infos();
    for hidden in ["loom-goal", "ws", "user"] {
        assert!(
            !infos.iter().any(|info| info.name == hidden),
            "host-wide disable reported `{hidden}`: {infos:?}"
        );
    }
    assert!(!config_dir.join("bundled").exists());
    assert!(!session.reload_extensions());
    assert!(!config_dir.join("bundled").exists());

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].tools.iter().any(|tool| tool.name == "get_goal"));
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "workspace_tool")
    );
}

#[tokio::test]
async fn host_wide_disabled_config_skips_injected_custom_host() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let mut config = test_config();
    config.extensions_enabled = Some(false);

    let (spec, _ext, source) = fake_extension_spec();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .with_extension_host_spec(spec);
    let session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap();

    assert!(source.captured().is_empty());
    assert!(
        session
            .services()
            .extension_host_spec_for(session.config())
            .is_none()
    );
    let names = tool_names(&session);
    assert!(!names.contains(&"injected_tool".to_string()), "{names:?}");
    let (_, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "fake_host"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|command| command.name == "injected_command")
    );
    assert!(!config_dir.join("bundled").exists());
}

#[cfg(not(feature = "scripting"))]
#[tokio::test]
async fn default_session_has_no_extension_host_without_scripting_feature() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir);
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(options)
        .build()
        .unwrap();

    assert!(session.services().extension_host_spec().is_none());
    let names = tool_names(&session);
    assert!(!names.contains(&"workspace_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"get_goal".to_string()), "{names:?}");
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn committed_reload_updates_delegate_tool_description_for_added_and_removed_package_subagents()
 {
    use loom_packages::{LockedPackage, Lockfile, package_tree_digest};

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let user_packages = config_dir.join("packages");
    let lock_path = config_dir.join("packages.lock");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&user_packages).unwrap();

    let (spec, _ext, _source) = fake_extension_spec();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .with_extension_host_spec(spec);
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .options(options)
        .build()
        .unwrap();

    let delegate_desc = |session: &CodingSession| -> String {
        session
            .tools()
            .iter()
            .find(|tool| tool.name() == "delegate")
            .expect("delegate tool registered")
            .description()
            .to_string()
    };
    assert!(
        !delegate_desc(&session).contains("pkg-reviewer"),
        "initial delegate description should not list pkg-reviewer: {}",
        delegate_desc(&session)
    );

    // Install a locked package contributing `pkg-reviewer` subagent and reload ONCE.
    let pkg_dir = user_packages.join("review-pack").join("1.0.0");
    fs::create_dir_all(pkg_dir.join("agents")).unwrap();
    fs::write(
        pkg_dir.join("manifest.toml"),
        "name = \"review-pack\"\nversion = \"1.0.0\"\nsubagents = [\"agents/pkg-reviewer.toml\"]\n",
    )
    .unwrap();
    fs::write(pkg_dir.join("main.lua"), "-- package\n").unwrap();
    fs::write(
        pkg_dir.join("agents").join("pkg-reviewer.toml"),
        "name = \"pkg-reviewer\"\ndescription = \"Reviews code from a package\"\nprompt = \"Review carefully.\"\n",
    )
    .unwrap();
    let digest = package_tree_digest(&pkg_dir).unwrap();
    let mut lockfile = Lockfile::new();
    lockfile.upsert(LockedPackage {
        name: "review-pack".to_string(),
        version: "1.0.0".to_string(),
        source: "local:review-pack".to_string(),
        source_origin: None,
        resolved: Default::default(),
        digest: Some(digest),
        capabilities: Vec::new(),
        installed_path: Some("review-pack/1.0.0".to_string()),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&lock_path).unwrap();

    assert!(session.try_reload_extensions().unwrap());
    let after_add = delegate_desc(&session);
    assert!(
        after_add.contains("pkg-reviewer: Reviews code from a package"),
        "delegate description must reflect newly added package subagent immediately after commit: {after_add}"
    );

    // Remove the package from the lockfile and reload ONCE -> delegate description drops it immediately.
    Lockfile::new().save(&lock_path).unwrap();
    assert!(session.try_reload_extensions().unwrap());
    let after_remove = delegate_desc(&session);
    assert!(
        !after_remove.contains("pkg-reviewer"),
        "delegate description must drop removed package subagent immediately after commit: {after_remove}"
    );
}
