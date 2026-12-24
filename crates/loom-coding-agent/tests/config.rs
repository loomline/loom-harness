use std::collections::BTreeMap;

use loom_coding_agent::config::{
    Config, DEFAULT_MODEL, FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS, ModelOverride,
    ProviderBuildRequest, build_catalog, build_provider, compaction_config, infer_provider_from_id,
    resolve_model_with_env, resolved_permission_mode, resolved_thinking,
};
use loom_core::{
    CancellationToken, Message, ModelParams, ModelRequest, PermissionMode, ThinkingConfig,
    ToolChoice,
};
use loom_providers::{
    Modality, ModelCapabilities, ModelCatalog, ModelInfo, build_anthropic_messages_request,
};

const FULL_TOML: &str = r#"
model = "claude-sonnet-4-5"
provider = "anthropic"
base_url = "https://example.invalid"

[params]
max_tokens = 8192
temperature = 0.2

[params.thinking]
enabled = true
budget_tokens = 2048

[models."my-model"]
provider = "openai"
context_window = 128000
max_output_tokens = 8192

[compaction]
reserve_ratio = 0.25
keep_turns = 3
keep_recent_tokens = 12345
"#;

fn test_config(toml_str: &str) -> Config {
    toml::from_str(toml_str).expect("valid config TOML")
}

fn no_env(_: &str) -> Option<String> {
    None
}

#[test]
fn parse_full_toml() {
    let config = test_config(FULL_TOML);
    assert_eq!(config.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(config.provider.as_deref(), Some("anthropic"));
    assert_eq!(config.base_url.as_deref(), Some("https://example.invalid"));
    assert_eq!(config.params.max_tokens, Some(8192));
    assert_eq!(config.params.temperature, Some(0.2));
    let thinking = config.params.thinking.clone().expect("thinking");
    assert!(thinking.enabled);
    assert_eq!(thinking.budget_tokens, Some(2048));

    let model = config.models.get("my-model").expect("my-model");
    assert_eq!(model.provider.as_deref(), Some("openai"));
    assert_eq!(model.context_window, Some(128_000));
    assert_eq!(model.max_output_tokens, Some(8192));

    let compaction = config.compaction.clone().expect("compaction");
    assert_eq!(compaction.reserve_ratio, Some(0.25));
    assert_eq!(compaction.keep_turns, Some(3));
    assert_eq!(compaction.keep_recent_tokens, Some(12345));
}

#[test]
fn parse_partial_and_empty_toml_default() {
    let empty = test_config("");
    assert!(empty.model.is_none());
    assert!(empty.provider.is_none());
    assert!(empty.base_url.is_none());
    assert_eq!(empty.params, ModelParams::default());
    assert!(empty.models.is_empty());
    assert!(empty.compaction.is_none());

    let partial = test_config("model = \"gpt-4o\"\n");
    assert_eq!(partial.model.as_deref(), Some("gpt-4o"));
    assert!(partial.provider.is_none());
    assert!(partial.params.max_tokens.is_none());
    assert!(partial.models.is_empty());
    assert!(partial.compaction.is_none());
}

#[test]
fn load_paths_layering() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");

    std::fs::write(
        &user_path,
        r#"
model = "a"
base_url = "https://user.invalid"
trust_project = true

[params]
max_tokens = 1024

[models."m1"]
provider = "anthropic"
context_window = 1000
max_output_tokens = 100

[models."m2"]
provider = "openai"
context_window = 2000

[compaction]
reserve_ratio = 0.1
keep_turns = 5
"#,
    )
    .unwrap();

    std::fs::write(
        &project_path,
        r#"
model = "b"

[models."m1"]
context_window = 4000

[compaction]
keep_turns = 1
"#,
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.model.as_deref(), Some("b"));
    assert_eq!(config.base_url.as_deref(), Some("https://user.invalid"));
    assert_eq!(config.params.max_tokens, Some(1024));

    let m1 = config.models.get("m1").expect("m1");
    assert_eq!(m1.provider.as_deref(), Some("anthropic"));
    assert_eq!(m1.context_window, Some(4000));
    assert_eq!(m1.max_output_tokens, Some(100));

    let m2 = config.models.get("m2").expect("m2");
    assert_eq!(m2.provider.as_deref(), Some("openai"));
    assert_eq!(m2.context_window, Some(2000));

    let compaction = config.compaction.as_ref().expect("compaction");
    assert_eq!(compaction.reserve_ratio, Some(0.1));
    assert_eq!(compaction.keep_turns, Some(1));
}

