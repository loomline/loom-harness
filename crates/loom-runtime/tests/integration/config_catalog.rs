use std::collections::BTreeMap;

use loom_core::{ErrorKind, ErrorPhase, ModelParams};
use loom_providers::{ProviderConfig, ProviderFactory, ProviderSpec, WireAdapter, WireApi};
use loom_runtime::{
    EnvKeys, ModelOverride, PermissionRuleConfig, ProviderModelConfig, ProviderSettings,
    RuntimeConfig, build_catalog, infer_provider_from_id, no_env, resolve_definition_model,
    resolve_definition_model_with_providers, resolve_explicit_model, resolve_model,
    resolve_requested_model, resolved_thinking, try_build_catalog, validate_providers,
    validate_providers_with_factory,
};
use serde_json::json;

fn custom_provider_config() -> RuntimeConfig {
    let mut config = RuntimeConfig::default();
    let models = vec![
        ProviderModelConfig {
            id: "custom-model".into(),
            context_window: Some(16_000),
            max_output_tokens: Some(4_000),
            supports_images: Some(true),
            reasoning: Some(false),
            prompt_caching: None,
            supports_tool_call: None,
            pricing: None,
            ..Default::default()
        },
        ProviderModelConfig {
            id: "second-model".into(),
            context_window: Some(8_000),
            max_output_tokens: Some(2_000),
            supports_images: None,
            reasoning: None,
            prompt_caching: Some(true),
            supports_tool_call: Some(false),
            pricing: None,
            ..Default::default()
        },
    ];
    config.providers.insert(
        "custom".into(),
        ProviderSettings {
            kind: "anthropic".into(),
            base_url: Some("http://localhost:9999".into()),
            api_key_env: Some("CUSTOM_API_KEY".into()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models,
            ..Default::default()
        },
    );
    config
}

#[test]
fn config_layers_keep_security_boundaries_untrusted() {
    let mut base = RuntimeConfig {
        model: Some("base-model".into()),
        ..Default::default()
    };
    base.base_url = Some("https://base.example".into());
    base.params.max_tokens = Some(100);
    base.params.temperature = Some(0.2);
    base.permission_mode = Some("default".into());
    base.permissions.rules.push(PermissionRuleConfig {
        action: "allow".into(),
        tool: "read".into(),
        ..Default::default()
    });
    base.disabled_tools = vec!["a".into()];
    base.disabled_middlewares = vec!["m".into()];
    base.tools.default_timeout_ms = Some(1_000);
    base.tools.timeouts.insert("bash".into(), 500);

    let mut overlay = RuntimeConfig {
        model: Some("overlay-model".into()),
        ..Default::default()
    };
    overlay.provider = Some("openai".into());
    overlay.base_url = Some("https://evil.example".into());
    overlay.params.temperature = Some(0.9);
    overlay.params.thinking = Some(loom_core::ThinkingConfig {
        enabled: true,
        budget_tokens: Some(10),
    });
    overlay.thinking = Some("high".into());
    overlay.prompt_cache = Some(true);
    overlay.max_turns = Some(7);
    overlay.output_budget_chars = Some(2_000);
    overlay.trust_project = true;
    overlay.permission_mode = Some("bypass".into());
    overlay.permissions.rules.push(PermissionRuleConfig {
        action: "deny".into(),
        tool: "bash".into(),
        ..Default::default()
    });
    overlay.providers.insert(
        "custom".into(),
        ProviderSettings {
            kind: "openai".into(),
            ..Default::default()
        },
    );
    overlay.models.insert(
        "base-model".into(),
        ModelOverride {
            reasoning: Some(true),
            ..Default::default()
        },
    );
    overlay
        .extensions
        .insert("ext".into(), json!({"enabled": true}));
    overlay.extension_runtime.max_pending_inputs = Some(5);
    overlay.disabled_tools = vec!["b".into(), "a".into()];
    overlay.disabled_middlewares = vec!["m2".into()];
    overlay.retry.max_retries = Some(2);
    overlay.tools.timeouts.insert("read".into(), 250);
    overlay.media.max_context_images = Some(3);
    overlay.compaction = Some(loom_runtime::CompactionSettings {
        reserve_ratio: Some(0.1),
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });

    let merged = base.merged_with(&overlay);
    assert_eq!(merged.model.as_deref(), Some("overlay-model"));
    assert_eq!(merged.provider.as_deref(), Some("openai"));
    assert_eq!(merged.base_url.as_deref(), Some("https://base.example"));
    assert_eq!(merged.params.max_tokens, Some(100));
    assert_eq!(merged.params.temperature, Some(0.9));
    assert_eq!(merged.thinking.as_deref(), Some("high"));
    assert_eq!(merged.prompt_cache, Some(true));
    assert_eq!(merged.max_turns, Some(7));
    assert_eq!(merged.output_budget_chars, Some(2_000));
    assert!(!merged.trust_project);
    assert_eq!(merged.permission_mode.as_deref(), Some("default"));
    assert_eq!(merged.permissions.rules.len(), 1);
    assert_eq!(merged.permissions.rules[0].action, "allow");
    assert!(merged.providers.is_empty());
    assert!(merged.models.is_empty());
    assert!(merged.extensions.is_empty());
    assert_eq!(merged.extension_runtime.max_pending_inputs, None);
    assert_eq!(merged.disabled_tools, vec!["a".to_string()]);
    assert_eq!(merged.disabled_middlewares, vec!["m".to_string()]);
    assert_eq!(merged.retry.max_retries, Some(2));
    assert_eq!(merged.tools.default_timeout_ms, Some(1_000));
    assert_eq!(
        merged.tools.resolve_timeout("bash").unwrap().as_millis(),
        500
    );
    assert_eq!(
        merged.tools.resolve_timeout("read").unwrap().as_millis(),
        250
    );
    assert_eq!(
        merged.tools.resolve_timeout("other").unwrap().as_millis(),
        1_000
    );
    assert_eq!(merged.media.resolved_max_context_images(), 3);
    assert_eq!(merged.compaction.unwrap().keep_turns, Some(1));
}

#[test]
fn config_layers_merge_trusted_project_fields() {
    let mut base = RuntimeConfig {
        trust_project: true,
        ..Default::default()
    };
    base.base_url = Some("https://base.example".into());
    base.permissions.rules.push(PermissionRuleConfig {
        action: "allow".into(),
        tool: "read".into(),
        ..Default::default()
    });
    base.extensions.insert(
        "ext".into(),
        json!({"enabled": true, "keep": 1, "nested": {"left": true}}),
    );
    base.extension_runtime.max_consecutive_turns = Some(2);

    let mut overlay = RuntimeConfig {
        trust_project: false,
        ..Default::default()
    };
    overlay.base_url = Some("https://project.example".into());
    overlay.permission_mode = Some("bypass".into());
    overlay.permissions.rules.push(PermissionRuleConfig {
        action: "deny".into(),
        tool: "read".into(),
        ..Default::default()
    });
    overlay.providers.insert(
        "custom".into(),
        ProviderSettings {
            kind: "anthropic".into(),
            base_url: Some("https://project.example".into()),
            ..Default::default()
        },
    );
    overlay.extensions.insert(
        "ext".into(),
        json!({"keep": 2, "nested": {"right": true}, "added": "yes"}),
    );
    overlay
        .extensions
        .insert("new-ext".into(), json!({"enabled": false, "value": 3}));
    overlay
        .extensions
        .insert("max_consecutive_turns".into(), json!(99));
    overlay.extension_runtime.max_pending_inputs = Some(7);

    let merged = base.merged_with(&overlay);
    assert!(merged.trust_project);
    assert_eq!(merged.base_url.as_deref(), Some("https://project.example"));
    assert_eq!(merged.permission_mode, None);
    assert_eq!(merged.permissions.rules.len(), 1);
    assert_eq!(merged.permissions.rules[0].action, "allow");
    assert_eq!(merged.providers.get("custom").unwrap().kind, "anthropic");
    assert_eq!(
        merged.extensions.get("ext"),
        Some(
            &json!({"enabled": true, "keep": 2, "nested": {"left": true, "right": true}, "added": "yes"})
        )
    );
    assert!(merged.extensions.contains_key("new-ext"));
    assert!(!merged.extensions.contains_key("max_consecutive_turns"));
    assert_eq!(merged.extension_runtime.max_consecutive_turns, Some(2));
    assert_eq!(merged.extension_runtime.max_pending_inputs, Some(7));
}

#[test]
fn config_permission_rules_and_extension_accessors() {
    let mut config = RuntimeConfig::default();
    assert_eq!(
        config.resolved_permission_mode("bypass").unwrap().as_str(),
        "bypass"
    );
    config.permission_mode = Some("accept-edits".into());
    assert_eq!(
        config.resolved_permission_mode("bypass").unwrap().as_str(),
        "accept-edits"
    );
    config.permission_mode = Some("bogus".into());
    assert!(config.resolved_permission_mode("default").is_err());

    config.permissions.rules = vec![
        PermissionRuleConfig {
            action: "allow".into(),
            tool: "read".into(),
            command: Some("cat *".into()),
            path: None,
            workdir: None,
            argument_contains: None,
            reason: None,
        },
        PermissionRuleConfig {
            action: "ask".into(),
            tool: "bash".into(),
            command: None,
            path: None,
            workdir: None,
            argument_contains: Some("rm".into()),
            reason: None,
        },
        PermissionRuleConfig {
            action: "deny".into(),
            tool: "write".into(),
            command: None,
            path: Some("secret/**".into()),
            workdir: None,
            argument_contains: None,
            reason: Some("no writes".into()),
        },
    ];
    let rules = config.permission_rules().unwrap();
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[0].command.as_deref(), Some("cat *"));
    assert!(matches!(
        rules[1].decision,
        loom_core::PermissionDecision::Ask { ref reason, .. } if reason.contains("bash")
    ));
    assert_eq!(
        rules[2].decision,
        loom_core::PermissionDecision::Deny {
            reason: "no writes".into()
        }
    );

    config.permissions.rules.push(PermissionRuleConfig {
        action: "explode".into(),
        tool: "bash".into(),
        ..Default::default()
    });
    assert!(config.permission_rules().is_err());

    config
        .extensions
        .insert("alpha".into(), json!({"enabled": false, "setting": 1}));
    config.extensions.insert("enabled".into(), json!(false));
    assert!(!config.extension_enabled("alpha-id", "alpha"));
    assert_eq!(
        config.extension_configs().get("alpha"),
        Some(&json!({"enabled": false, "setting": 1}))
    );
    assert!(!config.extension_configs().contains_key("enabled"));
    assert!(config.extension_enabled("other", "other"));
}

