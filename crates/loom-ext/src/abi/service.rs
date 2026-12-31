//! Host-service dispatch contracts and focused standard service traits.
//!
//! All runtimes invoke host capabilities through [`HostServiceRouter`] so
//! generation staleness, capability grants, scope isolation, provenance, and
//! ownership checks are enforced in one place by the host orchestrator.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{AgentInput, CancellationToken, ErrorKind, LoomError};
use loom_ui_contract::{
    ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDescriptor, UiDocument,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiResourceMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::scope::{AbiExecutionScope, CallLease};

/// Canonical standard host service names shared across all runtimes and routers.
pub const SERVICE_SESSION_LOG: &str = "session_log";
pub const SERVICE_SESSION_CONTROL: &str = "session_control";
pub const SERVICE_INPUT_ADMISSION: &str = "input_admission";
pub const SERVICE_JOBS: &str = "jobs";
pub const SERVICE_BUS: &str = "bus";
pub const SERVICE_CACHE: &str = "cache";
pub const SERVICE_NESTED_TOOL: &str = "nested_tool";
pub const SERVICE_UI: &str = "ui";
pub const SERVICE_SUBAGENT: &str = "subagent";
pub const SERVICE_BOARD: &str = "board";
pub const SERVICE_TIMER: &str = "timer";
pub const SERVICE_ARTIFACTS: &str = "artifacts";
pub const SERVICE_TASKS: &str = "tasks";
pub const SERVICE_TOOL_CATALOG: &str = "tool_catalog";
pub const SERVICE_TOOL_CONTROL: &str = "tool_control";
pub const SERVICE_MODEL_CONTROL: &str = "model_control";

/// Structured invocation routed from an extension to a host service.
#[derive(Debug, Clone)]
pub struct ServiceCall {
    pub extension_id: String,
    pub generation: u64,
    pub scope: AbiExecutionScope,
    pub cancel: CancellationToken,
    pub service: String,
    pub method: String,
    pub params: Value,
    pub lease: Option<CallLease>,
}

impl ServiceCall {
    pub fn new(
        extension_id: impl Into<String>,
        generation: u64,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
        service: impl Into<String>,
        method: impl Into<String>,
        params: Value,
    ) -> Self {
        Self {
            extension_id: extension_id.into(),
            generation,
            scope,
            cancel,
            service: service.into(),
            method: method.into(),
            params,
            lease: None,
        }
    }

    pub fn with_lease(mut self, lease: CallLease) -> Self {
        self.lease = Some(lease);
        self
    }
}

/// Structured error returned by [`ServiceHandler`] and [`HostServiceRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum ServiceError {
    StaleGeneration { expected: u64, actual: u64 },
    LeaseInvalid { reason: String },
    CapabilityDenied { capability: String },
    ScopeDenied { capability: String, reason: String },
    ServiceUnavailable { service: String },
    InvalidParams(String),
    NotFound(String),
    OwnershipViolation(String),
    Cancelled,
    Internal(String),
}

impl ServiceError {
    pub fn to_loom_error(&self) -> LoomError {
        match self {
            Self::StaleGeneration { expected, actual } => LoomError::new(
                ErrorKind::Permission,
                format!("stale extension generation: expected {expected}, got {actual}"),
            ),
            Self::LeaseInvalid { reason } => LoomError::context_lease_expired(reason.clone()),
            Self::CapabilityDenied { capability } => LoomError::new(
                ErrorKind::Permission,
                format!("missing capability: {capability}"),
            ),
            Self::ScopeDenied { capability, reason } => LoomError::new(
                ErrorKind::Permission,
                format!("scope denied capability `{capability}`: {reason}"),
            ),
            Self::ServiceUnavailable { service } => LoomError::new(
                ErrorKind::NotFound,
                format!("service unavailable: {service}"),
            ),
            Self::InvalidParams(msg) => LoomError::new(ErrorKind::InvalidRequest, msg.clone()),
            Self::NotFound(msg) => LoomError::new(ErrorKind::NotFound, msg.clone()),
            Self::OwnershipViolation(msg) => LoomError::new(ErrorKind::Permission, msg.clone()),
            Self::Cancelled => LoomError::new(ErrorKind::Cancelled, "service call cancelled"),
            Self::Internal(msg) => LoomError::new(ErrorKind::Internal, msg.clone()),
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_loom_error().message)
    }
}

impl std::error::Error for ServiceError {}

impl From<ServiceError> for LoomError {
    fn from(error: ServiceError) -> Self {
        error.to_loom_error()
    }
}

