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
    // soft_limit = floor(80_000 * 0.75) = 60_000
    assert_eq!(budget.soft_limit(), 60_000);
}

#[test]
fn output_reserve_uses_ceil_for_fractional_ratio() {
    let budget = ContextBudget::new(10).with_reserve_ratio(0.25);
    // ceil(2.5) = 3
    assert_eq!(budget.output_reserve(), 3);
    assert_eq!(budget.input_limit(), 7);
    // floor(7 * 0.75) = floor(5.25) = 5
    assert_eq!(budget.soft_limit(), 5);
}

#[test]
fn output_reserve_prefers_explicit_max_output_tokens_plus_safety_margin() {
    let budget = ContextBudget::new(128_000)
        .with_max_output_tokens(Some(8_192))
        .with_safety_margin_tokens(512);

    assert_eq!(budget.output_reserve(), 8_704);
    assert_eq!(budget.input_limit(), 119_296);
    assert_eq!(budget.soft_limit(), 89_472);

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
    // output_reserve = 2_000, input_limit = 8_000, soft_limit = 6_000
    assert_eq!(budget.soft_limit(), 6_000);
    assert_eq!(budget.input_limit(), 8_000);

    assert!(!budget.needs_microcompact(5_999));
    assert!(budget.needs_microcompact(6_000));
    assert!(!budget.needs_compaction(6_000));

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
}
