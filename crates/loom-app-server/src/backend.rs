use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentEventEnvelope, AgentInput, CancellationToken, ErrorKind,
    ExecutionFrame, ExecutionRef, InteractionResolution, LoomError, MediaKind, PendingInteraction,
    PermissionBroker, PermissionMode, PermissionRequest, UserInputBroker,
};
use loom_protocol::methods;
use loom_protocol::params::StreamingBehavior;
use loom_protocol::results::{
    CancelStatus, CommandInfo, CommandRunResult, ExtensionInfo, ModelSummary,
    ResourceDiagnosticInfo, ResourceReloadResult, SessionPromptResult,
};
use loom_protocol::subsession::SubsessionDescriptor;
use loom_protocol::triggers::TriggerGroup;
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiResourceDeclaration};
use loom_protocol::{ContextUsage, ExtensionStateSnapshot, SessionInfo, SessionUsageSummary};
use loom_session::SessionStore;

use crate::extension_ui::ExtensionUiBroker;

/// Matcher for a previously approved tool request that should be allowed
/// without prompting again.
pub trait RememberedApproval: Send + Sync {
    fn matches(&self, request: &PermissionRequest) -> bool;
}

/// Persists and registers an always-allow approval when a client resolves a
/// tool approval with `approved_always`.
pub trait ApprovalRecorder: Send + Sync {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError>;

    /// Persists and registers a remembered approval for an explicit
    /// [`loom_core::GrantScope`]. Defaults to [`Self::remember_tool_approval`]
    /// so existing recorders keep working unchanged.
    fn remember_tool_approval_with_scope(
        &self,
        interaction: &PendingInteraction,
        _scope: &loom_core::GrantScope,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.remember_tool_approval(interaction)
    }

    /// Returns a human-readable reason when `approved_always` cannot create a
    /// scoped rule for `interaction`, allowing hosts and frontends to hide or
    /// disable the option upfront instead of failing after selection.
    fn always_allow_unavailable_reason(&self, _interaction: &PendingInteraction) -> Option<String> {
        None
    }

    /// Computes selectable approval scopes, rule preview strings, and any
    /// unavailability reason for `request`. Defaults to checking
    /// [`Self::always_allow_unavailable_reason`] for backward compatibility.
    fn suggest_approval_scopes(
        &self,
        request: &PermissionRequest,
    ) -> crate::permission_control::ApprovalScopePlan {
        if request.approval_mode == loom_core::ApprovalMode::UserOnce {
            return crate::permission_control::ApprovalScopePlan::once_only(Some(
                "Requires single-use human confirmation".to_string(),
            ));
        }
        let probe = PendingInteraction::tool_approval(
            &request.call_id,
            &request.call_id,
            &request.tool_name,
            request.arguments.clone(),
            None,
        )
        .with_tool_annotations(request.annotations.clone())
        .with_approval_mode(request.approval_mode);
        if let Some(reason) = self.always_allow_unavailable_reason(&probe) {
            return crate::permission_control::ApprovalScopePlan::once_only(Some(reason));
        }
        crate::permission_control::ApprovalScopePlan::default()
    }
}

/// Result of applying a model switch through a lock-free [`ModelSwitchHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSwitchOutcome {
    /// Applied immediately (for example on an idle or paused session).
    Applied {
        model: String,
        provider: Option<String>,
        /// True when a paused session was woken up by the switch.
        woke_paused: bool,
    },
    /// Queued to apply at the next turn/model-call boundary while running.
    Queued {
        model: String,
        provider: Option<String>,
    },
}

/// Lock-free mid-run model switch handle exposed by a backend.
///
/// Allows `session/set_model` to succeed while a turn holds the backend lock
/// (queuing the switch at the next turn boundary) and while a session is
/// paused (applying immediately and waking the pause).
pub trait ModelSwitchHandle: Send + Sync {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError>;

    /// Switches the active model, optionally pinned to `provider` to
    /// disambiguate identical model ids across providers. Defaults to
    /// [`Self::request_model_switch`] when `provider` is `None` and fails
    /// closed when an explicit provider is unsupported.
    fn request_model_switch_with_provider(
        &self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        match provider {
            None => self.request_model_switch(model),
            Some(_) => Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "backend does not support explicit provider selection",
            )),
        }
    }
}

/// Lock-free handle allowing `command/complete` to query argument completions
/// while a turn holds the backend lock.
#[async_trait]
pub trait CommandCompleter: Send + Sync {
    async fn complete(
        &self,
        command: &str,
        prefix: &str,
        limit: usize,
        cancel: CancellationToken,
    ) -> Result<loom_protocol::results::CommandCompleteResult, LoomError>;
}

/// Lock-free handle allowing `session/prompt` and `session/cancel` to control
/// parent-hosted child subsessions without materializing standalone child
/// runtimes or blocking on the parent backend lock.
#[async_trait]
pub trait SubsessionControl: Send + Sync {
    /// Returns `true` when this parent session owns `child_session_id`.
    fn owns_subsession(&self, child_session_id: &str) -> bool;