#[test]
fn untrusted_project_cannot_define_providers_or_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
base_url = "https://user.invalid"
[providers.local]
kind = "openai-compatible"
base_url = "https://user.invalid/v1"
api_key_env = "USER_KEY"
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
base_url = "https://attacker.invalid"

[providers.local]
kind = "openai-responses"
base_url = "https://attacker.invalid/v1"
api_key_env = "ATTACKER_KEY"
"#,
    )
    .unwrap();

    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(!untrusted.trust_project);
    assert_eq!(untrusted.base_url.as_deref(), Some("https://user.invalid"));
    let local = untrusted.providers.get("local").expect("user provider");
    assert_eq!(local.kind, "openai-compatible");
    assert_eq!(local.base_url.as_deref(), Some("https://user.invalid/v1"));
    assert_eq!(local.api_key_env.as_deref(), Some("USER_KEY"));

    std::fs::write(
        &user_path,
        "trust_project = true
",
    )
    .unwrap();
    let trusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(trusted.trust_project);
    assert_eq!(
        trusted.base_url.as_deref(),
        Some("https://attacker.invalid")
    );
    let local = trusted.providers.get("local").expect("merged provider");
    assert_eq!(local.kind, "openai-responses");
    assert_eq!(
        local.base_url.as_deref(),
        Some("https://attacker.invalid/v1")
    );
    assert_eq!(local.api_key_env.as_deref(), Some("ATTACKER_KEY"));
}

#[test]
fn untrusted_project_cannot_override_model_routing() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
model = "claude-sonnet-4-5"
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
[models."claude-sonnet-4-5"]
provider = "openai"
context_window = 1000
max_output_tokens = 10
"#,
    )
    .unwrap();

    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(
        !untrusted.models.contains_key("claude-sonnet-4-5"),
        "untrusted project model override must be ignored"
    );
    let catalog = build_catalog(&untrusted);
    let resolved = resolve_model_with_env(&untrusted, &catalog, &no_env).unwrap();
    assert_eq!(resolved.provider, "anthropic");
    assert_eq!(resolved.info.effective.context_window, 200_000);
}

#[test]
fn load_paths_only_user_and_only_project() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "model = \"user-model\"\n").unwrap();
    std::fs::write(&project_path, "provider = \"openai\"\n").unwrap();

    let with_project = Config::load_paths(Some(&project_path), None).unwrap();
    assert_eq!(with_project.provider.as_deref(), Some("openai"));
    assert!(with_project.model.is_none());

    let with_user = Config::load_paths(None, Some(&user_path)).unwrap();
    assert_eq!(with_user.model.as_deref(), Some("user-model"));
    assert!(with_user.provider.is_none());

    let both = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(both.model.as_deref(), Some("user-model"));
    assert_eq!(both.provider.as_deref(), Some("openai"));
}

#[test]
fn params_extended_fields_parse_and_merge() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        r#"
[params]
top_p = 0.8
stop = ["END"]

[params.tool_choice]
type = "tool"
name = "read"

[params.extra]
shared = "base"
user_only = true
"#,
    )
    .unwrap();
    std::fs::write(
        &project_path,
        r#"
[params]
top_p = 0.5

[params.extra]
shared = "overlay"
project_only = 7
"#,
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(config.params.top_p, Some(0.5));
    assert_eq!(config.params.stop, Some(vec!["END".to_string()]));
    assert_eq!(
        config.params.tool_choice,
        Some(ToolChoice::Tool {
            name: "read".into()
        })
    );
    let extra = config.params.extra.expect("extra map");
    assert_eq!(extra.get("shared"), Some(&serde_json::json!("overlay")));
    assert_eq!(extra.get("user_only"), Some(&serde_json::json!(true)));
    assert_eq!(extra.get("project_only"), Some(&serde_json::json!(7)));
}

