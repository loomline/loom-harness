use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::hooks::{Hook, HookRegistry, ToolCallPayload, ToolGate, ToolResultAction};
use loom_core::loadout::ToolLoadout;
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolDefinition, ToolExposure, ToolOrigin,
    ToolSpec,
};
use loom_core::toolkit::{ToolGroup, Toolkit};
use loom_testing::ScriptedProvider;

struct MetaTool {
    name: &'static str,
    description: &'static str,
    schema: Value,
    exposure: ToolExposure,
    namespace: Option<&'static str>,
    default_active: bool,
    read_only: bool,
    annotations: ToolAnnotations,
    calls: Arc<AtomicUsize>,
    received: Arc<Mutex<Vec<Value>>>,
}

impl MetaTool {
    fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            schema: json!({"type": "object", "properties": {}}),
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
            read_only: false,
            annotations: ToolAnnotations::default(),
            calls: Arc::new(AtomicUsize::new(0)),
            received: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_exposure(mut self, exposure: ToolExposure) -> Self {
        self.exposure = exposure;
        self.default_active = !matches!(exposure, ToolExposure::Deferred | ToolExposure::Hidden);
        self
    }

    fn with_namespace(mut self, namespace: &'static str) -> Self {
        self.namespace = Some(namespace);
        self
    }

    fn with_default_active(mut self, default_active: bool) -> Self {
        self.default_active = default_active;
        self
    }

    fn with_schema(mut self, schema: Value) -> Self {
        self.schema = schema;
        self
    }

    fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for MetaTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.namespace
    }

    fn default_active(&self) -> bool {
        self.default_active
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.received.lock().unwrap().push(args);
        ToolResult::text(format!("ran {}", self.name))
    }
}

fn arc_tool(tool: MetaTool) -> (Arc<dyn Tool>, Arc<MetaTool>) {
    let inner = Arc::new(tool);
    (inner.clone() as Arc<dyn Tool>, inner)
}

fn names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.name().to_string()).collect()
}

fn definition_names(toolkit: &Toolkit) -> Vec<String> {
    toolkit
        .active_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect()
}

fn text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

// --- tool metadata -------------------------------------------------------

#[test]
fn exposure_defaults_serde_and_default_active_semantics() {
    let plain = MetaTool::new("plain", "plain tool");
    assert_eq!(plain.exposure(), ToolExposure::Direct);
    assert_eq!(plain.namespace(), None);
    assert!(plain.default_active());
    assert_eq!(plain.annotations(), ToolAnnotations::default());
    assert_eq!(ToolExposure::default(), ToolExposure::Direct);

    for (exposure, serialized, default_active) in [
        (ToolExposure::Direct, "direct", true),
        (ToolExposure::Deferred, "deferred", false),
        (ToolExposure::Hidden, "hidden", false),
        (ToolExposure::ModelOnly, "model_only", true),
    ] {
        assert_eq!(serde_json::to_value(exposure).unwrap(), json!(serialized));
        assert_eq!(
            serde_json::from_value::<ToolExposure>(json!(serialized)).unwrap(),
            exposure
        );
        let tool = MetaTool::new("t", "t").with_exposure(exposure);
        assert_eq!(tool.default_active(), default_active);
    }

    // A Deferred tool may opt into default activation.
    let deferred = MetaTool::new("d", "d")
        .with_exposure(ToolExposure::Deferred)
        .with_default_active(true);
    assert!(deferred.default_active());
}

