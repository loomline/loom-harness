//! Session-backed [`InputAdmitter`] plugged into [`DefaultInputAdmissionService`].

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ContentBlock, ContextTrust, Message, MessageProvenance, Role,
};
use loom_ext::abi::{
    AbiExecutionScope, BackgroundWorkSummary, InputDelivery, InputOutcome, InputRefusal,
    InputRequest, InputVisibility, LifecycleEvent, ServiceError, TerminalRefusal, TransientRefusal,
};
use loom_ext_host::{
    CompositeExtensionHost, DefaultInputAdmissionService, ExtensionRuntimeSettings,
    ExtensionWakeInput, InputAdmitter,
};
use loom_session::{EntryKind, ExtensionInputVisibility, SessionStore};

type WakerFn = Arc<dyn Fn() + Send + Sync>;
type BackgroundSourceFn = Arc<dyn Fn() -> BackgroundWorkSummary + Send + Sync>;

struct ExtensionWakeEntry {
    input: AgentInput,
    trigger: String,
    queue_only: bool,
}

struct TakenWake {
    input: AgentInput,
    trigger: String,
}

struct SessionAdmissionState {
    active_turn: bool,
    steerable: bool,
    interrupted: bool,
    shutdown: bool,
    user_input_pending_local: bool,
    consecutive_extension_turns: u32,
    last_trigger: String,
    active_cancel: Option<CancellationToken>,
    steer_target: Option<crate::session::SteerHandle>,
    wake_queue: VecDeque<ExtensionWakeEntry>,
    taken_wakes: VecDeque<TakenWake>,
    steered_messages: VecDeque<Message>,
}

impl Default for SessionAdmissionState {
    fn default() -> Self {
        Self {
            active_turn: false,
            steerable: false,
            interrupted: false,
            shutdown: false,
            user_input_pending_local: false,
            consecutive_extension_turns: 0,
            last_trigger: "user".to_string(),
            active_cancel: None,
            steer_target: None,
            wake_queue: VecDeque::new(),
            taken_wakes: VecDeque::new(),
            steered_messages: VecDeque::new(),
        }
    }
}

/// Host [`InputAdmitter`] enforcing branch deduplication, turn/interrupt gates,
/// wake queueing, and steering per `session_id`.
pub struct RuntimeInputAdmitter {
    store: Arc<dyn SessionStore>,
    settings: ExtensionRuntimeSettings,
    admission: Arc<DefaultInputAdmissionService>,
    sessions: Mutex<HashMap<String, SessionAdmissionState>>,
    waker: RwLock<Option<WakerFn>>,
    background_source: RwLock<Option<BackgroundSourceFn>>,
    user_input_pending_flag: RwLock<Option<Arc<AtomicBool>>>,
    local_pending_flag: std::sync::OnceLock<Arc<AtomicBool>>,
    host_ref: RwLock<Option<Weak<CompositeExtensionHost>>>,
    next_request_id: AtomicU64,
    last_request_ids: Mutex<HashMap<(String, String, String), String>>,
}