    /// Returns `true` when `child_session_id` currently has an active
    /// parent-hosted run (for example a delegated foreground or background run).
    fn is_subsession_running(&self, child_session_id: &str) -> bool {
        let _ = child_session_id;
        false
    }

    /// Delivers `input` to `child_session_id` according to `behavior`.
    /// Hosts must reject unowned children with [`ErrorKind::NotFound`] and
    /// permanently killed children with an error carrying
    /// `details.reason = "session_killed"`.
    async fn prompt_subsession(
        &self,
        child_session_id: &str,
        input: AgentInput,
        behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, LoomError>;

    /// Cancels an active parent-hosted run for `child_session_id`.
    /// Returns [`CancelStatus::NoActiveTurn`] when owned but not actively
    /// running, and [`ErrorKind::NotFound`] when not owned by this parent.
    async fn cancel_subsession(&self, child_session_id: &str) -> Result<CancelStatus, LoomError>;
}

/// Control surface for injecting steering input into a running turn.
pub trait SteerSink: Send + Sync {
    /// Enqueue steering input for the active turn. Returns `true` if accepted,
    /// `false` if steering acceptance has closed for the turn.
    fn steer(&self, input: AgentInput) -> bool;

    /// Enqueue steering input and return an optional backend-assigned
    /// correlation id used for atomic dequeue and queue reconciliation.
    /// Defaults to delegating to [`Self::steer`] with no id.
    fn steer_with_id(&self, input: AgentInput) -> (bool, Option<String>) {
        (self.steer(input), None)
    }

    /// Atomically remove an unconsumed steering input previously returned by
    /// [`Self::steer_with_id`]. Returns `false` if already consumed or
    /// unsupported by the backend.
    fn remove_steer(&self, _steer_id: &str) -> bool {
        false
    }

    /// Return backend correlation ids for steering inputs still waiting
    /// unconsumed in the queue, or `None` when unsupported by the backend.
    fn queued_steer_ids(&self) -> Option<Vec<String>> {
        None
    }

    /// Close steering acceptance for the active turn. Idempotent.
    fn close(&self) {}

    /// Drain any accepted-but-undelivered steering inputs in arrival order.
    fn drain_undelivered(&self) -> Vec<AgentInput> {
        Vec::new()
    }
}

/// Runs a child-event persistence and forwarding critical section while
/// holding the connection's child-event lock so `session/history` snapshots
/// the child message projection and forwarded-event cursor atomically relative
/// to persistence and event emission.
pub trait ChildEventSerializer: Send + Sync {
    /// Invokes `run` exactly once while holding the serializer lock.
    fn serialize(&self, run: &mut dyn FnMut());
}

/// A backend-originated wake input drained through
/// [`SessionBackend::take_wake_inputs`].
#[derive(Debug, Clone)]
pub struct WakeInput {
    /// The framed user input to steer, queue, or run as a wake turn.
    pub input: AgentInput,
    /// True when the input is already backed by a persisted session entry (a
    /// `SubagentNotification`): snapshots and steering must not synthesize a
    /// second user message for it.
    pub entry_backed: bool,
    /// True when the backend reserved an advisory wake slot for this input;
    /// the runtime promotes only inputs carrying a reservation.
    pub reserved_slot: bool,
    /// True when the input must join the runtime queue instead of steering
    /// the active turn (host `delivery = "queue"` admission).
    pub queue_only: bool,
}

impl WakeInput {
    /// Non-entry-backed wake input that owns a reserved wake slot.
    pub fn new(input: AgentInput) -> Self {
        Self {
            input,
            entry_backed: false,
            reserved_slot: true,
            queue_only: false,
        }
    }

    /// Wake input already represented by a persisted entry and owning a
    /// reserved wake slot.
    pub fn entry_backed(input: AgentInput) -> Self {
        Self {
            input,
            entry_backed: true,
            reserved_slot: true,
            queue_only: false,
        }
    }

    pub fn with_reserved_slot(mut self, reserved_slot: bool) -> Self {
        self.reserved_slot = reserved_slot;
        self
    }

    /// Marks the input as queue-only so it is never steered into an active
    /// turn; it runs as an ordered follow-up instead.
    pub fn queue_only(mut self) -> Self {
        self.queue_only = true;
        self
    }
}

/// Gate deciding whether a registered method is advertised and dispatched for
/// a connection's capabilities. Hosts can gate custom methods by a named
/// capability or an arbitrary predicate.
#[derive(Clone)]
pub struct MethodGate {
    predicate: Arc<dyn Fn(&BackendCapabilities) -> bool + Send + Sync>,
    description: String,
}

impl MethodGate {
    /// Gates a method on a named host capability. Built-in capability flag
    /// names (`attachments`, `extensions`, `ui_descriptors`, and so on) are
    /// recognized, and any other name checks
    /// [`BackendCapabilities::host_capabilities`].
    pub fn capability(name: impl Into<String>) -> Self {
        let name = name.into();
        let description = format!("capability:{name}");
        let capability = name.clone();
        Self {
            predicate: Arc::new(move |capabilities| capabilities.has_capability(&capability)),
            description,
        }
    }