#[test]
fn tool_annotations_default_false_and_serde_tolerates_partial_fields() {
    let annotations = ToolAnnotations::default();
    assert!(!annotations.read_only_hint);
    assert!(!annotations.destructive_hint);
    assert!(!annotations.idempotent_hint);
    assert!(!annotations.open_world_hint);
    assert_eq!(serde_json::to_value(annotations).unwrap(), json!({}));

    let parsed: ToolAnnotations =
        serde_json::from_value(json!({"read_only_hint": true, "open_world_hint": true})).unwrap();
    assert!(parsed.read_only_hint);
    assert!(!parsed.destructive_hint);
    assert!(!parsed.idempotent_hint);
    assert!(parsed.open_world_hint);

    let full = ToolAnnotations {
        read_only_hint: true,
        destructive_hint: true,
        idempotent_hint: true,
        open_world_hint: true,
        file_edit_hint: true,
        shell_command_arg: Some("cmd".to_string()),
        workdir_arg: Some("dir".to_string()),
        path_arg: Some("file".to_string()),
    };
    let value = serde_json::to_value(&full).unwrap();
    assert_eq!(value["destructive_hint"], json!(true));
    assert_eq!(value["file_edit_hint"], json!(true));
    assert_eq!(value["shell_command_arg"], json!("cmd"));
    assert_eq!(value["workdir_arg"], json!("dir"));
    assert_eq!(value["path_arg"], json!("file"));
    assert_eq!(
        serde_json::from_value::<ToolAnnotations>(value).unwrap(),
        full
    );
}

#[test]
fn tool_spec_carries_metadata_and_definition_stays_model_visible_only() {
    let annotations = ToolAnnotations {
        read_only_hint: true,
        ..ToolAnnotations::default()
    };
    let tool = MetaTool::new("fetch", "fetch a url")
        .with_exposure(ToolExposure::Deferred)
        .with_namespace("web")
        .with_annotations(annotations.clone())
        .with_read_only(true);
    let spec: ToolSpec = tool.spec();
    assert_eq!(spec.exposure, ToolExposure::Deferred);
    assert_eq!(spec.namespace.as_deref(), Some("web"));
    assert!(!spec.default_active);
    assert_eq!(spec.annotations, annotations);

    let definition = ToolDefinition::from(&spec);
    let value = serde_json::to_value(&definition).unwrap();
    assert_eq!(
        value.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["description", "name", "parameters"]
    );
    assert!(value.get("exposure").is_none());
    assert!(value.get("namespace").is_none());
    assert!(value.get("annotations").is_none());
    assert!(value.get("default_active").is_none());
}

#[test]
fn tool_result_structured_output_builders_and_serde_compatibility() {
    let plain = ToolResult::text("done");
    assert_eq!(plain.structured_output(), None);
    let error = ToolResult::error("failed");
    assert_eq!(error.structured_output(), None);
    let with_error = ToolResult::with_error(LoomError::tool("x"), "x");
    assert_eq!(with_error.structured_output(), None);
    assert_eq!(
        ToolResult::error_kind(ErrorKind::ToolError, "x").structured_output(),
        None
    );

    let structured = ToolResult::text("done").with_structured_output(json!({"ok": true}));
    assert_eq!(structured.structured_output(), Some(&json!({"ok": true})));

    let built = ToolResult::structured("model text", json!({"answer": 42}));
    assert!(!built.is_error);
    assert_eq!(text_of(&built.content), "model text");
    assert_eq!(built.structured_output(), Some(&json!({"answer": 42})));

    let value = serde_json::to_value(&structured).unwrap();
    assert_eq!(value["structured_output"], json!({"ok": true}));
    let back: ToolResult = serde_json::from_value(value).unwrap();
    assert_eq!(back, structured);

    // Legacy payloads without the field decode with None and never serialize it.
    let legacy: ToolResult = serde_json::from_value(json!({
        "content": [{"type": "text", "text": "legacy"}],
        "is_error": false
    }))
    .unwrap();
    assert_eq!(legacy.structured_output(), None);
    let plain_value = serde_json::to_value(ToolResult::text("x")).unwrap();
    assert!(plain_value.get("structured_output").is_none());
}

// --- toolkit exposure, search, loadout ----------------------------------

