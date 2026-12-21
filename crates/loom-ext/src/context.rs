//! Session entry sink, generation clock, and per-extension context.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use std::collections::BTreeMap;

use loom_core::{ContentBlock, ErrorKind, LoomError, Message, MessageProvenance, ToolResult};
use serde_json::Value;

use crate::api::ExtensionId;
use crate::bus::BusSink;
use crate::cache::{CacheSink, EphemeralStore};
use crate::capability::{
    CapabilityGrant, MODEL_CALL, SESSION_READ, SESSION_WRITE, STATE_WRITE, TOOL_EXECUTE,
    TURN_REQUEST, UI_REQUEST, UI_RESOURCE,
};
use crate::event::Generation;
use crate::lifecycle::SessionControlSink;
use crate::nested_tool::{
    ActiveToolCall, NestedToolExecutor, NestedToolOptions, NestedToolRequest,
};
use crate::runtime::{
    ExecutionScope, ExtensionContentVisibility, ExtensionReadEntry, ExtensionStateStatus,
    ModelCompleteRequest, ModelJobSink, RuntimeInputRequest, RuntimeInputSink, SessionBookmarkInfo,
};
use crate::ui::{
    ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDocument,
};
use crate::ui_descriptors::{
    UiDescriptor, UiDescriptorSink, UiRenderDescriptor, UiRenderKind, validate_render_custom_type,
    validate_ui_descriptor, validate_ui_descriptor_id, validate_ui_render_descriptor,
};

/// Host sink for entries appended by extensions. Persistence lives outside
/// this crate; implementations attach a namespace to the session log.
///
/// `append_entry` is the legacy required method. Hosts that support
/// extension-attributed custom/state entries, scoped reads, and session
/// message snapshots override the defaulted methods; the defaults either
/// delegate to `append_entry` or fail closed with a config error.
pub trait EntrySink: Send + Sync {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError>;

    fn append_extension_entry(
        &self,
        _extension: &str,
        namespace: &str,
        data: Value,
    ) -> Result<String, LoomError> {
        self.append_entry(namespace, data)
    }

    fn append_state(
        &self,
        _extension: &str,
        _key: &str,
        _value: Value,
        _status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "extension state entries are not supported by this entry sink",
        ))
    }

    fn read_entries(
        &self,
        _extension: &str,
        _namespace: Option<&str>,
        _after: Option<&str>,
    ) -> Result<Vec<ExtensionReadEntry>, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "extension session reads are not supported by this entry sink",
        ))
    }

    fn session_messages(&self, _extension: &str) -> Result<Vec<Message>, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "session message reads are not supported by this entry sink",
        ))
    }

    fn append_extension_content(
        &self,
        _extension: &str,
        _custom_type: &str,
        _visibility: ExtensionContentVisibility,
        _provenance: MessageProvenance,
        _content: Vec<ContentBlock>,
    ) -> Result<String, LoomError> {
        Err(unsupported_sink("extension content entries"))
    }

    fn set_session_name(&self, _extension: &str, _name: &str) -> Result<String, LoomError> {
        Err(unsupported_sink("session name updates"))
    }

    fn clear_session_name(&self, _extension: &str) -> Result<String, LoomError> {
        Err(unsupported_sink("session name updates"))
    }

    fn add_session_label(&self, _extension: &str, _label: &str) -> Result<String, LoomError> {
        Err(unsupported_sink("session label updates"))
    }

    fn remove_session_label(&self, _extension: &str, _label: &str) -> Result<String, LoomError> {
        Err(unsupported_sink("session label updates"))
    }

    fn set_session_bookmark(
        &self,
        _extension: &str,
        _entry_id: &str,
        _label: Option<&str>,
    ) -> Result<String, LoomError> {
        Err(unsupported_sink("session bookmark updates"))
    }

    fn remove_session_bookmark(
        &self,
        _extension: &str,
        _entry_id: &str,
    ) -> Result<String, LoomError> {
        Err(unsupported_sink("session bookmark updates"))
    }

    fn append_session_metadata(
        &self,
        _extension: &str,
        _namespace: &str,
        _key: &str,
        _value: Value,
    ) -> Result<String, LoomError> {
        Err(unsupported_sink("session metadata updates"))
    }

    fn remove_session_metadata(
        &self,
        _extension: &str,
        _namespace: &str,
        _key: &str,
    ) -> Result<String, LoomError> {
        Err(unsupported_sink("session metadata updates"))
    }

    fn read_session_name(&self, _extension: &str) -> Result<Option<String>, LoomError> {
        Err(unsupported_sink("session name reads"))
    }

    fn read_session_labels(&self, _extension: &str) -> Result<Vec<String>, LoomError> {
        Err(unsupported_sink("session label reads"))
    }

    fn read_session_bookmarks(
        &self,
        _extension: &str,
    ) -> Result<Vec<SessionBookmarkInfo>, LoomError> {
        Err(unsupported_sink("session bookmark reads"))
    }

    fn read_session_metadata(
        &self,
        _extension: &str,
        _namespace: &str,
    ) -> Result<BTreeMap<String, Value>, LoomError> {
        Err(unsupported_sink("session metadata reads"))
    }
}

