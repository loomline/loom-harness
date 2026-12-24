//! Unified observability sinks, redacting export, and diagnostic snapshot
//! aggregation for `loom-runtime`.
//!
//! Pure metadata-only contracts live in [`loom_core::observability`]. This
//! module provides thread-safe collectors, an optional append-only JSONL
//! exporter, the [`DiagnosticSnapshot`] summary, and [`RuntimeSession`]
//! wiring. Raw secrets, credentials, call leases, and full sensitive payloads
//! are always redacted before storage or export.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_compaction::CHARS_PER_TOKEN_ESTIMATE;
use loom_core::{
    ApprovalAuditEvent, CommitSeq, DecisionSource, ErrorKind, ExecutionFrame, HookDispatchSummary,
    LoomError, MiddlewareReport, ObservabilityRecord, ObservabilitySink, OperationKind,
    PermissionDecision, PermissionPolicy, PermissionRequest,
};
use serde::{Deserialize, Serialize};

use crate::context::{ContextReport, ContextReportObserver};
use crate::session::RuntimeSession;

/// Thread-safe in-memory [`ObservabilitySink`] for tests and embedded
/// diagnostics. Records are always redacted before being stored.
#[derive(Clone, Default)]
pub struct InMemoryObservabilitySink {
    records: Arc<Mutex<Vec<ObservabilityRecord>>>,
}

impl InMemoryObservabilitySink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<ObservabilityRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn len(&self) -> usize {
        self.records.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl ObservabilitySink for InMemoryObservabilitySink {
    fn record(&self, record: ObservabilityRecord) {
        let clean = record.redacted();
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(clean);
    }
}

/// Optional append-only JSONL exporter implementing [`ObservabilitySink`].
/// Every record is redacted before serialization.
#[derive(Clone)]
pub struct JsonlObservabilitySink {
    path: PathBuf,
    file: Arc<Mutex<File>>,
}

impl JsonlObservabilitySink {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                LoomError::new(
                    ErrorKind::Session,
                    format!(
                        "failed to create observability directory {}: {error}",
                        parent.display()
                    ),
                )
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| {
                LoomError::new(
                    ErrorKind::Session,
                    format!(
                        "failed to open observability log {}: {error}",
                        path.display()
                    ),
                )
            })?;
        Ok(Self {
            path,
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl ObservabilitySink for JsonlObservabilitySink {
    fn record(&self, record: ObservabilityRecord) {
        let clean = record.redacted();
        let Ok(mut line) = serde_json::to_string(&clean) else {
            return;
        };
        line.push('\n');
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.write_all(line.as_bytes());
        let _ = guard.flush();
    }
}

/// Aggregated point-in-time diagnostic view for a [`RuntimeSession`].
/// Contains metadata, digests, and counters only.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_report: Option<ContextReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middleware_report: Option<MiddlewareReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_summary: Option<HookDispatchSummary>,
    pub commit_seq: CommitSeq,
    pub active_background_tasks: usize,
}

/// Shared dynamically replaceable sink slot.
pub(crate) type ObservabilitySinkSlot = Arc<Mutex<Option<Arc<dyn ObservabilitySink>>>>;

/// Context observer that converts finalized [`ContextReport`]s into redacted
/// [`ObservabilityRecord::ContextSummary`] records.
pub(crate) struct ObservabilityContextObserver {
    sink: ObservabilitySinkSlot,
}

impl ObservabilityContextObserver {
    pub(crate) fn new(sink: ObservabilitySinkSlot) -> Self {
        Self { sink }
    }
}

impl ContextReportObserver for ObservabilityContextObserver {
    fn on_report(&self, report: &ContextReport) {
        let Some(sink) = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let prefix_bytes =
            (report.s0_estimated_tokens + report.s1_estimated_tokens + report.s2_estimated_tokens)
                .saturating_mul(CHARS_PER_TOKEN_ESTIMATE);
        let cache_hit_ratio = (prefix_bytes > 0)
            .then(|| (report.lcp_bytes as f64 / prefix_bytes as f64).clamp(0.0, 1.0));
        sink.record(
            ObservabilityRecord::ContextSummary {
                context_epoch: report.context_epoch,
                epoch_switch_reason: report
                    .epoch_switch_reason
                    .map(|reason| format!("{reason:?}")),
                s0_tokens: report.s0_estimated_tokens,
                s1_tokens: report.s1_estimated_tokens,
                s2_tokens: report.s2_estimated_tokens,
                s3_tokens: report.s3_estimated_tokens,
                lcp_bytes: report.lcp_bytes,
                cache_hit_ratio,
            }
            .redacted(),
        );
    }
}

/// Permission policy wrapper installed only when an [`ObservabilitySink`] is
/// active so disabled sessions pay zero overhead.
pub(crate) struct ObservabilityPermissionPolicy<P> {
    inner: P,
    sink: ObservabilitySinkSlot,
}

impl<P> ObservabilityPermissionPolicy<P> {
    pub(crate) fn new(inner: P, sink: ObservabilitySinkSlot) -> Self {
        Self { inner, sink }
    }
}

impl<P: PermissionPolicy> PermissionPolicy for ObservabilityPermissionPolicy<P> {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let decision = self.inner.evaluate(request);
        if let Some(sink) = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let audit = ApprovalAuditEvent {
                execution: request.execution.clone(),
                frame: ExecutionFrame::Operation {
                    kind: OperationKind::Tool,
                    attempt: 0,
                },
                tool_name: request.tool_name.clone(),
                origin: request.origin.clone(),
                argument_digest: request.argument_digest.clone(),
                reason: request.reason.clone(),
                decision: decision.clone(),
                decision_source: DecisionSource::Policy,
                scope: None,
                expires_at_ms: None,
                outcome: None,
            };
            sink.record(ObservabilityRecord::ApprovalAudit(audit).redacted());
        }
        decision
    }
}

