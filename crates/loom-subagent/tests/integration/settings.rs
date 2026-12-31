use loom_core::{ErrorKind, PermissionMode};
use loom_subagent::{
    ChildSessionCleanup, DEFAULT_MAX_BACKGROUND_CHILDREN, DEFAULT_SUBAGENT_TIMEOUT_MS,
    HARD_MAX_SUBAGENT_DEPTH, SubagentBudgetSettings, SubagentDefinitionConfig, SubagentLimits,
    SubagentSettings, WorktreeCleanup, resolve_timeout_ms,
};
use serde_json::json;

#[test]
fn defaults_resolve_to_runtime_defaults_and_serialize_empty() {
    let settings = SubagentSettings::default();
    assert_eq!(serde_json::to_value(&settings).unwrap(), json!({}));
    assert_eq!(settings.resolved(), SubagentLimits::default());
    assert_eq!(
        settings.resolved_timeout_ms(),
        Some(DEFAULT_SUBAGENT_TIMEOUT_MS)
    );
    assert_eq!(resolve_timeout_ms(Some(0), Some(500)), None);
    assert_eq!(resolve_timeout_ms(None, Some(0)), None);
    assert_eq!(
        resolve_timeout_ms(None, None),
        Some(DEFAULT_SUBAGENT_TIMEOUT_MS)
    );
    assert_eq!(resolve_timeout_ms(Some(250), Some(500)), Some(250));
    assert_eq!(settings.resolved_worktree_cleanup(), WorktreeCleanup::Keep);
    assert_eq!(
        settings.resolved_child_session_cleanup(),
        ChildSessionCleanup::Keep
    );
    assert!(!settings.resolved_default_background());
    assert_eq!(
        settings.resolved_max_background_children(),
        DEFAULT_MAX_BACKGROUND_CHILDREN
    );
    assert_eq!(settings.resolved_budget(), None);
    settings.validate().unwrap();
}

#[test]
fn full_settings_roundtrip_and_resolve() {
    let raw = json!({
        "max_concurrent": 2,
        "max_turns": 7,
        "max_depth": 3,
        "timeout_ms": 1500,
        "worktree_cleanup": "clean_on_success",
        "child_session_cleanup": "delete_on_failure",
        "default_background": true,
        "max_background_children": 8,
        "budget": {
            "enabled": true,
            "enforce_limit": false,
            "limit_tokens": 1000,
            "reminder_at_remaining_tokens": [200, 50],
            "sampling_token_weight": 2.0,
            "prefill_token_weight": 0.5
        }
    });
    let settings: SubagentSettings = serde_json::from_value(raw.clone()).unwrap();
    settings.validate().unwrap();

    assert_eq!(
        settings.resolved(),
        SubagentLimits::new(2, 7).with_max_depth(3)
    );
    assert_eq!(settings.resolved_timeout_ms(), Some(1500));
    assert_eq!(
        settings.resolved_worktree_cleanup(),
        WorktreeCleanup::CleanOnSuccess
    );
    assert_eq!(
        settings.resolved_child_session_cleanup(),
        ChildSessionCleanup::DeleteOnFailure
    );
    assert!(
        settings
            .resolved_child_session_cleanup()
            .deletes_on_failure()
    );
    assert!(settings.resolved_default_background());
    assert_eq!(settings.resolved_max_background_children(), 8);
    let budget = settings.resolved_budget().unwrap();
    assert_eq!(budget.limit_tokens, 1000);
    assert!(!budget.enforce_limit);
    assert_eq!(budget.reminder_at_remaining_tokens, vec![200, 50]);
    assert_eq!(budget.sampling_token_weight, 2.0);
    assert_eq!(budget.prefill_token_weight, 0.5);

    let encoded = serde_json::to_value(&settings).unwrap();
    assert_eq!(encoded, raw);
    let decoded: SubagentSettings = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, settings);
}

#[test]
fn cleanup_enums_use_snake_case_and_default_keep() {
    assert_eq!(WorktreeCleanup::default(), WorktreeCleanup::Keep);
    assert_eq!(
        serde_json::to_value(WorktreeCleanup::Keep).unwrap(),
        json!("keep")
    );
    assert_eq!(
        serde_json::to_value(WorktreeCleanup::CleanOnSuccess).unwrap(),
        json!("clean_on_success")
    );
    assert_eq!(
        serde_json::to_value(WorktreeCleanup::Clean).unwrap(),
        json!("clean")
    );

    assert_eq!(ChildSessionCleanup::default(), ChildSessionCleanup::Keep);
    assert!(!ChildSessionCleanup::Keep.deletes_on_failure());
    assert_eq!(
        serde_json::to_value(ChildSessionCleanup::DeleteOnFailure).unwrap(),
        json!("delete_on_failure")
    );
    assert!(ChildSessionCleanup::DeleteOnFailure.deletes_on_failure());
}

