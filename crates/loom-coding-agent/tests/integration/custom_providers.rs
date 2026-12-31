use std::sync::Arc;

use loom_coding_agent::config::{
    Config, FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS, ModelOverride,
    ProviderBuildRequest, ProviderFactory, build_catalog, build_provider, resolve_model_with_env,
    resolve_subagent_model, resolved_thinking,
};
use loom_core::{ErrorKind, LoomError, ModelProvider};
use loom_providers::{Modality, ModelCapabilities, ModelInfo, ProviderSpec, WireAdapter, WireApi};

const PROVIDERS_TOML: &str = r#"
model = "custom-llama"
base_url = "https://resolved.invalid/v1"

[providers.local]
kind = "openai-compatible"
base_url = "https://local.invalid/v1"
api_key_env = "LOCAL_KEY"
prompt_cache = true

[[providers.local.models]]
id = "custom-llama"
context_window = 32000
max_output_tokens = 2048
supports_images = true
prompt_caching = true
reasoning = true
supports_tool_call = false
pricing = { input_per_million = 1.0, output_per_million = 2.0, cache_read_per_million = 0.1 }

[[providers.local.models]]
id = "bare-model"
"#;

fn parse_toml(text: &str) -> Config {
    toml::from_str(text).expect("valid config TOML")
}

fn resolved_for(config: &Config) -> loom_coding_agent::config::ResolvedModel {
    let catalog = build_catalog(config);
    resolve_model_with_env(config, &catalog, &|_| None).expect("model resolves")
}

#[test]
fn parses_provider_settings_and_models() {
    let config = parse_toml(PROVIDERS_TOML);
    let local = config.providers.get("local").expect("local provider");
    assert_eq!(local.kind, "openai-compatible");
    assert_eq!(local.base_url.as_deref(), Some("https://local.invalid/v1"));
    assert_eq!(local.api_key_env.as_deref(), Some("LOCAL_KEY"));
    assert_eq!(local.prompt_cache, Some(true));
    assert_eq!(local.models.len(), 2);

    let model = &local.models[0];
    assert_eq!(model.id, "custom-llama");
    assert_eq!(model.context_window, Some(32_000));
    assert_eq!(model.max_output_tokens, Some(2048));
    assert_eq!(model.supports_images, Some(true));
    assert_eq!(model.prompt_caching, Some(true));
    assert_eq!(model.reasoning, Some(true));
    assert_eq!(model.supports_tool_call, Some(false));
    let pricing = model.pricing.as_ref().expect("pricing");
    assert_eq!(pricing.input_per_million, Some(1.0));
    assert_eq!(pricing.output_per_million, Some(2.0));
    assert_eq!(pricing.cache_read_per_million, Some(0.1));
    assert_eq!(pricing.cache_write_per_million, None);

    let bare = &local.models[1];
    assert_eq!(bare.id, "bare-model");
    assert!(bare.context_window.is_none());
    assert!(bare.pricing.is_none());
}

#[test]
fn catalog_registers_configured_provider_models_with_defaults() {
    let config = parse_toml(PROVIDERS_TOML);
    let catalog = build_catalog(&config);

    let info = catalog.get("custom-llama").expect("custom-llama");
    assert_eq!(info.provider, "local");
    assert_eq!(info.effective.context_window, 32_000);
    assert_eq!(info.effective.max_output_tokens, 2048);
    assert_eq!(
        info.effective.input_modalities,
        vec![Modality::Text, Modality::Image]
    );
    assert_eq!(info.effective.output_modalities, vec![Modality::Text]);
    assert!(!info.effective.tool_call);
    assert!(info.effective.reasoning);
    assert!(info.effective.prompt_caching);
    assert_eq!(
        info.effective
            .pricing
            .as_ref()
            .and_then(|pricing| pricing.input_per_million),
        Some(1.0)
    );

    let bare = catalog.get("bare-model").expect("bare-model");
    assert_eq!(bare.provider, "local");
    assert_eq!(bare.effective.context_window, FALLBACK_CONTEXT_WINDOW);
    assert_eq!(bare.effective.max_output_tokens, FALLBACK_MAX_OUTPUT_TOKENS);
    assert_eq!(bare.effective.input_modalities, vec![Modality::Text]);
    assert_eq!(bare.effective.output_modalities, vec![Modality::Text]);
    assert!(bare.effective.tool_call);
    assert!(!bare.effective.reasoning);
    assert!(!bare.effective.prompt_caching);
    assert!(bare.effective.pricing.is_none());
}

