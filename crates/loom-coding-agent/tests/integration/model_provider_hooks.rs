use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::config::{Config, build_catalog, resolve_model_with_env};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, ErrorPhase, Message,
    ModelEvent, ThinkingConfig,
};
use loom_session::EntryKind;
use loom_testing::{MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

fn test_config(model: &str, provider: &str) -> Config {
    Config {
        model: Some(model.to_string()),
        provider: Some(provider.to_string()),
        trust_project: true,
        ..Config::default()
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_script(workspace: &Path, name: &str, contents: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), contents).unwrap();
}

fn resolved(config: &Config) -> loom_coding_agent::config::ResolvedModel {
    let catalog = build_catalog(config);
    resolve_model_with_env(config, &catalog, &|_| None).unwrap()
}

#[tokio::test]
async fn model_and_thinking_hooks_replace_on_create_and_persist_switch_model() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "selection.lua",
        r#"
loom.on("model_select", function(ev)
  if ev.trigger ~= "switch_model" and ev.model == "claude-sonnet-4-5" then
    return { provider = "openai", model = "gpt-4o" }
  end
end)
loom.on("thinking_select", function(ev)
  if ev.model == "gpt-4o" then
    return { thinking = "low" }
  end
end)
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("first"),
        assistant_text("second"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config("claude-sonnet-4-5", "anthropic"))
        .provider(provider.clone())
        .build()
        .unwrap();

    assert_eq!(session.model(), "gpt-4o");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.config().model.as_deref(), Some("gpt-4o"));
    assert_eq!(session.config().provider.as_deref(), Some("openai"));
    let thinking = session.thinking_config().cloned().unwrap();
    assert_eq!(thinking, ThinkingConfig::from_level("low").unwrap());

    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    let reason = session
        .run_turn("hello", cancel, &mut on_event)
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "gpt-4o");
    assert_eq!(
        requests[0].params.thinking,
        Some(ThinkingConfig::from_level("low").unwrap())
    );

    session.switch_model("claude-haiku-4-5").unwrap();
    assert_eq!(session.model(), "claude-haiku-4-5");
    assert_eq!(session.provider_name(), "anthropic");
    assert_eq!(session.thinking_config(), None);
    let changes = session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter(|entry| matches!(entry.kind, EntryKind::ModelChange { .. }))
        .collect::<Vec<_>>();
    assert_eq!(changes.len(), 2);
    assert!(matches!(
        &changes[1].kind,
        EntryKind::ModelChange { model, provider }
            if model == "claude-haiku-4-5" && provider.as_deref() == Some("anthropic")
    ));

    session.switch_model("gpt-4o").unwrap();
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(
        session.thinking_config(),
        Some(&ThinkingConfig::from_level("low").unwrap())
    );
    let changes = session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter(|entry| matches!(entry.kind, EntryKind::ModelChange { .. }))
        .count();
    assert_eq!(changes, 3);

    // Switching to the already active target must not append a duplicate.
    session.switch_model("gpt-4o").unwrap();
    let changes = session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter(|entry| matches!(entry.kind, EntryKind::ModelChange { .. }))
        .count();
    assert_eq!(changes, 3);
}

#[tokio::test]
async fn model_select_reject_fails_setup_without_orphan_session() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "reject.lua",
        r#"
loom.on("model_select", function()
  return { reject = "blocked by policy" }
end)
"#,
    );

    let store = Arc::new(MemorySessionStore::new());
    let options = SessionOptions::new().with_session_store(store.clone());
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let err = CodingSession::builder(&workspace)
        .config(test_config("claude-sonnet-4-5", "anthropic"))
        .provider(provider)
        .options(options)
        .build()
        .err()
        .expect("hook rejection must fail session creation");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(!err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Setup));
    assert!(err.message.contains("blocked by policy"), "{}", err.message);
    assert!(
        store.sessions().is_empty(),
        "failed setup must delete the created session"
    );
}

#[tokio::test]
async fn model_select_invalid_catalog_target_is_non_retryable_setup_error() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "invalid.lua",
        r#"
loom.on("model_select", function()
  return { model = "missing-model" }
end)
"#,
    );

    let store = Arc::new(MemorySessionStore::new());
    let options = SessionOptions::new().with_session_store(store.clone());
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let err = CodingSession::builder(&workspace)
        .config(test_config("claude-sonnet-4-5", "anthropic"))
        .provider(provider)
        .options(options)
        .build()
        .err()
        .expect("unknown selected model must fail");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(!err.retryable);
    assert_eq!(err.phase, Some(ErrorPhase::Setup));
    assert!(store.sessions().is_empty());
}

#[tokio::test]
async fn model_select_runs_per_turn_with_trigger() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "turn.lua",
        r#"