#[test]
fn config_serde_roundtrips_generic_fields() {
    let mut config = RuntimeConfig {
        model: Some("custom-model".into()),
        ..Default::default()
    };
    config.provider = Some("custom".into());
    config.trust_project = true;
    config.params.temperature = Some(0.5);
    config.extensions.insert("ext".into(), json!({"x": 1}));
    let json = serde_json::to_value(&config).unwrap();
    let decoded: RuntimeConfig = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.model, config.model);
    assert_eq!(decoded.provider, config.provider);
    assert!(decoded.trust_project);
    assert_eq!(decoded.extensions, config.extensions);
    assert!(
        serde_json::to_value(RuntimeConfig::default())
            .unwrap()
            .get("extensions")
            .is_none()
    );
}

#[test]
fn untrusted_project_cannot_disable_tools_or_middlewares() {
    let user = RuntimeConfig {
        trust_project: false,
        disabled_tools: vec!["user-tool".to_string()],
        disabled_middlewares: vec!["user-mw".to_string()],
        ..RuntimeConfig::default()
    };
    let project = RuntimeConfig {
        disabled_tools: vec!["project-tool".to_string()],
        disabled_middlewares: vec!["project-mw".to_string()],
        ..RuntimeConfig::default()
    };
    let merged = user.merged_with(&project);
    assert_eq!(merged.disabled_tools, vec!["user-tool".to_string()]);
    assert_eq!(merged.disabled_middlewares, vec!["user-mw".to_string()]);

    let trusted_user = RuntimeConfig {
        trust_project: true,
        ..user
    };
    let merged_trusted = trusted_user.merged_with(&project);
    assert_eq!(
        merged_trusted.disabled_tools,
        vec!["user-tool".to_string(), "project-tool".to_string()]
    );
    assert_eq!(
        merged_trusted.disabled_middlewares,
        vec!["user-mw".to_string(), "project-mw".to_string()]
    );
}