impl RuntimeInputAdmitter {
    pub fn new(
        store: Arc<dyn SessionStore>,
        settings: ExtensionRuntimeSettings,
        admission: Arc<DefaultInputAdmissionService>,
    ) -> Self {
        Self {
            store,
            settings,
            admission,
            sessions: Mutex::new(HashMap::new()),
            waker: RwLock::new(None),
            background_source: RwLock::new(None),
            user_input_pending_flag: RwLock::new(None),
            local_pending_flag: std::sync::OnceLock::new(),
            host_ref: RwLock::new(None),
            next_request_id: AtomicU64::new(0),
            last_request_ids: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_host(&self, host: Weak<CompositeExtensionHost>) {
        *self.host_ref.write().unwrap_or_else(|e| e.into_inner()) = Some(host);
    }

    pub fn set_waker(&self, waker: Option<WakerFn>) {
        *self.waker.write().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    pub fn set_background_source(&self, source: Option<BackgroundSourceFn>) {
        *self
            .background_source
            .write()
            .unwrap_or_else(|e| e.into_inner()) = source;
    }

    pub fn local_user_pending_flag(&self) -> Arc<AtomicBool> {
        self.local_pending_flag
            .get_or_init(|| Arc::new(AtomicBool::new(false)))
            .clone()
    }

    pub fn set_local_user_pending(&self, pending: bool) {
        self.local_user_pending_flag()
            .store(pending, Ordering::SeqCst);
    }

    pub fn clear_local_user_pending_if_drained(&self, pending: &Mutex<Vec<AgentInput>>) {
        let empty = pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        if empty {
            self.set_local_user_pending(false);
        }
    }

    pub fn user_input_pending_flag_shared(&self) -> Option<Arc<AtomicBool>> {
        self.user_input_pending_flag
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_user_input_pending_flag(&self, flag: Option<Arc<AtomicBool>>) {
        *self
            .user_input_pending_flag
            .write()
            .unwrap_or_else(|e| e.into_inner()) = flag;
    }

    pub fn set_user_input_pending(&self, session_id: &str, pending: bool) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_default()
            .user_input_pending_local = pending;
        self.admission
            .set_pending_user_input(session_id, usize::from(pending));
    }

    pub fn begin_turn(&self, session_id: &str, cancel: Option<CancellationToken>) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let state = sessions.entry(session_id.to_string()).or_default();
        state.active_turn = true;
        state.steerable = false;
        state.active_cancel = cancel;
        drop(sessions);
        self.admission.set_active_turn(session_id, true);
    }

    pub fn finish_turn(&self, session_id: &str, interrupted: bool) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let state = sessions.entry(session_id.to_string()).or_default();
        state.active_turn = false;
        state.steerable = false;
        state.active_cancel = None;
        state.user_input_pending_local = false;
        if interrupted {
            state.interrupted = true;
        }
        drop(sessions);
        self.admission.set_active_turn(session_id, false);
        self.admission.set_pending_user_input(session_id, 0);
    }

    pub fn active_cancel(&self, session_id: &str) -> Option<CancellationToken> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(|s| s.active_cancel.clone())
    }