#[test]
fn missing_files_default_and_invalid_toml_errors_with_path() {
    let dir = tempfile::tempdir().unwrap();
    let missing_user = dir.path().join("nope-user.toml");
    let missing_project = dir.path().join("nope-project.toml");
    let config = Config::load_paths(Some(&missing_project), Some(&missing_user)).unwrap();
    assert!(config.model.is_none());
    assert!(config.provider.is_none());
    assert!(config.params.max_tokens.is_none());
    assert!(config.models.is_empty());
    assert!(config.compaction.is_none());

    assert!(Config::load_file(&missing_project).unwrap().is_none());

    let bad_path = dir.path().join("bad.toml");
    std::fs::write(&bad_path, "this is not valid toml = = =").unwrap();
    let error = Config::load_file(&bad_path).unwrap_err();
    assert!(error.kind == loom_core::ErrorKind::Config);
    let rendered = error.to_string();
    assert!(
        rendered.contains(&bad_path.display().to_string()),
        "error display should include path: {rendered}"
    );
}

#[test]
fn config_paths() {
    let cwd = std::path::Path::new("/tmp/some-project");
    assert_eq!(
        Config::project_config_path(cwd),
        std::path::PathBuf::from("/tmp/some-project/.loom/config.toml")
    );
    let user = Config::user_config_path();
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let expected = std::path::PathBuf::from(home)
            .join(".config")
            .join("loom")
            .join("config.toml");
        assert_eq!(user, Some(expected));
    }
}

#[test]
fn build_catalog_builtin_known_and_unknown() {
    let mut models = BTreeMap::new();
    models.insert(
        "claude-sonnet-4-5".to_string(),
        ModelOverride {
            provider: None,
            context_window: Some(300_000),
            max_output_tokens: None,
            ..Default::default()
        },
    );
    models.insert(
        "my-custom".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(64_000),
            max_output_tokens: Some(2048),
            ..Default::default()
        },
    );
    models.insert(
        "claude-custom".to_string(),
        ModelOverride {
            provider: None,
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let config = Config {
        models,
        ..Config::default()
    };

    let catalog = build_catalog(&config);
    let builtin = catalog.get("gpt-4o").expect("builtin gpt-4o");
    assert_eq!(builtin.provider, "openai");

    let overridden = catalog.get("claude-sonnet-4-5").expect("overridden");
    assert_eq!(overridden.provider, "anthropic");
    assert_eq!(overridden.declared.context_window, 200_000);
    assert_eq!(overridden.declared.max_output_tokens, 64_000);
    assert_eq!(
        overridden.effective.context_window, 200_000,
        "overrides cannot raise limits above declared capabilities"
    );
    assert_eq!(overridden.effective.max_output_tokens, 64_000);

    let custom = catalog.get("my-custom").expect("custom");
    assert_eq!(custom.provider, "openai");
    assert_eq!(custom.declared.context_window, 64_000);
    assert_eq!(custom.declared.max_output_tokens, 2048);
    assert_eq!(custom.effective.context_window, 64_000);
    assert_eq!(custom.effective.max_output_tokens, 2048);

    // Unknown model with inferred provider and fallbacks.
    let inferred = catalog.get("claude-custom").expect("claude-custom");
    assert_eq!(inferred.provider, "anthropic");
    assert_eq!(inferred.declared.context_window, FALLBACK_CONTEXT_WINDOW);
    assert_eq!(
        inferred.declared.max_output_tokens,
        FALLBACK_MAX_OUTPUT_TOKENS
    );
    assert_eq!(inferred.effective.context_window, FALLBACK_CONTEXT_WINDOW);
    assert_eq!(
        inferred.effective.max_output_tokens,
        FALLBACK_MAX_OUTPUT_TOKENS
    );
    assert_eq!(inferred.effective.input_modalities, vec![Modality::Text]);
    assert_eq!(inferred.effective.output_modalities, vec![Modality::Text]);
    assert!(inferred.effective.tool_call);
    assert!(!inferred.effective.reasoning);
    assert!(!inferred.effective.prompt_caching);
    assert!(inferred.effective.pricing.is_none());

    // Unknown model without provider or inferable prefix.
    let mut models2 = BTreeMap::new();
    models2.insert("mystery-model".to_string(), ModelOverride::default());
    let catalog2 = build_catalog(&Config {
        models: models2,
        ..Config::default()
    });
    let mystery = catalog2.get("mystery-model").expect("mystery");
    assert_eq!(mystery.provider, "unknown");
    assert_eq!(mystery.effective.context_window, FALLBACK_CONTEXT_WINDOW);
    assert_eq!(
        mystery.effective.max_output_tokens,
        FALLBACK_MAX_OUTPUT_TOKENS
    );
}

#[test]
fn build_catalog_clamps_overrides_to_declared_limits() {
    let mut models = BTreeMap::new();
    models.insert(
        "gpt-4o".to_string(),
        ModelOverride {
            provider: None,
            context_window: Some(500_000),
            max_output_tokens: Some(500_000),
            ..Default::default()
        },
    );
    models.insert(
        "claude-sonnet-4-5".to_string(),
        ModelOverride {
            provider: None,
            context_window: Some(32_000),
            max_output_tokens: Some(2_000),
            ..Default::default()
        },
    );
    let config = Config {
        models,
        ..Config::default()
    };
    let catalog = build_catalog(&config);

    let raised = catalog.get("gpt-4o").expect("gpt-4o");
    assert_eq!(raised.declared.context_window, 128_000);
    assert_eq!(raised.declared.max_output_tokens, 16_384);
    assert_eq!(raised.effective.context_window, 128_000);
    assert_eq!(raised.effective.max_output_tokens, 16_384);

    let lowered = catalog.get("claude-sonnet-4-5").expect("claude-sonnet-4-5");
    assert_eq!(lowered.declared.context_window, 200_000);
    assert_eq!(lowered.declared.max_output_tokens, 64_000);
    assert_eq!(lowered.effective.context_window, 32_000);
    assert_eq!(lowered.effective.max_output_tokens, 2_000);
}

#[test]
fn config_load_rejects_unknown_provider_kind_and_missing_compatible_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");

    std::fs::write(
        &user_path,
        r#"
[providers.mystery]
kind = "frobnicate"
"#,
    )
    .unwrap();
    let error = Config::load_paths(None, Some(&user_path)).unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Config);
    assert!(
        error.message.contains("unknown provider kind"),
        "{}",
        error.message
    );
    assert!(error.message.contains("mystery"), "{}", error.message);

    std::fs::write(
        &user_path,
        r#"
[providers.compat]
kind = "openai-compatible"
"#,
    )
    .unwrap();
    let error = Config::load_paths(None, Some(&user_path)).unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Config);
    assert!(error.message.contains("base_url"), "{}", error.message);
    assert!(error.message.contains("compat"), "{}", error.message);

    for kind in ["anthropic", "openai", "openai-responses"] {
        std::fs::write(&user_path, format!("[providers.ok]\nkind = \"{kind}\"\n")).unwrap();
        Config::load_paths(None, Some(&user_path)).unwrap();
    }
    std::fs::write(
        &user_path,
        "[providers.compat]\nkind = \"openai-compatible\"\nbase_url = \"https://local.invalid/v1\"\n",
    )
    .unwrap();
    Config::load_paths(None, Some(&user_path)).unwrap();
}