loom.on("model_select", function(ev)
  if ev.trigger == "user" and ev.model == "claude-haiku-4-5" then
    return { model = "claude-sonnet-4-5" }
  end
end)
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config("claude-sonnet-4-5", "anthropic"))
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(session.model(), "claude-sonnet-4-5");

    session.switch_model("claude-haiku-4-5").unwrap();
    assert_eq!(session.model(), "claude-haiku-4-5");

    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    let reason = session
        .run_turn("switch at runtime", cancel, &mut on_event)
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(session.model(), "claude-sonnet-4-5");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "claude-sonnet-4-5");
}

#[tokio::test]
async fn virtual_models_and_overrides_are_introspectable_in_rust_and_lua() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "probe.lua",
        r#"
loom.register_command{
  name = "models_probe",
  description = "Probe model registry",
  execute = function()
    local list = loom.models.list()
    local model = loom.models.get("fast-sonnet")
    local providers = loom.models.providers()
    table.sort(providers)
    return tostring(#list) .. "|" .. tostring(model and model.id) .. "|" .. tostring(model and model.provider) .. "|" .. table.concat(providers, ",")
  end,
}
"#,
    );

    let config: Config = toml::from_str(
        r#"
model = "fast-sonnet"
provider = "anthropic"
trust_project = true

[models.fast-sonnet]
base_model = "claude-sonnet-4-5"
context_window = 100000
supports_images = true
reasoning = true

[models.fast-sonnet.pricing]
input_per_million = 3.0
output_per_million = 15.0

[models.gpt-4o]
context_window = 1000
prompt_caching = true

[models.gpt-4o.pricing]
input_per_million = 0.5
"#,
    )
    .unwrap();
    let catalog = build_catalog(&config);
    assert!(
        catalog
            .get("fast-sonnet")
            .is_some_and(|info| info.effective.context_window == 100000)
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    assert_eq!(session.model(), "fast-sonnet");
    assert_eq!(session.provider_name(), "anthropic");
    let info = session.model_info();
    assert_eq!(info.id, "fast-sonnet");
    assert_eq!(info.provider, "anthropic");
    assert_eq!(info.effective.context_window, 100000);
    assert!(
        info.effective
            .supports_input(loom_providers::Modality::Image)
    );
    assert!(info.effective.reasoning);
    assert_eq!(
        info.effective
            .pricing
            .as_ref()
            .and_then(|p| p.input_per_million),
        Some(3.0)
    );
    assert_eq!(
        info.effective
            .pricing
            .as_ref()
            .and_then(|p| p.output_per_million),
        Some(15.0)
    );

    let overridden = session.model_info_for("gpt-4o").unwrap();
    assert_eq!(overridden.effective.context_window, 1000);
    assert!(overridden.declared.context_window > 1000);
    assert!(overridden.effective.prompt_caching);
    assert_eq!(
        overridden
            .effective
            .pricing
            .as_ref()
            .and_then(|p| p.input_per_million),
        Some(0.5)
    );
    assert!(session.model_registry().get("gpt-4o").is_some());
    assert!(session.model_infos().iter().any(|m| m.id == "gpt-4o"));

    let output = session.run_command("models_probe", "").await.unwrap();
    let parts = output.split('|').collect::<Vec<_>>();
    assert_eq!(parts.len(), 4, "{output}");
    assert_eq!(parts[1], "fast-sonnet");
    assert_eq!(parts[2], "anthropic");
    let providers = parts[3].split(',').collect::<Vec<_>>();
    assert!(providers.contains(&"anthropic"));
    assert!(providers.contains(&"openai"));
    assert!(parts[0].parse::<usize>().unwrap() >= 2);
}

#[test]
fn virtual_model_base_cycle_fails_config_load() {
    let dir = tempdir().unwrap();
    let user = dir.path().join("config.toml");
    std::fs::write(
        &user,
        r#"
[models.a]
base_model = "b"

[models.b]
base_model = "a"
"#,
    )
    .unwrap();
    let err = Config::load_paths(None, Some(&user)).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("cycle"), "{}", err.message);
}

#[tokio::test]
async fn resume_triggers_model_selection_hook() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "resume.lua",
        r#"
loom.on("model_select", function(ev)
  if ev.trigger == "resume" then
    return { provider = "openai", model = "gpt-4o" }
  end
end)
"#,
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let store = Arc::new(MemorySessionStore::new());
    let first = CodingSession::builder(&workspace)
        .config(test_config("claude-sonnet-4-5", "anthropic"))
        .resolved(resolved(&test_config("claude-sonnet-4-5", "anthropic")))
        .provider(provider.clone())
        .options(SessionOptions::new().with_session_store(store.clone()))
        .build()
        .unwrap();
    let session_id = first.session_id().to_string();
    drop(first);

    let resumed = CodingSession::builder(&workspace)
        .config(test_config("claude-sonnet-4-5", "anthropic"))
        .resolved_explicit(resolved(&test_config("claude-sonnet-4-5", "anthropic")))
        .provider(provider)
        .options(SessionOptions::new().with_session_store(store))
        .resume(&session_id)
        .build()
        .unwrap();
    assert_eq!(resumed.model(), "gpt-4o");
    assert_eq!(resumed.provider_name(), "openai");
}
