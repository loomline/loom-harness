//! Secondary-host proof of extension-less `resource/reload` over
//! `loom-app-server` and `loom-app-client`, plus `EmbeddedSession::reload_resources`,
//! without depending on `loom-coding-agent`.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_app_client::{ClientConfig, ClientEvent, connect_stream};
use loom_app_server::{BackendCapabilities, ServerConfig, serve};
use loom_core::{ContentBlock, Message, ModelEvent, Role};
use loom_embed::{
    AppServerFactoryBuilder, EmbeddingBuilder, RuntimeConfig, RuntimeHooks, SessionOptions,
    SessionPaths,
};
use loom_protocol::params::{PromptContent, StreamingBehavior};
use loom_protocol::{SessionEvent, methods};
use loom_testing::{MemoryBlobStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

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

#[tokio::test]
async fn extensionless_secondary_host_reloads_resources_over_app_server_and_executes_new_skill() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let skills_root = config_dir.join("skills");
    write_skill(&skills_root, "alpha", "Initial alpha", "ALPHA BODY");

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("call-beta", "skill", json!({"name": "beta"})),
        assistant_text("beta executed"),
    ]));

    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let paths = SessionPaths::new(&workspace, ".alt-host").with_config_dir(&config_dir);
    let blobs = Arc::new(MemoryBlobStore::new());
    let options = SessionOptions::new()
        .with_blob_store(blobs.clone())
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .without_extensions();
    let factory = AppServerFactoryBuilder::new(paths, config)
        .with_options(options)
        .with_hooks(RuntimeHooks::new())
        .with_provider(Arc::clone(&provider) as Arc<dyn loom_core::ModelProvider>)
        .build_sync();

    let mut server_config = ServerConfig::new(blobs);
    server_config.capabilities = BackendCapabilities {
        extensions: false,
        ..BackendCapabilities::default()
    };

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    let server_handle = tokio::spawn(async move {
        let _ = serve(server_read, server_write, server_config, factory).await;
    });

    let (client, mut events) =
        connect_stream(client_stream, ClientConfig::new("alt-client", "1.0"))
            .await
            .expect("client must connect");
    let init = client.initialize().await.expect("initialize must succeed");

    // Verify `resource/reload` is advertised even when extensions are disabled.
    assert!(init.capabilities.supports_method(methods::RESOURCE_RELOAD));
    assert!(!init.capabilities.supports_method(methods::EXTENSION_RELOAD));
    let caps = client
        .server_capabilities()
        .expect("server capabilities available after initialize");
    assert!(caps.supports_method(methods::RESOURCE_RELOAD));
    assert!(!caps.supports_method(methods::EXTENSION_RELOAD));

    let created = client.session_create(None).await.unwrap();
    let session_id = created.session_id;
    let _subscribed = client.session_subscribe(&session_id, None).await.unwrap();

    // Initial command list contains `skill:alpha` only.
    let initial_cmds = client.command_list(&session_id).await.unwrap();
    assert!(
        initial_cmds
            .commands
            .iter()
            .any(|cmd| cmd.name == "skill:alpha")
    );
    assert!(
        !initial_cmds
            .commands
            .iter()
            .any(|cmd| cmd.name == "skill:beta")
    );

    // Mutate disk skills: add beta, update alpha, add broken skill.
    write_skill(&skills_root, "alpha", "Updated alpha", "ALPHA BODY");
    write_skill(&skills_root, "beta", "Newly added beta", "BETA FRESH BODY");
    write_file(
        &skills_root.join("broken").join("SKILL.md"),
        "---\nname: [broken\n---\nBAD\n",
    );

    // Trigger standalone resource/reload via typed app-client method.
    let reloaded = client.reload_resources(&session_id).await.unwrap();
    assert_eq!(reloaded.added, vec!["beta"]);
    assert_eq!(reloaded.updated, vec!["alpha"]);
    assert!(reloaded.removed.is_empty());
    assert_eq!(reloaded.invalid, vec!["broken"]);
    assert_eq!(reloaded.generation, 2);
    assert!(reloaded.model_index_changed);
    assert!(reloaded.commands_changed);
    assert!(!reloaded.diagnostics.is_empty());

    // Wait for transient SessionEvent::CommandsChanged on the client event stream.
    let mut saw_commands_changed = false;
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()).await {
            Ok(Some(ClientEvent::Session(params)))
                if matches!(params.event, SessionEvent::CommandsChanged) =>
            {
                saw_commands_changed = true;
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert!(
        saw_commands_changed,
        "client must observe transient SessionEvent::CommandsChanged after resource/reload"
    );

    // Command list now reflects `skill:beta` and updated `skill:alpha` description.
    let updated_cmds = client.command_list(&session_id).await.unwrap();
    let alpha = updated_cmds
        .commands
        .iter()
        .find(|cmd| cmd.name == "skill:alpha")
        .expect("skill:alpha present");
    assert_eq!(alpha.description, "Updated alpha");
    let beta = updated_cmds
        .commands
        .iter()
        .find(|cmd| cmd.name == "skill:beta")
        .expect("skill:beta present");
    assert_eq!(beta.aliases, vec!["beta"]);

    // Execute a prompt turn that invokes SkillTool for the newly reloaded `beta` skill.
    client
        .session_prompt(
            &session_id,
            vec![PromptContent::Text {
                text: "run beta".to_string(),
            }],
            StreamingBehavior::FollowUp,
        )
        .await
        .unwrap();

    loop {
        let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("turn must finish")
        else {
            panic!("event stream closed before agent_end");
        };
        if let ClientEvent::Session(params) = event
            && matches!(params.event, SessionEvent::AgentEnd { .. })
        {
            break;
        }
    }

    let requests = provider.requests();
    assert!(requests.len() >= 2);
    let system_prompt = requests[0].system.as_deref().unwrap_or("");
    assert!(
        system_prompt.contains("beta: Newly added beta"),
        "reloaded skill must appear in S0 prompt: {system_prompt}"
    );
    let tool_output = blocks_text(&requests[1].messages.last().unwrap().content);
    assert!(
        tool_output.contains("BETA FRESH BODY"),
        "SkillTool must execute newly reloaded skill body: {tool_output}"
    );

    drop(client);
    drop(events);
    let _ = server_handle.await;
}

#[test]
fn embedded_session_reload_resources_works_without_extensions() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let skills_root = config_dir.join("skills");
    write_skill(&skills_root, "alpha", "Initial", "BODY A");

    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let mut embedded = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".alt-host")
        .with_config_dir(&config_dir)
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .without_extensions()
        .build_session()
        .unwrap();

    write_skill(&skills_root, "beta", "Added via embed", "BODY B");
    let report = embedded.reload_resources().unwrap();
    assert_eq!(report.added, vec!["beta"]);
    assert_eq!(report.generation, 2);
    assert!(report.model_index_changed);
    assert!(report.commands_changed);
}

