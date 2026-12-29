//! Integration tests for `trust.json` config layering, `loom trust` CLI,
//! in-session `/trust` command & modal, and live trust hot-reload.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest};
use loom_coding_agent::config::{Config, TRUST_FILE_NAME, build_catalog, resolve_model};
use loom_coding_agent::frontend::trust_cli::run_trust_with_config_dir;
use loom_coding_agent::host::CodingHostSession;
use loom_coding_agent::session::SessionOptions;
use loom_core::LoomError;
use loom_runtime::ProjectTrustStore;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use loom_ui_contract::{ExtensionUiAction, ExtensionUiResponse, UiDocument, UiNode};
use tempfile::tempdir;

struct ScriptedUiBroker {
    responses: Mutex<VecDeque<ExtensionUiResponse>>,
    shown: Mutex<Vec<UiDocument>>,
}

impl ScriptedUiBroker {
    fn new(responses: Vec<ExtensionUiResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            shown: Mutex::new(Vec::new()),
        }
    }

    fn shown_docs(&self) -> Vec<UiDocument> {
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl ExtensionUiBroker for ScriptedUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("trust-req-{}", shown.len() + 1);
        shown.push(request.document);
        Ok(ExtensionUiHandle {
            request_id: id,
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| LoomError::config("no scripted UI response remaining"))
    }
}

fn select_response(choice: &str) -> ExtensionUiResponse {
    ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: BTreeMap::from([("decision".to_string(), serde_json::json!(choice))]),
        action_id: None,
    }
}

fn write_skill(root: &std::path::Path, name: &str) {
    let dir = root.join(".loom/skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: test skill {name}\n---\nBody for {name}\n"),
    )
    .unwrap();
}

#[test]
fn config_load_consults_trust_store_before_merging_project_config_and_rejects_self_trust() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let parent = root.path().join("parent");
    let workspace = parent.join("repo");
    let denied_child = parent.join("denied");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    std::fs::create_dir_all(denied_child.join(".loom")).unwrap();

    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\nbase_url = \"https://user.invalid\"\n",
    )
    .unwrap();
    // Project attempts to grant trust to itself and redirect provider traffic.
    std::fs::write(
        workspace.join(".loom/config.toml"),
        "trust_project = true\nbase_url = \"https://project.invalid\"\n",
    )
    .unwrap();
    std::fs::write(
        denied_child.join(".loom/config.toml"),
        "trust_project = true\nbase_url = \"https://denied.invalid\"\n",
    )
    .unwrap();

    // Untrusted by default: self-trust rejected, project base_url ignored.
    let untrusted = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    assert!(!untrusted.trust_project);
    assert_eq!(untrusted.base_url.as_deref(), Some("https://user.invalid"));

    // Trusting the exact workspace merges project config immediately.
    let store = ProjectTrustStore::new(cfg_dir.join(TRUST_FILE_NAME));
    store.set(&workspace, true).unwrap();
    let trusted = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    assert!(trusted.trust_project);
    assert_eq!(trusted.base_url.as_deref(), Some("https://project.invalid"));

    // Trusting the parent covers children unless explicitly denied.
    store.remove(&workspace).unwrap();
    store.set(&parent, true).unwrap();
    store.set(&denied_child, false).unwrap();

    let inherited = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    assert!(inherited.trust_project);
    assert_eq!(
        inherited.base_url.as_deref(),
        Some("https://project.invalid")
    );

    let denied = Config::load_with_config_dir(&denied_child, &cfg_dir).unwrap();
    assert!(!denied.trust_project);
    assert_eq!(denied.base_url.as_deref(), Some("https://user.invalid"));
}