fn unsupported_sink(what: &str) -> LoomError {
    LoomError::new(
        ErrorKind::Config,
        format!("{what} are not supported by this entry sink"),
    )
}

/// Builds the stale write error; the message contains the required
/// `stale extension generation` phrase for hosts and tests.
pub(crate) fn stale_generation_error(
    extension_id: Option<&ExtensionId>,
    generation: Generation,
    active: Generation,
) -> LoomError {
    let subject = match extension_id {
        Some(id) => format!("extension `{id}`"),
        None => "handle".to_string(),
    };
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!(
            "stale extension generation: {subject} is at generation {generation}, active generation is {active}"
        ),
    )
}

#[derive(Debug, Clone, Copy)]
struct ClockState {
    published: u64,
    active: u64,
}

/// Tracks published and active extension generations.
///
/// Beginning a new generation makes it active so setup-time `append_entry`
/// calls pass the stale guard while the previous generation's writes fail.
/// Publishing promotes the active generation to published; dropping an
/// unfinished builder restores the previous active generation.
#[derive(Debug)]
pub struct GenerationClock {
    state: Mutex<ClockState>,
}

impl GenerationClock {
    pub fn new(generation: Generation) -> Self {
        let value = generation.get();
        Self {
            state: Mutex::new(ClockState {
                published: value,
                active: value,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ClockState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn published(&self) -> Generation {
        Generation::new(self.lock().published)
    }

    pub fn active(&self) -> Generation {
        Generation::new(self.lock().active)
    }

    pub fn is_active(&self, generation: Generation) -> bool {
        self.lock().active == generation.get()
    }

    pub fn begin_generation(&self) -> Generation {
        let mut state = self.lock();
        let next = state.published.max(state.active) + 1;
        state.active = next;
        Generation::new(next)
    }

    pub fn confirm_publish(&self, generation: Generation) -> Result<(), LoomError> {
        let mut state = self.lock();
        if state.active != generation.get() || generation.get() <= state.published {
            return Err(stale_generation_error(
                None,
                generation,
                Generation::new(state.active),
            ));
        }
        state.published = generation.get();
        Ok(())
    }

    pub fn abandon_generation(&self, generation: Generation) {
        let mut state = self.lock();
        if state.active == generation.get() {
            state.active = state.published;
        }
    }
}

/// Context handed to extension event handlers, lifecycle callbacks, and
/// commands. Carries the generation, identity, and capability grant of the
/// extension instance that registered the callback.
#[derive(Clone)]
pub struct ExtensionContext {
    extension_id: ExtensionId,
    generation: Generation,
    capabilities: CapabilityGrant,
    clock: Arc<GenerationClock>,
    entry_sink: Option<Arc<dyn EntrySink>>,
    ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    ui_descriptor_sink: Option<Arc<dyn UiDescriptorSink>>,
    input_sink: Option<Arc<dyn RuntimeInputSink>>,
    model_job_sink: Option<Arc<dyn ModelJobSink>>,
    session_control_sink: Option<Arc<dyn SessionControlSink>>,
    bus_sink: Option<Arc<dyn BusSink>>,
    cache_sink: Option<Arc<dyn CacheSink>>,
    ephemeral_store: Option<EphemeralStore>,
    config: Option<Value>,
    scope: Option<ExecutionScope>,
    nested_tool_executor: Option<Arc<dyn NestedToolExecutor>>,
    active_tool_call: Option<ActiveToolCall>,
    cancel_token: Option<loom_core::cancellation::CancellationToken>,
}

impl ExtensionContext {
    pub fn new(
        extension_id: ExtensionId,
        generation: Generation,
        capabilities: CapabilityGrant,
        clock: Arc<GenerationClock>,
    ) -> Self {
        Self {
            extension_id,
            generation,
            capabilities,
            clock,
            entry_sink: None,
            ui_broker: None,
            ui_descriptor_sink: None,
            input_sink: None,
            model_job_sink: None,
            session_control_sink: None,
            bus_sink: None,
            cache_sink: None,
            ephemeral_store: None,
            config: None,
            scope: None,
            nested_tool_executor: None,
            active_tool_call: None,
            cancel_token: None,
        }
    }

    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtensionUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn with_ui_descriptor_sink(mut self, sink: Arc<dyn UiDescriptorSink>) -> Self {
        self.ui_descriptor_sink = Some(sink);
        self
    }

    pub fn with_input_sink(mut self, sink: Arc<dyn RuntimeInputSink>) -> Self {
        self.input_sink = Some(sink);
        self
    }

    pub fn with_model_job_sink(mut self, sink: Arc<dyn ModelJobSink>) -> Self {
        self.model_job_sink = Some(sink);
        self
    }

    pub fn with_session_control_sink(mut self, sink: Arc<dyn SessionControlSink>) -> Self {
        self.session_control_sink = Some(sink);
        self
    }

    pub fn with_bus_sink(mut self, sink: Arc<dyn BusSink>) -> Self {
        self.bus_sink = Some(sink);
        self
    }

    pub fn with_cache_sink(mut self, sink: Arc<dyn CacheSink>) -> Self {
        self.cache_sink = Some(sink);
        self
    }

    pub fn with_ephemeral_store(mut self, store: EphemeralStore) -> Self {
        self.ephemeral_store = Some(store);
        self
    }

    pub fn with_config(mut self, config: Value) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_scope(mut self, scope: ExecutionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_nested_tool_executor(mut self, executor: Arc<dyn NestedToolExecutor>) -> Self {
        self.nested_tool_executor = Some(executor);
        self
    }

    pub fn with_active_tool_call(
        mut self,
        call_id: impl Into<String>,
        depth: usize,
        cancel: loom_core::cancellation::CancellationToken,
    ) -> Self {
        self.active_tool_call = Some(ActiveToolCall {
            call_id: call_id.into(),
            depth,
            cancel,
        });
        self
    }

    /// Attaches the caller's cancellation token so long-running command
    /// handlers can stop promptly when the session or request is cancelled.
    pub fn with_cancel_token(mut self, cancel: loom_core::cancellation::CancellationToken) -> Self {
        self.cancel_token = Some(cancel);
        self
    }

    /// Clone this context with a replaced execution scope, preserving identity,
    /// capabilities, generation, sinks, and config.
    pub fn scoped(&self, scope: ExecutionScope) -> ExtensionContext {
        let mut context = self.clone();
        context.scope = Some(scope);
        context
    }

    pub fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn capabilities(&self) -> &CapabilityGrant {
        &self.capabilities
    }

    pub fn require_capability(&self, token: &str) -> Result<(), LoomError> {
        self.capabilities.require(token)
    }

    pub fn is_current(&self) -> bool {
        self.clock.is_active(self.generation)
    }

    /// Rejects writes and operations from a generation that is no longer
    /// active.
    pub fn ensure_current(&self) -> Result<(), LoomError> {
        if self.is_current() {
            Ok(())
        } else {
            Err(stale_generation_error(
                Some(&self.extension_id),
                self.generation,
                self.clock.active(),
            ))
        }
    }

    pub fn entry_sink(&self) -> Option<Arc<dyn EntrySink>> {
        self.entry_sink.clone()
    }

    pub fn ui_broker(&self) -> Option<Arc<dyn ExtensionUiBroker>> {
        self.ui_broker.clone()
    }

    pub fn ui_descriptor_sink(&self) -> Option<Arc<dyn UiDescriptorSink>> {
        self.ui_descriptor_sink.clone()
    }

    pub fn input_sink(&self) -> Option<Arc<dyn RuntimeInputSink>> {
        self.input_sink.clone()
    }

    pub fn model_job_sink(&self) -> Option<Arc<dyn ModelJobSink>> {
        self.model_job_sink.clone()
    }

    pub fn session_control_sink(&self) -> Option<Arc<dyn SessionControlSink>> {
        self.session_control_sink.clone()
    }

    pub fn bus_sink(&self) -> Option<Arc<dyn BusSink>> {
        self.bus_sink.clone()
    }

    pub fn cache_sink(&self) -> Option<Arc<dyn CacheSink>> {
        self.cache_sink.clone()
    }

    pub fn ephemeral_store(&self) -> Option<EphemeralStore> {
        self.ephemeral_store.clone()
    }

    pub fn config(&self) -> Option<&Value> {
        self.config.as_ref()
    }

    pub fn scope(&self) -> Option<&ExecutionScope> {
        self.scope.as_ref()
    }

    pub fn nested_tool_executor(&self) -> Option<Arc<dyn NestedToolExecutor>> {
        self.nested_tool_executor.clone()
    }

    pub fn active_tool_call(&self) -> Option<&ActiveToolCall> {
        self.active_tool_call.as_ref()
    }

    pub fn cancel_token(&self) -> Option<&loom_core::cancellation::CancellationToken> {
        self.cancel_token.as_ref()
    }

    fn nested_tool_executor_required(&self) -> Result<Arc<dyn NestedToolExecutor>, LoomError> {
        self.nested_tool_executor.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no nested tool executor",
                    self.extension_id
                ),
            )
        })
    }

    /// Executes one tool through the host nested-tool path. Fails closed when
    /// the grant lacks `tool:execute`, the generation is stale, the name is
    /// empty, or the host has not attached an executor.
    pub async fn execute_tool(
        &self,
        tool_name: &str,
        arguments: Value,
        options: Option<NestedToolOptions>,
    ) -> Result<ToolResult, LoomError> {
        self.capabilities.require(TOOL_EXECUTE)?;
        self.ensure_current()?;
        if tool_name.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "nested tool name must not be empty",
            ));
        }
        let executor = self.nested_tool_executor_required()?;
        let active = self.active_tool_call.as_ref();
        let parent_call_id = options
            .and_then(|options| options.parent)
            .or_else(|| active.map(|active| active.call_id.clone()));
        let depth = active.map_or(1, |active| active.depth.saturating_add(1));
        let cancel = active
            .map(|active| active.cancel.child_token())
            .unwrap_or_default();
        executor
            .execute_tool(
                self.extension_id.as_str(),
                self.generation,
                NestedToolRequest {
                    tool_name: tool_name.to_string(),
                    arguments,
                    parent_call_id,
                    depth,
                    cancel,
                },
            )
            .await
    }

    fn entry_sink_required(&self) -> Result<Arc<dyn EntrySink>, LoomError> {
        self.entry_sink.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no session entry sink",
                    self.extension_id
                ),
            )
        })
    }

    fn input_sink_required(&self) -> Result<Arc<dyn RuntimeInputSink>, LoomError> {
        self.input_sink.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no runtime input sink",
                    self.extension_id
                ),
            )
        })
    }

    fn model_job_sink_required(&self) -> Result<Arc<dyn ModelJobSink>, LoomError> {
        self.model_job_sink.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no model job sink", self.extension_id),
            )
        })
    }

    fn authorize_ui(&self) -> Result<(), LoomError> {
        self.capabilities.require(UI_REQUEST)?;
        self.ensure_current()
    }

    fn ui_broker_required(&self) -> Result<Arc<dyn ExtensionUiBroker>, LoomError> {
        self.ui_broker.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no UI broker", self.extension_id),
            )
        })
    }

    fn ui_descriptor_sink_required(&self) -> Result<Arc<dyn UiDescriptorSink>, LoomError> {
        self.ui_descriptor_sink.clone().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no UI descriptor sink",
                    self.extension_id
                ),
            )
        })
    }

    /// Publishes or replaces a declarative UI descriptor. The host stamps the
    /// owning extension before validating bounds so scripts cannot claim
    /// another extension; fails closed on missing `ui:request`, stale
    /// generation, invalid bounds, or a missing sink.
    pub fn set_ui_descriptor(&self, mut descriptor: UiDescriptor) -> Result<(), LoomError> {
        self.authorize_ui()?;
        descriptor.extension = self.extension_id.as_str().to_string();
        validate_ui_descriptor(&descriptor)?;
        let sink = self.ui_descriptor_sink_required()?;
        sink.set_descriptor(self.extension_id.as_str(), self.generation, descriptor)
    }

    /// Removes one declarative descriptor owned by this extension.
    pub fn remove_ui_descriptor(&self, id: &str) -> Result<bool, LoomError> {
        self.authorize_ui()?;
        validate_ui_descriptor_id(id)?;
        let sink = self.ui_descriptor_sink_required()?;
        sink.remove_descriptor(self.extension_id.as_str(), self.generation, id)
    }

    /// Publishes or replaces a structured render descriptor. The host stamps
    /// the owning extension before validating bounds.
    pub fn set_ui_render_descriptor(
        &self,
        mut descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError> {
        self.authorize_ui()?;
        descriptor.extension = self.extension_id.as_str().to_string();
        validate_ui_render_descriptor(&descriptor)?;
        let sink = self.ui_descriptor_sink_required()?;
        sink.set_render_descriptor(self.extension_id.as_str(), self.generation, descriptor)
    }

    /// Removes one structured render descriptor owned by this extension.
    pub fn remove_ui_render_descriptor(
        &self,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, LoomError> {
        self.authorize_ui()?;
        validate_render_custom_type(custom_type)?;
        let sink = self.ui_descriptor_sink_required()?;
        sink.remove_render_descriptor(
            self.extension_id.as_str(),
            self.generation,
            kind,
            custom_type,
        )
    }

    /// Clears every descriptor and render descriptor owned by this extension.
    pub fn clear_ui_descriptors(&self) -> Result<(), LoomError> {
        self.authorize_ui()?;
        let sink = self.ui_descriptor_sink_required()?;
        sink.clear(self.extension_id.as_str(), self.generation)
    }

    fn validate_ui_handle(&self, handle: &ExtensionUiHandle) -> Result<(), LoomError> {
        if handle.extension == self.extension_id.as_str()
            && handle.generation == self.generation.get()
        {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "extension UI handle does not belong to extension `{}` at generation {}",
                    self.extension_id, self.generation
                ),
            ))
        }
    }

    /// Shows a declarative UI document. Fails closed when the grant lacks
    /// `ui:request`, the generation is stale, or no broker is installed.
    pub async fn show_ui(&self, document: UiDocument) -> Result<ExtensionUiHandle, LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        let handle = broker
            .show(ExtensionUiRequest {
                extension: self.extension_id.as_str().to_string(),
                generation: self.generation.get(),
                document,
            })
            .await?;
        self.validate_ui_handle(&handle)?;
        Ok(handle)
    }

    pub async fn update_ui(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        self.validate_ui_handle(handle)?;
        broker.update(handle, document).await
    }

    pub async fn close_ui(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        self.validate_ui_handle(handle)?;
        broker.close(handle, reason).await
    }

    pub async fn wait_ui(
        &self,
        handle: &ExtensionUiHandle,
    ) -> Result<ExtensionUiResponse, LoomError> {
        self.authorize_ui()?;
        let broker = self.ui_broker_required()?;
        self.validate_ui_handle(handle)?;
        broker.wait(handle).await
    }

    /// Shows a document and waits for the client's response.
    pub async fn request_ui(&self, document: UiDocument) -> Result<ExtensionUiResponse, LoomError> {
        let handle = self.show_ui(document).await?;
        self.wait_ui(&handle).await
    }

    fn authorize_ui_resource(&self) -> Result<(), LoomError> {
        self.capabilities.require(UI_RESOURCE)?;
        self.ensure_current()
    }

    /// Declares or replaces a sandboxed `ui://` resource. Fails closed when the
    /// grant lacks `ui:resource`, the declaration is invalid or belongs to
    /// another extension, the generation is stale, or the host does not
    /// support the optional rich UI resource surface.
    pub async fn declare_ui_resource(
        &self,
        declaration: crate::ui_descriptors::UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        self.authorize_ui_resource()?;
        if declaration.extension != self.extension_id.as_str() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "ui resource declaration belongs to extension `{}`, not `{}`",
                    declaration.extension, self.extension_id
                ),
            ));
        }
        crate::ui_descriptors::validate_ui_resource_declaration(&declaration)?;
        let broker = self.ui_broker_required()?;
        broker.declare_resource(declaration).await
    }

    /// Withdraws a previously declared resource by URI.
    pub async fn withdraw_ui_resource(&self, uri: &str) -> Result<(), LoomError> {
        self.authorize_ui_resource()?;
        let broker = self.ui_broker_required()?;
        broker.withdraw_resource(uri).await
    }

    /// Appends an entry to the session log. Fails closed when the extension
    /// lacks `session:write`, when its generation is stale, or when no sink is
    /// attached.
    pub fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.capabilities.require(SESSION_WRITE)?;
        self.ensure_current()?;
        if namespace.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "entry namespace must not be empty",
            ));
        }
        let Some(sink) = &self.entry_sink else {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!(
                    "extension `{}` has no session entry sink",
                    self.extension_id
                ),
            ));
        };
        sink.append_extension_entry(self.extension_id.as_str(), namespace, data)
    }

    /// Appends a durable extension state entry keyed by `(extension, key)`.
    /// Fails closed when the extension lacks `state:write`, its generation is
    /// stale, the key is empty, or no sink is attached.
    pub fn append_state(
        &self,
        key: &str,
        value: Value,
        status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        self.capabilities.require(STATE_WRITE)?;
        self.ensure_current()?;
        if key.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "state key must not be empty",
            ));
        }
        let sink = self.entry_sink_required()?;
        sink.append_state(self.extension_id.as_str(), key, value, status)
    }

    /// Reads the active branch's entries owned by this extension.
    pub fn read_entries(
        &self,
        namespace: Option<&str>,
        after: Option<&str>,
    ) -> Result<Vec<ExtensionReadEntry>, LoomError> {
        self.capabilities.require(SESSION_READ)?;
        self.ensure_current()?;
        let sink = self.entry_sink_required()?;
        sink.read_entries(self.extension_id.as_str(), namespace, after)
    }

    /// Returns the active branch's projected session messages.
    pub fn session_messages(&self) -> Result<Vec<Message>, LoomError> {
        self.capabilities.require(SESSION_READ)?;
        self.ensure_current()?;
        let sink = self.entry_sink_required()?;
        sink.session_messages(self.extension_id.as_str())
    }

    /// Copies `session:write` and `ensure_current` for metadata/content writes.
    fn write_guard(&self) -> Result<Arc<dyn EntrySink>, LoomError> {
        self.capabilities.require(SESSION_WRITE)?;
        self.ensure_current()?;
        self.entry_sink_required()
    }

    /// Copies `session:read` and `ensure_current` for metadata/content reads.
    fn read_guard(&self) -> Result<Arc<dyn EntrySink>, LoomError> {
        self.capabilities.require(SESSION_READ)?;
        self.ensure_current()?;
        self.entry_sink_required()
    }

    /// Appends an extension content entry visible according to `visibility`.
    /// Empty provenance source/kind default to `extension:<id>`/`custom_type`;
    /// whitespace-only values are rejected so attribution cannot be blank.
    pub fn append_extension_content(
        &self,
        custom_type: &str,
        visibility: ExtensionContentVisibility,
        mut provenance: MessageProvenance,
        content: Vec<ContentBlock>,
    ) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        if custom_type.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "extension content custom_type must not be empty",
            ));
        }
        if content.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "extension content must not be empty",
            ));
        }
        if provenance.source.trim().is_empty() {
            provenance.source = format!("extension:{}", self.extension_id);
        }
        if provenance.kind.trim().is_empty() {
            provenance.kind = custom_type.to_string();
        }
        sink.append_extension_content(
            self.extension_id.as_str(),
            custom_type,
            visibility,
            provenance,
            content,
        )
    }

    pub fn set_session_name(&self, name: &str) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        sink.set_session_name(self.extension_id.as_str(), name)
    }

    pub fn clear_session_name(&self) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        sink.clear_session_name(self.extension_id.as_str())
    }

    pub fn add_session_label(&self, label: &str) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        sink.add_session_label(self.extension_id.as_str(), label)
    }

    pub fn remove_session_label(&self, label: &str) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        sink.remove_session_label(self.extension_id.as_str(), label)
    }

    pub fn set_session_bookmark(
        &self,
        entry_id: &str,
        label: Option<&str>,
    ) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        sink.set_session_bookmark(self.extension_id.as_str(), entry_id, label)
    }

    pub fn remove_session_bookmark(&self, entry_id: &str) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        sink.remove_session_bookmark(self.extension_id.as_str(), entry_id)
    }

    pub fn append_session_metadata(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        if namespace.is_empty() || key.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "metadata namespace and key must not be empty",
            ));
        }
        sink.append_session_metadata(self.extension_id.as_str(), namespace, key, value)
    }

    pub fn remove_session_metadata(&self, namespace: &str, key: &str) -> Result<String, LoomError> {
        let sink = self.write_guard()?;
        if namespace.is_empty() || key.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "metadata namespace and key must not be empty",
            ));
        }
        sink.remove_session_metadata(self.extension_id.as_str(), namespace, key)
    }

    pub fn session_name(&self) -> Result<Option<String>, LoomError> {
        let sink = self.read_guard()?;
        sink.read_session_name(self.extension_id.as_str())
    }

    pub fn session_labels(&self) -> Result<Vec<String>, LoomError> {
        let sink = self.read_guard()?;
        sink.read_session_labels(self.extension_id.as_str())
    }

    pub fn session_bookmarks(&self) -> Result<Vec<SessionBookmarkInfo>, LoomError> {
        let sink = self.read_guard()?;
        sink.read_session_bookmarks(self.extension_id.as_str())
    }

    pub fn session_metadata(&self, namespace: &str) -> Result<BTreeMap<String, Value>, LoomError> {
        let sink = self.read_guard()?;
        if namespace.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "metadata namespace must not be empty",
            ));
        }
        sink.read_session_metadata(self.extension_id.as_str(), namespace)
    }

    /// Submits a host-admitted runtime input request. The host stamps the
    /// source as `extension:<id>` so scripts cannot spoof another extension.
    pub fn request_input(&self, mut request: RuntimeInputRequest) -> Result<String, LoomError> {
        self.capabilities.require(TURN_REQUEST)?;
        self.ensure_current()?;
        let sink = self.input_sink_required()?;
        request.source = format!("extension:{}", self.extension_id);
        sink.request_input(self.extension_id.as_str(), self.generation, request)
    }

    /// Flushes queued runtime input callbacks. Errors are ignored; hosts call
    /// this after extension callbacks return.
    pub fn flush_runtime_inputs(&self) {
        if let Some(sink) = &self.input_sink {
            sink.flush();
        }
    }

    /// Submits a tool-less auxiliary model completion job.
    pub fn model_complete(&self, request: ModelCompleteRequest) -> Result<String, LoomError> {
        self.capabilities.require(MODEL_CALL)?;
        self.ensure_current()?;
        if request.purpose.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "model completion purpose must not be empty",
            ));
        }
        let sink = self.model_job_sink_required()?;
        sink.submit_model_complete(self.extension_id.as_str(), self.generation, request)
    }

    /// Cancels a pending auxiliary model job owned by this extension.
    pub fn cancel_model_job(&self, job_id: &str) -> Result<bool, LoomError> {
        self.capabilities.require(MODEL_CALL)?;
        self.ensure_current()?;
        let sink = self.model_job_sink_required()?;
        sink.cancel_job(self.extension_id.as_str(), self.generation, job_id)
    }
}