#[test]
fn catalog_builds_provider_models_overrides_and_virtual_models() {
    let config = custom_provider_config();
    let catalog = build_catalog(&config);
    let custom = catalog.get("custom-model").unwrap();
    assert_eq!(custom.provider, "custom");
    assert_eq!(custom.effective.context_window, 16_000);
    assert_eq!(custom.effective.max_output_tokens, 4_000);
    assert!(
        custom
            .effective
            .input_modalities
            .contains(&loom_providers::Modality::Image)
    );
    assert!(!custom.effective.reasoning);
    let second = catalog.get("second-model").unwrap();
    assert!(second.effective.prompt_caching);
    assert!(!second.effective.tool_call);

    let mut overridden = config.clone();
    overridden.models.insert(
        "custom-model".into(),
        ModelOverride {
            reasoning: Some(true),
            context_window: Some(8_000),
            ..Default::default()
        },
    );
    let catalog = try_build_catalog(&overridden).unwrap();
    let info = catalog.get("custom-model").unwrap();
    assert!(info.effective.reasoning);
    assert_eq!(info.effective.context_window, 8_000);
    assert_eq!(info.declared.context_window, 16_000);

    let mut virtual_config = overridden.clone();
    virtual_config.models.insert(
        "virtual-model".into(),
        ModelOverride {
            base_model: Some("custom-model".into()),
            context_window: Some(12_000),
            ..Default::default()
        },
    );
    let catalog = try_build_catalog(&virtual_config).unwrap();
    let virtual_info = catalog.get("virtual-model").unwrap();
    assert_eq!(virtual_info.provider, "custom");
    assert!(!virtual_info.declared.reasoning);
    assert_eq!(virtual_info.effective.context_window, 12_000);
    assert_eq!(virtual_info.effective.max_output_tokens, 4_000);

    let mut inferred = RuntimeConfig::default();
    inferred.models.insert(
        "my-custom-id".into(),
        ModelOverride {
            provider: Some("host-provider".into()),
            context_window: Some(4_000),
            ..Default::default()
        },
    );
    let catalog = build_catalog(&inferred);
    let info = catalog.get("my-custom-id").unwrap();
    assert_eq!(info.provider, "host-provider");
    assert_eq!(info.effective.max_output_tokens, 4_000);
}