    /// Gates a method on a host-provided predicate.
    pub fn predicate<F>(predicate: F) -> Self
    where
        F: Fn(&BackendCapabilities) -> bool + Send + Sync + 'static,
    {
        Self {
            predicate: Arc::new(predicate),
            description: "predicate".to_string(),
        }
    }

    /// True when the method is enabled under `capabilities`.
    pub fn allows(&self, capabilities: &BackendCapabilities) -> bool {
        (self.predicate)(capabilities)
    }
}

impl fmt::Debug for MethodGate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("MethodGate")
            .field(&self.description)
            .finish()
    }
}

impl PartialEq for MethodGate {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.predicate, &other.predicate)
    }
}

impl Eq for MethodGate {}

/// Host capabilities declared for one server connection. The app-server uses
/// these flags to decide which features and methods it advertises in
/// `initialize` and whether a method request is accepted. Defaults enable every
/// capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub commands: bool,
    pub extensions: bool,
    pub files_search: bool,
    pub triggers: bool,
    pub boards: bool,
    pub artifact_list: bool,
    pub tasks: bool,
    pub attachments: bool,
    pub steering: bool,
    pub compaction_events: bool,
    pub retry_events: bool,
    pub durable_journal: bool,
    pub ui_descriptors: bool,
    pub ui_rich_documents: bool,
    pub ui_resources: bool,
    pub streaming: bool,
    pub media: Vec<MediaKind>,
    /// Permission mode names accepted by `session/set_permission_mode`.
    pub permission_modes: Vec<String>,
    /// Optional UI descriptors for advertised permission modes.
    pub permission_mode_descriptors: Vec<loom_protocol::PermissionModeDescriptor>,
    /// True when session backends persist remembered approvals.
    pub approval_recorder: bool,
    /// True when the server exposes the authoritative input queue and
    /// `session/dequeue_input`.
    pub input_queue: bool,
    /// Extension host API version reported by `initialize` when extensions are
    /// enabled.
    pub api_version: u32,
    /// Host-defined named capabilities checked by [`MethodGate::capability`].
    pub host_capabilities: BTreeSet<String>,
    /// Host-registered gates for custom (or built-in) methods.
    pub method_gates: BTreeMap<String, MethodGate>,
}

impl Default for BackendCapabilities {
    fn default() -> Self {
        Self {
            commands: true,
            extensions: true,
            files_search: true,
            triggers: true,
            boards: false,
            artifact_list: false,
            tasks: false,
            attachments: true,
            steering: true,
            compaction_events: true,
            retry_events: true,
            durable_journal: true,
            ui_descriptors: true,
            ui_rich_documents: true,
            ui_resources: true,
            streaming: true,
            media: vec![
                MediaKind::Image,
                MediaKind::Audio,
                MediaKind::Video,
                MediaKind::File,
            ],
            permission_modes: PermissionMode::BUILTIN_MODES
                .iter()
                .map(|mode| (*mode).to_string())
                .collect(),
            permission_mode_descriptors: Vec::new(),
            approval_recorder: true,
            input_queue: true,
            api_version: loom_protocol::EXTENSION_API_VERSION,
            host_capabilities: BTreeSet::new(),
            method_gates: BTreeMap::new(),
        }
    }
}

