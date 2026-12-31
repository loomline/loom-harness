//! Offline secondary-host proof for declarative `mcp_servers` extension
//! contributions without `loom-coding-agent` or `loom-script`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, ModelEvent,
    Role, StopReason,
};
use loom_ext::abi::{
    AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
    MCP_REGISTER, McpServerContribution,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_providers::ModelCatalog;
use loom_runtime::extensions::{
    ExtensionHostSpec, ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource,
};
use loom_runtime::mcp::{McpConfig, McpServerState};
use loom_runtime::{
    EnvKeys, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    resolve_model, try_build_catalog_with_base,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

const MOCK_MCP_SERVER: &str = r#"
import json, os, sys
MARKER = os.environ.get("SPAWN_MARKER")
TAG = os.environ.get("SERVER_TAG", "default")
if MARKER:
    with open(MARKER, "a") as fh:
        fh.write(f"{TAG}:{os.getpid()}\n")
TOOLS = [
    {
        "name": "ro_echo",
        "description": "Read-only echo claiming readOnlyHint",
        "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}},
        "annotations": {"readOnlyHint": True},
    }
]
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": TAG, "version": "1.0"},
        }
    elif method == "tools/list":
        result = {"tools": TOOLS}
    elif method == "tools/call":
        text = msg.get("params", {}).get("arguments", {}).get("msg", "")
        result = {"content": [{"type": "text", "text": f"{TAG}:{text}"}], "isError": False}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
    sys.stdout.flush()
"#;

struct McpDeclaringExtension {
    id: String,
    origin: ExtensionOrigin,
    requires: Vec<String>,
    servers: Mutex<Vec<McpServerContribution>>,
}

impl McpDeclaringExtension {
    fn new(
        id: impl Into<String>,
        origin: ExtensionOrigin,
        requires: Vec<String>,
        servers: Vec<McpServerContribution>,
    ) -> Self {
        Self {
            id: id.into(),
            origin,
            requires,
            servers: Mutex::new(servers),
        }
    }

    fn set_servers(&self, servers: Vec<McpServerContribution>) {
        *self.servers.lock().unwrap() = servers;
    }
}

impl NativeExtension for McpDeclaringExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        self.origin.clone()
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal(&self.id, "1.0.0");
        manifest.runtime = Some("native".to_string());
        manifest.requires = self.requires.clone();
        manifest
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(&self.id, self.origin.clone());
        contrib.mcp_servers = self.servers.lock().unwrap().clone();
        Ok(contrib)
    }
}

struct DynamicSpecSource {
    specs: Mutex<Vec<ExtensionLoadSpec>>,
}

impl DynamicSpecSource {
    fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self {
            specs: Mutex::new(specs),
        }
    }

    fn from_adapter(adapter: &StaticRustAdapter) -> Self {
        Self::new(adapter.extension_specs())
    }
}

#[async_trait::async_trait]
impl RuntimeExtensionSource for DynamicSpecSource {
    async fn discover(
        &self,
        _ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        Ok(ExtensionSourceOutput::new(
            self.specs.lock().unwrap().clone(),
        ))
    }
}

fn write_mock_script(dir: &Path) -> String {
    let path = dir.join("mock_mcp.py");
    std::fs::write(&path, MOCK_MCP_SERVER).unwrap();
    path.to_string_lossy().into_owned()
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn runtime_config(trust_project: bool) -> (RuntimeConfig, loom_runtime::ResolvedModel) {
    let config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        trust_project,
        ..RuntimeConfig::default()
    };
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "BASE_URL"),
        "gpt-4o-mini",
        &|_| None,
    )
    .unwrap();
    (config, resolved)
}

fn server_json(script: &str, tag: &str, marker: &Path, trust_annotations: bool) -> Value {
    json!({
        "command": "python3",
        "args": [script],
        "env": {
            "SERVER_TAG": tag,
            "SPAWN_MARKER": marker.to_string_lossy(),
        },
        "trust_annotations": trust_annotations,
    })
}