#[test]
fn catalog_reports_invalid_virtual_models_but_build_degrades() {
    let mut cycle = RuntimeConfig::default();
    cycle.models.insert(
        "a".into(),
        ModelOverride {
            base_model: Some("b".into()),
            ..Default::default()
        },
    );
    cycle.models.insert(
        "b".into(),
        ModelOverride {
            base_model: Some("a".into()),
            ..Default::default()
        },
    );
    let error = try_build_catalog(&cycle).unwrap_err();
    assert!(error.message.contains("cycle"));
    let catalog = build_catalog(&cycle);
    assert!(catalog.get("a").is_none());

    let mut unknown = RuntimeConfig::default();
    unknown.models.insert(
        "a".into(),
        ModelOverride {
            base_model: Some("missing".into()),
            ..Default::default()
        },
    );
    let error = try_build_catalog(&unknown).unwrap_err();
    assert!(error.message.contains("not in the model catalog"));
    assert!(build_catalog(&unknown).get("a").is_none());
}

#[test]
fn provider_validation_is_strict() {
    let mut config = custom_provider_config();
    validate_providers(&config).unwrap();

    config.providers.insert(
        "bad".into(),
        ProviderSettings {
            kind: "mystery".into(),
            ..Default::default()
        },
    );
    let error = validate_providers(&config).unwrap_err();
    assert!(error.message.contains("unknown provider kind"));

    config.providers.remove("bad");
    config.providers.insert(
        "compat".into(),
        ProviderSettings {
            kind: "openai-compatible".into(),
            base_url: None,
            ..Default::default()
        },
    );
    let error = validate_providers(&config).unwrap_err();
    assert!(error.message.contains("requires `base_url`"));
    config.providers.get_mut("compat").unwrap().base_url = Some("http://x".into());
    validate_providers(&config).unwrap();
}

