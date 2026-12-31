use loom_compaction::{
    ContextBudget, DEFAULT_MICROCOMPACT_RATIO, DEFAULT_RESERVE_RATIO, DEFAULT_S3_MAX_TOKENS,
    DEFAULT_S3_RETRIEVAL_MAX_TOKENS, DEFAULT_SAFETY_MARGIN_TOKENS,
};

#[test]
fn context_budget_defaults_and_ratio_reserve() {
    let budget = ContextBudget::new(100_000);
    assert_eq!(budget.context_window, 100_000);
    assert_eq!(budget.max_output_tokens, None);
    assert_eq!(budget.reserve_ratio, DEFAULT_RESERVE_RATIO);
    assert_eq!(budget.safety_margin_tokens, DEFAULT_SAFETY_MARGIN_TOKENS);
    assert_eq!(budget.microcompact_ratio, DEFAULT_MICROCOMPACT_RATIO);
    assert_eq!(budget.s3_max_tokens, DEFAULT_S3_MAX_TOKENS);
    assert_eq!(
        budget.s3_retrieval_max_tokens,
        DEFAULT_S3_RETRIEVAL_MAX_TOKENS
    );

    // reserve = ceil(100_000 * 0.2) = 20_000
    assert_eq!(budget.output_reserve(), 20_000);
    // input_limit = 100_000 - 20_000 = 80_000
    assert_eq!(budget.input_limit(), 80_000);
    // soft_limit = floor(80_000 * 0.85) = 68_000
    assert_eq!(budget.soft_limit(), 68_000);
    assert_eq!(DEFAULT_MICROCOMPACT_RATIO, 0.85);
}

#[test]
fn output_reserve_uses_ceil_for_fractional_ratio() {
    let budget = ContextBudget::new(10).with_reserve_ratio(0.25);
    // ceil(2.5) = 3
    assert_eq!(budget.output_reserve(), 3);
    assert_eq!(budget.input_limit(), 7);
    // floor(7 * 0.85) = floor(5.95) = 5
    assert_eq!(budget.soft_limit(), 5);
}

#[test]
fn output_reserve_prefers_explicit_max_output_tokens_plus_safety_margin() {
    let budget = ContextBudget::new(128_000)
        .with_max_output_tokens(Some(8_192))
        .with_safety_margin_tokens(512);

    assert_eq!(budget.output_reserve(), 8_704);
    assert_eq!(budget.input_limit(), 119_296);
    assert_eq!(budget.soft_limit(), 101_401);

    // Explicit max_output_tokens exceeding context_window saturates input_limit to 0.
    let tight = ContextBudget::new(1_000).with_max_output_tokens(Some(2_000));
    assert_eq!(tight.output_reserve(), 2_512);
    assert_eq!(tight.input_limit(), 0);
    assert_eq!(tight.soft_limit(), 0);
}

#[test]
fn effective_input_tokens_takes_max_of_local_and_anchored_delta() {
    let budget = ContextBudget::new(32_000);

    // No usage anchor yet -> local full-request estimate wins.
    assert_eq!(budget.effective_input_tokens(4_500, None, 1_000), 4_500);

    // Local full-request estimate higher than stale anchor + delta (e.g. newly
    // added large tool schema or S3 item).
    assert_eq!(
        budget.effective_input_tokens(28_000, Some(500), 100),
        28_000
    );

    // Anchored provider usage + post-anchor delta higher than local chars/4
    // estimate (e.g. high token-density payload).
    assert_eq!(
        budget.effective_input_tokens(12_000, Some(20_000), 6_000),
        26_000
    );

    // Saturating addition prevents overflow on extreme usage counts.
    assert_eq!(
        budget.effective_input_tokens(100, Some(usize::MAX), 10),
        usize::MAX
    );
}

#[test]
fn needs_microcompact_and_needs_compaction_thresholds() {
    let budget = ContextBudget::new(10_000);
    // output_reserve = 2_000, input_limit = 8_000, soft_limit = 6_800
    assert_eq!(budget.soft_limit(), 6_800);
    assert_eq!(budget.input_limit(), 8_000);

    assert!(!budget.needs_microcompact(6_799));
    assert!(budget.needs_microcompact(6_800));
    assert!(!budget.needs_compaction(6_800));

    assert!(!budget.needs_compaction(7_999));
    assert!(budget.needs_compaction(8_000));
    assert!(budget.needs_microcompact(8_000));
}

#[test]
fn zero_context_window_disables_thresholds() {
    let budget = ContextBudget::new(0);
    assert_eq!(budget.output_reserve(), 0);
    assert_eq!(budget.input_limit(), 0);
    assert_eq!(budget.soft_limit(), 0);
    assert!(!budget.needs_microcompact(0));
    assert!(!budget.needs_microcompact(100_000));
    assert!(!budget.needs_compaction(0));
    assert!(!budget.needs_compaction(100_000));
    assert!(budget.validate().is_ok());
}

#[test]
fn context_budget_validate_rejects_invalid_ratios_and_zero_input_limit() {
    use loom_core::ErrorKind;

    for invalid_reserve in [1.0, 1.5, -0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let budget = ContextBudget::new(10_000).with_reserve_ratio(invalid_reserve);
        let err = budget
            .validate()
            .expect_err(&format!("reserve_ratio {invalid_reserve} must fail closed"));
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
    }

    for invalid_micro in [0.0, -0.25, 1.01, f64::NAN, f64::INFINITY] {
        let budget = ContextBudget::new(10_000).with_microcompact_ratio(invalid_micro);
        let err = budget.validate().expect_err(&format!(
            "microcompact_ratio {invalid_micro} must fail closed"
        ));
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
    }

    // max_output_tokens + safety_margin >= context_window -> input_limit == 0 -> fail closed
    let exact_zero = ContextBudget::new(1_000)
        .with_max_output_tokens(Some(488))
        .with_safety_margin_tokens(512);
    assert_eq!(exact_zero.input_limit(), 0);
    assert_eq!(exact_zero.soft_limit(), 0);
    assert_eq!(
        exact_zero.validate().unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    // Unvalidated zero-limit budget must not trigger compaction/microcompact thrash.
    assert!(!exact_zero.needs_compaction(1));
    assert!(!exact_zero.needs_microcompact(1));

    let over_window = ContextBudget::new(1_000).with_max_output_tokens(Some(2_000));
    assert_eq!(
        over_window.validate().unwrap_err().kind,
        ErrorKind::InvalidRequest
    );

    // Valid edge boundaries succeed.
    assert!(
        ContextBudget::new(10_000)
            .with_reserve_ratio(0.0)
            .validate()
            .is_ok()
    );
    assert!(
        ContextBudget::new(10_000)
            .with_microcompact_ratio(1.0)
            .validate()
            .is_ok()
    );
    assert!(
        ContextBudget::new(1_000)
            .with_max_output_tokens(Some(487))
            .with_safety_margin_tokens(512)
            .validate()
            .is_ok()
    );
}