/// Handler backing a single named host service (standard or app-defined).
#[async_trait]
pub trait ServiceHandler: Send + Sync {
    fn service_name(&self) -> &str;

    /// Returns the capability token required for `method`, or `None` if the
    /// method is ungated beyond generation and scope checks.
    fn required_capability(&self, method: &str) -> Option<&str>;

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError>;
}

/// Central host router that dispatches [`ServiceCall`] values across services.
#[async_trait]
pub trait HostServiceRouter: Send + Sync {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError>;

    fn supports_service(&self, service: &str) -> bool;

    fn service_names(&self) -> Vec<String>;
}

/// Fail-closed [`HostServiceRouter`] used during side-effect-free extension preview.
///
/// Rejects every host service invocation with [`ServiceError::CapabilityDenied`]
/// (`preview:<service>:<method>`) so native, Lua, and RPC preview handshakes
/// behave identically and never mutate host state.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllPreviewRouter;

#[async_trait]
impl HostServiceRouter for DenyAllPreviewRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::CapabilityDenied {
            capability: format!("preview:{}:{}", call.service, call.method),
        })
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Delivery strategy for extension-initiated runtime input requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDelivery {
    StartIfIdle,
    Steer,
    Queue,
}

/// Transcript visibility of an admitted extension input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputVisibility {
    #[default]
    User,
    ModelOnly,
}

/// Request to admit an extension-initiated turn or steering message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputRequest {
    pub trigger: String,
    pub delivery: InputDelivery,
    #[serde(default)]
    pub visibility: InputVisibility,
    pub idempotency_key: String,
    pub input: AgentInput,
}

impl InputRequest {
    pub fn new(
        trigger: impl Into<String>,
        delivery: InputDelivery,
        idempotency_key: impl Into<String>,
        input: AgentInput,
    ) -> Self {
        Self {
            trigger: trigger.into(),
            delivery,
            visibility: InputVisibility::User,
            idempotency_key: idempotency_key.into(),
            input,
        }
    }

    pub fn with_visibility(mut self, visibility: InputVisibility) -> Self {
        self.visibility = visibility;
        self
    }
}

/// Refusal caused by temporary runtime state.
///
/// Transient refusals MUST NOT be cached in idempotency receipts so a later
/// retry can succeed once the condition clears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransientRefusal {
    Busy,
    PendingUserInput,
    BackgroundWork,
    NoActiveTurn,
    TurnNotSteerable,
    Interrupted,
    AdmissionLimit,
    Cancelled,
    Host { code: String, message: String },
}

/// Refusal representing a durable decision for a given request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalRefusal {
    Disabled,
    CapabilityDenied,
    InvalidInput,
    ConfigLimit,
    Duplicate,
    Host { code: String, message: String },
}

/// Structured input admission refusal split by cacheability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "durability", content = "reason", rename_all = "snake_case")]
pub enum InputRefusal {
    Transient(TransientRefusal),
    Terminal(TerminalRefusal),
}

impl InputRefusal {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal(_))
    }

    /// Only terminal refusals may be persisted in idempotency receipts.
    pub fn should_cache_receipt(&self) -> bool {
        self.is_terminal()
    }
}

/// Final outcome of an input admission attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InputOutcome {
    Admitted { delivery: InputDelivery },
    Refused(InputRefusal),
}

impl InputOutcome {
    /// Returns whether this outcome may be stored in idempotency receipts.
    pub fn should_cache_receipt(&self) -> bool {
        match self {
            Self::Admitted { .. } => true,
            Self::Refused(refusal) => refusal.should_cache_receipt(),
        }
    }
}

/// Receipt recorded for an idempotent input admission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputReceipt {
    pub idempotency_key: String,
    pub extension_id: String,
    pub outcome: InputOutcome,
}

impl InputReceipt {
    pub fn is_cacheable(&self) -> bool {
        self.outcome.should_cache_receipt()
    }
}

/// Pluggable host policy predicate evaluated during input admission.
///
/// Replaces hardcoded application mode flags in the extension ABI.
pub trait InputAdmissionPredicate: Send + Sync {
    fn check(&self, scope: &AbiExecutionScope, request: &InputRequest) -> Result<(), InputRefusal>;
}

/// Optional service for reading and appending session log entries.
#[async_trait]
pub trait SessionLogService: Send + Sync {
    async fn append_entry(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        entry_type: &str,
        payload: Value,
    ) -> Result<String, ServiceError>;

    async fn append_content(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        payload: Value,
    ) -> Result<String, ServiceError>;

    async fn read_entries(
        &self,
        scope: &AbiExecutionScope,
        query: Value,
    ) -> Result<Vec<Value>, ServiceError>;

