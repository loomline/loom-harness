use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::catalog::HookPoint;

/// Default consecutive error/timeout threshold before a quarantine-eligible
/// hook registration is skipped for the remainder of the session.
pub const DEFAULT_HOOK_QUARANTINE_STRIKES: u32 = 3;

/// Hard upper bound on consecutive `ForceContinue` requests from `turn.end` /
/// `run.before_settle` with no intervening tool call.
pub const DEFAULT_MAX_CONTINUATIONS: usize = 8;

/// Maximum number of retained in-memory [`HookAuditRecord`] entries.
pub const MAX_AUDIT_RECORDS: usize = 1024;

/// Payload-free decision audit record for a single hook dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookAuditRecord {
    pub sequence: u64,
    pub point: HookPoint,
    pub registration: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

/// Aggregate dispatch counters suitable for embedding in `ContextReport`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookDispatchSummary {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dispatches_by_point: BTreeMap<String, u64>,
    #[serde(default)]
    pub timeouts: u64,
    #[serde(default)]
    pub quarantines: u64,
    #[serde(default)]
    pub continuation_cap_refusals: u64,
    #[serde(default)]
    pub cancellations: u64,
}

#[derive(Default)]
pub(crate) struct HookAuditState {
    next_sequence: u64,
    records: Vec<HookAuditRecord>,
    pub(crate) summary: HookDispatchSummary,
    strikes: HashMap<(u64, HookPoint), u32>,
    quarantined: HashSet<(u64, HookPoint)>,
}

impl HookAuditState {
    pub(crate) fn record_dispatch(&mut self, point: HookPoint) {
        *self
            .summary
            .dispatches_by_point
            .entry(point.as_str().to_string())
            .or_insert(0) += 1;
    }

    pub(crate) fn record_audit(
        &mut self,
        point: HookPoint,
        registration: &str,
        decision: impl Into<String>,
        reason: Option<String>,
        content_hash: Option<String>,
    ) {
        self.next_sequence += 1;
        let record = HookAuditRecord {
            sequence: self.next_sequence,
            point,
            registration: registration.to_string(),
            decision: decision.into(),
            reason,
            content_hash,
        };
        if self.records.len() >= MAX_AUDIT_RECORDS {
            let overflow = self.records.len() + 1 - MAX_AUDIT_RECORDS;
            self.records.drain(0..overflow);
        }
        self.records.push(record);
    }

    pub(crate) fn record_success(&mut self, reg_id: u64, point: HookPoint) {
        self.strikes.remove(&(reg_id, point));
    }

    /// Record a failure or timeout for `(reg_id, point)`.
    ///
    /// Returns `true` if this failure triggered quarantine. Only points where
    /// [`HookPoint::is_quarantine_eligible`] is `true` may ever quarantine.
    pub(crate) fn record_failure(
        &mut self,
        reg_id: u64,
        name: &str,
        point: HookPoint,
        is_timeout: bool,
        reason: &str,
    ) -> bool {
        if is_timeout {
            self.summary.timeouts += 1;
        }
        let decision = if is_timeout { "timeout" } else { "error" };
        self.record_audit(point, name, decision, Some(reason.to_string()), None);

        if !point.is_quarantine_eligible() {
            return false;
        }

        let key = (reg_id, point);
        let strike_count = {
            let strikes = self.strikes.entry(key).or_insert(0);
            *strikes = strikes.saturating_add(1);
            *strikes
        };
        if strike_count >= DEFAULT_HOOK_QUARANTINE_STRIKES && self.quarantined.insert(key) {
            self.summary.quarantines += 1;
            self.record_audit(
                point,
                name,
                "quarantined",
                Some(format!(
                    "quarantined after {DEFAULT_HOOK_QUARANTINE_STRIKES} consecutive failures"
                )),
                None,
            );
            tracing::warn!(
                hook = name,
                point = point.as_str(),
                strikes = strike_count,
                "hook registration quarantined after repeated failures"
            );
            return true;
        }
        false
    }

    pub(crate) fn record_cancellation(&mut self, point: HookPoint, name: &str) {
        self.summary.cancellations += 1;
        self.record_audit(point, name, "cancelled", None, None);
    }

    pub(crate) fn record_continuation_cap_refusal(&mut self) {
        self.summary.continuation_cap_refusals += 1;
        self.record_audit(
            HookPoint::TurnEnd,
            "loop",
            "continuation_cap_refused",
            Some(format!(
                "exceeded max consecutive continuations ({DEFAULT_MAX_CONTINUATIONS})"
            )),
            None,
        );
    }

    pub(crate) fn record_settle_rejection(&mut self, point: HookPoint, reason: &str) {
        self.record_audit(
            point,
            "loop",
            "settle_action_rejected",
            Some(reason.to_string()),
            None,
        );
    }

    pub(crate) fn is_quarantined(&self, reg_id: u64, point: HookPoint) -> bool {
        point.is_quarantine_eligible() && self.quarantined.contains(&(reg_id, point))
    }

    pub(crate) fn records(&self) -> Vec<HookAuditRecord> {
        self.records.clone()
    }
}