#[test]
fn toolkit_exposure_tiers_visibility_and_explicit_activation() {
    let direct = Arc::new(MetaTool::new("direct", "direct tool"));
    let deferred =
        Arc::new(MetaTool::new("deferred", "deferred tool").with_exposure(ToolExposure::Deferred));
    let hidden =
        Arc::new(MetaTool::new("hidden", "hidden tool").with_exposure(ToolExposure::Hidden));
    let model_only =
        Arc::new(MetaTool::new("model_only", "model tool").with_exposure(ToolExposure::ModelOnly));
    let deferred_default = Arc::new(
        MetaTool::new("deferred_default", "default deferred")
            .with_exposure(ToolExposure::Deferred)
            .with_default_active(true),
    );
    let toolkit = Toolkit::new(
        vec![
            direct.clone() as Arc<dyn Tool>,
            deferred.clone() as Arc<dyn Tool>,
            hidden.clone() as Arc<dyn Tool>,
            model_only.clone() as Arc<dyn Tool>,
            deferred_default.clone() as Arc<dyn Tool>,
        ],
        vec![],
    );

    assert_eq!(
        names(&toolkit.all_tools()),
        vec![
            "direct",
            "deferred",
            "hidden",
            "model_only",
            "deferred_default"
        ]
    );
    assert_eq!(
        names(&toolkit.active_tools()),
        vec!["direct", "model_only", "deferred_default"]
    );
    assert_eq!(
        definition_names(&toolkit),
        vec!["direct", "model_only", "deferred_default"]
    );
    assert_eq!(
        names(&toolkit.user_visible_tools()),
        vec!["direct", "deferred_default"]
    );
    assert_eq!(
        toolkit
            .user_visible_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>(),
        vec!["direct", "deferred_default"]
    );
    assert!(!toolkit.is_tool_active("deferred"));
    assert!(!toolkit.is_tool_active("hidden"));
    assert!(toolkit.is_tool_active("deferred_default"));

    assert_eq!(toolkit.activate_tool("deferred"), Ok(true));
    assert!(toolkit.is_tool_active("deferred"));
    assert_eq!(toolkit.activate_tool("deferred"), Ok(false));
    assert_eq!(
        toolkit.activate_tool("hidden"),
        Err(LoomError::config("tool is hidden: hidden"))
    );
    assert_eq!(
        toolkit.activate_tool("missing"),
        Err(LoomError::config("unknown tool: missing"))
    );
    // Hidden is never active even when the name is resolved.
    assert!(!toolkit.is_tool_active("hidden"));
}

#[test]
fn toolkit_group_gating_still_applies_to_direct_and_deferred_tools() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(MetaTool::new("read", "read files")) as Arc<dyn Tool>,
            Arc::new(MetaTool::new("gated", "gated tool").with_exposure(ToolExposure::Deferred))
                as Arc<dyn Tool>,
        ],
        vec![ToolGroup::new(
            "files",
            "file tools",
            ["read", "gated"],
            false,
        )],
    );
    assert_eq!(names(&toolkit.active_tools()), Vec::<String>::new());
    assert!(!toolkit.is_tool_active("read"));
    assert!(!toolkit.is_tool_active("gated"));

    assert_eq!(toolkit.activate_tool("gated"), Ok(true));
    assert!(toolkit.is_tool_active("gated"));
    assert!(!toolkit.is_tool_active("read"));

    toolkit.activate_group("files").unwrap();
    assert!(toolkit.is_tool_active("read"));
    assert!(toolkit.is_tool_active("gated"));
}

#[test]
fn toolkit_search_matches_namespaces_and_activates_deferred_tools_only() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(
                MetaTool::new("fetch", "fetch a url")
                    .with_exposure(ToolExposure::Deferred)
                    .with_namespace("web"),
            ) as Arc<dyn Tool>,
            Arc::new(
                MetaTool::new("crawl", "crawl pages")
                    .with_exposure(ToolExposure::Deferred)
                    .with_namespace("web"),
            ) as Arc<dyn Tool>,
            Arc::new(
                MetaTool::new("secret", "secret web tool")
                    .with_exposure(ToolExposure::Hidden)
                    .with_namespace("web"),
            ) as Arc<dyn Tool>,
            Arc::new(
                MetaTool::new("read", "read files")
                    .with_exposure(ToolExposure::Deferred)
                    .with_namespace("files"),
            ) as Arc<dyn Tool>,
        ],
        vec![],
    );
    assert_eq!(names(&toolkit.active_tools()), Vec::<String>::new());

    let by_namespace = toolkit.search_and_activate("WEB");
    assert_eq!(by_namespace.matched_namespaces, vec!["web"]);
    assert_eq!(by_namespace.matched_tools, vec!["crawl", "fetch"]);
    assert_eq!(by_namespace.newly_active_tools, vec!["crawl", "fetch"]);
    assert_eq!(by_namespace.total_matches, 2);
    assert!(toolkit.is_tool_active("fetch"));
    assert!(toolkit.is_tool_active("crawl"));
    assert!(!toolkit.is_tool_active("secret"));
    assert!(!toolkit.is_tool_active("read"));

    let by_tool = toolkit.search_and_activate("read");
    assert_eq!(by_tool.matched_tools, vec!["read"]);
    assert_eq!(by_tool.matched_namespaces, vec!["files"]);
    assert_eq!(by_tool.newly_active_tools, vec!["read"]);
    assert!(toolkit.is_tool_active("read"));

    let hidden = toolkit.search_and_activate("secret");
    assert!(hidden.matched_groups.is_empty());
    assert!(hidden.matched_namespaces.is_empty());
    assert!(hidden.matched_tools.is_empty());
    assert!(hidden.newly_active_tools.is_empty());
    assert!(!toolkit.is_tool_active("secret"));
}