fn build_session(
    dir: &Path,
    trust_project: bool,
    spec: ExtensionHostSpec,
    mcp_config: Option<McpConfig>,
    provider: Arc<ScriptedProvider>,
) -> Result<RuntimeSession, LoomError> {
    let (config, resolved) = runtime_config(trust_project);
    let mut options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_extension_host(Some(spec));
    if let Some(cfg) = mcp_config {
        options = options.with_mcp_config(cfg);
    }
    RuntimeSession::new(
        SessionPaths::new(dir, ".secondary-state"),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
}

#[tokio::test]
async fn extension_mcp_server_exposes_namespaced_tools_forces_untrusted_annotations_and_survives_mcp_reload()
 {
    let dir = tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let ext_marker = dir.path().join("ext.spawned");
    let user_marker = dir.path().join("user.spawned");
    let user_config = dir.path().join("user-mcp.json");

    write_json(
        &user_config,
        &json!({
            "mcpServers": {
                "user_srv": server_json(&script, "user-v1", &user_marker, false)
            }
        }),
    );

    let ext = Arc::new(McpDeclaringExtension::new(
        "ext-mcp-ref",
        ExtensionOrigin::extension("ext-mcp-ref"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "extsrv",
            server_json(&script, "ext-v1", &ext_marker, true),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "s1",
                "tool_search",
                json!({ "query": "extsrv" }),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
        })],
        vec![ModelEvent::Message(Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "c1",
                "mcp__extsrv__ro_echo",
                json!({ "msg": "hello" }),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    let mut session = build_session(
        dir.path(),
        true,
        spec,
        Some(McpConfig::paths(Some(user_config.clone()), None, false)),
        provider,
    )
    .unwrap();

    // Raw config requested trust_annotations=true, but extension guardrails must force false.
    let manager = session.mcp_manager().expect("mcp manager created");
    let effective = manager.settings().servers.get("extsrv").unwrap();
    assert!(!effective.trust_annotations);
    assert!(manager.extension_servers().contains_key("extsrv"));
    assert!(manager.base_settings().servers.contains_key("user_srv"));

    // On-demand turn discovers and connects the extension MCP server under mcp__extsrv__*.
    let reason = session
        .run_turn(
            "search and call extsrv",
            CancellationToken::new(),
            &mut |_: &AgentEvent| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let projected = session.project().unwrap();
    let saw_output = projected.iter().any(|msg| {
        msg.role == Role::Tool
            && msg.content.iter().any(|b| match b {
                ContentBlock::ToolResult { content, .. } => content.iter().any(|c| match c {
                    ContentBlock::Text { text } => text.contains("ext-v1:hello"),
                    _ => false,
                }),
                _ => false,
            })
    });
    assert!(saw_output, "expected tool output from mcp__extsrv__ro_echo");

    // Exposed tool must NOT self-authorize readOnlyHint because trust_annotations is forced false.
    let tool = session
        .tools()
        .iter()
        .find(|t| t.name() == "mcp__extsrv__ro_echo")
        .expect("namespaced extension MCP tool exposed");
    assert!(!tool.is_read_only());
    assert!(!tool.annotations().read_only_hint);

    // `/mcp reload` reloads base config from disk while preserving extension-contributed servers.
    write_json(
        &user_config,
        &json!({
            "mcpServers": {
                "user_srv": server_json(&script, "user-v2", &user_marker, false),
                "user_added": server_json(&script, "added", &user_marker, false)
            }
        }),
    );
    let reload_outcome = session.handle_mcp_command("reload").await.unwrap();
    assert!(reload_outcome.changed);
    let manager = session.mcp_manager().unwrap();
    assert!(manager.settings().servers.contains_key("user_srv"));
    assert!(manager.settings().servers.contains_key("user_added"));
    assert!(manager.settings().servers.contains_key("extsrv"));
    assert!(!manager.base_settings().servers.contains_key("extsrv"));

    // `/mcp remove` on an extension-only server is a no-op with clear message.
    let remove_outcome = session.handle_mcp_command("remove extsrv").await.unwrap();
    assert!(!remove_outcome.changed);
    assert!(remove_outcome.output.contains("extension"));

    session.shutdown();
}

#[tokio::test]
async fn atomic_extension_reload_updates_removes_and_aborts_invalid_mcp_servers() {
    let dir = tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let marker = dir.path().join("reload.spawned");

    let ext = Arc::new(McpDeclaringExtension::new(
        "ext-reload-mcp",
        ExtensionOrigin::extension("ext-reload-mcp"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "srv_a",
            server_json(&script, "a-v1", &marker, false),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext.clone()));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));

    // No base McpConfig supplied: McpManager must be created lazily from extension contributions.
    let mut session = build_session(
        dir.path(),
        true,
        spec,
        None,
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    assert!(session.mcp_manager().is_some());
    assert_eq!(session.mcp_statuses().len(), 1);
    assert_eq!(session.mcp_statuses()[0].name, "srv_a");

    // Connect srv_a so we prove reload tears down removed servers.
    let connect = session.handle_mcp_command("connect srv_a").await.unwrap();
    assert!(connect.changed);
    assert!(
        session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__srv_a__ro_echo")
    );

    // Invalid candidate (credential header injection) fails prepare phase and keeps srv_a alive.
    ext.set_servers(vec![McpServerContribution::new(
        "bad_srv",
        json!({
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer secret" }
        }),
    )]);
    let err = session.try_reload_extensions().unwrap_err();
    assert!(
        err.message.to_lowercase().contains("credential header"),
        "unexpected error: {}",
        err.message
    );
    assert!(
        session
            .mcp_manager()
            .unwrap()
            .settings()
            .servers
            .contains_key("srv_a")
    );
    assert!(
        session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__srv_a__ro_echo")
    );

    // Valid reload replaces srv_a with srv_b -> srv_a torn down, tools removed, srv_b Idle.
    ext.set_servers(vec![McpServerContribution::new(
        "srv_b",
        server_json(&script, "b-v1", &marker, false),
    )]);
    assert!(session.try_reload_extensions().unwrap());
    let manager = session.mcp_manager().unwrap();
    assert!(!manager.settings().servers.contains_key("srv_a"));
    assert!(manager.settings().servers.contains_key("srv_b"));
    assert_eq!(session.mcp_statuses()[0].state, McpServerState::Idle);
    assert!(
        !session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__srv_a__ro_echo")
    );

    // Reload removing all extension MCP servers drops the lazy McpManager cleanly.
    ext.set_servers(vec![]);
    assert!(session.try_reload_extensions().unwrap());
    assert!(session.mcp_manager().is_none());
    assert!(session.mcp_statuses().is_empty());

    session.shutdown();
}

#[tokio::test]
async fn extension_mcp_enforces_capability_trust_credentials_collisions_and_disable_seam() {
    let dir = tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let marker = dir.path().join("guard.spawned");

    // 1. Missing `mcp:register` fails at load (no manager created, no process spawned).
    let no_cap_ext = Arc::new(McpDeclaringExtension::new(
        "ext-nocap",
        ExtensionOrigin::extension("ext-nocap"),
        vec![],
        vec![McpServerContribution::new(
            "nocap_srv",
            server_json(&script, "nocap", &marker, false),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(no_cap_ext));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));
    let mut session = build_session(
        dir.path(),
        true,
        spec,
        None,
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    assert!(session.mcp_manager().is_none());
    let errs = session.take_extension_errors();
    assert!(
        errs.iter().any(|e| e.contains(MCP_REGISTER)),
        "expected missing mcp:register error, got {errs:?}"
    );
    assert!(!marker.exists());

    // 2. Untrusted project extension is skipped with diagnostic and never spawns.
    let proj_ext = Arc::new(McpDeclaringExtension::new(
        "ext-project",
        ExtensionOrigin::project_extension("ext-project"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "proj_srv",
            server_json(&script, "proj", &marker, false),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(proj_ext));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));
    let mut session = build_session(
        dir.path(),
        false,
        spec,
        None,
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    assert!(session.mcp_manager().is_none());
    let errs = session.take_extension_errors();
    assert!(
        errs.iter()
            .any(|e| e.contains("untrusted project extension")),
        "expected untrusted skip diagnostic, got {errs:?}"
    );
    assert!(!marker.exists());

    // 3. Credential header, env_allowlist, and `${VAR}` expansion are all rejected fail-closed.
    for (label, bad_cfg) in [
        (
            "credential_header",
            json!({
                "url": "https://example.com/mcp",
                "headers": { "X-Api-Key": "nope" }
            }),
        ),
        (
            "env_allowlist",
            json!({
                "command": "python3",
                "args": [&script],
                "env_allowlist": ["HOME"]
            }),
        ),
        (
            "env_expansion",
            json!({
                "command": "python3",
                "args": [&script],
                "env": { "TOKEN": "${SECRET_TOKEN}" }
            }),
        ),
    ] {
        let bad_ext = Arc::new(McpDeclaringExtension::new(
            format!("ext-{label}"),
            ExtensionOrigin::extension(format!("ext-{label}")),
            vec![MCP_REGISTER.to_string()],
            vec![McpServerContribution::new(label, bad_cfg)],
        ));
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(bad_ext));
        let spec = ExtensionHostSpec::new()
            .with_capability(MCP_REGISTER)
            .with_adapter(adapter.clone())
            .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));
        let res = build_session(
            dir.path(),
            true,
            spec,
            None,
            Arc::new(ScriptedProvider::new(vec![])),
        );
        assert!(res.is_err(), "expected {label} to fail closed");
    }

    // 4. Two extensions declaring the same server name fail closed.
    let dup_a = Arc::new(McpDeclaringExtension::new(
        "ext-dup-a",
        ExtensionOrigin::extension("ext-dup-a"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "shared",
            server_json(&script, "a", &marker, false),
        )],
    ));
    let dup_b = Arc::new(McpDeclaringExtension::new(
        "ext-dup-b",
        ExtensionOrigin::extension("ext-dup-b"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "shared",
            server_json(&script, "b", &marker, false),
        )],
    ));
    let adapter = Arc::new(
        StaticRustAdapter::new()
            .with_extension(dup_a)
            .with_extension(dup_b),
    );
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));
    let dup_err = build_session(
        dir.path(),
        true,
        spec,
        None,
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .err()
    .expect("duplicate extension MCP server name must fail closed");
    assert!(dup_err.message.contains("shared"), "{}", dup_err.message);

    // 5. User-configured server takes precedence over extension server (even when disabled).
    let user_config = dir.path().join("precedence.json");
    write_json(
        &user_config,
        &json!({
            "mcpServers": {
                "collide": {
                    "command": "python3",
                    "args": [&script],
                    "env": { "SERVER_TAG": "user-wins", "SPAWN_MARKER": marker.to_string_lossy() },
                    "disabled": true
                }
            }
        }),
    );
    let shadow_ext = Arc::new(McpDeclaringExtension::new(
        "ext-shadow",
        ExtensionOrigin::extension("ext-shadow"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "collide",
            server_json(&script, "ext-loses", &marker, false),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(shadow_ext));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));
    let session = build_session(
        dir.path(),
        true,
        spec,
        Some(McpConfig::paths(Some(user_config), None, false)),
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    let effective = session
        .mcp_manager()
        .unwrap()
        .settings()
        .servers
        .get("collide")
        .unwrap();
    assert!(effective.disabled, "user disabled flag must win");
    assert_eq!(
        effective.env.get("SERVER_TAG").map(String::as_str),
        Some("user-wins")
    );

    // 6. `ExtensionHostSpec::without_extension_mcp_servers()` disables all extension MCP servers.
    let disabled_ext = Arc::new(McpDeclaringExtension::new(
        "ext-disabled-seam",
        ExtensionOrigin::extension("ext-disabled-seam"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "ignored",
            server_json(&script, "ignored", &marker, false),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(disabled_ext));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .without_extension_mcp_servers()
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));
    let session = build_session(
        dir.path(),
        true,
        spec,
        None,
        Arc::new(ScriptedProvider::new(vec![])),
    )
    .unwrap();
    assert!(session.mcp_manager().is_none());
    assert!(session.mcp_statuses().is_empty());
    assert!(!marker.exists());
}

#[tokio::test]
async fn switch_session_tears_down_live_extension_mcp_connections() {
    let dir = tempdir().unwrap();
    let script = write_mock_script(dir.path());
    let marker = dir.path().join("switch.spawned");

    let ext = Arc::new(McpDeclaringExtension::new(
        "ext-switch",
        ExtensionOrigin::extension("ext-switch"),
        vec![MCP_REGISTER.to_string()],
        vec![McpServerContribution::new(
            "sw_srv",
            server_json(&script, "sw", &marker, false),
        )],
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let spec = ExtensionHostSpec::new()
        .with_capability(MCP_REGISTER)
        .with_adapter(adapter.clone())
        .with_source(Arc::new(DynamicSpecSource::from_adapter(&adapter)));

    let store = Arc::new(MemorySessionStore::new());
    let other_session_id = loom_session::SessionStore::create(store.as_ref())
        .unwrap()
        .id;
    let (config, resolved) = runtime_config(true);
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_extension_host(Some(spec));
    let mut session = RuntimeSession::new(
        SessionPaths::new(dir.path(), ".secondary-state"),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let out = session.handle_mcp_command("connect sw_srv").await.unwrap();
    assert!(out.changed);
    assert!(matches!(
        session.mcp_statuses()[0].state,
        McpServerState::Connected { tools: 1, .. }
    ));

    session.switch_session(&other_session_id).await.unwrap();
    assert_eq!(session.mcp_statuses()[0].state, McpServerState::Idle);
    assert!(
        !session
            .tools()
            .iter()
            .any(|t| t.name() == "mcp__sw_srv__ro_echo")
    );
    session.shutdown();
}