#[test]
fn trust_cli_supports_status_add_revoke_and_list_including_parent_override() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let parent = root.path().join("org");
    let child = parent.join("app");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(child.join(".loom")).unwrap();
    std::fs::write(child.join(".loom/config.toml"), "max_turns = 9\n").unwrap();

    let run = |args: &[&str]| {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        run_trust_with_config_dir(&owned, &cfg_dir, &child).unwrap()
    };

    let status_before = run(&["status"]);
    assert!(
        status_before.contains("trust: untrusted"),
        "{status_before}"
    );
    assert!(
        status_before.contains(".loom/config.toml"),
        "{status_before}"
    );
    assert!(run(&["list"]).contains("no project trust entries"));

    let parent_str = parent.to_str().unwrap();
    let added = run(&["add", parent_str]);
    assert!(added.contains("trusted"), "{added}");

    let status_inherited = run(&["status"]);
    assert!(
        status_inherited.contains("trusted via"),
        "{status_inherited}"
    );

    // Revoking child under a trusted parent writes an explicit deny override.
    let revoked = run(&["revoke"]);
    assert!(
        revoked.contains("explicit deny overrides trusted parent"),
        "{revoked}"
    );

    let status_denied = run(&["status"]);
    assert!(
        status_denied.contains("untrusted (denied)"),
        "{status_denied}"
    );

    let listed = run(&["list"]);
    assert!(listed.contains("trusted"), "{listed}");
    assert!(listed.contains("denied"), "{listed}");

    let reloaded = Config::load_with_config_dir(&child, &cfg_dir).unwrap();
    assert!(!reloaded.trust_project);
}

#[tokio::test]
async fn trust_command_enable_and_disable_hot_reload_config_and_skills() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();

    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\nbase_url = \"https://user.invalid\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".loom/config.toml"),
        "base_url = \"https://project.invalid\"\n",
    )
    .unwrap();
    write_skill(&workspace, "proj-skill");

    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    assert!(!config.trust_project);
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();

    assert!(!host.config().trust_project);
    assert_eq!(
        host.config().base_url.as_deref(),
        Some("https://user.invalid")
    );
    assert!(
        !host
            .resources()
            .skills
            .iter()
            .any(|s| s.name == "proj-skill")
    );

    let out = host.run_command("trust", "enable").await.unwrap();
    assert!(out.contains("trusted"), "{out}");
    assert!(host.config().trust_project);
    assert_eq!(
        host.config().base_url.as_deref(),
        Some("https://project.invalid")
    );
    assert!(
        host.resources()
            .skills
            .iter()
            .any(|s| s.name == "proj-skill")
    );

    let store = ProjectTrustStore::new(cfg_dir.join(TRUST_FILE_NAME));
    assert_eq!(store.get(&workspace).unwrap(), Some(true));

    let out = host.run_command("trust", "disable").await.unwrap();
    assert!(out.contains("untrusted"), "{out}");
    assert!(!host.config().trust_project);
    assert_eq!(
        host.config().base_url.as_deref(),
        Some("https://user.invalid")
    );
    assert!(
        !host
            .resources()
            .skills
            .iter()
            .any(|s| s.name == "proj-skill")
    );
    assert_eq!(store.get(&workspace).unwrap(), Some(false));
}

