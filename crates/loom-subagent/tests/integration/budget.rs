use std::sync::Arc;

use loom_core::{ErrorKind, Usage};
use loom_subagent::{
    RolloutBudget, RolloutBudgetConfig, SubagentLimits, SubagentRuntime, TaskSpawner,
};

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        reasoning_tokens: None,
        budget_units: None,
    }
}

fn usage_with_units(input: u64, output: u64, units: f64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        reasoning_tokens: None,
        budget_units: Some(units),
    }
}

#[test]
fn provider_budget_units_take_precedence_over_weighted_tokens() {
    let budget =
        RolloutBudget::new(RolloutBudgetConfig::new(100, true).with_weights(2.0, 0.5)).unwrap();
    // Provider units win even though weighted tokens would be 100 * 0.5 + 20 * 2 = 90.
    let charged = usage_with_units(100, 20, 12.5);
    assert!(!budget.record_usage(&charged));
    assert_eq!(budget.used_weighted_tokens(), 12.5);
    assert!(budget.check_exhausted().is_ok());

    // Usage without provider units falls back to weighted tokens.
    assert!(budget.record_usage(&usage(100, 20)));
    assert_eq!(budget.used_weighted_tokens(), 102.5);
    assert!(budget.is_exhausted());
    assert_eq!(budget.remaining_tokens(), 0.0);
}

#[test]
fn provider_budget_units_overflow_saturates_and_exhausts() {
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(100, true)).unwrap();
    assert!(budget.record_usage(&usage_with_units(0, 0, f64::MAX)));
    assert!(budget.record_usage(&usage_with_units(0, 0, f64::MAX)));
    assert_eq!(budget.used_weighted_tokens(), f64::MAX);
    assert!(budget.used_weighted_tokens().is_finite());
    assert!(budget.is_exhausted());
    assert!(budget.check_exhausted().is_err());
}

#[test]
fn invalid_provider_budget_units_do_not_corrupt_accumulator() {
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(100, true)).unwrap();
    assert!(!budget.record_usage(&usage(10, 5)));
    assert_eq!(budget.used_weighted_tokens(), 15.0);
    for units in [f64::NAN, -5.0, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(!budget.record_usage(&usage_with_units(10, 5, units)));
        assert_eq!(budget.used_weighted_tokens(), 15.0);
    }
    assert_eq!(budget.remaining_tokens(), 85.0);
    assert!(!budget.is_exhausted());
}

#[test]
fn weighted_cost_charges_output_and_non_cached_input() {
    let budget =
        RolloutBudget::new(RolloutBudgetConfig::new(1000, true).with_weights(2.0, 0.5)).unwrap();
    // Cached input is already excluded from input_tokens by normalized usage.
    let cached = Usage {
        input_tokens: 100,
        output_tokens: 20,
        cache_read_input_tokens: Some(900),
        cache_creation_input_tokens: Some(50),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        reasoning_tokens: None,
        budget_units: None,
    };
    assert_eq!(budget.weighted_cost(&cached), 20.0 * 2.0 + 100.0 * 0.5);
    budget.record_usage(&cached);
    assert_eq!(budget.used_weighted_tokens(), 90.0);
    assert_eq!(budget.remaining_tokens(), 910.0);
}

#[test]
fn units_take_precedence_for_a_call_and_accumulate_monotonically() {
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(100, false)).unwrap();
    assert!(!budget.record_usage(&usage(10, 5)));
    assert!(!budget.record_units(20.0));
    assert_eq!(budget.used_weighted_tokens(), 35.0);
    // Advisory exhaustion never reports exhausted and never errors.
    assert!(!budget.record_units(100.0));
    assert_eq!(budget.used_weighted_tokens(), 135.0);
    assert_eq!(budget.remaining_tokens(), 0.0);
    assert!(!budget.is_exhausted());
    assert!(budget.check_exhausted().is_ok());
}

#[test]
fn enforced_budget_reports_exhaustion_with_non_retryable_error() {
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(100, true)).unwrap();
    assert!(!budget.record_usage(&usage(60, 20)));
    assert!(budget.check_exhausted().is_ok());
    assert!(budget.record_units(20.0));
    assert!(budget.is_exhausted());
    assert_eq!(budget.remaining_tokens(), 0.0);
    let error = budget.check_exhausted().unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(!error.retryable);
    assert!(
        error.message.contains("budget exceeded"),
        "{}",
        error.message
    );
}