    pub fn set_steerable(&self, session_id: &str, steerable: bool) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_default()
            .steerable = steerable;
    }

    pub fn set_steer_target(&self, session_id: &str, handle: Option<crate::session::SteerHandle>) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_default()
            .steer_target = handle;
    }

    pub fn set_shutdown(&self, session_id: &str, shutdown: bool) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_default()
            .shutdown = shutdown;
    }

    pub fn note_user_prompt(&self, session_id: &str) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let state = sessions.entry(session_id.to_string()).or_default();
        state.interrupted = false;
        state.consecutive_extension_turns = 0;
        state.user_input_pending_local = false;
        drop(sessions);
        self.admission.set_pending_user_input(session_id, 0);
    }

    pub fn last_trigger(&self, session_id: &str) -> String {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|s| s.last_trigger.clone())
            .unwrap_or_else(|| "user".to_string())
    }

    pub fn set_last_trigger(&self, session_id: &str, trigger: impl Into<String>) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_default()
            .last_trigger = trigger.into();
    }

    pub fn queued_wake_count(&self, session_id: &str) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map_or(0, |s| s.wake_queue.len())
    }

    pub fn consecutive_extension_turns(&self, session_id: &str) -> u32 {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map_or(0, |s| s.consecutive_extension_turns)
    }

    pub fn take_wake_inputs(&self, session_id: &str) -> Vec<ExtensionWakeInput> {
        let drained: Vec<ExtensionWakeEntry> = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let Some(state) = sessions.get_mut(session_id) else {
                return Vec::new();
            };
            let entries: Vec<_> = state.wake_queue.drain(..).collect();
            for entry in &entries {
                state.taken_wakes.push_back(TakenWake {
                    input: entry.input.clone(),
                    trigger: entry.trigger.clone(),
                });
            }
            entries
        };
        self.admission.set_pending_wakes(session_id, 0);
        drained
            .into_iter()
            .map(|entry| ExtensionWakeInput {
                input: entry.input,
                queue_only: entry.queue_only,
            })
            .collect()
    }

    pub fn match_wake_trigger(&self, session_id: &str, input: &AgentInput) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let state = sessions.get_mut(session_id)?;
        let pos = state.taken_wakes.iter().position(|w| &w.input == input)?;
        state.taken_wakes.remove(pos).map(|w| w.trigger)
    }

    pub fn consume_steered_message(&self, session_id: &str, message: &Message) -> bool {
        if message.role != Role::User {
            return false;
        }
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = sessions.get_mut(session_id) else {
            return false;
        };
        if let Some(pos) = state
            .steered_messages
            .iter()
            .position(|expected| expected.content == message.content)
        {
            state.steered_messages.remove(pos);
            return true;
        }
        if let Some(pos) = state.taken_wakes.iter().position(|wake| {
            !wake.input.is_empty() && wake.input.to_user_message().content == message.content
        }) {
            state.taken_wakes.remove(pos);
            return true;
        }
        false
    }

    pub fn clear_session(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.last_request_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(sid, _, _), _| sid != session_id);
        self.admission.clear_session(session_id);
    }

    fn user_input_pending(&self, session_id: &str) -> bool {
        let local = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .is_some_and(|s| s.user_input_pending_local);
        if local {
            return true;
        }
        if self
            .local_pending_flag
            .get()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return true;
        }
        self.user_input_pending_flag
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn background_summary(&self) -> BackgroundWorkSummary {
        self.background_source
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|source| source())
            .unwrap_or_default()
    }

    fn notify_waker(&self) {
        let waker = self.waker.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    fn persist_input(
        &self,
        session_id: &str,
        extension_id: &str,
        request: &InputRequest,
        idempotency_key: &str,
    ) -> Result<Message, ServiceError> {
        let source = format!("extension:{extension_id}");
        let message = request
            .input
            .to_user_message()
            .with_provenance(MessageProvenance {
                source: source.clone(),
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            });
        let visibility = match request.visibility {
            InputVisibility::User => ExtensionInputVisibility::User,
            InputVisibility::ModelOnly => ExtensionInputVisibility::ModelOnly,
        };
        self.store
            .append(
                session_id,
                EntryKind::ExtensionInput {
                    extension: extension_id.to_string(),
                    source,
                    trigger: request.trigger.clone(),
                    visibility,
                    idempotency_key: idempotency_key.to_string(),
                    message,
                },
            )
            .map_err(|err| ServiceError::Internal(err.message))?;
        Ok(request.input.to_user_message())
    }

    fn allocate_request_id(
        &self,
        session_id: &str,
        extension_id: &str,
        idempotency_key: &str,
    ) -> String {
        let req_id = format!(
            "req-{}",
            self.next_request_id.fetch_add(1, Ordering::SeqCst) + 1
        );
        self.last_request_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                (
                    session_id.to_string(),
                    extension_id.to_string(),
                    idempotency_key.to_string(),
                ),
                req_id.clone(),
            );
        req_id
    }

    async fn emit_result(
        &self,
        scope: &AbiExecutionScope,
        request_id: String,
        outcome: &InputOutcome,
    ) {
        let host = self
            .host_ref
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        let Some(host) = host else {
            return;
        };
        let _ = host
            .dispatch_lifecycle(
                LifecycleEvent::ExtensionInputResult {
                    request_id,
                    outcome: outcome.clone(),
                    detail: None,
                },
                scope.clone(),
            )
            .await;
    }

    fn evaluate_admission(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: &InputRequest,
    ) -> Result<(InputOutcome, bool, Option<usize>), ServiceError> {
        let key = request.idempotency_key.trim();
        if key.is_empty() || input_is_empty(&request.input) {
            return Ok((
                InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::InvalidInput)),
                false,
                None,
            ));
        }
        let session_id = &scope.session_id;
        if let Ok(session) = self.store.load(session_id)
            && loom_session::find_extension_input(&session, extension_id, key)
                .ok()
                .flatten()
                .is_some()
        {
            return Ok((
                InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::Duplicate)),
                false,
                None,
            ));
        }

        let (interrupted, shutdown) = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .get(session_id)
                .map_or((false, false), |s| (s.interrupted, s.shutdown))
        };
        if shutdown {
            return Ok((
                InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Cancelled)),
                false,
                None,
            ));
        }
        if interrupted {
            return Ok((
                InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Interrupted)),
                false,
                None,
            ));
        }

        match request.delivery {
            InputDelivery::StartIfIdle => {
                let bg = self.background_summary();
                if bg.active > 0 || bg.queued > 0 {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::BackgroundWork,
                        )),
                        false,
                        None,
                    ));
                }
                if self.user_input_pending(session_id) {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::PendingUserInput,
                        )),
                        false,
                        None,
                    ));
                }
                let (at_limit, queue_full, active_turn) = {
                    let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let state = sessions.get(session_id);
                    (
                        state.is_some_and(|s| {
                            s.consecutive_extension_turns >= self.settings.max_consecutive_turns()
                        }),
                        state.is_some_and(|s| {
                            s.wake_queue.len() >= self.settings.max_pending_inputs()
                        }),
                        state.is_some_and(|s| s.active_turn),
                    )
                };
                if at_limit {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::ConfigLimit)),
                        false,
                        None,
                    ));
                }
                if queue_full {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::AdmissionLimit,
                        )),
                        false,
                        None,
                    ));
                }
                if active_turn {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Busy)),
                        false,
                        None,
                    ));
                }
                self.persist_input(session_id, extension_id, request, key)?;
                let wake_input = match request.visibility {
                    InputVisibility::User => request.input.clone(),
                    InputVisibility::ModelOnly => AgentInput::default(),
                };
                let pending_len = {
                    let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let state = sessions.entry(session_id.to_string()).or_default();
                    state.wake_queue.push_back(ExtensionWakeEntry {
                        input: wake_input,
                        trigger: format!("extension:{extension_id}"),
                        queue_only: false,
                    });
                    state.consecutive_extension_turns =
                        state.consecutive_extension_turns.saturating_add(1);
                    state.wake_queue.len()
                };
                Ok((
                    InputOutcome::Admitted {
                        delivery: InputDelivery::StartIfIdle,
                    },
                    true,
                    Some(pending_len),
                ))
            }
            InputDelivery::Queue => {
                if self.user_input_pending(session_id) {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::PendingUserInput,
                        )),
                        false,
                        None,
                    ));
                }
                let queue_full = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(session_id)
                    .is_some_and(|s| s.wake_queue.len() >= self.settings.max_pending_inputs());
                if queue_full {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::AdmissionLimit,
                        )),
                        false,
                        None,
                    ));
                }
                self.persist_input(session_id, extension_id, request, key)?;
                let wake_input = match request.visibility {
                    InputVisibility::User => request.input.clone(),
                    InputVisibility::ModelOnly => AgentInput::default(),
                };
                let pending_len = {
                    let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let state = sessions.entry(session_id.to_string()).or_default();
                    state.wake_queue.push_back(ExtensionWakeEntry {
                        input: wake_input,
                        trigger: format!("extension:{extension_id}"),
                        queue_only: true,
                    });
                    state.wake_queue.len()
                };
                Ok((
                    InputOutcome::Admitted {
                        delivery: InputDelivery::Queue,
                    },
                    true,
                    Some(pending_len),
                ))
            }
            InputDelivery::Steer => {
                let (active_turn, steerable, target) = {
                    let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    match sessions.get(session_id) {
                        Some(state) => (
                            state.active_turn,
                            state.steerable,
                            state.steer_target.clone(),
                        ),
                        None => (false, false, None),
                    }
                };
                if !active_turn {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::NoActiveTurn,
                        )),
                        false,
                        None,
                    ));
                }
                let Some(target) = target.filter(|handle| steerable && handle.is_accepting())
                else {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::TurnNotSteerable,
                        )),
                        false,
                        None,
                    ));
                };
                let Some(expected) = target.try_steer_extension_with(|| {
                    let expected = self.persist_input(session_id, extension_id, request, key)?;
                    Ok((request.input.clone(), expected))
                })?
                else {
                    return Ok((
                        InputOutcome::Refused(InputRefusal::Transient(
                            TransientRefusal::TurnNotSteerable,
                        )),
                        false,
                        None,
                    ));
                };
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(session_id.to_string())
                    .or_default()
                    .steered_messages
                    .push_back(expected);
                Ok((
                    InputOutcome::Admitted {
                        delivery: InputDelivery::Steer,
                    },
                    false,
                    None,
                ))
            }
        }
    }
}

#[async_trait]
impl InputAdmitter for RuntimeInputAdmitter {
    async fn admit(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: &InputRequest,
    ) -> Result<InputOutcome, ServiceError> {
        let request_id =
            self.allocate_request_id(&scope.session_id, extension_id, &request.idempotency_key);
        let (outcome, wake, pending_len) = self.evaluate_admission(scope, extension_id, request)?;
        if let Some(len) = pending_len {
            self.admission.set_pending_wakes(&scope.session_id, len);
        }
        self.emit_result(scope, request_id, &outcome).await;
        if wake {
            self.notify_waker();
        }
        Ok(outcome)
    }

    fn request_id_for(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        idempotency_key: &str,
    ) -> Option<String> {
        self.last_request_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(
                scope.session_id.clone(),
                extension_id.to_string(),
                idempotency_key.to_string(),
            ))
            .cloned()
    }
}

fn input_is_empty(input: &AgentInput) -> bool {
    input.content.is_empty()
        || input.content.iter().all(|block| match block {
            ContentBlock::Text { text } => text.trim().is_empty(),
            _ => false,
        })
}