#[test]
fn loadout_narrows_ceiling_and_enables_only_allowed_deferred_tools() {
    let annotations = ToolAnnotations {
        read_only_hint: true,
        ..ToolAnnotations::default()
    };
    let toolkit = Toolkit::new_with_origins(
        vec![
            (
                Arc::new(
                    MetaTool::new("read", "read files")
                        .with_read_only(true)
                        .with_annotations(annotations),
                ) as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(
                    MetaTool::new("fetch", "fetch a url")
                        .with_exposure(ToolExposure::Deferred)
                        .with_namespace("web"),
                ) as Arc<dyn Tool>,
                ToolOrigin::Extension("goal".into()),
            ),
            (
                Arc::new(MetaTool::new("gated", "gated tool")) as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(MetaTool::new("hidden", "hidden").with_exposure(ToolExposure::Hidden))
                    as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
        ],
        vec![ToolGroup::new("g", "group", ["gated"], false)],
    );

    let mut loadout = toolkit.loadout();
    assert_eq!(loadout.descriptors().len(), 4);
    let fetch = loadout
        .descriptors()
        .iter()
        .find(|descriptor| descriptor.name == "fetch")
        .unwrap();
    assert_eq!(fetch.origin, ToolOrigin::Extension("goal".into()));
    assert_eq!(fetch.namespace.as_deref(), Some("web"));
    assert_eq!(fetch.exposure, ToolExposure::Deferred);
    assert_eq!(fetch.groups, Vec::<String>::new());
    assert!(!fetch.default_active);
    let read = loadout
        .descriptors()
        .iter()
        .find(|descriptor| descriptor.name == "read")
        .unwrap();
    assert!(read.read_only);
    assert!(read.annotations.read_only_hint);
    let gated = loadout
        .descriptors()
        .iter()
        .find(|descriptor| descriptor.name == "gated")
        .unwrap();
    assert_eq!(gated.groups, vec!["g"]);
    assert_eq!(loadout.groups().len(), 1);
    assert_eq!(
        loadout.ceiling().iter().cloned().collect::<Vec<_>>(),
        vec!["fetch", "gated", "read"]
    );
    assert!(loadout.is_active("read"));
    assert!(!loadout.is_active("fetch"));
    assert!(!loadout.is_active("gated"));
    assert!(!loadout.is_active("hidden"));

    // Disable and re-enable deferred tools.
    assert!(loadout.disable("read"));
    assert!(!loadout.disable("read"));
    assert!(!loadout.is_active("read"));
    assert!(!loadout.enable("read"));
    assert!(!loadout.enable("hidden"));
    assert!(loadout.enable("fetch"));
    assert!(!loadout.enable("fetch"));
    assert!(loadout.is_active("fetch"));
    assert!(!loadout.is_active("gated"));

    // allow_only only narrows the ceiling; it never widens it.
    let removed = loadout.allow_only(["read", "gated", "fetch"]);
    assert_eq!(removed, 0);
    let removed = loadout.allow_only(["read"]);
    assert_eq!(removed, 2);
    assert!(!loadout.in_ceiling("fetch"));
    assert!(!loadout.is_active("fetch"));
    assert!(loadout.in_ceiling("read"));
    assert!(!loadout.is_available("read"));
    assert!(!loadout.enable("fetch"));
    // Re-allowing a narrowed name keeps the ceiling narrowed.
    loadout.allow_only(["read", "fetch"]);
    assert!(!loadout.in_ceiling("fetch"));

    // Namespace denial and activation.
    let mut namespaced = toolkit.loadout();
    assert_eq!(namespaced.activate_namespace("web"), 1);
    assert!(namespaced.is_active("fetch"));
    assert_eq!(namespaced.activate_namespace("web"), 0);
    assert_eq!(namespaced.deny_namespace("web"), 1);
    assert!(!namespaced.is_active("fetch"));
    assert!(!namespaced.enable("fetch"));
    assert!(!namespaced.is_available("fetch"));
}

#[test]
fn apply_loadout_derives_narrowed_toolkit_and_preserves_origin_and_groups() {
    let extension = ToolOrigin::Extension("goal".into());
    let toolkit = Toolkit::new_with_origins(
        vec![
            (
                Arc::new(MetaTool::new("read", "read files")) as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
            (
                Arc::new(
                    MetaTool::new("fetch", "fetch a url").with_exposure(ToolExposure::Deferred),
                ) as Arc<dyn Tool>,
                extension.clone(),
            ),
            (
                Arc::new(MetaTool::new("gated", "gated tool")) as Arc<dyn Tool>,
                ToolOrigin::Builtin,
            ),
        ],
        vec![ToolGroup::new("g", "group", ["gated"], true)],
    );

    let mut loadout = toolkit.loadout();
    loadout.disable("read");
    loadout.allow_only(["fetch", "read"]);
    assert!(loadout.enable("fetch"));

    let derived = toolkit.apply_loadout(loadout);
    assert_eq!(names(&derived.all_tools()), vec!["read", "fetch", "gated"]);
    assert_eq!(names(&derived.active_tools()), vec!["fetch"]);
    assert_eq!(definition_names(&derived), vec!["fetch"]);
    assert!(!derived.is_tool_active("read"));
    assert!(!derived.is_tool_active("gated"));
    assert!(derived.is_tool_active("fetch"));
    assert_eq!(derived.origin_of("fetch"), Some(extension));
    assert_eq!(derived.origin_of("read"), Some(ToolOrigin::Builtin));

    // Derived views preserve the overlay: adding a new tool cannot widen the
    // ceiling, and replacement rebinding keeps the overlay restrictions.
    let added = derived.with_tool(Arc::new(MetaTool::new("late", "late tool")));
    assert!(!added.is_tool_active("late"));
    let replaced = derived.with_replaced_tool_origin(
        Arc::new(MetaTool::new("read", "extension read")),
        ToolOrigin::Extension("pkg".into()),
    );
    assert!(!replaced.is_tool_active("read"));
    assert_eq!(
        replaced.origin_of("read"),
        Some(ToolOrigin::Extension("pkg".into()))
    );

    // Applying another loadout can only narrow the existing ceiling further.
    let mut hook_loadout = toolkit.loadout();
    hook_loadout.allow_only(["read", "gated"]);
    assert!(hook_loadout.enable("read"));
    let narrowed = derived.apply_loadout(hook_loadout);
    assert!(!narrowed.is_tool_active("fetch"));
    assert!(!narrowed.is_tool_active("gated"));
    // read was denied by the original overlay and cannot be resurrected.
    assert!(!narrowed.is_tool_active("read"));

    // A freshly constructed loadout starts with every non-hidden tool in the
    // ceiling and default-active groups active.
    let fresh = ToolLoadout::new(
        toolkit.loadout().descriptors().to_vec(),
        toolkit.groups().to_vec(),
    );
    assert!(fresh.is_active("read"));
    assert!(fresh.is_active("gated"));
    assert!(!fresh.is_active("fetch"));
    assert!(!fresh.in_ceiling("hidden"));
}

struct NarrowingLoadoutHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for NarrowingLoadoutHook {
    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(loadout.descriptors().len().to_string());
        loadout.deny_namespace("web");
        loadout.disable("gated");
        loadout.allow_only(["read", "fetch", "gated"]);
        loadout.enable("fetch");
        Ok(())
    }
}

struct FailingLoadoutHook;

#[async_trait]
impl Hook for FailingLoadoutHook {
    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        Err(LoomError::config("loadout rejected"))
    }
}

