//! Runtime implementations of [`OperationCommitPort`] and [`EffectCommitPort`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    EffectCommitPort, ErrorKind, ExecutionRef, LoomError, MergedBatchEffects, OperationCommitPort,
    OperationIntentRecord, OperationOutcomeRecord, StateDelta, StateScope,
};
use loom_session::{DurabilityLevel, EntryKind, SessionStore, WriterLease, replay_branch_state};

use crate::services::Clock;

use super::state::{HostStateBackend, RuntimeStateAccessor};

/// Write-ahead [`OperationCommitPort`] backed by a canonical [`SessionStore`].
///
/// Every batch of intents commits atomically with [`DurabilityLevel::PowerLoss`]
/// before any sibling tool executes, and every outcome commits immediately as
/// each call settles. Errors propagate directly so the loop fails closed.
pub struct RuntimeOperationCommitPort {
    store: Arc<dyn SessionStore>,
    session_id: String,
    branch_id: String,
    lease: Option<WriterLease>,
}

impl RuntimeOperationCommitPort {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: impl Into<String>,
        branch_id: impl Into<String>,
        lease: Option<WriterLease>,
    ) -> Self {
        Self {
            store,
            session_id: session_id.into(),
            branch_id: branch_id.into(),
            lease,
        }
    }
}

#[async_trait]
impl OperationCommitPort for RuntimeOperationCommitPort {
    async fn commit_intents(&self, intents: Vec<OperationIntentRecord>) -> Result<(), LoomError> {
        if intents.is_empty() {
            return Ok(());
        }
        let entries = intents
            .into_iter()
            .map(|intent| EntryKind::OperationIntent { intent })
            .collect();
        self.store.commit_batch(
            &self.session_id,
            self.lease.as_ref(),
            &self.branch_id,
            entries,
            None,
            None,
            DurabilityLevel::PowerLoss,
        )?;
        Ok(())
    }

    async fn commit_outcome(&self, outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
        self.store.commit_batch(
            &self.session_id,
            self.lease.as_ref(),
            &self.branch_id,
            vec![EntryKind::OperationOutcome { outcome }],
            None,
            None,
            DurabilityLevel::PowerLoss,
        )?;
        Ok(())
    }
}

/// [`EffectCommitPort`] routing merged batch state deltas by [`StateScope`] and
/// persisting any [`SuspensionRequest`](loom_core::SuspensionRequest) entries
/// atomically with [`DurabilityLevel::PowerLoss`].
pub struct RuntimeEffectCommitPort {
    store: Arc<dyn SessionStore>,
    session_id: String,
    branch_id: String,
    lease: Option<WriterLease>,
    state: Arc<RuntimeStateAccessor>,
    host_backend: Option<Arc<dyn HostStateBackend>>,
    clock: Arc<dyn Clock>,
}

impl RuntimeEffectCommitPort {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: impl Into<String>,
        branch_id: impl Into<String>,
        lease: Option<WriterLease>,
        state: Arc<RuntimeStateAccessor>,
        host_backend: Option<Arc<dyn HostStateBackend>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            session_id: session_id.into(),
            branch_id: branch_id.into(),
            lease,
            state,
            host_backend,
            clock,
        }
    }
}

fn check_host_deltas_revision(
    backend: &dyn HostStateBackend,
    scope: StateScope,
    deltas: &[StateDelta],
) -> Result<loom_core::CommitSeq, LoomError> {
    let current = backend.revision(scope)?;
    for delta in deltas {
        if let Some(base) = delta.base_revision
            && base != current
        {
            return Err(LoomError::stale_revision(format!(
                "stale {scope:?} state revision for `{}`: expected {base}, current {current}",
                delta.key
            )));
        }
    }
    Ok(current)
}

