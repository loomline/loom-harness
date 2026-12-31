//! Input admission service with pluggable policy predicates, terminal-only
//! receipt caching, and session idle-state tracking.
//!
//! Contains zero application-specific mode flags. Hosts inject domain rules via
//! [`InputAdmissionPredicate`].

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_ext::abi::{
    AbiExecutionScope, InputAdmissionPredicate, InputAdmissionService, InputOutcome, InputReceipt,
    InputRefusal, InputRequest, ServiceCall, ServiceError, ServiceHandler, TURN_READ, TURN_REQUEST,
    TransientRefusal,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::participant::{GenerationCommitContext, GenerationParticipant, ParticipantState};
use crate::services::jobs::ScopedJobService;

/// Optional host callback that delivers an admitted [`InputRequest`].
#[async_trait]
pub trait InputAdmitter: Send + Sync {
    async fn admit(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: &InputRequest,
    ) -> Result<InputOutcome, ServiceError>;

    /// Returns the host-allocated request id for the most recent admission of
    /// `(session_id, extension_id, idempotency_key)`, if the admitter assigns one.
    fn request_id_for(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _idempotency_key: &str,
    ) -> Option<String> {
        None
    }
}

/// Runtime activity flags used to compute true session idleness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionActivity {
    pub active_turn: bool,
    pub pending_wakes: usize,
    pub pending_user_input: usize,
}

/// Default [`InputAdmissionService`] enforcing pluggable predicates and
/// caching only terminal outcomes (`outcome.should_cache_receipt()`).
pub struct DefaultInputAdmissionService {
    predicates: RwLock<Vec<Arc<dyn InputAdmissionPredicate>>>,
    extension_predicates: RwLock<Vec<Arc<dyn InputAdmissionPredicate>>>,
    admitter: RwLock<Option<Arc<dyn InputAdmitter>>>,
    jobs: RwLock<Option<Arc<ScopedJobService>>>,
    activity: RwLock<HashMap<String, SessionActivity>>,
    receipts: RwLock<HashMap<(String, String, String), InputReceipt>>,
    idle_notify: Arc<Notify>,
}

impl DefaultInputAdmissionService {
    pub fn new() -> Self {
        Self {
            predicates: RwLock::new(Vec::new()),
            extension_predicates: RwLock::new(Vec::new()),
            admitter: RwLock::new(None),
            jobs: RwLock::new(None),
            activity: RwLock::new(HashMap::new()),
            receipts: RwLock::new(HashMap::new()),
            idle_notify: Arc::new(Notify::new()),
        }
    }

    pub fn idle_notify(&self) -> Arc<Notify> {
        self.idle_notify.clone()
    }

    pub fn add_predicate(&self, predicate: Arc<dyn InputAdmissionPredicate>) {
        self.predicates
            .write()
            .expect("admission predicates lock poisoned")
            .push(predicate);
    }

    pub fn with_predicate(self, predicate: Arc<dyn InputAdmissionPredicate>) -> Self {
        self.add_predicate(predicate);
        self
    }

    /// Replaces generation-scoped extension predicates atomically without
    /// altering host-installed predicates.
    pub fn set_extension_predicates(&self, predicates: Vec<Arc<dyn InputAdmissionPredicate>>) {
        *self
            .extension_predicates
            .write()
            .expect("admission extension predicates lock poisoned") = predicates;
    }

    /// Clears generation-scoped extension predicates on shutdown.
    pub fn clear_extension_predicates(&self) {
        self.extension_predicates
            .write()
            .expect("admission extension predicates lock poisoned")
            .clear();
    }

    pub fn set_admitter(&self, admitter: Arc<dyn InputAdmitter>) {
        *self.admitter.write().expect("admitter lock poisoned") = Some(admitter);
    }

    pub fn set_job_service(&self, jobs: Arc<ScopedJobService>) {
        jobs.set_idle_notify(self.idle_notify.clone());
        *self.jobs.write().expect("admission jobs lock poisoned") = Some(jobs);
    }

    pub fn set_active_turn(&self, session_id: &str, active: bool) {
        self.activity
            .write()
            .expect("admission activity lock poisoned")
            .entry(session_id.to_string())
            .or_default()
            .active_turn = active;
        self.idle_notify.notify_waiters();
    }

    pub fn set_pending_wakes(&self, session_id: &str, count: usize) {
        self.activity
            .write()
            .expect("admission activity lock poisoned")
            .entry(session_id.to_string())
            .or_default()
            .pending_wakes = count;
        self.idle_notify.notify_waiters();
    }

    pub fn set_pending_user_input(&self, session_id: &str, count: usize) {
        self.activity
            .write()
            .expect("admission activity lock poisoned")
            .entry(session_id.to_string())
            .or_default()
            .pending_user_input = count;
        self.idle_notify.notify_waiters();
    }

    /// Drops per-session activity flags and cached receipts (for session switch).
    pub fn clear_session(&self, session_id: &str) {
        self.activity
            .write()
            .expect("admission activity lock poisoned")
            .remove(session_id);
        self.receipts
            .write()
            .expect("admission receipts lock poisoned")
            .retain(|(sid, _, _), _| sid != session_id);
        self.idle_notify.notify_waiters();
    }