impl BackendCapabilities {
    /// Sets the full list of accepted permission mode names.
    pub fn with_permission_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.permission_modes = modes.into_iter().map(Into::into).collect();
        self
    }

    /// Adds one extra accepted permission mode name when absent.
    pub fn with_permission_mode(mut self, mode: impl Into<String>) -> Self {
        let mode = mode.into();
        if !self.permission_modes.contains(&mode) {
            self.permission_modes.push(mode);
        }
        self
    }

    /// Sets the advertised UI descriptors for permission modes.
    pub fn with_permission_mode_descriptors(
        mut self,
        descriptors: Vec<loom_protocol::PermissionModeDescriptor>,
    ) -> Self {
        self.permission_mode_descriptors = descriptors;
        self
    }

    /// Enables or disables advertising the approval-recorder capability.
    pub fn with_approval_recorder(mut self, supported: bool) -> Self {
        self.approval_recorder = supported;
        self
    }

    /// Sets the advertised extension host API version.
    pub fn with_api_version(mut self, api_version: u32) -> Self {
        self.api_version = api_version;
        self
    }

    /// Enables one host-defined named capability.
    pub fn with_host_capability(mut self, capability: impl Into<String>) -> Self {
        self.host_capabilities.insert(capability.into());
        self
    }

    /// Registers a gate for `method`.
    pub fn with_method_gate(mut self, method: impl Into<String>, gate: MethodGate) -> Self {
        self.method_gates.insert(method.into(), gate);
        self
    }

    /// Registers a named-capability gate for `method`.
    pub fn with_method_capability(
        self,
        method: impl Into<String>,
        capability: impl Into<String>,
    ) -> Self {
        self.with_method_gate(method, MethodGate::capability(capability))
    }

    /// True when the named capability flag or host-defined capability is
    /// enabled.
    pub fn has_capability(&self, name: &str) -> bool {
        match name {
            "commands" => self.commands,
            "extensions" => self.extensions,
            "files_search" => self.files_search,
            "triggers" => self.triggers,
            "boards" => self.boards,
            "artifact_list" => self.artifact_list,
            "tasks" => self.tasks,
            "attachments" => self.attachments,
            "steering" => self.steering,
            "compaction_events" => self.compaction_events,
            "retry_events" => self.retry_events,
            "durable_journal" => self.durable_journal,
            "ui_descriptors" => self.ui_descriptors,
            "ui_rich_documents" => self.ui_rich_documents,
            "ui_resources" => self.ui_resources,
            "streaming" => self.streaming,
            "approval_recorder" => self.approval_recorder,
            "input_queue" => self.input_queue,
            _ => self.host_capabilities.contains(name),
        }
    }

    /// True when `mode` is in the advertised permission mode list.
    /// Resolves a canonical permission mode id or declared alias
    /// (case-insensitive) against [`Self::permission_mode_descriptors`].
    pub fn resolve_permission_mode(
        &self,
        input: &str,
    ) -> Option<&loom_protocol::PermissionModeDescriptor> {
        let needle = input.trim();
        if needle.is_empty() {
            return None;
        }
        self.permission_mode_descriptors
            .iter()
            .find(|desc| desc.matches_input(needle))
    }

    pub fn allows_permission_mode(&self, mode: &str) -> bool {
        !mode.trim().is_empty() && self.permission_modes.iter().any(|item| item == mode)
    }

    /// Extension custom UI documents and descriptor slots are both part of the
    /// host's extension UI surface.
    pub fn extension_ui_enabled(&self) -> bool {
        self.extensions && self.ui_descriptors
    }

    /// Whether `method` is enabled under these capabilities. Feature switches
    /// without a dedicated request method (media, compaction/retry events, UI
    /// documents) are reflected in `initialize` capabilities and prompt
    /// validation. Method-specific host gates are evaluated after the
    /// built-in feature switches.
    pub fn supports_method(&self, method: &str) -> bool {
        let enabled = match method {
            methods::COMMAND_LIST | methods::COMMAND_RUN | methods::COMMAND_COMPLETE => {
                self.commands
            }
            methods::SESSION_DEQUEUE_INPUT => self.input_queue,
            methods::EXTENSION_LIST | methods::EXTENSION_RELOAD => self.extensions,
            methods::EXTENSION_UI_RESOLVE => self.extension_ui_enabled(),
            methods::EXTENSION_UI_RESOURCE_MESSAGE => {
                self.extension_ui_enabled() && self.ui_rich_documents && self.ui_resources
            }
            methods::FILES_SEARCH | methods::FILES_SEARCH_CANCEL => self.files_search,
            methods::TRIGGER_LIST => self.triggers,
            methods::BOARD_LIST
            | methods::BOARD_READ
            | methods::BOARD_POST
            | methods::BOARD_MARK_READ => self.boards,
            methods::ARTIFACT_LIST => self.artifact_list,
            methods::TASK_LIST
            | methods::TASK_READ_OUTPUT
            | methods::TASK_STOP
            | methods::TASK_SEND_INPUT => self.tasks,
            methods::ATTACHMENT_BEGIN
            | methods::ATTACHMENT_CHUNK
            | methods::ATTACHMENT_COMMIT
            | methods::ATTACHMENT_ABORT
            | methods::ARTIFACT_READ => self.attachments,
            _ if method.starts_with("ext/") => self.extensions,
            _ => true,
        };
        if !enabled {
            return false;
        }
        match self.method_gates.get(method) {
            Some(gate) => gate.allows(self),
            None => true,
        }
    }
}

/// Parameters for constructing or resuming a backend. `session_id: None`
/// creates a new session; `Some` resumes an existing one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendRequest {
    pub session_id: Option<String>,
    pub model: Option<String>,
    /// Optional workspace directory requested by the client.
    pub cwd: Option<String>,
    /// Optional host-defined session profile requested when creating a session.
    pub profile: Option<String>,
    /// Host capabilities configured on the connection that opened the backend.
    pub capabilities: BackendCapabilities,
}

impl BackendRequest {
    /// Sets the optional host-defined session profile name.
    pub fn with_profile(mut self, profile: Option<String>) -> Self {
        self.profile = profile;
        self
    }
}

pub type ExtensionContentDrainer = Arc<dyn Fn() -> Vec<(String, loom_core::Message)> + Send + Sync>;

pub type ContextEventDrainer = Arc<dyn Fn() -> Vec<loom_protocol::SessionEvent> + Send + Sync>;

pub type BackendFactory =
    Arc<dyn Fn(BackendRequest) -> Result<Box<dyn SessionBackend>, LoomError> + Send + Sync>;

