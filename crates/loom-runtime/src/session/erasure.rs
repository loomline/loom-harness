//! Tier 4 security erasure for [`RuntimeSession`].
//!
//! Purges targeted content-addressed artifacts (`blob:<sha256>`) and/or
//! canonical session entries (`entry:<id>`), records an explicit durable
//! [`EntryKind::SecurityErasure`] audit entry, clears [`SkillLoadCache`],
//! forces a fresh [`EpochSwitchReason::SecurityErasure`] context epoch, and
//! rebuilds live session state.

use std::collections::HashSet;

use loom_artifacts::{
    ContextHandle, ContextHandleRef, normalize_blob_id, parse_context_handle_ref,
};
use loom_core::{ErrorKind, LoomError};
use loom_session::{EntryErasureRequest, EntryId};
use serde_json::json;

use crate::context::EpochSwitchReason;

use super::RuntimeSession;

/// Explicit host-initiated Tier 4 security erasure request.
///
/// Requires a non-empty audit `reason` and at least one target context handle
/// (`blob:<sha256>` or `entry:<id>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityErasureRequest {
    pub reason: String,
    pub targets: Vec<ContextHandleRef>,
}

impl SecurityErasureRequest {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            targets: Vec::new(),
        }
    }

    pub fn with_handle(mut self, handle: &ContextHandle) -> Result<Self, LoomError> {
        let parsed = parse_context_handle_ref(&handle.canonical_ref())?;
        self.targets.push(parsed);
        Ok(self)
    }

    pub fn with_handle_ref(mut self, handle_ref: ContextHandleRef) -> Self {
        self.targets.push(handle_ref);
        self
    }

    pub fn with_handle_str(mut self, raw: &str) -> Result<Self, LoomError> {
        self.targets.push(parse_context_handle_ref(raw)?);
        Ok(self)
    }

    pub fn with_blob_id(mut self, blob_id: &str) -> Result<Self, LoomError> {
        let normalized = normalize_blob_id(blob_id)?;
        self.targets.push(ContextHandleRef::Blob(normalized));
        Ok(self)
    }

    pub fn with_entry_id(mut self, entry_id: impl Into<String>) -> Self {
        self.targets
            .push(ContextHandleRef::SessionEntry(entry_id.into()));
        self
    }
}

/// Summary returned after a Tier 4 security erasure completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityErasureReport {
    pub reason: String,
    pub audit_entry_id: EntryId,
    pub erased_blob_ids: Vec<String>,
    pub missing_blob_ids: Vec<String>,
    pub erased_entry_ids: Vec<EntryId>,
    pub context_epoch: u64,
}