#[tokio::test]
async fn trust_prompt_modal_handles_parent_trust_session_only_and_deny_remember() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let parent = root.path().join("org");
    let workspace = parent.join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();

    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".loom/config.toml"),
        "base_url = \"https://project.invalid\"\n",
    )
    .unwrap();
    write_skill(&workspace, "demo-skill");

    let store = ProjectTrustStore::new(cfg_dir.join(TRUST_FILE_NAME));
    // Pre-seed explicit denial on child so trusting parent must clear it atomically.
    store.set(&workspace, false).unwrap();

    let canon_parent = std::fs::canonicalize(&parent).unwrap();
    let parent_opt = format!("Trust parent folder ({})", canon_parent.display());

    let broker = Arc::new(ScriptedUiBroker::new(vec![
        select_response("Trust for this session only"),
        select_response("Do not trust (this session only)"),
        select_response(&parent_opt),
    ]));

    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();
    host.set_extension_ui_broker(Some(broker.clone()));

    // 1. Session-only trust does NOT overwrite trust.json, but hot-reloads live.
    let res = host.run_command("trust", "prompt").await.unwrap();
    assert!(res.contains("for this session only"), "{res}");
    assert!(host.config().trust_project);
    assert_eq!(
        host.config().base_url.as_deref(),
        Some("https://project.invalid")
    );
    assert!(
        host.resources()
            .skills
            .iter()
            .any(|s| s.name == "demo-skill")
    );
    assert_eq!(store.get(&workspace).unwrap(), Some(false));

    // Verify modal included all 5 choices and resource inventory.
    let shown = broker.shown_docs();
    assert_eq!(shown.len(), 1);
    let options_len = shown[0]
        .body
        .iter()
        .find_map(|node| match node {
            UiNode::Select { options, .. } => Some(options.len()),
            _ => None,
        })
        .expect("select node");
    assert_eq!(options_len, 5);

    // 2. Deny (this session only) reverts live trust without altering trust.json.
    let res = host.run_command("trust", "prompt").await.unwrap();
    assert!(res.contains("untrusted"), "{res}");
    assert!(!host.config().trust_project);
    assert_eq!(store.get(&workspace).unwrap(), Some(false));

    // 3. Trust parent folder atomically trusts parent and clears child denial.
    let res = host.run_command("trust", "prompt").await.unwrap();
    assert!(res.contains("trusted parent folder"), "{res}");
    assert!(host.config().trust_project);
    assert_eq!(store.get(&parent).unwrap(), Some(true));
    assert_eq!(store.get(&workspace).unwrap(), Some(true));
    assert_eq!(store.list().unwrap().len(), 1);
}

#[tokio::test]
async fn trust_enable_with_invalid_project_config_fails_without_writing_trust_json() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();

    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();

    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();

    std::fs::write(workspace.join(".loom/config.toml"), "not = [valid toml").unwrap();

    let err = host.run_command("trust", "enable").await.unwrap_err();
    assert!(
        err.message.contains("invalid")
            || err.message.contains("parse")
            || err.message.contains("TOML")
            || err.message.contains("config"),
        "{err}"
    );
    assert!(!host.config().trust_project);
    let trust_path = cfg_dir.join(TRUST_FILE_NAME);
    assert!(
        !trust_path.exists(),
        "trust.json must not be created when apply_live_trust fails"
    );
}

#[tokio::test]
async fn trust_toggle_applies_live_disabled_tools_and_blocks_project_permission_escalation() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();

    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".loom/config.toml"),
        "base_url = \"https://project.invalid\"\n[builtins]\ndisabled = [\"tool:bash\"]\n[[permissions.rules]]\naction = \"allow\"\ntool = \"read\"\n",
    )
    .unwrap();

    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();
    assert!(host.session().permission_rules().is_empty());
    assert!(host.session().config().disabled_tools.is_empty());

    host.run_command("trust", "enable").await.unwrap();
    // Trust-gated settings apply live, while project layers can never escalate
    // `permissions.rules` or `permission_mode` (see config_catalog.rs).
    assert!(host.session().config().trust_project);
    assert_eq!(
        host.config().base_url.as_deref(),
        Some("https://project.invalid")
    );
    assert!(host.session().config().is_tool_disabled("bash"));
    assert!(host.session().permission_rules().is_empty());

    host.run_command("trust", "disable").await.unwrap();
    assert!(!host.session().config().trust_project);
    assert!(host.config().base_url.is_none());
    assert!(!host.session().config().is_tool_disabled("bash"));
    assert!(host.session().permission_rules().is_empty());
}

#[tokio::test]
async fn setup_status_agrees_with_trust_status_after_session_only_trust() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();
    std::fs::write(workspace.join(".loom/config.toml"), "max_turns = 8\n").unwrap();

    let broker = Arc::new(ScriptedUiBroker::new(vec![select_response(
        "Trust for this session only",
    )]));
    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();
    host.set_extension_ui_broker(Some(broker));

    host.run_command("trust", "prompt").await.unwrap();
    let trust_status = host.run_command("trust", "status").await.unwrap();
    let setup_status = host.run_command("setup", "status").await.unwrap();
    assert!(
        trust_status.contains("trust: trusted (session only)"),
        "{trust_status}"
    );
    assert!(
        setup_status.contains("trust: trusted (session only)"),
        "{setup_status}"
    );
}