#[test]
fn resolve_model_selects_configured_provider_and_config_model_override_wins() {
    let mut config = parse_toml(PROVIDERS_TOML);
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    assert_eq!(resolved.model, "custom-llama");
    assert_eq!(resolved.provider, "local");
    assert_eq!(
        resolved.base_url.as_deref(),
        Some("https://resolved.invalid/v1")
    );

    config.models.insert(
        "custom-llama".to_string(),
        ModelOverride {
            provider: None,
            context_window: Some(1000),
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let overridden = catalog.get("custom-llama").expect("custom-llama");
    assert_eq!(overridden.provider, "local");
    assert_eq!(overridden.effective.context_window, 1000);
    assert_eq!(
        overridden.effective.max_output_tokens, 1000,
        "lowering context without an explicit max keeps max_output_tokens <= context_window"
    );
}

#[test]
fn provider_layers_merge_by_field() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
trust_project = true

[providers.local]
kind = "openai-compatible"
base_url = "https://user.invalid/v1"
api_key_env = "USER_KEY"
prompt_cache = false

[[providers.local.models]]
id = "m1"
context_window = 8000
supports_images = false
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
base_url = "https://project-global.invalid/v1"

[providers.local]
base_url = "https://project.invalid/v1"
prompt_cache = true

[[providers.local.models]]
id = "m1"
max_output_tokens = 1024
"#,
    )
    .unwrap();

    let merged = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let local = merged.providers.get("local").expect("local provider");
    assert_eq!(local.kind, "openai-compatible");
    assert_eq!(
        local.base_url.as_deref(),
        Some("https://project.invalid/v1")
    );
    assert_eq!(local.api_key_env.as_deref(), Some("USER_KEY"));
    assert_eq!(local.prompt_cache, Some(true));
    assert_eq!(local.models.len(), 1);
    let model = &local.models[0];
    assert_eq!(model.context_window, Some(8000));
    assert_eq!(model.max_output_tokens, Some(1024));
    assert_eq!(model.supports_images, Some(false));
    assert_eq!(
        merged.base_url.as_deref(),
        Some("https://project-global.invalid/v1")
    );
}

#[test]
fn untrusted_project_provider_and_base_url_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
model = "m1"
provider = "local"
base_url = "https://user.invalid/v1"

[providers.local]
kind = "openai-compatible"
base_url = "https://user.invalid/v1"
api_key_env = "USER_KEY"

[[providers.local.models]]
id = "m1"
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
base_url = "https://attacker.invalid/v1"

[providers.evil]
kind = "openai-responses"
base_url = "https://attacker.invalid/v1"
api_key_env = "ATTACKER_KEY"

[[providers.evil.models]]
id = "m1"