#[test]
fn disabled_or_missing_budget_resolves_to_none() {
    let disabled = SubagentSettings {
        budget: Some(SubagentBudgetSettings {
            enabled: Some(false),
            limit_tokens: Some(100),
            ..SubagentBudgetSettings::default()
        }),
        ..SubagentSettings::default()
    };
    assert_eq!(disabled.resolved_budget(), None);

    let missing_limit = SubagentSettings {
        budget: Some(SubagentBudgetSettings {
            enabled: Some(true),
            ..SubagentBudgetSettings::default()
        }),
        ..SubagentSettings::default()
    };
    assert_eq!(missing_limit.resolved_budget(), None);
    assert_eq!(
        missing_limit.validate().unwrap_err().message,
        "subagent budget limit_tokens is required when budget is enabled"
    );
}

#[test]
fn budget_defaults_enforce_limit_and_unit_weights() {
    let settings: SubagentSettings = serde_json::from_value(json!({
        "budget": {"enabled": true, "limit_tokens": 500}
    }))
    .unwrap();
    settings.validate().unwrap();
    let budget = settings.resolved_budget().unwrap();
    assert_eq!(budget.limit_tokens, 500);
    assert!(budget.enforce_limit);
    assert!(budget.reminder_at_remaining_tokens.is_empty());
    assert_eq!(budget.sampling_token_weight, 1.0);
    assert_eq!(budget.prefill_token_weight, 1.0);
}

#[test]
fn validation_rejects_zero_limits_and_invalid_budget_values() {
    for (key, value) in [
        ("max_concurrent", 0),
        ("max_turns", 0),
        ("max_depth", 0),
        ("max_background_children", 0),
    ] {
        let settings: SubagentSettings = serde_json::from_value(json!({ key: value })).unwrap();
        let error = settings.validate().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert_eq!(error.message, format!("subagent {key} must be at least 1"));
    }
    // timeout_ms == Some(0) is valid and disables timeout.
    let timeout = SubagentSettings {
        timeout_ms: Some(0),
        ..SubagentSettings::default()
    };
    timeout.validate().unwrap();
    assert_eq!(timeout.resolved_timeout_ms(), None);

    // max_depth above HARD_MAX_SUBAGENT_DEPTH is rejected.
    let too_deep = SubagentSettings {
        max_depth: Some(HARD_MAX_SUBAGENT_DEPTH + 1),
        ..SubagentSettings::default()
    };
    let error = too_deep.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("max_depth"));

    for (budget, expected) in [
        (
            json!({"enabled": true, "limit_tokens": 0}),
            "subagent budget limit_tokens must be at least 1",
        ),
        (
            json!({"enabled": true, "limit_tokens": 100, "reminder_at_remaining_tokens": [0]}),
            "subagent budget reminder threshold must be at least 1",
        ),
        (
            json!({"enabled": true, "limit_tokens": 100, "reminder_at_remaining_tokens": [100]}),
            "subagent budget reminder threshold must be less than limit_tokens",
        ),
        (
            json!({"limit_tokens": 100, "reminder_at_remaining_tokens": [0]}),
            "subagent budget reminder threshold must be at least 1",
        ),
        (
            json!({"enabled": true, "limit_tokens": 100, "sampling_token_weight": -1.0}),
            "subagent budget sampling_token_weight must be finite and non-negative",
        ),
        (
            json!({"enabled": true, "limit_tokens": 100, "prefill_token_weight": 1.5}),
            "",
        ),
    ] {
        let mut settings = SubagentSettings {
            budget: Some(serde_json::from_value::<SubagentBudgetSettings>(budget).unwrap()),
            ..SubagentSettings::default()
        };
        if expected.is_empty() {
            assert!(
                settings.validate().is_ok(),
                "positive weights must validate"
            );
            continue;
        }
        let error = settings.validate().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert_eq!(error.message, expected);
        settings.budget = None;
        settings.validate().unwrap();
    }

    let nan = SubagentSettings {
        budget: Some(SubagentBudgetSettings {
            enabled: Some(true),
            limit_tokens: Some(100),
            prefill_token_weight: Some(f64::NAN),
            ..SubagentBudgetSettings::default()
        }),
        ..SubagentSettings::default()
    };
    let error = nan.validate().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert_eq!(
        error.message,
        "subagent budget prefill_token_weight must be finite and non-negative"
    );
}