#[test]
fn invalid_units_are_ignored_safely() {
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(10, true)).unwrap();
    budget.record_units(3.0);
    assert!(!budget.record_units(f64::NAN));
    assert!(!budget.record_units(-5.0));
    assert!(!budget.record_units(f64::INFINITY));
    assert_eq!(budget.used_weighted_tokens(), 3.0);
    assert_eq!(budget.remaining_tokens(), 7.0);
}

#[test]
fn overflowed_weighted_cost_saturates_and_exhausts_enforced_budget() {
    let budget =
        RolloutBudget::new(RolloutBudgetConfig::new(100, true).with_weights(f64::MAX, 0.0))
            .unwrap();
    let overflowing = usage(0, 2);
    assert_eq!(budget.weighted_cost(&overflowing), f64::MAX);
    assert!(budget.record_usage(&overflowing));
    assert_eq!(budget.used_weighted_tokens(), f64::MAX);
    assert!(budget.used_weighted_tokens().is_finite());
    assert!(!budget.used_weighted_tokens().is_nan());
    assert!(budget.is_exhausted());
    assert!(budget.check_exhausted().is_err());
}

#[test]
fn accumulation_saturates_instead_of_overflowing() {
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(100, true)).unwrap();
    assert!(budget.record_units(f64::MAX));
    assert!(budget.record_units(f64::MAX));
    assert_eq!(budget.used_weighted_tokens(), f64::MAX);
    assert!(budget.used_weighted_tokens().is_finite());
    assert!(budget.used_weighted_tokens() >= 100.0);
    assert!(budget.is_exhausted());
}

#[test]
fn reminder_selects_smallest_crossed_threshold() {
    let budget = RolloutBudget::new(
        RolloutBudgetConfig::new(1000, false).with_reminders(vec![800, 300, 100]),
    )
    .unwrap();
    assert_eq!(budget.reminder_at_remaining(), None);
    budget.record_units(100.0); // remaining 900
    assert_eq!(budget.reminder_at_remaining(), None);
    budget.record_units(100.0); // remaining 800
    assert_eq!(budget.reminder_at_remaining(), Some(800));
    budget.record_units(500.0); // remaining 300
    assert_eq!(budget.reminder_at_remaining(), Some(300));
    budget.record_units(150.0); // remaining 150
    assert_eq!(budget.reminder_at_remaining(), Some(300));
    budget.record_units(50.0); // remaining 100
    assert_eq!(budget.reminder_at_remaining(), Some(100));
    budget.record_units(500.0); // remaining 0
    assert_eq!(budget.reminder_at_remaining(), Some(100));
}

#[test]
fn validation_rejects_bad_configs() {
    assert!(RolloutBudget::new(RolloutBudgetConfig::new(0, true)).is_err());
    assert!(
        RolloutBudget::new(RolloutBudgetConfig::new(10, true).with_reminders(vec![0])).is_err()
    );
    assert!(
        RolloutBudget::new(RolloutBudgetConfig::new(10, true).with_reminders(vec![10])).is_err()
    );
    assert!(
        RolloutBudget::new(RolloutBudgetConfig::new(10, true).with_weights(f64::NAN, 1.0)).is_err()
    );
    assert!(
        RolloutBudget::new(RolloutBudgetConfig::new(10, true).with_weights(1.0, -0.1)).is_err()
    );
    assert!(RolloutBudget::new(RolloutBudgetConfig::new(10, true).with_weights(0.0, 0.0)).is_ok());
}

#[test]
fn runtime_exposes_optional_shared_budget() {
    struct NoopSpawner;
    impl TaskSpawner for NoopSpawner {
        fn spawn(&self, _future: futures::future::BoxFuture<'static, ()>) {}
    }
    let plain = SubagentRuntime::new(SubagentLimits::default());
    assert!(plain.budget().is_none());
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(50, true)).unwrap();
    let runtime = SubagentRuntime::with_spawner_and_budget(
        SubagentLimits::default(),
        Arc::new(NoopSpawner),
        budget.clone(),
    );
    let exposed = runtime.budget().unwrap();
    assert!(Arc::ptr_eq(&budget, &exposed));
    exposed.record_units(60.0);
    assert!(budget.is_exhausted());
}