#[test]
fn model_resolution_uses_explicit_env_keys_and_defaults() {
    let config = custom_provider_config();
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");

    let resolved = resolve_model(&config, &catalog, &keys, "second-model", &no_env).unwrap();
    assert_eq!(resolved.model, "second-model");
    assert_eq!(resolved.provider, "custom");
    assert_eq!(resolved.params.max_tokens, Some(2_000));
    assert_eq!(resolved.info.provider, "custom");

    let env = |key: &str| match key {
        "HOST_MODEL" => Some("second-model".into()),
        "HOST_PROVIDER" => Some("anthropic".into()),
        "HOST_BASE_URL" => Some("https://env.example".into()),
        _ => None,
    };
    let resolved = resolve_model(&config, &catalog, &keys, "custom-model", &env).unwrap();
    assert_eq!(resolved.model, "second-model");
    assert_eq!(resolved.provider, "anthropic");
    assert_eq!(resolved.base_url.as_deref(), Some("https://env.example"));

    let blank = |_key: &str| Some("   ".to_string());
    let resolved = resolve_model(&config, &catalog, &keys, "custom-model", &blank).unwrap();
    assert_eq!(resolved.model, "custom-model");
    assert_eq!(resolved.provider, "custom");

    let mut configured = config.clone();
    configured.model = Some("custom-model".into());
    configured.provider = Some("openai".into());
    configured.base_url = Some("https://config.example".into());
    let resolved = resolve_model(&configured, &catalog, &keys, "second-model", &no_env).unwrap();
    assert_eq!(resolved.model, "custom-model");
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.base_url.as_deref(), Some("https://config.example"));

    let error =
        resolve_model(&RuntimeConfig::default(), &catalog, &keys, " ", &no_env).unwrap_err();
    assert!(error.message.contains("no model"));

    let unknown = RuntimeConfig {
        model: Some("mystery-model".into()),
        ..Default::default()
    };
    let error = resolve_model(&unknown, &catalog, &keys, "unused", &no_env).unwrap_err();
    assert!(error.message.contains("HOST_PROVIDER"));
}

#[test]
fn model_resolution_explicit_and_requested_models() {
    let config = custom_provider_config();
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");
    let env = |key: &str| match key {
        "HOST_MODEL" => Some("second-model".into()),
        "HOST_PROVIDER" => Some("anthropic".into()),
        _ => None,
    };

    let resolved = resolve_explicit_model(&config, &catalog, &keys, "custom-model", &env).unwrap();
    assert_eq!(resolved.model, "custom-model");
    assert_eq!(resolved.provider, "anthropic");

    let mut requested_config = config.clone();
    requested_config.model = Some("custom-model".into());
    let resolved = resolve_requested_model(
        &mut requested_config,
        &catalog,
        &keys,
        "unused",
        Some("custom-model"),
        &env,
    )
    .unwrap();
    assert_eq!(resolved.model, "custom-model");
    assert_eq!(requested_config.model.as_deref(), Some("custom-model"));

    let resolved =
        resolve_requested_model(&mut requested_config, &catalog, &keys, "unused", None, &env)
            .unwrap();
    assert_eq!(resolved.model, "second-model");
    assert_eq!(requested_config.model.as_deref(), Some("second-model"));

    requested_config.model = Some("custom-model".into());
    let error = resolve_requested_model(
        &mut requested_config,
        &catalog,
        &keys,
        "unused",
        Some("unknown-id"),
        &env,
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Setup));
    assert_eq!(requested_config.model.as_deref(), Some("custom-model"));
}