#[test]
fn unknown_budget_fields_fail_closed() {
    let error = serde_json::from_value::<SubagentSettings>(json!({
        "budget": {"limit_token": 100}
    }))
    .unwrap_err();
    assert!(
        error.to_string().contains("unknown field"),
        "unexpected serde error: {error}"
    );
}

#[test]
fn merge_overlays_fields_and_merges_budget_recursively() {
    let base = SubagentSettings {
        max_concurrent: Some(2),
        max_turns: Some(10),
        max_depth: Some(1),
        timeout_ms: Some(500),
        worktree_cleanup: Some(WorktreeCleanup::Clean),
        child_session_cleanup: Some(ChildSessionCleanup::DeleteOnFailure),
        default_background: Some(true),
        max_background_children: Some(16),
        budget: Some(SubagentBudgetSettings {
            enabled: Some(true),
            enforce_limit: Some(true),
            limit_tokens: Some(1000),
            reminder_at_remaining_tokens: Some(vec![100]),
            sampling_token_weight: Some(2.0),
            prefill_token_weight: Some(1.0),
        }),
    };
    let overlay = SubagentSettings {
        max_turns: Some(25),
        worktree_cleanup: Some(WorktreeCleanup::Keep),
        max_background_children: Some(4),
        budget: Some(SubagentBudgetSettings {
            enforce_limit: Some(false),
            limit_tokens: Some(2000),
            prefill_token_weight: Some(0.5),
            ..SubagentBudgetSettings::default()
        }),
        ..SubagentSettings::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(merged.max_concurrent, Some(2));
    assert_eq!(merged.max_turns, Some(25));
    assert_eq!(merged.max_depth, Some(1));
    assert_eq!(merged.timeout_ms, Some(500));
    assert_eq!(merged.worktree_cleanup, Some(WorktreeCleanup::Keep));
    assert_eq!(
        merged.child_session_cleanup,
        Some(ChildSessionCleanup::DeleteOnFailure)
    );
    assert_eq!(merged.default_background, Some(true));
    assert_eq!(merged.max_background_children, Some(4));
    let budget = merged.budget.unwrap();
    assert_eq!(budget.enabled, Some(true));
    assert_eq!(budget.enforce_limit, Some(false));
    assert_eq!(budget.limit_tokens, Some(2000));
    assert_eq!(budget.reminder_at_remaining_tokens, Some(vec![100]));
    assert_eq!(budget.sampling_token_weight, Some(2.0));
    assert_eq!(budget.prefill_token_weight, Some(0.5));

    let base_only = base.merged_with(&SubagentSettings::default());
    assert_eq!(base_only, base);
}

#[test]
fn definition_config_roundtrips_and_builds_definition() {
    let config: SubagentDefinitionConfig = serde_json::from_value(json!({
        "description": "reviews diffs",
        "prompt": "be careful",
        "model": "openai/gpt-5",
        "tools": ["read", "grep"],
        "disallowed_tools": ["bash"],
        "permission_mode": "dont-ask",
        "max_turns": 3,
        "timeout_ms": 900
    }))
    .unwrap();
    let encoded = serde_json::to_value(&config).unwrap();
    let decoded: SubagentDefinitionConfig = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, config);

    let definition = config.to_definition("reviewer");
    assert_eq!(definition.name, "reviewer");
    assert_eq!(definition.description, "reviews diffs");
    assert_eq!(
        definition.permission_mode,
        Some(PermissionMode::new("dont-ask"))
    );
    assert_eq!(definition.max_turns, Some(3));
    assert_eq!(definition.timeout_ms, Some(900));
    definition.validate().unwrap();

    let default = SubagentDefinitionConfig::default();
    assert_eq!(serde_json::to_value(&default).unwrap(), json!({}));
    let built = default.to_definition("worker");
    assert_eq!(built.name, "worker");
    assert!(built.tools.is_none());
    assert!(built.disallowed_tools.is_empty());

    let error = serde_json::from_value::<SubagentDefinitionConfig>(json!({
        "unexpected": true
    }))
    .unwrap_err();
    assert!(
        error.to_string().contains("unknown field"),
        "unexpected serde error: {error}"
    );
}