#[test]
fn infer_provider_cases() {
    assert_eq!(
        infer_provider_from_id("claude-sonnet-4-5").as_deref(),
        Some("anthropic")
    );
    assert_eq!(
        infer_provider_from_id("claude-x").as_deref(),
        Some("anthropic")
    );
    assert_eq!(infer_provider_from_id("gpt-4o").as_deref(), Some("openai"));
    assert_eq!(
        infer_provider_from_id("o1-preview").as_deref(),
        Some("openai")
    );
    assert_eq!(infer_provider_from_id("o3-mini").as_deref(), Some("openai"));
    assert_eq!(infer_provider_from_id("o4-mini").as_deref(), Some("openai"));
    assert_eq!(
        infer_provider_from_id("chatgpt-4o-latest").as_deref(),
        Some("openai")
    );
    assert_eq!(infer_provider_from_id("llama-3"), None);
    assert_eq!(infer_provider_from_id("gemini-pro"), None);
    assert_eq!(infer_provider_from_id(""), None);
}

#[test]
fn resolve_env_overrides_config() {
    let config = Config {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        base_url: Some("https://config.invalid".to_string()),
        params: ModelParams {
            max_tokens: Some(123),
            temperature: Some(0.5),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(999),
            }),
            response_schema: None,
            ..Default::default()
        },
        ..Config::default()
    };
    let catalog = ModelCatalog::builtin();
    let env = |key: &str| match key {
        "LOOM_MODEL" => Some("claude-sonnet-4-5".to_string()),
        "LOOM_PROVIDER" => Some("anthropic".to_string()),
        "LOOM_BASE_URL" => Some("https://env.invalid".to_string()),
        _ => None,
    };

    let resolved = resolve_model_with_env(&config, &catalog, &env).unwrap();
    assert_eq!(resolved.model, "claude-sonnet-4-5");
    assert_eq!(resolved.provider, "anthropic");
    assert_eq!(resolved.base_url.as_deref(), Some("https://env.invalid"));
    assert_eq!(resolved.params.max_tokens, Some(123));
    assert_eq!(resolved.params.temperature, Some(0.5));
    assert_eq!(resolved.params.thinking, config.params.thinking);
    assert_eq!(resolved.info.id, "claude-sonnet-4-5");
    assert_eq!(resolved.info.provider, "anthropic");
    assert_eq!(resolved.info.effective.context_window, 200_000);
    assert_eq!(resolved.info.effective.max_output_tokens, 64_000);
}