impl RuntimeSession {
    /// Return a metadata-only [`DiagnosticSnapshot`] summarizing the latest
    /// context projection, middleware invocation, hook dispatch counters,
    /// canonical commit sequence, and active detached background task count.
    pub fn diagnostic_snapshot(&self) -> DiagnosticSnapshot {
        let context_report = self.last_context_report();
        let middleware_report = self
            .agent
            .middleware_registry()
            .last_report()
            .or_else(|| self.request_projector.current_middleware_report())
            .or_else(|| {
                context_report
                    .as_ref()
                    .and_then(|report| report.middleware_report.clone())
            });
        let hook_summary = self
            .request_projector
            .current_hook_summary()
            .or_else(|| Some(self.agent.hook_registry().dispatch_summary()));
        let commit_seq = self
            .store
            .load(&self.session_id)
            .map(|session| session.commit_seq)
            .unwrap_or(CommitSeq::ZERO);
        #[cfg(feature = "tasks")]
        let active_background_tasks = self
            .task_registry
            .as_ref()
            .map_or(0, |registry| registry.active_count(&self.session_id));
        #[cfg(not(feature = "tasks"))]
        let active_background_tasks = 0;
        DiagnosticSnapshot {
            context_report,
            middleware_report,
            hook_summary,
            commit_seq,
            active_background_tasks,
        }
    }

    /// Install, replace, or disable (`None`) the [`ObservabilitySink`] for
    /// this session.
    pub fn set_observability_sink(&mut self, sink: Option<Arc<dyn ObservabilitySink>>) {
        let was_enabled = self.services.observability_sink().is_some();
        let now_enabled = sink.is_some();
        self.services.set_observability_sink(sink);
        if was_enabled != now_enabled {
            if now_enabled && !self.obs_context_observer_installed {
                self.request_projector
                    .add_observer(Arc::new(ObservabilityContextObserver::new(
                        self.services.observability_sink_slot(),
                    )));
                self.obs_context_observer_installed = true;
            }
            let _ = self.rebuild_agent();
        }
    }

    /// Emit newly recorded [`loom_core::HookAuditRecord`]s and the latest
    /// [`MiddlewareReport`] to the configured [`ObservabilitySink`], if any.
    pub(crate) fn flush_turn_observability(&self) {
        let Some(sink) = self.services.observability_sink() else {
            return;
        };
        let mut last_seq = self
            .last_hook_audit_seq
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for record in self.agent.hook_registry().audit_records() {
            if record.sequence > *last_seq {
                *last_seq = record.sequence;
                sink.record(ObservabilityRecord::HookAudit(record).redacted());
            }
        }
        drop(last_seq);
        if let Some(report) = self
            .agent
            .middleware_registry()
            .last_report()
            .or_else(|| self.request_projector.current_middleware_report())
        {
            sink.record(ObservabilityRecord::Middleware(report).redacted());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::HookPoint;

    #[test]
    fn in_memory_and_jsonl_sinks_redact_before_storage_and_export() {
        let mem = InMemoryObservabilitySink::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("obs").join("events.jsonl");
        let jsonl = JsonlObservabilitySink::new(&path).unwrap();

        let rec = ObservabilityRecord::HookAudit(loom_core::HookAuditRecord {
            sequence: 1,
            point: HookPoint::ToolBefore,
            registration: "policy".into(),
            decision: "deny".into(),
            reason: Some("blocked api_key=raw-key-value Bearer tok_abc12345".into()),
            content_hash: Some("sha256:112233".into()),
        });
        mem.record(rec.clone());
        jsonl.record(rec);

        let stored = mem.records();
        assert_eq!(stored.len(), 1);
        let serialized = serde_json::to_string(&stored[0]).unwrap();
        assert!(!serialized.contains("raw-key-value"));
        assert!(!serialized.contains("tok_abc12345"));
        assert!(serialized.contains("sha256:112233"));

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(!content.contains("raw-key-value"));
        assert!(!content.contains("tok_abc12345"));
        assert!(content.contains("sha256:112233"));
    }
}
