//! Secondary-host proof for Phase 4B (Tools, Skills & MCP Hardening) with zero
//! `loom-coding-agent` dependency:
//! - completely disabling MCP and Skills creates zero managers and exposes zero
//!   skill tools,
//! - enabling/replacing Skills and MCP works cleanly via public runtime seams.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{Tool, ToolContext, ToolResult};
use loom_providers::ModelCatalog;
use loom_resources::{ResourceLoader, ResourceSet, ResourceSource, Skill, SkillTool};
use loom_runtime::mcp::{McpServerConfig, McpServerState, McpSettings};
use loom_runtime::{
    EnvKeys, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths,
    resolve_model, try_build_catalog_with_base,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

struct StaticSkillLoader(ResourceSet);

impl ResourceLoader for StaticSkillLoader {
    fn load(&self, _layout: &loom_layout::WorkspaceLayout, _project_trusted: bool) -> ResourceSet {
        self.0.clone()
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
        ToolResult::text("custom")
    }
}

fn resolved_model(config: &RuntimeConfig) -> loom_runtime::ResolvedModel {
    let catalog = try_build_catalog_with_base(config, ModelCatalog::builtin()).unwrap();
    resolve_model(
        config,
        &catalog,
        &EnvKeys::new("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "BASE_URL"),
        "gpt-4o-mini",
        &|_| None,
    )
    .unwrap()
}

#[test]
fn secondary_host_can_disable_enable_and_replace_mcp_and_skills() {
    let dir = tempdir().unwrap();
    let config = RuntimeConfig {
        model: Some("gpt-4o-mini".into()),
        permission_mode: Some("bypass".into()),
        ..RuntimeConfig::default()
    };
    let resolved = resolved_model(&config);

    // 1. Both MCP and Skills disabled: zero managers and zero skill tools.
    let disabled_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_resource_loader(Arc::new(StaticSkillLoader(ResourceSet::default())));
    let disabled_session = RuntimeSession::new(
        SessionPaths::new(dir.path(), ".secondary-disabled"),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        disabled_options,
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(disabled_session.mcp_manager().is_none());
    assert!(disabled_session.mcp_statuses().is_empty());
    assert!(disabled_session.toolkit().origin_of("skill").is_none());

    // 2. Skills enabled via SkillTool + MCP enabled via injected settings.
    let skill_set = ResourceSet {
        skills: vec![Skill {
            name: "host-guide".to_string(),
            description: "Guide".to_string(),
            body: "Follow host instructions.".to_string(),
            source: ResourceSource::User,
            path: dir.path().join("skills/host-guide/SKILL.md"),
            disable_model_invocation: false,
            allowed_tools: Some(vec!["read".to_string()]),
        }],
        ..ResourceSet::default()
    };
    let mcp_settings = McpSettings {
        servers: BTreeMap::from([(
            "demo".to_string(),
            McpServerConfig::url("https://demo.example/mcp"),
        )]),
    };
    let enabled_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_resource_loader(Arc::new(StaticSkillLoader(skill_set.clone())))
        .with_mcp_settings(mcp_settings);
    let enabled_hooks =
        RuntimeHooks::new().with_base_tools(vec![Arc::new(SkillTool::new(Arc::new(
            skill_set.clone(),
        ))) as Arc<dyn Tool>]);
    let enabled_session = RuntimeSession::new(
        SessionPaths::new(dir.path(), ".secondary-enabled"),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        enabled_options,
        enabled_hooks,
    )
    .unwrap();
    assert!(enabled_session.mcp_manager().is_some());
    assert_eq!(enabled_session.mcp_statuses().len(), 1);
    assert_eq!(
        enabled_session.mcp_statuses()[0].state,
        McpServerState::Idle
    );
    assert!(enabled_session.toolkit().origin_of("skill").is_some());

    // 3. Skills replaced with host tool and MCP disabled.
    let replaced_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_resource_loader(Arc::new(StaticSkillLoader(skill_set)));
    let replaced_hooks =
        RuntimeHooks::new().with_base_tools(vec![Arc::new(CustomSkillReaderTool) as Arc<dyn Tool>]);
    let replaced_session = RuntimeSession::new(
        SessionPaths::new(dir.path(), ".secondary-replaced"),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        replaced_options,
        replaced_hooks,
    )
    .unwrap();
    assert!(replaced_session.mcp_manager().is_none());
    assert!(replaced_session.toolkit().origin_of("skill").is_none());
    assert!(
        replaced_session
            .toolkit()
            .origin_of("custom_skill_reader")
            .is_some()
    );
}