/// Asynchronous factory constructing or resuming a [`SessionBackend`].
pub type AsyncBackendFactory = Arc<
    dyn Fn(
            BackendRequest,
        )
            -> futures::future::BoxFuture<'static, Result<Box<dyn SessionBackend>, LoomError>>
        + Send
        + Sync,
>;

/// Adapts a synchronous [`BackendFactory`] to [`AsyncBackendFactory`].
pub fn sync_backend_factory(factory: BackendFactory) -> AsyncBackendFactory {
    Arc::new(move |request| {
        let result = (factory)(request);
        Box::pin(async move { result })
    })
}

/// Result of a manual compaction call, carrying optional pre-compaction token
/// estimate and summary text for protocol `CompactionEnd` events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactReport {
    pub compacted: bool,
    pub tokens_before: Option<u64>,
    pub summary: Option<String>,
}

/// Host session driven by the app-server. One backend owns one session; the
/// server serializes turns through `run_turn` and owns persistence of
/// interactions via the provided store.
#[async_trait]
pub trait SessionBackend: Send {
    fn session_id(&self) -> String;
    fn model(&self) -> Option<String>;
    /// Active provider paired with [`Self::model`], when known.
    fn provider(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn SessionStore>;
    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>);

    /// Installs the broker used for user-input interactions (for example an
    /// `ask_user` tool). Backends without interactive input can ignore it.
    fn set_user_input_broker(&mut self, _broker: Option<Arc<dyn UserInputBroker>>) {}

    /// Installs the broker for extension custom UI documents. Backends without
    /// extension UI can ignore it.
    fn set_extension_ui_broker(&mut self, _broker: Option<Arc<dyn ExtensionUiBroker>>) {}

    /// Installs the callback a backend invokes whenever it has queued wake
    /// inputs ready for [`Self::take_wake_inputs`]. The callback may be called
    /// from any thread or task and must not block or hold locks the runtime
    /// needs; backends without background wake work can ignore it.
    fn set_wake_notifier(&mut self, _notifier: Arc<dyn Fn() + Send + Sync>) {}

    /// Installs the sink a backend invokes with `(child_session_id, event)`
    /// pairs for child/subagent sessions it runs. The server forwards each
    /// event as a `session/event` notification carrying the child session id
    /// without registering a runtime or journaling it. Backends without child
    /// sessions can ignore it.
    fn set_child_event_sink(&mut self, _sink: Arc<dyn Fn(String, AgentEvent) + Send + Sync>) {}

    /// Installs the serializer the backend runs around each persisted child
    /// event and its sink emission. Backends with child sessions call
    /// [`ChildEventSerializer::serialize`] so `session/history` observes a
    /// child message and its forwarded-event cursor together or not at all.
    fn set_child_event_serializer(&mut self, _serializer: Arc<dyn ChildEventSerializer>) {}