#[test]
fn embedded_session_strict_manifest_reload_preserves_previous_snapshot_on_invalid_json() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    let versioned_root = dir.path().join("versioned-skills");
    let manifest_skills_dir = dir.path().join("manifest-skills");
    let manifest_path = config_dir.join("skills-manifest.json");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    // Versioned skill under `stable` channel alongside an older SemVer dir.
    write_file(
        &versioned_root.join("ver-alpha/1.0.0/SKILL.md"),
        "---\nname: ver-alpha\ndescription: Old version\n---\nOLD BODY\n",
    );
    write_file(
        &versioned_root.join("ver-alpha/stable/SKILL.md"),
        "---\nname: ver-alpha\ndescription: Stable versioned skill\n---\nSTABLE BODY\n",
    );

    // Skill exposed via JSON discovery manifest.
    write_skill(
        &manifest_skills_dir,
        "manifest-one",
        "First manifest skill",
        "MANIFEST ONE BODY",
    );
    write_file(
        &manifest_path,
        &serde_json::json!({
            "entries": [manifest_skills_dir.to_string_lossy().to_string()]
        })
        .to_string(),
    );

    let loader = loom_embed::DefaultResourceLoader::with_options(
        loom_embed::ResourceLoadOptions::new()
            .with_skill_root(loom_embed::SkillRootSpec::versioned(
                &versioned_root,
                loom_embed::SkillOriginScope::User,
                1_000,
                false,
                "stable",
            ))
            .with_manifest(loom_embed::ManifestSpec::user(&manifest_path, 4_000, None)),
    );

    let config = RuntimeConfig {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let mut embedded = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(".alt-host")
        .with_config_dir(&config_dir)
        .with_model_catalog(loom_providers::ModelCatalog::builtin())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_resource_loader(Arc::new(loader))
        .without_extensions()
        .build_session()
        .unwrap();

    let initial_snapshot = embedded.session().resource_snapshot();
    assert_eq!(initial_snapshot.generation, 1);
    assert_eq!(
        initial_snapshot
            .resources
            .skill("ver-alpha")
            .expect("versioned skill loaded")
            .description,
        "Stable versioned skill"
    );
    assert!(initial_snapshot.resources.skill("manifest-one").is_some());

    // Corrupt the JSON discovery manifest and trigger reload: strict reload
    // must fail closed and retain the entire previous snapshot intact.
    write_file(&manifest_path, "{ not valid json");
    let err = embedded
        .reload_resources()
        .expect_err("broken discovery manifest must fail strict reload");
    assert_eq!(err.kind, loom_core::ErrorKind::Config);

    let after_failed = embedded.session().resource_snapshot();
    assert_eq!(
        after_failed.generation, 1,
        "failed strict reload must not bump snapshot generation"
    );
    assert_eq!(
        after_failed, initial_snapshot,
        "failed strict reload must preserve the entire previous snapshot"
    );

    // Repair the manifest and add a second skill; reload must now succeed.
    write_skill(
        &manifest_skills_dir,
        "manifest-two",
        "Second manifest skill",
        "MANIFEST TWO BODY",
    );
    write_file(
        &manifest_path,
        &serde_json::json!({
            "entries": [manifest_skills_dir.to_string_lossy().to_string()]
        })
        .to_string(),
    );
    let report = embedded
        .reload_resources()
        .expect("repaired manifest must reload cleanly");
    assert_eq!(report.generation, 2);
    assert_eq!(report.added, vec!["manifest-two"]);
    assert!(report.removed.is_empty());
    assert!(embedded.session().resources().skill("ver-alpha").is_some());
    assert!(
        embedded
            .session()
            .resources()
            .skill("manifest-one")
            .is_some()
    );
    assert!(
        embedded
            .session()
            .resources()
            .skill("manifest-two")
            .is_some()
    );
}
