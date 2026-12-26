use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::catalog::{HookDispatchKind, HookFailurePolicy, HookPoint, NOTIFY_DEFAULT_TIMEOUT};

/// Separates primary typed hook point dispatch from `on_event` notification
/// dispatch when a [`super::catalog::HookEvent`] maps onto a non-`Notify`
/// [`HookPoint`] (such as `SystemPromptAssembled` on `PromptAssemble` or
/// `TurnEnd` notification on `TurnEnd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DispatchChannel {
    /// Primary typed hook point dispatch (and genuine `Notify` points).
    Point(HookPoint),
    /// Notification-only (`on_event`) dispatch sharing a non-`Notify` catalog point.
    NotifyShadow(HookPoint),
}

impl DispatchChannel {
    pub(crate) const fn for_point(point: HookPoint) -> Self {
        Self::Point(point)
    }

    pub(crate) const fn for_notify(point: HookPoint) -> Self {
        if matches!(point.dispatch_kind(), HookDispatchKind::Notify) {
            Self::Point(point)
        } else {
            Self::NotifyShadow(point)
        }
    }

    pub(crate) const fn point(self) -> HookPoint {
        match self {
            Self::Point(point) | Self::NotifyShadow(point) => point,
        }
    }

    pub(crate) const fn dispatch_kind(self) -> HookDispatchKind {
        match self {
            Self::Point(point) => point.dispatch_kind(),
            Self::NotifyShadow(_) => HookDispatchKind::Notify,
        }
    }

    pub(crate) const fn failure_policy(self) -> HookFailurePolicy {
        match self {
            Self::Point(point) => point.failure_policy(),
            Self::NotifyShadow(_) => HookFailurePolicy::FailOpen,
        }
    }

    pub(crate) const fn is_quarantine_eligible(self) -> bool {
        match self {
            Self::Point(point) => point.is_quarantine_eligible(),
            Self::NotifyShadow(_) => true,
        }
    }

    pub(crate) const fn default_timeout(self) -> Duration {
        match self {
            Self::Point(point) => point.default_timeout(),
            Self::NotifyShadow(_) => NOTIFY_DEFAULT_TIMEOUT,
        }
    }

    pub(crate) fn summary_key(self, event_name: Option<&str>) -> String {
        match self {
            Self::Point(point) => point.as_str().to_string(),
            Self::NotifyShadow(point) => match event_name {
                Some(name) => format!("notify:{name}"),
                None => format!("notify:{}", point.as_str()),
            },
        }
    }
}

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
    /// Dispatch semantics actually applied (`Notify` for `on_event` dispatches,
    /// including shadow notifications on `PromptAssemble`/`TurnEnd`; primary
    /// `point.dispatch_kind()` for typed point dispatches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_kind: Option<HookDispatchKind>,
    /// Lifecycle event wire name (for example `"system_prompt_assembled"` or
    /// `"turn_end"`) when this record originated from `on_event` notification
    /// dispatch; `None` for primary typed hook point dispatches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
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
    strikes: HashMap<(u64, DispatchChannel), u32>,
    quarantined: HashSet<(u64, DispatchChannel)>,
}

impl HookAuditState {
    pub(crate) fn record_dispatch(&mut self, channel: DispatchChannel, event_name: Option<&str>) {
        *self
            .summary
            .dispatches_by_point
            .entry(channel.summary_key(event_name))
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
        self.record_audit_channel(
            DispatchChannel::for_point(point),
            None,
            registration,
            decision,
            reason,
            content_hash,
        );
    }

    pub(crate) fn record_audit_channel(
        &mut self,
        channel: DispatchChannel,
        event_name: Option<&str>,
        registration: &str,
        decision: impl Into<String>,
        reason: Option<String>,
        content_hash: Option<String>,
    ) {
        self.next_sequence += 1;
        let record = HookAuditRecord {
            sequence: self.next_sequence,
            point: channel.point(),
            dispatch_kind: Some(channel.dispatch_kind()),
            event: event_name.map(ToOwned::to_owned),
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

    pub(crate) fn record_success(&mut self, reg_id: u64, channel: DispatchChannel) {
        self.strikes.remove(&(reg_id, channel));
    }

    /// Record a failure or timeout for `(reg_id, channel)`.
    ///
    /// Returns `true` if this failure triggered quarantine. Only channels where
    /// [`DispatchChannel::is_quarantine_eligible`] is `true` may ever quarantine.
    pub(crate) fn record_failure(
        &mut self,
        reg_id: u64,
        name: &str,
        channel: DispatchChannel,
        event_name: Option<&str>,
        is_timeout: bool,
        reason: &str,
    ) -> bool {
        let point = channel.point();
        if is_timeout {
            self.summary.timeouts += 1;
        }
        let decision = if is_timeout { "timeout" } else { "error" };
        self.record_audit_channel(
            channel,
            event_name,
            name,
            decision,
            Some(reason.to_string()),
            None,
        );

        if !channel.is_quarantine_eligible() {
            return false;
        }

        let key = (reg_id, channel);
        let strike_count = {
            let strikes = self.strikes.entry(key).or_insert(0);
            *strikes = strikes.saturating_add(1);
            *strikes
        };
        if strike_count >= DEFAULT_HOOK_QUARANTINE_STRIKES && self.quarantined.insert(key) {
            self.summary.quarantines += 1;
            let quarantine_reason = match event_name {
                Some(ev) => format!(
                    "notify event `{ev}` quarantined after {DEFAULT_HOOK_QUARANTINE_STRIKES} consecutive failures"
                ),
                None => format!(
                    "quarantined after {DEFAULT_HOOK_QUARANTINE_STRIKES} consecutive failures"
                ),
            };
            self.record_audit_channel(
                channel,
                event_name,
                name,
                "quarantined",
                Some(quarantine_reason),
                None,
            );
            tracing::warn!(
                hook = name,
                point = point.as_str(),
                event = event_name.unwrap_or(""),
                strikes = strike_count,
                "hook registration quarantined after repeated failures"
            );
            return true;
        }
        false
    }

    pub(crate) fn record_cancellation(
        &mut self,
        channel: DispatchChannel,
        event_name: Option<&str>,
        name: &str,
    ) {
        self.summary.cancellations += 1;
        self.record_audit_channel(channel, event_name, name, "cancelled", None, None);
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

    pub(crate) fn is_quarantined_channel(&self, reg_id: u64, channel: DispatchChannel) -> bool {
        channel.is_quarantine_eligible() && self.quarantined.contains(&(reg_id, channel))
    }

    pub(crate) fn is_quarantined(&self, reg_id: u64, point: HookPoint) -> bool {
        self.is_quarantined_channel(reg_id, DispatchChannel::for_point(point))
    }

    pub(crate) fn records(&self) -> Vec<HookAuditRecord> {
        self.records.clone()
    }
}