    async fn bookmarks(&self, scope: &AbiExecutionScope) -> Result<Vec<Value>, ServiceError>;
}

/// Optional service for guarded session mutations.
#[async_trait]
pub trait SessionControlService: Send + Sync {
    async fn compact(
        &self,
        scope: &AbiExecutionScope,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, ServiceError>;

    async fn fork(&self, scope: &AbiExecutionScope, params: Value) -> Result<Value, ServiceError>;

    async fn navigate_tree(
        &self,
        scope: &AbiExecutionScope,
        entry_id: &str,
    ) -> Result<Value, ServiceError>;

    async fn rename(&self, scope: &AbiExecutionScope, title: &str) -> Result<(), ServiceError>;
}

/// Optional service for host-mediated runtime input admission.
#[async_trait]
pub trait InputAdmissionService: Send + Sync {
    async fn request_input(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: InputRequest,
    ) -> Result<InputOutcome, ServiceError>;

    async fn receipt(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<InputReceipt>, ServiceError>;
}

/// Optional service for host-owned auxiliary model jobs.
#[async_trait]
pub trait JobService: Send + Sync {
    async fn submit_model_job(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        request: Value,
    ) -> Result<String, ServiceError>;

    async fn cancel_job(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        job_id: &str,
    ) -> Result<(), ServiceError>;

    async fn get_job(
        &self,
        scope: &AbiExecutionScope,
        job_id: &str,
    ) -> Result<Option<Value>, ServiceError>;

    async fn list_jobs(&self, scope: &AbiExecutionScope) -> Result<Vec<Value>, ServiceError>;
}

/// Optional inter-extension event bus service.
#[async_trait]
pub trait BusService: Send + Sync {
    async fn publish(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        topic: &str,
        payload: Value,
    ) -> Result<(), ServiceError>;

    /// Waits until in-flight bus deliveries for `generation` finish or `timeout` elapses.
    async fn drain(&self, generation: u64, timeout: Duration) -> Result<(), ServiceError>;
}

/// Optional persistent/ephemeral key-value cache service.
#[async_trait]
pub trait CacheService: Send + Sync {
    async fn get(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<Option<Value>, ServiceError>;

    async fn set(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
        value: Value,
    ) -> Result<(), ServiceError>;

    async fn delete(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        key: &str,
    ) -> Result<bool, ServiceError>;

    async fn list(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
    ) -> Result<Vec<String>, ServiceError> {
        Ok(Vec::new())
    }
}

/// Optional service for executing nested tool calls under the current scope.
#[async_trait]
pub trait NestedToolService: Send + Sync {
    async fn execute_tool(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        tool_name: &str,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<Value, ServiceError>;
}

/// Optional backend mediating interactive UI requests (`show`/`update`/`close`/`wait`)
/// and optional `ui://` resource mirroring.
#[async_trait]
pub trait UiBrokerBackend: Send + Sync {
    async fn show(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: ExtensionUiRequest,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError>;

    async fn update(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), ServiceError>;

    async fn close(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), ServiceError>;

    async fn wait(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError>;

    async fn declare_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: "ui:resource".to_string(),
        })
    }

    async fn withdraw_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _uri: &str,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: "ui:resource".to_string(),
        })
    }

    async fn send_resource_message(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _generation: u64,
        _uri: &str,
        _message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: "ui:resource_message".to_string(),
        })
    }
}

/// Optional UI mediation service backed by shared `loom-ui-contract` types.
#[async_trait]
pub trait UiService: Send + Sync {
    async fn show(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: ExtensionUiRequest,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError>;

    async fn update(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), ServiceError>;

    async fn close(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), ServiceError>;

    async fn wait(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError>;

    async fn declare_resource(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError>;

    async fn withdraw_resource(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        uri: &str,
    ) -> Result<(), ServiceError>;

    async fn send_resource_message(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _generation: u64,
        _uri: &str,
        _message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: "ui:resource_message".to_string(),
        })
    }

    async fn take_resource_messages(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _generation: u64,
        _uri: &str,
    ) -> Result<Vec<UiResourceMessage>, ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: "ui:resource_message".to_string(),
        })
    }

    async fn set_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        descriptor: UiDescriptor,
    ) -> Result<(), ServiceError>;

    async fn remove_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        id: &str,
    ) -> Result<bool, ServiceError>;

    async fn set_render_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), ServiceError>;

    async fn remove_render_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, ServiceError>;

    async fn clear_descriptors(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
    ) -> Result<(), ServiceError>;
}