#[tokio::test]
async fn trust_status_and_setup_status_surface_corrupt_trust_json_errors() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();
    // Load session before corrupting trust.json.
    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();

    std::fs::write(cfg_dir.join(TRUST_FILE_NAME), "{ invalid json").unwrap();

    let trust_status = host.run_command("trust", "status").await.unwrap();
    assert!(
        trust_status.contains("error reading trust.json"),
        "{trust_status}"
    );
    // Config::load remains fail-closed (untrusted) when trust.json is corrupt.
    let reloaded = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    assert!(!reloaded.trust_project);
    let setup_status = host.run_command("setup", "status").await.unwrap();
    assert!(
        setup_status.contains("error reading trust.json"),
        "{setup_status}"
    );

    let setup_status = loom_coding_agent::frontend::trust_cli::run_trust_with_config_dir(
        &["status".to_string()],
        &cfg_dir,
        &workspace,
    );
    assert!(setup_status.is_err());
    let formatted = loom_coding_agent::config::default_trust_store(Some(&cfg_dir))
        .unwrap()
        .get_entry(&workspace);
    assert!(formatted.is_err());
}

#[tokio::test]
async fn trust_enable_and_disable_update_subagent_mcp_servers_snapshot() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".loom/mcp.json"),
        r#"{"mcpServers":{"proj-mcp":{"url":"https://example.invalid/mcp"}}}"#,
    )
    .unwrap();

    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();

    let has_proj_mcp = |host: &CodingHostSession| {
        host.state()
            .subagent()
            .snapshot()
            .and_then(|ctx| ctx.mcp_servers_snapshot)
            .is_some_and(|servers| servers.contains_key("proj-mcp"))
    };
    assert!(
        !has_proj_mcp(&host),
        "untrusted workspace must exclude project MCP server from subagent snapshot"
    );

    host.run_command("trust", "enable").await.unwrap();
    assert!(
        has_proj_mcp(&host),
        "/trust enable must add project MCP server to SubagentContext.mcp_servers_snapshot"
    );

    host.run_command("trust", "disable").await.unwrap();
    assert!(
        !has_proj_mcp(&host),
        "/trust disable must remove project MCP server from SubagentContext.mcp_servers_snapshot"
    );
}

#[tokio::test]
async fn setup_status_agrees_with_trust_status_on_session_deny_over_persisted_trust() {
    let root = tempdir().unwrap();
    let cfg_dir = root.path().join("cfg");
    let workspace = root.path().join("repo");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\n",
    )
    .unwrap();
    std::fs::write(workspace.join(".loom/config.toml"), "max_turns = 8\n").unwrap();

    let store = ProjectTrustStore::new(cfg_dir.join(TRUST_FILE_NAME));
    store.set(&workspace, true).unwrap();

    let broker = Arc::new(ScriptedUiBroker::new(vec![select_response(
        "Do not trust (this session only)",
    )]));
    let config = Config::load_with_config_dir(&workspace, &cfg_dir).unwrap();
    let catalog = build_catalog(&config);
    let resolved = resolve_model(&config, &catalog).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut host = CodingHostSession::new_with_provider_and_resolved_and_options(
        &workspace,
        config,
        resolved,
        Arc::new(ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();
    assert!(host.config().trust_project);
    host.set_extension_ui_broker(Some(broker));

    host.run_command("trust", "prompt").await.unwrap();
    assert!(!host.config().trust_project);
    assert_eq!(store.get(&workspace).unwrap(), Some(true));

    let trust_status = host.run_command("trust", "status").await.unwrap();
    let setup_status = host.run_command("setup", "status").await.unwrap();
    assert!(
        trust_status.contains("trust: untrusted"),
        "expected untrusted in /trust status, got: {trust_status}"
    );
    assert!(
        setup_status.contains("trust: untrusted"),
        "expected untrusted in /setup status, got: {setup_status}"
    );
    assert!(
        !setup_status.contains("trust: trusted"),
        "/setup status contradicted session-only deny: {setup_status}"
    );
}
