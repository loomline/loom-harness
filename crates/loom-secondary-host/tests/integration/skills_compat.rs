//! Secondary-host verification for P1.1 skills ecosystem compatibility
//! without depending on `loom-coding-agent`.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{CommandFacet, SessionBackend};
use loom_core::LoomError;
use loom_embed::{
    DefaultResourceLoader, EmbeddingBuilder, ResourceDiagnosticCode, ResourceLoadOptions,
    ResourceSource, RuntimeConfig, RuntimeHooks, RuntimeSessionBackend, SkillDirSpec,
};
use loom_protocol::results::{CommandKind, CommandOutputAction};
use loom_runtime::session::CommandHandler;
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

struct ShadowCommand;

#[async_trait]
impl CommandHandler for ShadowCommand {
    fn description(&self) -> &str {
        "Shadows bare skill name"
    }

    async fn handle(&self, _args: &str) -> Result<String, LoomError> {
        Ok("shadow-output".to_string())
    }
}

#[tokio::test]
async fn secondary_host_configures_agents_skills_diagnostics_and_skill_prefix() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let user_agents = dir.path().join("home/.agents/skills");
    let extra_dir = dir.path().join("extra");

    write_file(
        &user_agents.join("review/SKILL.md"),
        "---\nname: review\ndescription: User review\n---\nUSER REVIEW BODY\n",
    );
    write_file(
        &workspace.join(".agents/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Project review\n---\nPROJECT REVIEW BODY\n",
    );
    write_file(
        &extra_dir.join("manual/SKILL.md"),
        "---\nname: manual\ndescription: Manual only skill\ndisable-model-invocation: true\n---\nMANUAL BODY\n",
    );

    let loader = Arc::new(DefaultResourceLoader::with_options(
        ResourceLoadOptions::new()
            .with_agents_skills(true)
            .with_user_agents_skills_dir(&user_agents)
            .with_extra_skill_dir(SkillDirSpec::new(&extra_dir, ResourceSource::User, false)),
    ));

    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project: true,
        ..RuntimeConfig::default()
    };
    let hooks = RuntimeHooks::new()
        .with_command_handler("review", Arc::new(ShadowCommand))
        .with_skills_metadata_max_bytes(Some(10));

    let session = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".host")
        .with_config_dir(&config_dir)
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_resource_loader(loader)
        .with_hooks(hooks)
        .without_extensions()
        .build_session()
        .unwrap();

    let mut backend = RuntimeSessionBackend::new(session.into_session());

    // command_infos and protocol_command_infos both emit canonical skill:<name>.
    let cmds = backend.session().command_infos();
    let review_skill = cmds.iter().find(|c| c.name == "skill:review").unwrap();
    assert_eq!(review_skill.kind, CommandKind::Skill);
    assert_eq!(
        review_skill.output_action,
        CommandOutputAction::SubmitToModel
    );
    assert_eq!(review_skill.source.as_deref(), Some("skills/review"));
    assert!(cmds.iter().any(|c| c.name == "skill:manual"));

    let proto_cmds = backend.list_commands("s").await.unwrap();
    assert!(proto_cmds.iter().any(|c| c.name == "skill:review"));
    assert!(proto_cmds.iter().any(|c| c.name == "skill:manual"));

    // Bare /review runs the shadowing handler; /skill:review bypasses it.
    let shadow_res = backend.run_command("s", "review", "").await.unwrap();
    assert_eq!(shadow_res.output, "shadow-output");
    assert_eq!(shadow_res.output_action, CommandOutputAction::Display);
    assert_eq!(
        shadow_res.command.as_ref().map(|c| c.name.as_str()),
        Some("review")
    );
    let bypassed = backend.run_command("s", "skill:review", "").await.unwrap();
    assert!(
        bypassed.output.contains("PROJECT REVIEW BODY"),
        "{}",
        bypassed.output
    );
    assert_eq!(bypassed.output_action, CommandOutputAction::SubmitToModel);
    assert_eq!(
        bypassed.command.as_ref().map(|c| c.name.as_str()),
        Some("skill:review")
    );
    assert!(
        bypassed
            .command
            .as_ref()
            .is_some_and(|c| c.aliases.is_empty()),
        "shadowed skill must not claim bare alias: {:?}",
        bypassed.command
    );

    // disable-model-invocation skill still works via /skill:<name> and bare alias.
    let manual = backend.run_command("s", "skill:manual", "").await.unwrap();
    assert!(manual.output.contains("MANUAL BODY"), "{}", manual.output);
    assert_eq!(
        manual.command.as_ref().map(|c| c.aliases.as_slice()),
        Some(&["manual".to_string()][..])
    );

    // Diagnostics surface collision + metadata truncation in both session_info and resource_diagnostics.
    let diags = backend.resource_diagnostics();
    assert!(
        diags
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::Collision.as_str()
                && d.name.as_deref() == Some("review")),
        "{diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::MetadataTruncated.as_str()),
        "{diags:?}"
    );

    let info = backend.session_info();
    let meta_diags = info
        .metadata
        .get("resource_diagnostics")
        .and_then(|v| v.as_array())
        .expect("resource_diagnostics in session_info.metadata");
    assert_eq!(meta_diags.len(), diags.len());
}

#[tokio::test]
async fn secondary_host_emits_metadata_truncated_diagnostic_when_entries_degrade_to_name_only() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config_dir.join("skills/alpha/SKILL.md"),
        &format!(
            "---\nname: alpha\ndescription: Alpha skill {}\n---\nALPHA BODY\n",
            "x".repeat(120)
        ),
    );
    write_file(
        &config_dir.join("skills/beta/SKILL.md"),
        &format!(
            "---\nname: beta\ndescription: Beta skill {}\n---\nBETA BODY\n",
            "y".repeat(120)
        ),
    );

    // Configure budget via `ResourceLoadOptions` (without setting
    // `RuntimeHooks::with_skills_metadata_max_bytes`) so both skills degrade to
    // name-only (`degraded_count == 2, omitted_count == 0`).
    let loader = Arc::new(DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_metadata_budget_bytes(Some(140)),
    ));
    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    };
    let session = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".host")
        .with_config_dir(&config_dir)
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_resource_loader(loader)
        .without_extensions()
        .build_session()
        .unwrap();

    let render = session
        .session()
        .resources()
        .render_skills_metadata_default();
    assert_eq!(render.included_count, 2);
    assert_eq!(render.degraded_count, 2);
    assert_eq!(render.omitted_count, 0);
    assert!(render.total_bytes <= 140);

    let backend = RuntimeSessionBackend::new(session.into_session());
    let diags = backend.resource_diagnostics();
    let truncated = diags
        .iter()
        .find(|d| d.code == ResourceDiagnosticCode::MetadataTruncated.as_str())
        .expect("degraded-only S0 render must emit MetadataTruncated diagnostic");
    assert!(
        truncated.message.contains("degraded to name-only"),
        "{}",
        truncated.message
    );
}