#[test]
fn loadout_hook_narrows_without_widening_the_ceiling() {
    let toolkit = Toolkit::new(
        vec![
            Arc::new(MetaTool::new("read", "read files")) as Arc<dyn Tool>,
            Arc::new(
                MetaTool::new("fetch", "fetch a url")
                    .with_exposure(ToolExposure::Deferred)
                    .with_namespace("web"),
            ) as Arc<dyn Tool>,
            Arc::new(MetaTool::new("gated", "gated tool")) as Arc<dyn Tool>,
            Arc::new(MetaTool::new("other", "other tool")) as Arc<dyn Tool>,
        ],
        vec![ToolGroup::new("g", "group", ["gated"], true)],
    );

    let log = Arc::new(Mutex::new(Vec::new()));
    let hooks = HookRegistry::new().with(Arc::new(NarrowingLoadoutHook { log: log.clone() }));
    let mut loadout = toolkit.loadout();
    block_on(hooks.tool_loadout(&loom_core::ReadonlyContext::default(), &mut loadout)).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["4".to_string()]);
    assert!(loadout.denied().contains("fetch"));
    assert!(!loadout.is_active("fetch"));
    assert!(!loadout.is_active("gated"));
    assert!(!loadout.is_active("other"));
    assert!(loadout.is_active("read"));

    let derived = toolkit.apply_loadout(loadout);
    assert_eq!(names(&derived.active_tools()), vec!["read"]);
    assert_eq!(definition_names(&derived), vec!["read"]);

    let failing = HookRegistry::new().with(Arc::new(FailingLoadoutHook));
    let mut loadout = toolkit.loadout();
    assert_eq!(
        block_on(failing.tool_loadout(&loom_core::ReadonlyContext::default(), &mut loadout)),
        Err(LoomError::config("loadout rejected"))
    );
}