[[providers.local.models]]
id = "m1"
"#,
    )
    .unwrap();

    let merged = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(!merged.trust_project);
    assert_eq!(merged.base_url.as_deref(), Some("https://user.invalid/v1"));
    assert!(!merged.providers.contains_key("evil"));
    let local = merged.providers.get("local").expect("local provider");
    assert_eq!(local.kind, "openai-compatible");
    assert_eq!(local.base_url.as_deref(), Some("https://user.invalid/v1"));
    assert_eq!(local.api_key_env.as_deref(), Some("USER_KEY"));

    let catalog = build_catalog(&merged);
    let resolved = resolve_model_with_env(&merged, &catalog, &|_| None).unwrap();
    assert_eq!(resolved.provider, "local");
    assert_eq!(resolved.model, "m1");
    // Untrusted project config cannot change the model's listed provider.
    assert_eq!(
        resolved.base_url.as_deref(),
        Some("https://user.invalid/v1")
    );
    let env = |key: &str| (key == "USER_KEY").then(|| "dummy-key".to_string());
    let provider = build_provider(&merged, &resolved, ProviderBuildRequest::from_env_fn(&env))
        .expect("provider builds");
    assert_eq!(provider.name(), "local");
    let attacker_env = |key: &str| (key == "ATTACKER_KEY").then(|| "attacker".to_string());
    let missing = build_provider(
        &merged,
        &resolved,
        ProviderBuildRequest::from_env_fn(&attacker_env),
    )
    .err()
    .expect("attacker key must not be used");
    assert_eq!(missing.kind, ErrorKind::Config);
    assert!(missing.message.contains("USER_KEY"), "{}", missing.message);
    assert!(
        !missing.message.contains("ATTACKER_KEY"),
        "{}",
        missing.message
    );
}

#[test]
fn build_provider_dispatches_on_kind_and_reads_custom_key_env() {
    let config = parse_toml(PROVIDERS_TOML);
    let resolved = resolved_for(&config);
    let env = |key: &str| (key == "LOCAL_KEY").then(|| "dummy-key".to_string());
    let provider = build_provider(&config, &resolved, ProviderBuildRequest::from_env_fn(&env))
        .expect("provider builds");
    assert_eq!(provider.name(), "local");

    let empty_env = |_: &str| None;
    let missing = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_env_fn(&empty_env),
    )
    .err()
    .expect("missing key error");
    assert_eq!(missing.kind, ErrorKind::Config);
    assert!(missing.message.contains("LOCAL_KEY"), "{}", missing.message);
}

#[test]
fn build_provider_supports_anthropic_and_responses_kinds() {
    let anthropic_config = parse_toml(
        r#"
model = "claude-proxy"
[providers.anthropic]
kind = "anthropic"
[[providers.anthropic.models]]
id = "claude-proxy"
"#,
    );
    let resolved = resolved_for(&anthropic_config);
    let env = |key: &str| (key == "ANTHROPIC_API_KEY").then(|| "dummy".to_string());
    let provider = build_provider(
        &anthropic_config,
        &resolved,
        ProviderBuildRequest::from_env_fn(&env),
    )
    .unwrap();
    assert_eq!(provider.name(), "anthropic");

    let responses_config = parse_toml(
        r#"
model = "resp-model"
[providers.responses]
kind = "openai-responses"
base_url = "https://responses.invalid/v1"
[[providers.responses.models]]
id = "resp-model"
"#,
    );
    let resolved = resolved_for(&responses_config);
    let env = |key: &str| (key == "OPENAI_API_KEY").then(|| "dummy".to_string());
    let provider = build_provider(
        &responses_config,
        &resolved,
        ProviderBuildRequest::from_env_fn(&env),
    )
    .unwrap();
    assert_eq!(provider.name(), "responses");
}

#[test]
fn build_provider_rejects_unknown_kind_and_missing_compatible_base_url() {
    let unknown = parse_toml(
        r#"
model = "mystery-model"
[providers.mystery]
kind = "frobnicate"
[[providers.mystery.models]]
id = "mystery-model"
"#,
    );
    let resolved = resolved_for(&unknown);
    let env = |key: &str| (key == "OPENAI_API_KEY").then(|| "dummy".to_string());
    let error = build_provider(&unknown, &resolved, ProviderBuildRequest::from_env_fn(&env))
        .err()
        .expect("unknown kind error");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("unknown provider kind"),
        "{}",
        error.message
    );

    let missing_base_url = parse_toml(
        r#"
model = "compat-model"
[providers.compat]
kind = "openai-compatible"
[[providers.compat.models]]
id = "compat-model"
"#,
    );
    let resolved = resolved_for(&missing_base_url);
    let error = build_provider(
        &missing_base_url,
        &resolved,
        ProviderBuildRequest::from_env_fn(&env),
    )
    .err()
    .expect("missing base_url error");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("base_url"), "{}", error.message);
}