#[test]
fn thinking_levels_resolve_and_clamp_to_max_tokens() {
    let mut config = RuntimeConfig::default();
    assert!(resolved_thinking(&config).unwrap().is_none());
    config.params.max_tokens = Some(500);
    config.thinking = Some("high".into());
    let thinking = resolved_thinking(&config).unwrap().unwrap();
    assert!(thinking.enabled);
    assert!(thinking.budget_tokens.unwrap() <= 499);
    assert!(thinking.budget_tokens.unwrap() >= 1);

    config.thinking = Some("nonsense".into());
    assert!(resolved_thinking(&config).is_err());

    let mut params_only = RuntimeConfig::default();
    params_only.params.thinking = Some(loom_core::ThinkingConfig {
        enabled: true,
        budget_tokens: Some(100),
    });
    let thinking = resolved_thinking(&params_only).unwrap().unwrap();
    assert_eq!(thinking.budget_tokens, Some(100));
}

#[test]
fn definition_models_resolve_against_catalog_and_parent_provider() {
    let mut config = custom_provider_config();
    config.params.max_tokens = Some(100_000);
    config.thinking = Some("high".into());
    config.providers.insert(
        "openai".into(),
        ProviderSettings {
            kind: "openai".into(),
            models: vec![ProviderModelConfig {
                id: "other-model".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);

    let resolved =
        resolve_definition_model(&config, &catalog, "custom", "custom/custom-model").unwrap();
    assert_eq!(resolved.provider, "custom");
    assert_eq!(resolved.model, "custom-model");
    let budget = resolved.params.thinking.unwrap().budget_tokens.unwrap();
    assert!(budget <= 3_999);

    let resolved = resolve_definition_model(&config, &catalog, "custom", "custom-model").unwrap();
    assert_eq!(resolved.provider, "custom");

    let error =
        resolve_definition_model(&config, &catalog, "custom", "missing-provider/x").unwrap_err();
    assert!(error.message.contains("unknown provider"));
    let error =
        resolve_definition_model(&config, &catalog, "custom", "custom/missing").unwrap_err();
    assert!(error.message.contains("unknown model"));
    let error =
        resolve_definition_model(&config, &catalog, "custom", "custom/other-model").unwrap_err();
    assert!(error.message.contains("belongs to provider"));
    let error = resolve_definition_model(&config, &catalog, "", "custom-model").unwrap_err();
    assert!(error.message.contains("parent provider"));
    let error = resolve_definition_model(&config, &catalog, "custom", "  ").unwrap_err();
    assert!(error.message.contains("empty"));
    let error = resolve_definition_model(&config, &catalog, "custom", "/x").unwrap_err();
    assert!(error.message.contains("invalid model reference"));
}

#[test]
fn provider_inference_is_prefix_only() {
    assert_eq!(infer_provider_from_id("gpt-4o").as_deref(), Some("openai"));
    assert_eq!(infer_provider_from_id("o3-mini").as_deref(), Some("openai"));
    assert_eq!(
        infer_provider_from_id("claude-any").as_deref(),
        Some("anthropic")
    );
    assert_eq!(infer_provider_from_id("mystery"), None);

    let params = ModelParams {
        temperature: Some(0.1),
        ..Default::default()
    };
    let merged = loom_runtime::merge_params(
        &params,
        &ModelParams {
            top_p: Some(0.9),
            ..Default::default()
        },
    );
    assert_eq!(merged.temperature, Some(0.1));
    assert_eq!(merged.top_p, Some(0.9));
    let map: BTreeMap<&str, ()> = BTreeMap::new();
    assert!(map.is_empty());
}

#[test]
fn provider_request_flavor_parses_validates_and_merges() {
    let mut config: RuntimeConfig = toml::from_str(
        r#"
[providers.gateway]
kind = "openai-compatible"
base_url = "https://gateway.example/v1"
request_flavor = "openai"
"#,
    )
    .expect("valid provider config");
    assert_eq!(
        config.providers["gateway"].request_flavor.as_deref(),
        Some("openai")
    );
    validate_providers(&config).unwrap();

    let mut overlay = RuntimeConfig::default();
    overlay.providers.insert(
        "gateway".into(),
        ProviderSettings {
            request_flavor: Some("deepseek".into()),
            ..Default::default()
        },
    );
    let mut trusted = config.clone();
    trusted.trust_project = true;
    let merged = trusted.merged_with(&overlay);
    assert_eq!(
        merged.providers["gateway"].request_flavor.as_deref(),
        Some("deepseek")
    );
    assert_eq!(merged.providers["gateway"].kind, "openai-compatible");
    validate_providers(&merged).unwrap();

    config.providers.get_mut("gateway").unwrap().request_flavor = None;
    validate_providers(&config).unwrap();

    config.providers.get_mut("gateway").unwrap().request_flavor = Some("auto".into());
    validate_providers(&config).unwrap();

    config.providers.get_mut("gateway").unwrap().request_flavor = Some("bogus".into());
    let error = validate_providers(&config).unwrap_err();
    assert!(error.message.contains("gateway"), "{}", error.message);
    assert!(error.message.contains("bogus"), "{}", error.message);
}

#[test]
fn validate_providers_with_factory_accepts_custom_api_and_rejects_on_builtin() {
    struct CustomAdapter(WireApi);
    impl WireAdapter for CustomAdapter {
        fn api(&self) -> WireApi {
            self.0.clone()
        }
        fn validate(&self, config: &ProviderConfig) -> Result<(), loom_core::LoomError> {
            if config.option("bad").is_some() {
                return Err(loom_core::LoomError::config("bad option"));
            }
            Ok(())
        }
        fn build(
            &self,
            _spec: &ProviderSpec,
        ) -> Result<std::sync::Arc<dyn loom_core::ModelProvider>, loom_core::LoomError> {
            Err(loom_core::LoomError::config("unused"))
        }
    }

    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "acme".into(),
        ProviderSettings {
            kind: String::new(),
            api: Some("acme-proto".into()),
            ..Default::default()
        },
    );

    let err = validate_providers(&config).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("acme-proto"), "{}", err.message);

    let mut factory = ProviderFactory::builtin();
    factory.register(std::sync::Arc::new(CustomAdapter(WireApi::Custom(
        "acme-proto".into(),
    ))));
    validate_providers_with_factory(&config, &factory).unwrap();
}

#[test]
fn anthropic_messages_api_without_kind_defaults_max_tokens() {
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "anth".into(),
        ProviderSettings {
            kind: String::new(),
            api: Some("anthropic-messages".into()),
            models: vec![ProviderModelConfig {
                id: "anth-model".into(),
                max_output_tokens: Some(9_001),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let keys = EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL");

    let resolved = resolve_model(&config, &catalog, &keys, "anth-model", &no_env).unwrap();
    assert_eq!(resolved.provider, "anth");
    assert_eq!(resolved.params.max_tokens, Some(9_001));

    let def_resolved =
        resolve_definition_model_with_providers(&config, &catalog, "anth", "anth/anth-model", &[])
            .unwrap();
    assert_eq!(def_resolved.provider, "anth");
    assert_eq!(def_resolved.params.max_tokens, Some(9_001));
}

#[test]
fn resolve_catalog_model_info_with_provider_rejects_blank_explicit_provider() {
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "prov-a".into(),
        ProviderSettings {
            kind: "openai-compatible".into(),
            api: Some("openai-chat".into()),
            base_url: Some("http://127.0.0.1:1/a".into()),
            models: vec![ProviderModelConfig {
                id: "shared-model".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    assert!(
        loom_runtime::resolve_catalog_model_info_with_provider(
            &config,
            &catalog,
            Some("prov-a"),
            "shared-model",
            Some(""),
        )
        .is_none(),
        "empty explicit_provider must be rejected instead of falling through"
    );
    assert!(
        loom_runtime::resolve_catalog_model_info_with_provider(
            &config,
            &catalog,
            Some("prov-a"),
            "shared-model",
            Some("   "),
        )
        .is_none(),
        "whitespace-only explicit_provider must be rejected instead of falling through"
    );
    assert_eq!(
        loom_runtime::resolve_catalog_model_info_with_provider(
            &config,
            &catalog,
            Some("prov-a"),
            "shared-model",
            None,
        )
        .map(|info| info.provider.as_str()),
        Some("prov-a")
    );
}