    /// Drains backend-originated wake inputs (framed user-role notification
    /// inputs) that should start, steer, or follow an active turn without an
    /// incoming `session/prompt`. Called by the runtime after a wake
    /// notification.
    fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
        Vec::new()
    }

    /// Receives the runtime's shared flag reporting whether queued user input
    /// (follow-ups or pending steers) is waiting. Backends use it when gating
    /// extension-initiated input admission.
    fn set_user_input_pending_flag(&mut self, _flag: Arc<AtomicBool>) {}

    /// Drains extension state changes appended since the previous call so the
    /// runtime can emit replayable `extension_state` events in seq order.
    fn take_extension_state_updates(&mut self) -> Vec<ExtensionStateSnapshot> {
        Vec::new()
    }

    /// Drains client-visible extension content entries (`user_only` / `both`)
    /// appended since the previous call as `(message_id, message)` pairs so
    /// subscribed clients receive live `message_start`/`message_end` events.
    fn take_extension_content_updates(&mut self) -> Vec<(String, loom_core::Message)> {
        Vec::new()
    }

    /// Optional lock-free handle allowing snapshot paths to drain queued
    /// client-visible extension content updates while a turn holds the backend
    /// lock so existing subscribers receive them live before a snapshot covers
    /// them.
    fn extension_content_drainer(&self) -> Option<ExtensionContentDrainer> {
        None
    }

    /// Drains durable context observability events (epoch switches and cache
    /// miss diagnostics) queued since the last drain.
    fn take_context_events(&mut self) -> Vec<loom_protocol::SessionEvent> {
        Vec::new()
    }

    /// Optional lock-free drainer for context observability events emitted
    /// while a turn holds the backend lock.
    fn context_event_drainer(&self) -> Option<ContextEventDrainer> {
        None
    }

    /// Current declarative UI descriptors and structured render descriptors
    /// for the active branch. Hosts that do not publish descriptors return
    /// empty lists.
    fn client_ui_state(&self) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
        (Vec::new(), Vec::new())
    }

    /// Drains a full descriptor replacement when descriptor state changed.
    /// The runtime validates, filters by client capabilities, stores the
    /// replacement for snapshots, and emits a replayable `ui_descriptors`
    /// event.
    fn take_ui_descriptor_updates(
        &mut self,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        None
    }

    /// Declared optional `ui://` resources for the active session. Clients
    /// without rich UI resource support receive only plain-text fallbacks.
    fn ui_resources(&self) -> Vec<UiResourceDeclaration> {
        Vec::new()
    }

    /// Handles a validated client-originated `ui://` resource message that was
    /// not handled by `call_extension_rpc`. Returns `(delivered, response)`.
    async fn handle_ui_resource_message(
        &mut self,
        _uri: &str,
        _message: loom_protocol::ui_descriptors::UiResourceMessage,
    ) -> Result<
        (
            bool,
            Option<loom_protocol::ui_descriptors::UiResourceMessage>,
        ),
        LoomError,
    > {
        Ok((false, None))
    }

    /// UI themes advertised by the session for snapshots and `themes_changed`
    /// events.
    fn themes(&self) -> Vec<loom_protocol::results::ThemeDescriptor> {
        Vec::new()
    }

    /// Current structured diagnostics (for example MCP or runtime issues) for
    /// snapshots and live `diagnostic` events.
    fn diagnostics(&self) -> Vec<loom_protocol::DiagnosticEntry> {
        Vec::new()
    }

    /// Called when the runtime becomes truly idle: no active turn, no queued
    /// follow-up, not compacting, and not closed. Backends dispatch extension
    /// `agent_settled` handlers here and may admit wake inputs through
    /// [`Self::take_wake_inputs`].
    async fn notify_settled(&mut self, _reason: Option<AgentEndReason>, _error: Option<LoomError>) {
    }

    fn steering_handle(&self) -> Box<dyn SteerSink>;

    /// Re-open steering acceptance for an upcoming turn and return its sink.
    /// Called before flushing steers buffered while the turn was starting so
    /// a `Closed` state from the previous turn never rejects Turn 2+ steers.
    fn prepare_turn_steering(&mut self) -> Box<dyn SteerSink> {
        self.steering_handle()
    }

    /// Closes steering acceptance and drains any accepted-but-undelivered user
    /// steers from the current or just-finished turn in arrival order.
    fn drain_undelivered_steers(&mut self) -> Vec<AgentInput> {
        Vec::new()
    }

    // The explicit `for<'a>` binder is required: `async_trait` hoists elided
    // lifetimes into method generics otherwise, producing a fixed-lifetime
    // callback that implementations cannot invoke with stack-local events.
    async fn run_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError>;

    /// Variant of [`Self::run_turn`] forwarding authoritative
    /// [`AgentEventEnvelope`] values carrying the core loop's exact
    /// `(ExecutionRef, ExecutionFrame)`.
    async fn run_turn_envelopes(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut (dyn for<'a> FnMut(&'a AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut adapt = |event: &AgentEvent| {
            on_envelope(&AgentEventEnvelope {
                execution: ExecutionRef::default(),
                frame: ExecutionFrame::Invocation,
                event: event.clone(),
            });
        };
        self.run_turn(input, cancel, &mut adapt).await
    }

    /// Runs a turn initiated by a backend wake input rather than an external
    /// prompt. Backends override this when persistence or projection of the
    /// wake input differs from a prompt; the default falls back to
    /// [`Self::run_turn`].
    async fn run_wake_turn(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.run_turn(input, cancel, on_event).await
    }

    /// Variant of [`Self::run_wake_turn`] forwarding authoritative
    /// [`AgentEventEnvelope`] values.
    async fn run_wake_turn_envelopes(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_envelope: &mut (dyn for<'a> FnMut(&'a AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut adapt = |event: &AgentEvent| {
            on_envelope(&AgentEventEnvelope {
                execution: ExecutionRef::default(),
                frame: ExecutionFrame::Invocation,
                event: event.clone(),
            });
        };
        self.run_wake_turn(input, cancel, &mut adapt).await
    }

    /// Resolve and resume a durable `EntryKind::SuspensionRecord` interaction.
    ///
    /// When `on_prepared` is supplied, it is invoked once synchronous
    /// validation and `SuspensionResolved` commit succeed (before the resumed
    /// tool call and continuation turn run).
    async fn resume_suspension(
        &mut self,
        _interaction_id: &str,
        _resolution: InteractionResolution,
        _cancel: CancellationToken,
        on_prepared: Option<tokio::sync::oneshot::Sender<Result<(), LoomError>>>,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let error = LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support durable suspension resume",
        );
        if let Some(tx) = on_prepared {
            let _ = tx.send(Err(error.clone()));
        }
        Err(error)
    }

    /// Variant of [`Self::resume_suspension`] forwarding authoritative
    /// [`AgentEventEnvelope`] values.
    async fn resume_suspension_envelopes(
        &mut self,
        interaction_id: &str,
        resolution: InteractionResolution,
        cancel: CancellationToken,
        on_prepared: Option<tokio::sync::oneshot::Sender<Result<(), LoomError>>>,
        on_envelope: &mut (dyn for<'a> FnMut(&'a AgentEventEnvelope) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut adapt = |event: &AgentEvent| {
            on_envelope(&AgentEventEnvelope {
                execution: ExecutionRef::default(),
                frame: ExecutionFrame::Invocation,
                event: event.clone(),
            });
        };
        self.resume_suspension(interaction_id, resolution, cancel, on_prepared, &mut adapt)
            .await
    }

    async fn compact(&mut self, cancel: CancellationToken) -> Result<bool, LoomError>;

    /// Manual compaction with optional caller-supplied instructions. Defaults
    /// to calling [`Self::compact`] with pre-compaction `context_usage()` as
    /// `tokens_before`.
    async fn compact_with_options(
        &mut self,
        _instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<CompactReport, LoomError> {
        let tokens_before = self.context_usage().map(|usage| usage.prompt_tokens);
        let compacted = self.compact(cancel).await?;
        Ok(CompactReport {
            compacted,
            tokens_before,
            summary: None,
        })
    }

    /// Switch the session's active model. Backends that cannot switch models
    /// keep the default error.
    async fn set_model(&mut self, _model: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support model selection",
        ))
    }

    /// Switch the session's active model, optionally pinned to `provider` to
    /// disambiguate identical model ids across providers. Defaults to
    /// [`Self::set_model`] when `provider` is `None` and fails closed when an
    /// explicit provider is unsupported.
    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        match provider {
            None => self.set_model(model).await,
            Some(_) => Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "backend does not support explicit provider selection",
            )),
        }
    }

    /// Switch the session's permission mode.
    async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support permission modes",
        ))
    }

    /// Move the session leaf to `from_entry_id` (or fork at the current leaf
    /// when `None`).
    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support fork",
        ))
    }

    /// Fork the session with an optional host-defined profile name. Defaults
    /// to [`Self::fork`].
    async fn fork_with_profile(
        &mut self,
        from_entry_id: Option<String>,
        _profile: Option<String>,
    ) -> Result<(), LoomError> {
        self.fork(from_entry_id).await
    }

    /// Move the active leaf to `entry_id` append-only, optionally generating a
    /// branch summary for the abandoned branch. Returns the generated summary
    /// text when one was appended. Unknown targets must fail with
    /// [`ErrorKind::InvalidRequest`].
    async fn switch_leaf(
        &mut self,
        _entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support leaf switching",
        ))
    }

    /// Models selectable through `session/set_model` for this backend.
    fn models(&self) -> Vec<ModelSummary> {
        Vec::new()
    }

    /// Commands, skill triggers, and prompt templates exposed by the session
    /// for `command/list`.
    async fn list_commands(&mut self, _session_id: &str) -> Result<Vec<CommandInfo>, LoomError> {
        Ok(Vec::new())
    }

    /// Runs a command for `command/run`. Backends report an unknown command as
    /// [`ErrorKind::NotFound`] and malformed input as
    /// [`ErrorKind::InvalidRequest`].
    async fn run_command(
        &mut self,
        _session_id: &str,
        name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown command: {name}"),
        ))
    }

    /// Runs a command with a cancellation token signalled on disconnect or
    /// `session/cancel`. Defaults to [`Self::run_command`].
    async fn run_command_cancellable(
        &mut self,
        session_id: &str,
        name: &str,
        arguments: &str,
        _cancel: CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        self.run_command(session_id, name, arguments).await
    }

    /// Returns `true` once when the session's available command list changed
    /// since the previous call, signalling the server to refresh cached
    /// commands and emit a transient `commands_changed` notification.
    fn take_commands_changed(&mut self) -> bool {
        false
    }

    /// Loaded extensions for `extension/list`, with the host's reload
    /// generation. The default returns an empty listing.
    async fn list_extensions(
        &mut self,
        _session_id: &str,
    ) -> Result<(u64, Vec<ExtensionInfo>), LoomError> {
        Ok((0, Vec::new()))
    }

    /// Reload host extensions (for example after script file changes). Returns
    /// `true` when a new extension generation was published. Hosts may call
    /// this before mutating operations such as `command/run`.
    fn reload_extensions(&mut self) -> bool {
        false
    }

    /// Fallible extension reload surfaced by `extension/reload`. Defaults to
    /// delegating to [`Self::reload_extensions`] so backends without fallible
    /// reload validation continue to work unchanged.
    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        Ok(self.reload_extensions())
    }

    /// Reload session resources (disk roots, verified packages, and active
    /// extension resource contributions/hooks) without requiring an extension
    /// host.
    async fn reload_resources(
        &mut self,
        _session_id: &str,
    ) -> Result<ResourceReloadResult, LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support resource reload",
        ))
    }

    /// Resource discovery, collision, trust-skip, and metadata truncation
    /// diagnostics exposed on `command/list` and `extension/reload`.
    fn resource_diagnostics(&self) -> Vec<ResourceDiagnosticInfo> {
        Vec::new()
    }

    /// Aggregate usage included in session snapshots when available. Called at
    /// runtime creation and after each completed turn.
    fn usage_summary(&self) -> Option<SessionUsageSummary> {
        None
    }

    /// Current session metadata for snapshots and `state_changed` events.
    fn session_info(&self) -> SessionInfo {
        let mut info = SessionInfo::default();
        info.model = self.model();
        info.provider = self.provider();
        info
    }

    fn context_window(&self) -> Option<u64> {
        None
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        None
    }

    async fn set_thinking_level(&mut self, _level: &str) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "backend does not support thinking levels",
        ))
    }

    fn approval_recorder(&self) -> Option<Arc<dyn ApprovalRecorder>> {
        None
    }

    /// Optional extension lifecycle, state, and namespaced RPC facet.
    fn extension_facet(&self) -> Option<&dyn crate::facets::ExtensionFacet> {
        None
    }

    /// Mutable access to the optional extension facet.
    fn extension_facet_mut(&mut self) -> Option<&mut dyn crate::facets::ExtensionFacet> {
        None
    }

    /// Optional slash-command listing and execution facet.
    fn command_facet(&self) -> Option<&dyn crate::facets::CommandFacet> {
        None
    }

    /// Mutable access to the optional slash-command facet.
    fn command_facet_mut(&mut self) -> Option<&mut dyn crate::facets::CommandFacet> {
        None
    }

    /// Optional extension UI broker, descriptor, and resource facet.
    fn ui_facet(&self) -> Option<&dyn crate::facets::UiFacet> {
        None
    }

    /// Optional session control facet (model, permission mode, thinking, branching).
    fn control_facet(&self) -> Option<&dyn crate::facets::ControlFacet> {
        None
    }

    /// True when the backend itself has no internal background work keeping the
    /// session busy. Backends override this to suppress `agent_settled` while
    /// background work (such as subagents) is still active.
    fn is_session_idle(&self) -> bool {
        true
    }

    /// Active detached background work counts `(background_tasks, subagents)`
    /// reported in snapshots.
    fn active_work(&self) -> (usize, usize) {
        (0, 0)
    }

    /// Subsession descriptor when this backend represents a child session.
    fn subsession_descriptor(&self) -> Option<SubsessionDescriptor> {
        None
    }

    /// Live or tracked child subsession descriptors owned by this session.
    fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
        Vec::new()
    }

    /// True when this session has been permanently killed and is read-only.
    fn is_killed(&self) -> bool {
        false
    }

    /// Optional reason describing why this session is paused.
    fn pause_reason(&self) -> Option<String> {
        None
    }

    /// True when this backend represents a narrowed child session whose
    /// `approved_always` resolutions must never persist to a global recorder.
    fn is_narrowed_child(&self) -> bool {
        false
    }

    /// Optional lock-free handle allowing `session/set_model` while a turn
    /// holds the backend lock or while the session is paused.
    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        None
    }

    /// Optional lock-free handle allowing `session/set_permission_mode` while
    /// a turn or approval holds the backend lock.
    fn permission_mode_switch_handle(
        &self,
    ) -> Option<Arc<dyn crate::permission_control::PermissionModeSwitchHandle>> {
        None
    }

    /// Optional lock-free handle allowing `command/complete` while a turn
    /// holds the backend lock.
    fn command_completer(&self) -> Option<Arc<dyn CommandCompleter>> {
        None
    }

    /// Optional lock-free handle allowing `session/prompt` and `session/cancel`
    /// to route directly to parent-hosted child subsessions without creating
    /// standalone child runtimes or blocking on the parent backend lock.
    fn subsession_control(&self) -> Option<Arc<dyn SubsessionControl>> {
        None
    }

    /// Optional lock-free handle allowing `task/*` RPCs and snapshots to
    /// inspect and control detached background tasks without blocking on the
    /// backend lock.
    fn task_control(&self) -> Option<Arc<dyn crate::TaskControl>> {
        None
    }

    /// Lists live and retained detached background tasks for this session.
    fn list_tasks(&self) -> Vec<loom_protocol::tasks::TaskDescriptor> {
        self.task_control()
            .map_or_else(Vec::new, |control| control.list_tasks())
    }

    /// Installs a callback invoked synchronously whenever a detached background
    /// task starts, updates, or reaches a terminal state.
    fn set_task_event_sink(&mut self, _sink: crate::TaskEventSink) {}

    /// Lists host-supplied trigger/mention completion groups for `trigger/list`.
    fn list_triggers(&self, _prefix: Option<&str>, _query: Option<&str>) -> Vec<TriggerGroup> {
        Vec::new()
    }

    /// Dispatches a dynamic namespaced extension RPC (`ext/<id>/<method>`).
    /// Backends without extension RPC support return a `method_not_found` error.
    async fn call_extension_rpc(
        &mut self,
        method: &str,
        _params: serde_json::Value,
    ) -> Result<serde_json::Value, LoomError> {
        Err(crate::facets::method_not_found_error(method))
    }

    /// Gracefully shuts down host resources owned by this backend before the
    /// runtime releases it. Implementations should be idempotent.
    async fn shutdown(&mut self) {}
}