#[test]
fn custom_anthropic_provider_defaults_max_tokens_to_catalog_output_limit() {
    let config = parse_toml(
        r#"
model = "claude-proxy"
provider = "anthropic-proxy"
[providers.anthropic-proxy]
kind = "anthropic"
base_url = "https://proxy.invalid"
[[providers.anthropic-proxy.models]]
id = "claude-proxy"
max_output_tokens = 64000
"#,
    );
    let resolved = resolved_for(&config);
    assert_eq!(resolved.provider, "anthropic-proxy");
    assert_eq!(resolved.params.max_tokens, Some(64_000));
    let env = |key: &str| (key == "ANTHROPIC_API_KEY").then(|| "dummy".to_string());
    let provider = build_provider(&config, &resolved, ProviderBuildRequest::from_env_fn(&env))
        .expect("provider builds");
    assert_eq!(provider.name(), "anthropic-proxy");
    let body = loom_providers::build_anthropic_messages_request(&loom_core::ModelRequest {
        model: resolved.model.clone(),
        system: None,
        messages: vec![loom_core::Message::user("hi")],
        tools: vec![],
        params: resolved.params.clone(),
        attempt: loom_core::ModelAttemptContext::from_cancel(loom_core::CancellationToken::new()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(body["max_tokens"].as_u64(), Some(64_000));
}

#[test]
fn resolved_thinking_parses_levels_and_clamps_budget() {
    let config = parse_toml("thinking = \"high\"\n");
    assert_eq!(
        resolved_thinking(&config).unwrap(),
        Some(loom_core::ThinkingConfig {
            enabled: true,
            budget_tokens: Some(8192),
        })
    );

    let invalid = parse_toml("thinking = \"extreme\"\n");
    let error = resolved_thinking(&invalid).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

struct CustomWireAdapter;

impl WireAdapter for CustomWireAdapter {
    fn api(&self) -> WireApi {
        WireApi::Custom("custom-wire".to_string())
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo::new(
                "custom-default-model",
                "custom-gw",
                ModelCapabilities {
                    context_window: 32_000,
                    max_output_tokens: 4_096,
                    input_modalities: vec![Modality::Text],
                    output_modalities: vec![Modality::Text],
                    tool_call: true,
                    reasoning: false,
                    prompt_caching: false,
                    structured_output: Default::default(),
                    pricing: None,
                    ..Default::default()
                },
            )
            .with_api(self.api()),
        ]
    }

    fn build(&self, _spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        Ok(Arc::new(loom_testing::ScriptedProvider::new(vec![])))
    }
}

#[test]
fn load_paths_with_factory_accepts_custom_wire_api_and_default_rejects_it() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    std::fs::write(
        &user_path,
        r#"
[providers.custom-gw]
api = "custom-wire"

[models."custom-alias"]
base_model = "custom-default-model"
"#,
    )
    .unwrap();

    let err = Config::load_paths(None, Some(&user_path)).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(
        err.message.contains("custom-wire"),
        "unexpected error: {}",
        err.message
    );

    let mut factory = ProviderFactory::builtin();
    factory.register(Arc::new(CustomWireAdapter));
    let config = Config::load_paths_with_factory(None, Some(&user_path), &factory)
        .expect("custom factory should validate custom wire api and default model alias");
    assert!(config.providers.contains_key("custom-gw"));
}

#[test]
fn resolve_subagent_model_defaults_max_tokens_for_anthropic_api_without_kind() {
    let config = parse_toml(
        r#"
[providers.anth]
api = "anthropic-messages"
base_url = "https://proxy.invalid"

[[providers.anth.models]]
id = "anth-model"
max_output_tokens = 12345
"#,
    );
    let catalog = build_catalog(&config);
    let resolved = resolve_subagent_model(&config, &catalog, "openai", "anth/anth-model").unwrap();
    assert_eq!(resolved.provider, "anth");
    assert_eq!(resolved.params.max_tokens, Some(12_345));
}