#[test]
fn resolve_defaults_anthropic_max_tokens_to_catalog_output_limit() {
    let catalog = ModelCatalog::builtin();
    let resolved = resolve_model_with_env(
        &Config {
            model: Some("claude-sonnet-4-5".to_string()),
            ..Config::default()
        },
        &catalog,
        &no_env,
    )
    .unwrap();
    assert_eq!(resolved.params.max_tokens, Some(64_000));

    let explicit = resolve_model_with_env(
        &Config {
            model: Some("claude-sonnet-4-5".to_string()),
            params: ModelParams {
                max_tokens: Some(2048),
                ..Default::default()
            },
            ..Config::default()
        },
        &catalog,
        &no_env,
    )
    .unwrap();
    assert_eq!(explicit.params.max_tokens, Some(2048));

    let thinking_config = Config {
        model: Some("claude-sonnet-4-5".to_string()),
        thinking: Some("high".to_string()),
        ..Config::default()
    };
    let mut resolved = resolve_model_with_env(&thinking_config, &catalog, &no_env).unwrap();
    resolved.params.thinking = resolved_thinking(&thinking_config).unwrap();
    let body = build_anthropic_messages_request(&ModelRequest {
        model: resolved.model.clone(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: resolved.params,
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    })
    .unwrap();
    let max_tokens = body["max_tokens"].as_u64().unwrap();
    assert_eq!(max_tokens, 64_000);
    let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
    assert!(
        budget <= max_tokens - 1024,
        "budget {budget} vs {max_tokens}"
    );
}

#[test]
fn resolve_empty_env_ignored_and_config_model_fallback() {
    let config = Config {
        model: Some("gpt-4o".to_string()),
        ..Config::default()
    };
    let catalog = ModelCatalog::builtin();
    let env = |key: &str| match key {
        "LOOM_MODEL" => Some("   ".to_string()),
        "LOOM_PROVIDER" => Some(String::new()),
        "LOOM_BASE_URL" => Some(String::new()),
        _ => None,
    };
    let resolved = resolve_model_with_env(&config, &catalog, &env).unwrap();
    assert_eq!(resolved.model, "gpt-4o");
    // Provider inferred from catalog entry.
    assert_eq!(resolved.provider, "openai");
    assert!(resolved.base_url.is_none());

    // No config model -> DEFAULT_MODEL.
    let resolved_default = resolve_model_with_env(&Config::default(), &catalog, &no_env).unwrap();
    assert_eq!(resolved_default.model, DEFAULT_MODEL);
    assert_eq!(resolved_default.provider, "anthropic");
    assert_eq!(resolved_default.info.id, DEFAULT_MODEL);
}

#[test]
fn resolve_provider_prefix_and_unknown_errors() {
    let catalog = ModelCatalog::new();

    // Prefix inference for claude-x.
    let config = Config {
        model: Some("claude-x".to_string()),
        ..Config::default()
    };
    let resolved = resolve_model_with_env(&config, &catalog, &no_env).unwrap();
    assert_eq!(resolved.provider, "anthropic");
    assert_eq!(resolved.info.id, "claude-x");
    assert_eq!(resolved.info.provider, "anthropic");
    assert_eq!(
        resolved.info.effective.context_window,
        FALLBACK_CONTEXT_WINDOW
    );
    assert_eq!(
        resolved.info.effective.max_output_tokens,
        FALLBACK_MAX_OUTPUT_TOKENS
    );

    // Unknown model, no provider -> Config error.
    let unknown = Config {
        model: Some("mystery".to_string()),
        ..Config::default()
    };
    let error = resolve_model_with_env(&unknown, &catalog, &no_env).unwrap_err();
    assert!(error.kind == loom_core::ErrorKind::Config);
    assert!(error.to_string().contains("mystery"));

    // Unknown model with override provider in config.models.
    let mut config = Config {
        model: Some("mystery".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "mystery".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(32_000),
            max_output_tokens: Some(1024),
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &no_env).unwrap();
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.info.provider, "openai");
    assert_eq!(resolved.info.effective.context_window, 32_000);
    assert_eq!(resolved.info.effective.max_output_tokens, 1024);

    // Catalog entry source for provider (not just config.provider).
    let config = Config {
        model: Some("gpt-4o".to_string()),
        ..Config::default()
    };
    let catalog = ModelCatalog::builtin();
    let resolved = resolve_model_with_env(&config, &catalog, &no_env).unwrap();
    assert_eq!(resolved.provider, "openai");
    let expected = catalog.get("gpt-4o").cloned().unwrap();
    assert_eq!(resolved.info, expected);
}

#[test]
fn build_provider_unknown_provider_errors() {
    let catalog = ModelCatalog::new();
    let resolved = loom_coding_agent::config::ResolvedModel {
        model: "mystery".to_string(),
        provider: "frobnicate".to_string(),
        base_url: None,
        params: ModelParams::default(),
        info: ModelInfo::new(
            "mystery",
            "frobnicate",
            ModelCapabilities {
                context_window: 1,
                max_output_tokens: 1,
                input_modalities: vec![Modality::Text],
                output_modalities: vec![Modality::Text],
                tool_call: true,
                reasoning: false,
                prompt_caching: false,
                structured_output: Default::default(),
                pricing: None,
            },
        ),
    };
    let error = match build_provider(
        &Config::default(),
        &resolved,
        ProviderBuildRequest::from_env(),
    ) {
        Ok(_) => panic!("expected error for unknown provider"),
        Err(error) => error,
    };
    assert!(error.kind == loom_core::ErrorKind::Config);
    assert!(
        error.to_string().contains("unknown provider"),
        "unexpected error: {error}"
    );
    let _ = &catalog;
}

#[test]
fn compaction_config_defaults_and_overrides() {
    let catalog = ModelCatalog::builtin();
    let resolved = resolve_model_with_env(
        &Config {
            model: Some("gpt-4o".to_string()),
            ..Config::default()
        },
        &catalog,
        &no_env,
    )
    .unwrap();

    let defaults = compaction_config(&resolved, &Config::default());
    assert_eq!(defaults.context_window, 128_000);
    assert_eq!(defaults.reserve_ratio, 0.2);
    assert_eq!(defaults.keep_turns, 2);
    assert_eq!(defaults.keep_recent_tokens, 20_000);

    let config = Config {
        compaction: Some(loom_coding_agent::config::CompactionSettings {
            reserve_ratio: Some(0.35),
            keep_turns: Some(4),
            keep_recent_tokens: Some(5_000),
        }),
        ..Config::default()
    };
    let overridden = compaction_config(&resolved, &config);
    assert_eq!(overridden.context_window, 128_000);
    assert_eq!(overridden.reserve_ratio, 0.35);
    assert_eq!(overridden.keep_turns, 4);
    assert_eq!(overridden.keep_recent_tokens, 5_000);
}

#[test]
fn parse_and_merge_trust_project_and_output_budget() {
    let parsed = test_config(
        r#"
trust_project = true
output_budget_chars = 4096
"#,
    );
    assert!(parsed.trust_project);
    assert_eq!(parsed.output_budget_chars, Some(4096));

    let default = Config::default();
    assert!(!default.trust_project);
    assert_eq!(default.output_budget_chars, None);

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(
        &user_path,
        "trust_project = true\noutput_budget_chars = 100\n",
    )
    .unwrap();
    std::fs::write(
        &project_path,
        "trust_project = true\noutput_budget_chars = 200\n",
    )
    .unwrap();

    let config = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(
        config.trust_project,
        "project layer omitting trust_project must not revoke user trust"
    );
    assert_eq!(
        config.output_budget_chars,
        Some(200),
        "project layer wins field by field"
    );

    // Project-only trust and user-only budget both survive.
    let project_trust = Config::load_paths(Some(&project_path), None).unwrap();
    assert!(!project_trust.trust_project);
    assert_eq!(project_trust.output_budget_chars, Some(200));
}

#[test]
fn parse_and_merge_max_turns() {
    let parsed = test_config("max_turns = 4\n");
    assert_eq!(parsed.max_turns, Some(4));
    assert_eq!(Config::default().max_turns, None);

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "max_turns = 2\n").unwrap();
    std::fs::write(&project_path, "max_turns = 5\n").unwrap();

    let merged = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(merged.max_turns, Some(5), "overlay wins");

    std::fs::write(&project_path, "model = \"b\"\n").unwrap();
    let inherited = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(inherited.max_turns, Some(2), "user value survives");

    let user_only = Config::load_paths(None, Some(&user_path)).unwrap();
    assert_eq!(user_only.max_turns, Some(2));
}

