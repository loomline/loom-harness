//! Unified context-window budgeting and epoch-scoped dual token estimation.
//!
//! Combines local full-request token estimates (`S0 + tools + S1 + S2 + S3`)
//! with the current epoch's provider-reported usage anchor plus post-anchor
//! delta so newly added tool outputs, tool schemas, or ephemeral S3 items
//! trigger microcompaction or durable compaction before hitting the provider.

use loom_core::error::{ErrorKind, LoomError};

/// Default fraction of `context_window` reserved for output when
/// `max_output_tokens` is unset.
pub const DEFAULT_RESERVE_RATIO: f64 = 0.2;

/// Default safety margin added on top of explicit `max_output_tokens`.
pub const DEFAULT_SAFETY_MARGIN_TOKENS: usize = 512;

/// Default soft-limit ratio of `input_limit` that triggers opt-in
/// microcompaction.
pub const DEFAULT_MICROCOMPACT_RATIO: f64 = 0.85;

/// Default total token budget for the ephemeral S3 working tail.
pub const DEFAULT_S3_MAX_TOKENS: usize = 2_000;

/// Default sub-budget for retrieval / external reference items inside S3.
pub const DEFAULT_S3_RETRIEVAL_MAX_TOKENS: usize = 600;

/// Unified token budget governing S3 caps, microcompaction soft limits, and
/// durable compaction hard input limits for a model context window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextBudget {
    pub context_window: usize,
    pub max_output_tokens: Option<usize>,
    pub reserve_ratio: f64,
    pub safety_margin_tokens: usize,
    pub microcompact_ratio: f64,
    pub s3_max_tokens: usize,
    pub s3_retrieval_max_tokens: usize,
}

impl ContextBudget {
    /// Construct a budget for `context_window` using harness defaults.
    pub fn new(context_window: usize) -> Self {
        Self {
            context_window,
            max_output_tokens: None,
            reserve_ratio: DEFAULT_RESERVE_RATIO,
            safety_margin_tokens: DEFAULT_SAFETY_MARGIN_TOKENS,
            microcompact_ratio: DEFAULT_MICROCOMPACT_RATIO,
            s3_max_tokens: DEFAULT_S3_MAX_TOKENS,
            s3_retrieval_max_tokens: DEFAULT_S3_RETRIEVAL_MAX_TOKENS,
        }
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<usize>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    pub fn with_reserve_ratio(mut self, reserve_ratio: f64) -> Self {
        self.reserve_ratio = reserve_ratio;
        self
    }

    pub fn with_safety_margin_tokens(mut self, safety_margin_tokens: usize) -> Self {
        self.safety_margin_tokens = safety_margin_tokens;
        self
    }

    pub fn with_microcompact_ratio(mut self, microcompact_ratio: f64) -> Self {
        self.microcompact_ratio = microcompact_ratio;
        self
    }

    pub fn with_s3_max_tokens(mut self, s3_max_tokens: usize) -> Self {
        self.s3_max_tokens = s3_max_tokens;
        self
    }

    pub fn with_s3_retrieval_max_tokens(mut self, s3_retrieval_max_tokens: usize) -> Self {
        self.s3_retrieval_max_tokens = s3_retrieval_max_tokens;
        self
    }

    /// Tokens reserved for model output plus safety margin.
    ///
    /// When `max_output_tokens` is configured, reserves
    /// `max_output_tokens + safety_margin_tokens`; otherwise reserves
    /// `ceil(context_window * reserve_ratio)`.
    pub fn output_reserve(&self) -> usize {
        if let Some(max_output) = self.max_output_tokens {
            return max_output.saturating_add(self.safety_margin_tokens);
        }
        if !self.reserve_ratio.is_finite() || self.reserve_ratio <= 0.0 {
            return 0;
        }
        let reserve = (self.context_window as f64 * self.reserve_ratio).ceil();
        if reserve >= usize::MAX as f64 {
            usize::MAX
        } else {
            reserve as usize
        }
    }

    /// Maximum input tokens available before durable compaction is required.
    pub fn input_limit(&self) -> usize {
        self.context_window.saturating_sub(self.output_reserve())
    }

    /// Soft input token limit (`floor(input_limit * microcompact_ratio)`) that
    /// triggers request-only microcompaction before durable compaction.
    pub fn soft_limit(&self) -> usize {
        if !self.microcompact_ratio.is_finite() || self.microcompact_ratio <= 0.0 {
            return 0;
        }
        let ratio = self.microcompact_ratio.min(1.0);
        ((self.input_limit() as f64) * ratio).floor() as usize
    }

    /// Combine the full-request local token estimate with an epoch-scoped
    /// provider usage anchor plus post-anchor local delta:
    ///
    /// `max(full_request_local_estimate, epoch_anchor_prompt_tokens + delta_since_anchor_estimate)`.
    pub fn effective_input_tokens(
        &self,
        full_request_local_estimate: usize,
        epoch_anchor_prompt_tokens: Option<usize>,
        delta_since_anchor_estimate: usize,
    ) -> usize {
        let anchored = epoch_anchor_prompt_tokens
            .map_or(0, |usage| usage.saturating_add(delta_since_anchor_estimate));
        full_request_local_estimate.max(anchored)
    }

    /// Validate budget ratios and derived limits fail-closed so invalid
    /// configurations cannot produce `input_limit == 0` / compaction thrash.
    pub fn validate(&self) -> Result<(), LoomError> {
        if !self.reserve_ratio.is_finite() || self.reserve_ratio < 0.0 || self.reserve_ratio >= 1.0
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "invalid context budget reserve_ratio {}: must be finite and in [0.0, 1.0)",
                    self.reserve_ratio
                ),
            ));
        }
        if !self.microcompact_ratio.is_finite()
            || self.microcompact_ratio <= 0.0
            || self.microcompact_ratio > 1.0
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "invalid context budget microcompact_ratio {}: must be finite and in (0.0, 1.0]",
                    self.microcompact_ratio
                ),
            ));
        }
        if self.context_window > 0 && self.input_limit() == 0 {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "invalid context budget: output_reserve ({}) >= context_window ({}), leaving input_limit = 0",
                    self.output_reserve(),
                    self.context_window
                ),
            ));
        }
        Ok(())
    }

    /// True when `effective_tokens` reaches or exceeds `soft_limit()` for a
    /// non-zero context window with a positive soft limit.
    pub fn needs_microcompact(&self, effective_tokens: usize) -> bool {
        let soft = self.soft_limit();
        self.context_window > 0 && soft > 0 && effective_tokens >= soft
    }

    /// True when `effective_tokens` reaches or exceeds `input_limit()` for a
    /// non-zero context window with a positive input limit.
    pub fn needs_compaction(&self, effective_tokens: usize) -> bool {
        let limit = self.input_limit();
        self.context_window > 0 && limit > 0 && effective_tokens >= limit
    }
}
