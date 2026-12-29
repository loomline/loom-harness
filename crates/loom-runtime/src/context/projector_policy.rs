//! Opt-in microcompaction gating, hysteresis cooldown, and cache cost-benefit
//! evaluation for [`super::RuntimeRequestProjector`].

use loom_compaction::estimate_messages_tokens;
use loom_core::Message;
use loom_session::{MicroCompactionConfig, MicroCompactionOutcome, count_tool_batches};

use super::ledger::ProjectionLedger;

/// Fraction of `input_limit` used as a dynamic minimum savings floor for
/// automatic pressure-triggered microcompaction.
const AUTO_PRESSURE_MIN_SAVINGS_RATIO: f64 = 0.15;

/// Inputs describing the current turn's trigger state when evaluating whether
/// automatic pressure, idle TTL, or explicit microcompaction may apply.
pub(crate) struct MicrocompactEvalInput<'a> {
    pub config: &'a MicroCompactionConfig,
    pub ledger: &'a ProjectionLedger,
    pub messages: &'a [Message],
    pub pressure: usize,
    pub soft_limit: Option<usize>,
    pub input_limit: Option<usize>,
    pub explicit_microcompact: bool,
    pub ttl_triggered: bool,
    pub cache_already_invalidated: bool,
}

/// Decision returned by [`evaluate_microcompact_precheck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MicrocompactPrecheck {
    pub should_attempt: bool,
    pub is_pressure_trigger: bool,
    pub is_emergency: bool,
    pub clear_cooldown: bool,
}

/// Minimum token savings required for an automatic pressure microcompact.
pub(crate) fn effective_min_savings(
    config: &MicroCompactionConfig,
    input_limit: Option<usize>,
) -> usize {
    let dynamic_floor = input_limit.filter(|&limit| limit > 0).map_or(0, |limit| {
        ((limit as f64) * AUTO_PRESSURE_MIN_SAVINGS_RATIO) as usize
    });
    config.min_savings_tokens.max(dynamic_floor)
}

/// Emergency pressure threshold above which opt-in automatic microcompaction
/// may bypass the cache-payoff gate and cooldown.
pub(crate) fn emergency_pressure_limit(
    config: &MicroCompactionConfig,
    input_limit: Option<usize>,
) -> Option<usize> {
    let limit = input_limit.filter(|&l| l > 0)?;
    let ratio = config.emergency_pressure_ratio;
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    Some(((limit as f64) * ratio.min(1.0)).floor() as usize)
}

/// Estimate how many previously cached S2 tokens would be invalidated by a
/// microcompaction whose earliest modified message is at `earliest_idx`.
pub(crate) fn estimate_invalidated_cached_tokens(
    messages: &[Message],
    prev_committed_message_count: usize,
    earliest_idx: Option<usize>,
) -> usize {
    let Some(earliest) = earliest_idx else {
        return 0;
    };
    let prefix_len = prev_committed_message_count.min(messages.len());
    if earliest >= prefix_len {
        return 0;
    }
    estimate_messages_tokens(&messages[earliest..prefix_len])
}

/// Determine whether to attempt batch microcompaction on this projection pass.
///
/// Automatic pressure microcompaction is strictly opt-in
/// (`config.auto_pressure_enabled == true`). When enabled, consecutive turns
/// hovering at or above `soft_limit` are suppressed by cooldown until either
/// pressure drops below `soft_limit`, enough new tool batches accumulate, or
/// pressure reaches the emergency band.
pub(crate) fn evaluate_microcompact_precheck(
    input: &MicrocompactEvalInput<'_>,
) -> MicrocompactPrecheck {
    let pressure_triggered = input
        .soft_limit
        .is_some_and(|limit| limit > 0 && input.pressure >= limit);
    let clear_cooldown = input
        .soft_limit
        .is_some_and(|limit| limit > 0 && input.pressure < limit);
    let emergency_limit = emergency_pressure_limit(input.config, input.input_limit);
    let is_emergency = emergency_limit.is_some_and(|limit| input.pressure >= limit);

    if input.explicit_microcompact || input.ttl_triggered {
        return MicrocompactPrecheck {
            should_attempt: true,
            is_pressure_trigger: false,
            is_emergency,
            clear_cooldown,
        };
    }

    if !input.config.auto_pressure_enabled || !pressure_triggered {
        return MicrocompactPrecheck {
            should_attempt: false,
            is_pressure_trigger: false,
            is_emergency,
            clear_cooldown,
        };
    }

    if input.ledger.microcompact_cooldown_active
        && !is_emergency
        && !input.cache_already_invalidated
    {
        let current_batches = count_tool_batches(input.messages);
        let prev_batches = input.ledger.last_microcompact_batch_count.unwrap_or(0);
        let new_batches = current_batches.saturating_sub(prev_batches);
        if new_batches < input.config.min_new_batches_since_microcompact {
            return MicrocompactPrecheck {
                should_attempt: false,
                is_pressure_trigger: true,
                is_emergency,
                clear_cooldown,
            };
        }
    }

    MicrocompactPrecheck {
        should_attempt: true,
        is_pressure_trigger: true,
        is_emergency,
        clear_cooldown,
    }
}

/// Gate a candidate automatic pressure microcompact outcome against
/// `effective_min_savings` and the cache-payoff amortization rule.
///
/// Explicit/manual and idle-TTL triggers already enforce
/// `config.min_savings_tokens` inside `microcompact_tool_batches_with_positions`.
pub(crate) fn allow_microcompact_outcome(
    input: &MicrocompactEvalInput<'_>,
    precheck: MicrocompactPrecheck,
    outcome: &MicroCompactionOutcome,
) -> bool {
    if !outcome.applied {
        return false;
    }
    if !precheck.is_pressure_trigger {
        return true;
    }
    let min_savings = effective_min_savings(input.config, input.input_limit);
    if outcome.saved_tokens < min_savings {
        return false;
    }
    if precheck.is_emergency || input.cache_already_invalidated {
        return true;
    }
    let invalidated = estimate_invalidated_cached_tokens(
        input.messages,
        input.ledger.last_committed_message_count,
        outcome.earliest_compacted_msg_idx,
    );
    outcome
        .saved_tokens
        .saturating_mul(input.config.cache_payoff_turns)
        >= invalidated
}