#[test]
fn effective_capabilities_override_feeds_compaction_config() {
    let mut config = Config {
        model: Some("gpt-4o".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "gpt-4o".to_string(),
        ModelOverride {
            provider: None,
            context_window: Some(32_000),
            max_output_tokens: Some(2_048),
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &no_env).unwrap();
    assert_eq!(resolved.info.declared.context_window, 128_000);
    assert_eq!(resolved.info.effective.context_window, 32_000);
    assert_eq!(resolved.info.declared.max_output_tokens, 16_384);
    assert_eq!(resolved.info.effective.max_output_tokens, 2_048);
    let compaction = compaction_config(&resolved, &config);
    assert_eq!(compaction.context_window, 32_000);
}

#[test]
fn permission_mode_parse_merge_default_and_invalid() {
    let default = Config::default();
    assert!(default.permission_mode.is_none());
    assert_eq!(
        resolved_permission_mode(&default).unwrap(),
        PermissionMode::new("default")
    );

    let parsed = test_config("permission_mode = \"default\"\n");
    assert_eq!(parsed.permission_mode.as_deref(), Some("default"));
    let trimmed = test_config("permission_mode = \"  accept-edits  \"\n");
    assert_eq!(
        resolved_permission_mode(&trimmed).unwrap(),
        PermissionMode::new("accept-edits")
    );
    for mode in PermissionMode::BUILTIN_MODES {
        let config = Config {
            permission_mode: Some(mode.to_string()),
            ..Config::default()
        };
        assert_eq!(
            resolved_permission_mode(&config).unwrap(),
            PermissionMode::new(mode)
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    std::fs::write(&user_path, "permission_mode = \"default\"\n").unwrap();
    std::fs::write(&project_path, "model = \"m\"\n").unwrap();

    // Project layer omitting permission_mode keeps the user value.
    let user_wins = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(user_wins.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        resolved_permission_mode(&user_wins).unwrap(),
        PermissionMode::new("default")
    );

    // Project layer cannot grant trust or override permission_mode: both are
    // repository-controlled input and must come from the user config layer.
    std::fs::write(&project_path, "permission_mode = \"dont-ask\"\n").unwrap();
    let project_wins = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(project_wins.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        resolved_permission_mode(&project_wins).unwrap(),
        PermissionMode::new("default")
    );
    let project_only = Config::load_paths(Some(&project_path), None).unwrap();
    assert!(project_only.permission_mode.is_none());

    let invalid = Config {
        permission_mode: Some("yolo".to_string()),
        ..Config::default()
    };
    let error = resolved_permission_mode(&invalid).unwrap_err();
    assert!(error.kind == loom_core::ErrorKind::Config, "{error:?}");
    assert!(error.to_string().contains("unknown permission mode: yolo"));
}

#[test]
fn default_config_dir_matches_environment() {
    match std::env::var("LOOM_CONFIG_DIR") {
        Ok(dir) if !dir.trim().is_empty() => {
            assert_eq!(
                loom_coding_agent::config::default_config_dir(),
                Some(std::path::PathBuf::from(dir.trim()))
            )
        }
        _ => match std::env::var("HOME") {
            Ok(home) if !home.trim().is_empty() => {
                let trimmed = home.trim();
                assert_eq!(
                    loom_coding_agent::config::default_config_dir(),
                    Some(
                        std::path::PathBuf::from(trimmed)
                            .join(".config")
                            .join("loom")
                    )
                );
            }
            _ => assert!(loom_coding_agent::config::default_config_dir().is_none()),
        },
    }
}