impl RuntimeSession {
    /// Execute a Tier 4 security erasure against this session:
    ///
    /// 1. Rejects non-idle sessions fail-closed (`is_session_idle()`).
    /// 2. Validates a non-empty audit `reason` and at least one target handle.
    /// 3. Preflights store erasure support, active writer-lease authority, and
    ///    target entry validity BEFORE mutating any backing store.
    /// 4. Permanently removes targeted blobs via [`BlobStore::erase`] (recording
    ///    a partial audit entry, clearing `SkillLoadCache`, and bumping the
    ///    context epoch if some blobs were erased before a later failure).
    /// 5. Redacts targeted session entries (and companion tool/interaction
    ///    records) durably on disk and appends an explicit
    ///    [`loom_session::EntryKind::SecurityErasure`] audit record.
    /// 6. Clears [`loom_resources::SkillLoadCache`] and forces a fresh
    ///    [`EpochSwitchReason::SecurityErasure`] context epoch before
    ///    rebuilding live session state.
    pub async fn erase_for_security(
        &mut self,
        request: SecurityErasureRequest,
    ) -> Result<SecurityErasureReport, LoomError> {
        if !self.is_session_idle() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "cannot perform security erasure while session is busy",
            ));
        }

        let reason = request.reason.trim();
        if reason.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "security erasure reason must not be empty",
            ));
        }
        if request.targets.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "security erasure requires at least one target handle",
            ));
        }

        let mut blob_ids = Vec::new();
        let mut seen_blobs = HashSet::new();
        let mut entry_ids = Vec::new();
        let mut seen_entries = HashSet::new();

        for target in request.targets {
            match target {
                ContextHandleRef::Blob(raw_id) => {
                    let normalized = normalize_blob_id(&raw_id)?;
                    if seen_blobs.insert(normalized.clone()) {
                        blob_ids.push(normalized);
                    }
                }
                ContextHandleRef::SessionEntry(raw_id) => {
                    let trimmed = raw_id.trim();
                    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
                        return Err(LoomError::new(
                            ErrorKind::InvalidRequest,
                            format!("invalid entry id for security erasure: {raw_id:?}"),
                        ));
                    }
                    if seen_entries.insert(trimmed.to_string()) {
                        entry_ids.push(trimmed.to_string());
                    }
                }
            }
        }

        let erased_at_ms = Some(self.services.clock().now_unix_ms());
        let entry_request = EntryErasureRequest::new(reason)
            .with_entry_ids(entry_ids)
            .with_blob_ids(blob_ids.clone())
            .with_erased_at_ms(erased_at_ms);

        // Preflight store erasure support, active writer-lease authority, and
        // all target entry IDs BEFORE deleting any blobs.
        self.store
            .preflight_erasure(&self.session_id, None, &entry_request)?;

        let blob_store = self.services.blob_store();
        let mut erased_blob_ids = Vec::new();
        let mut missing_blob_ids = Vec::new();
        let mut failed_blobs: Vec<(String, String)> = Vec::new();
        for blob_id in &blob_ids {
            match blob_store.erase(blob_id).await {
                Ok(true) => erased_blob_ids.push(blob_id.clone()),
                Ok(false) => missing_blob_ids.push(blob_id.clone()),
                Err(err) => failed_blobs.push((blob_id.clone(), err.to_string())),
            }
        }
        if !failed_blobs.is_empty() {
            let mut partial_audit_entry_id = None;
            if !erased_blob_ids.is_empty() {
                self.skill_load_cache.clear();
                self.error_evidence.clear();
                self.clear_loop_guard();
                self.compaction_thrash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_all();
                self.request_projector.reset_all_error_telemetry();
                self.capability_health
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .purge_session_bound();
                self.reset_context_epoch(EpochSwitchReason::SecurityErasure);
                if let Ok(partial) = self.store.erase_entries(
                    &self.session_id,
                    None,
                    EntryErasureRequest::new(reason)
                        .with_blob_ids(erased_blob_ids.clone())
                        .with_erased_at_ms(erased_at_ms),
                ) {
                    partial_audit_entry_id = Some(partial.audit_entry.id);
                }
                let _ = self.restore_activation_from_store_and_rebuild();
            }
            let failed_ids: Vec<&str> = failed_blobs.iter().map(|(id, _)| id.as_str()).collect();
            let failed_errors: Vec<serde_json::Value> = failed_blobs
                .iter()
                .map(|(id, err)| json!({ "blob_id": id, "error": err }))
                .collect();
            return Err(LoomError::session(format!(
                "security erasure failed for blob(s) [{}] (erased: [{}])",
                failed_ids.join(", "),
                erased_blob_ids.join(", ")
            ))
            .with_details(json!({
                "erased_blob_ids": erased_blob_ids,
                "missing_blob_ids": missing_blob_ids,
                "failed_blob_ids": failed_ids,
                "failed_errors": failed_errors,
                "partial_audit_entry_id": partial_audit_entry_id,
            })));
        }

        let outcome = match self
            .store
            .erase_entries(&self.session_id, None, entry_request)
        {
            Ok(outcome) => outcome,
            Err(err) => {
                if !erased_blob_ids.is_empty() {
                    self.skill_load_cache.clear();
                    self.error_evidence.clear();
                    self.clear_loop_guard();
                    self.compaction_thrash
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reset_all();
                    self.request_projector.reset_all_error_telemetry();
                    self.capability_health
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .purge_session_bound();
                    self.reset_context_epoch(EpochSwitchReason::SecurityErasure);
                    let _ = self.restore_activation_from_store_and_rebuild();
                    let details = match err.details.clone() {
                        Some(serde_json::Value::Object(mut map)) => {
                            map.insert("erased_blob_ids".to_string(), json!(erased_blob_ids));
                            map.insert("missing_blob_ids".to_string(), json!(missing_blob_ids));
                            serde_json::Value::Object(map)
                        }
                        Some(other) => json!({
                            "cause_details": other,
                            "erased_blob_ids": erased_blob_ids,
                            "missing_blob_ids": missing_blob_ids,
                        }),
                        None => json!({
                            "erased_blob_ids": erased_blob_ids,
                            "missing_blob_ids": missing_blob_ids,
                        }),
                    };
                    return Err(err.with_details(details));
                }
                return Err(err);
            }
        };

        // Invalidate caches and force the SecurityErasure epoch BEFORE
        // rebuilding so a rebuild-hook rejection cannot leave stale overrides
        // or suppress the SecurityErasure epoch transition.
        self.skill_load_cache.clear();
        self.error_evidence.clear();
        self.clear_loop_guard();
        self.compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_all();
        self.request_projector.reset_all_error_telemetry();
        self.capability_health
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .purge_session_bound();
        self.reset_context_epoch(EpochSwitchReason::SecurityErasure);
        self.restore_activation_from_store_and_rebuild()?;

        Ok(SecurityErasureReport {
            reason: reason.to_string(),
            audit_entry_id: outcome.audit_entry.id,
            erased_blob_ids,
            missing_blob_ids,
            erased_entry_ids: outcome.erased_entry_ids,
            context_epoch: self.context_epoch(),
        })
    }
}