#[async_trait]
impl EffectCommitPort for RuntimeEffectCommitPort {
    async fn commit_effects(
        &self,
        execution: ExecutionRef,
        effects: MergedBatchEffects,
    ) -> Result<(), LoomError> {
        let mut session_deltas = Vec::new();
        let mut invocation_deltas = Vec::new();
        let mut app_deltas = Vec::new();
        let mut user_deltas = Vec::new();

        for delta in effects.state {
            match delta.key.scope {
                StateScope::Session => session_deltas.push(delta),
                StateScope::Invocation => invocation_deltas.push(delta),
                StateScope::Operation => {
                    // Operation-scoped deltas are discarded once the operation completes.
                }
                StateScope::App => app_deltas.push(delta),
                StateScope::User => user_deltas.push(delta),
            }
        }

        // Pre-write validation: fail closed before any durable write occurs.
        if (!app_deltas.is_empty() || !user_deltas.is_empty()) && self.host_backend.is_none() {
            return Err(LoomError::new(
                ErrorKind::Config,
                "host state backend is disabled; cannot commit App/User state deltas",
            ));
        }

        let app_expected = if !app_deltas.is_empty() {
            let backend = self.host_backend.as_deref().expect("checked above");
            Some(check_host_deltas_revision(
                backend,
                StateScope::App,
                &app_deltas,
            )?)
        } else {
            None
        };
        let user_expected = if !user_deltas.is_empty() {
            let backend = self.host_backend.as_deref().expect("checked above");
            Some(check_host_deltas_revision(
                backend,
                StateScope::User,
                &user_deltas,
            )?)
        } else {
            None
        };

        let mut session_entries: Vec<EntryKind> = Vec::new();
        let mut pending_session_commit = false;
        let mut expected_log_seq = None;
        let mut committed_state_revision = None;

        if !session_deltas.is_empty() || !effects.suspensions.is_empty() {
            let current = self.store.load(&self.session_id)?;
            expected_log_seq = Some(current.commit_seq);
            if !session_deltas.is_empty() {
                let (_, current_state_rev) = replay_branch_state(&current)?;
                for delta in &session_deltas {
                    if let Some(base) = delta.base_revision
                        && base != current_state_rev
                    {
                        return Err(LoomError::stale_revision(format!(
                            "stale session state revision for `{}`: expected {base}, current {current_state_rev}",
                            delta.key
                        )));
                    }
                }
                let resulting_revision = current.commit_seq.next();
                committed_state_revision = Some(resulting_revision);
                session_entries.push(EntryKind::StateDelta {
                    execution: execution.clone(),
                    branch_id: self.branch_id.clone(),
                    expected_revision: current_state_rev,
                    resulting_revision,
                    deltas: session_deltas.clone(),
                    committed_at_ms: Some(self.clock.now_unix_ms()),
                });
            }
            for request in effects.suspensions {
                session_entries.push(EntryKind::SuspensionRecord {
                    execution: execution.clone(),
                    request,
                });
            }
            pending_session_commit = true;
        }

        if pending_session_commit {
            let receipt = self.store.commit_batch(
                &self.session_id,
                self.lease.as_ref(),
                &self.branch_id,
                session_entries,
                None,
                expected_log_seq,
                DurabilityLevel::PowerLoss,
            )?;
            if !session_deltas.is_empty() {
                let rev = committed_state_revision.unwrap_or(receipt.commit_seq);
                self.state
                    .apply_committed_session_deltas(&session_deltas, rev)?;
            }
        }

        if let (Some(expected), Some(backend)) = (app_expected, self.host_backend.as_deref())
            && let Err(error) = backend.commit_deltas(StateScope::App, expected, &app_deltas)
        {
            return Err(partial_commit_error(
                &execution,
                pending_session_commit,
                "App",
                error,
            ));
        }
        if let (Some(expected), Some(backend)) = (user_expected, self.host_backend.as_deref())
            && let Err(error) = backend.commit_deltas(StateScope::User, expected, &user_deltas)
        {
            return Err(partial_commit_error(
                &execution,
                pending_session_commit || app_expected.is_some(),
                "User",
                error,
            ));
        }

        if !invocation_deltas.is_empty() {
            self.state.apply_invocation_deltas(&invocation_deltas)?;
        }

        Ok(())
    }
}

fn partial_commit_error(
    execution: &ExecutionRef,
    prior_committed: bool,
    scope_label: &str,
    error: LoomError,
) -> LoomError {
    if !prior_committed {
        return error;
    }
    LoomError::new(
        error.kind,
        format!(
            "partial batch commit on invocation `{}` while committing {scope_label} state: {}",
            execution.invocation_id, error.message
        ),
    )
    .with_retryable(false)
    .with_details(serde_json::json!({
        "code": "partial_batch_commit",
        "failed_scope": scope_label,
        "invocation_id": execution.invocation_id,
        "session_id": execution.session_id,
    }))
}