/// Command handlers receive the same context shape as event handlers.
pub type CommandContext = ExtensionContext;

impl fmt::Debug for ExtensionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionContext")
            .field("extension_id", &self.extension_id)
            .field("generation", &self.generation)
            .field("capabilities", &self.capabilities)
            .field("has_entry_sink", &self.entry_sink.is_some())
            .field("has_ui_broker", &self.ui_broker.is_some())
            .field("has_ui_descriptor_sink", &self.ui_descriptor_sink.is_some())
            .field("has_input_sink", &self.input_sink.is_some())
            .field("has_model_job_sink", &self.model_job_sink.is_some())
            .field(
                "has_session_control_sink",
                &self.session_control_sink.is_some(),
            )
            .field("has_bus_sink", &self.bus_sink.is_some())
            .field("has_cache_sink", &self.cache_sink.is_some())
            .field("has_ephemeral_store", &self.ephemeral_store.is_some())
            .field("has_config", &self.config.is_some())
            .field("has_scope", &self.scope.is_some())
            .field(
                "has_nested_tool_executor",
                &self.nested_tool_executor.is_some(),
            )
            .field("has_active_tool_call", &self.active_tool_call.is_some())
            .field("has_cancel_token", &self.cancel_token.is_some())
            .finish()
    }
}