#[test]
fn agent_applies_loadout_hooks_and_filters_definitions() {
    struct HideReadHook;
    #[async_trait]
    impl Hook for HideReadHook {
        async fn tool_loadout(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            loadout: &mut ToolLoadout,
        ) -> Result<(), LoomError> {
            loadout.disable("read");
            Ok(())
        }
    }
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let (read, read_inner) = arc_tool(MetaTool::new("read", "read files"));
    let (write, _) = arc_tool(MetaTool::new("write", "write files"));
    let toolkit = Toolkit::new(vec![read, write], vec![]);
    let agent = Agent::builder(provider.clone(), "m")
        .toolkit(toolkit)
        .hook(Arc::new(HideReadHook))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    assert_eq!(read_inner.calls(), 0);
    assert_eq!(
        provider.requests()[0]
            .tools
            .iter()
            .map(|definition| definition.name.as_str())
            .collect::<Vec<_>>(),
        vec!["write"]
    );
    let result = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert_eq!(text_of(&result.content), "unknown tool: read");
}

// --- typed tool hooks ----------------------------------------------------

type SeenToolCall = (
    String,
    Option<ToolOrigin>,
    Option<String>,
    ToolExposure,
    ToolAnnotations,
    bool,
);

struct TypedBeforeHook {
    seen: Arc<Mutex<Vec<SeenToolCall>>>,
    rewrite: Option<Value>,
    rename: Option<&'static str>,
}

#[async_trait]
impl Hook for TypedBeforeHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.seen.lock().unwrap().push((
            call.tool_name.clone(),
            call.origin.clone(),
            call.namespace.clone(),
            call.exposure,
            call.annotations.clone(),
            call.spec.name == call.tool_name,
        ));
        if let Some(arguments) = &self.rewrite {
            call.arguments = arguments.clone();
        }
        if let Some(name) = self.rename {
            call.tool_name = name.to_string();
        }
        Ok(ToolGate::Allow)
    }
}

struct RecordingLegacyHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingLegacyHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before:{}:{:?}", call.tool_name, call.arguments));
        Ok(ToolGate::Allow)
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("after:{}", call.tool_name));
        result.content = vec![ContentBlock::text("legacy rewrite")];
        Ok(ToolResultAction::Continue)
    }
}