    /// Waits via `tokio::sync::Notify` until `session_id` becomes idle or
    /// `timeout` elapses. Returns `true` if idle when returning.
    pub async fn wait_for_idle(&self, session_id: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_idle(session_id) {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.is_idle(session_id);
            }
        }
    }

    pub fn activity(&self, session_id: &str) -> SessionActivity {
        self.activity
            .read()
            .expect("admission activity lock poisoned")
            .get(session_id)
            .copied()
            .unwrap_or_default()
    }

    /// Returns true only when no turn is active, no wakes or user input are
    /// pending, and no auxiliary jobs are active for `session_id`.
    pub fn is_idle(&self, session_id: &str) -> bool {
        let activity = self.activity(session_id);
        let active_jobs = self
            .jobs
            .read()
            .expect("admission jobs lock poisoned")
            .as_ref()
            .map_or(0, |jobs| jobs.active_job_count(session_id));
        !activity.active_turn
            && activity.pending_wakes == 0
            && activity.pending_user_input == 0
            && active_jobs == 0
    }

    fn cache_receipt_if_terminal(
        &self,
        session_id: &str,
        extension_id: &str,
        idempotency_key: &str,
        outcome: &InputOutcome,
    ) {
        if !outcome.should_cache_receipt() {
            return;
        }
        let receipt = InputReceipt {
            idempotency_key: idempotency_key.to_string(),
            extension_id: extension_id.to_string(),
            outcome: outcome.clone(),
        };
        self.receipts
            .write()
            .expect("admission receipts lock poisoned")
            .insert(
                (
                    session_id.to_string(),
                    extension_id.to_string(),
                    idempotency_key.to_string(),
                ),
                receipt,
            );
    }
}

impl Default for DefaultInputAdmissionService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl InputAdmissionService for DefaultInputAdmissionService {
    async fn request_input(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: InputRequest,
    ) -> Result<InputOutcome, ServiceError> {
        if request.idempotency_key.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "input request `idempotency_key` must not be empty".to_string(),
            ));
        }
        let key = (
            scope.session_id.clone(),
            extension_id.to_string(),
            request.idempotency_key.clone(),
        );
        if let Some(existing) = self
            .receipts
            .read()
            .expect("admission receipts lock poisoned")
            .get(&key)
        {
            return Ok(existing.outcome.clone());
        }

        let mut predicates = self
            .predicates
            .read()
            .expect("admission predicates lock poisoned")
            .clone();
        predicates.extend(
            self.extension_predicates
                .read()
                .expect("admission extension predicates lock poisoned")
                .iter()
                .cloned(),
        );
        for predicate in predicates {
            let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                predicate.check(scope, &request)
            }));
            let refusal = match check {
                Ok(Ok(())) => continue,
                Ok(Err(refusal)) => refusal,
                Err(_) => InputRefusal::Transient(TransientRefusal::Host {
                    code: "predicate_panic".to_string(),
                    message: "input admission predicate panicked".to_string(),
                }),
            };
            let outcome = InputOutcome::Refused(refusal);
            self.cache_receipt_if_terminal(
                &scope.session_id,
                extension_id,
                &request.idempotency_key,
                &outcome,
            );
            return Ok(outcome);
        }

        let admitter = self
            .admitter
            .read()
            .expect("admitter lock poisoned")
            .clone();
        let outcome = match admitter {
            Some(admitter) => admitter.admit(scope, extension_id, &request).await?,
            None => InputOutcome::Admitted {
                delivery: request.delivery,
            },
        };
        self.cache_receipt_if_terminal(
            &scope.session_id,
            extension_id,
            &request.idempotency_key,
            &outcome,
        );
        Ok(outcome)
    }

    async fn receipt(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<InputReceipt>, ServiceError> {
        let key = (
            scope.session_id.clone(),
            extension_id.to_string(),
            idempotency_key.to_string(),
        );
        Ok(self
            .receipts
            .read()
            .expect("admission receipts lock poisoned")
            .get(&key)
            .cloned())
    }
}

#[async_trait]
impl ServiceHandler for DefaultInputAdmissionService {
    fn service_name(&self) -> &str {
        "input_admission"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "request_input" => Some(TURN_REQUEST),
            "receipt" => Some(TURN_READ),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "request_input" => {
                let raw_request = call.params.get("request").cloned().unwrap_or_else(|| {
                    let mut obj = call.params.clone();
                    if let Some(map) = obj.as_object_mut() {
                        map.remove("provenance");
                    }
                    obj
                });
                let request: InputRequest = serde_json::from_value(raw_request).map_err(|err| {
                    ServiceError::InvalidParams(format!("invalid input request payload: {err}"))
                })?;
                let idempotency_key = request.idempotency_key.clone();
                let outcome = self
                    .request_input(&call.scope, &call.extension_id, request)
                    .await?;
                let mut value = serde_json::to_value(outcome)
                    .map_err(|err| ServiceError::Internal(err.to_string()))?;
                if let Some(admitter) = self
                    .admitter
                    .read()
                    .expect("admitter lock poisoned")
                    .as_ref()
                    && let Some(req_id) =
                        admitter.request_id_for(&call.scope, &call.extension_id, &idempotency_key)
                    && let Some(obj) = value.as_object_mut()
                {
                    obj.insert("request_id".to_string(), Value::String(req_id));
                }
                Ok(value)
            }
            "receipt" => {
                let key = call
                    .params
                    .get("idempotency_key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "input_admission.receipt requires `idempotency_key`".into(),
                        )
                    })?;
                let receipt = self.receipt(&call.scope, &call.extension_id, key).await?;
                Ok(json!({ "receipt": receipt }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown input_admission method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl GenerationParticipant for DefaultInputAdmissionService {
    fn on_commit_sync(&self, ctx: &GenerationCommitContext<'_>) -> Option<ParticipantState> {
        let predicates = ctx
            .contributions
            .input_admission_predicates()
            .cloned()
            .collect();
        self.set_extension_predicates(predicates);
        None
    }
}