fn calc_provider(arguments: Value) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "calc", arguments),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]))
}

fn run_all(agent: &Agent) -> Vec<AgentEvent> {
    block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

#[test]
fn typed_before_hook_receives_metadata_and_invalid_rewrite_is_revalidated() {
    let schema = json!({
        "type": "object",
        "properties": {"count": {"type": "integer"}},
        "required": ["count"],
        "additionalProperties": false,
    });
    let inner = Arc::new(
        MetaTool::new("calc", "calculate")
            .with_schema(schema)
            .with_exposure(ToolExposure::Deferred)
            .with_namespace("math")
            .with_annotations(ToolAnnotations {
                idempotent_hint: true,
                ..ToolAnnotations::default()
            }),
    );
    let toolkit = Toolkit::new_with_origins(
        vec![(
            inner.clone() as Arc<dyn Tool>,
            ToolOrigin::Extension("goal".into()),
        )],
        vec![],
    );
    toolkit.activate_tool("calc").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = calc_provider(json!({"count": 1}));
    let agent = Agent::builder(provider, "m")
        .toolkit(toolkit)
        .hook(Arc::new(TypedBeforeHook {
            seen: seen.clone(),
            rewrite: Some(json!({"count": "not-an-integer", "extra": true})),
            rename: None,
        }))
        .build();

    let events = run_all(&agent);
    assert_eq!(inner.calls(), 0);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "calc".to_string(),
            Some(ToolOrigin::Extension("goal".into())),
            Some("math".to_string()),
            ToolExposure::Deferred,
            ToolAnnotations {
                idempotent_hint: true,
                ..ToolAnnotations::default()
            },
            true,
        )]
    );
    let result = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert!(
        text_of(&result.content).starts_with("invalid arguments for tool `calc`: "),
        "unexpected result: {result:?}"
    );
}

#[test]
fn typed_before_hook_valid_rewrite_reaches_tool_and_legacy_hook_bridges() {
    let inner = Arc::new(MetaTool::new("calc", "calculate").with_schema(json!({
        "type": "object",
        "properties": {"count": {"type": "integer"}},
        "required": ["count"],
        "additionalProperties": false,
    })));
    let log = Arc::new(Mutex::new(Vec::new()));
    let provider = calc_provider(json!({"count": 1}));
    let agent = Agent::builder(provider, "m")
        .tool(inner.clone() as Arc<dyn Tool>)
        .hook(Arc::new(TypedBeforeHook {
            seen: Arc::new(Mutex::new(Vec::new())),
            rewrite: Some(json!({"count": "7"})),
            rename: None,
        }))
        .hook(Arc::new(RecordingLegacyHook { log: log.clone() }))
        .build();

    let events = run_all(&agent);
    assert_eq!(inner.calls(), 1);
    assert_eq!(*inner.received.lock().unwrap(), vec![json!({"count": 7})]);
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "before:calc:Object {\"count\": String(\"7\")}".to_string(),
            "after:calc".to_string()
        ]
    );
    let result = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(text_of(&result.content), "legacy rewrite");
}

struct TypedAfterActionHook {
    action: ToolResultAction,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Hook for TypedAfterActionHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.action.clone())
    }
}

#[test]
fn typed_after_hook_can_block_or_replace_results() {
    for (action, expected_error, expected_text) in [
        (
            ToolResultAction::Block {
                reason: "policy".into(),
            },
            Some(ErrorKind::Permission),
            "tool result blocked: policy",
        ),
        (
            ToolResultAction::Replace(ToolResult::text("replaced")),
            None,
            "replaced",
        ),
    ] {
        let inner = Arc::new(MetaTool::new("calc", "calculate"));
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = calc_provider(json!({}));
        let agent = Agent::builder(provider, "m")
            .tool(inner.clone() as Arc<dyn Tool>)
            .hook(Arc::new(TypedAfterActionHook {
                action,
                calls: calls.clone(),
            }))
            .build();

        let events = run_all(&agent);
        assert_eq!(inner.calls(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let result = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
                _ => None,
            })
            .unwrap();
        assert_eq!(result.error_kind_of(), expected_error);
        assert_eq!(text_of(&result.content), expected_text);
    }
}
