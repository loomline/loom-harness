//! Unified async runtime adapter contracts.
//!
//! Native Rust, scripting VMs, and out-of-process RPC runtimes all implement
//! [`RuntimeAdapter`] and emit [`AdapterGeneration`] instances that can run
//! side-by-side in a composite host orchestrator.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{AgentEndReason, HookPoint, LoomError, Message};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::capability::{
    COMPACTION_REGISTER, MCP_REGISTER, PROVIDER_REGISTER, RESOURCE_REGISTER, SKILL_REGISTER,
    SUBAGENT_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER,
};
use crate::abi::contribution::ExtensionContributionSet;
use crate::abi::manifest::AbiManifest;
use crate::abi::origin::ExtensionOrigin;
use crate::abi::scope::{AbiExecutionScope, CallLease};
use crate::abi::service::{HostServiceRouter, InputOutcome};

/// Kind of middleware around-point supported by a [`RuntimeAdapter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiddlewareKind {
    ModelCall,
    ToolCall,
    Compaction,
    SystemPrompt,
}

impl MiddlewareKind {
    pub const ALL: &[Self] = &[
        Self::ModelCall,
        Self::ToolCall,
        Self::Compaction,
        Self::SystemPrompt,
    ];
}

/// Machine-checkable capability and hook support matrix declared by a [`RuntimeAdapter`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSupportMatrix {
    #[serde(default)]
    pub supported_hooks: BTreeSet<HookPoint>,
    #[serde(default)]
    pub supported_middlewares: BTreeSet<MiddlewareKind>,
    #[serde(default)]
    pub supports_providers: bool,
    #[serde(default)]
    pub supports_resources: bool,
    #[serde(default)]
    pub supports_subagents: bool,
    #[serde(default)]
    pub supports_session_mutations: bool,
    #[serde(default)]
    pub supports_rpc_methods: bool,
    #[serde(default)]
    pub supports_compaction_handler: bool,
    #[serde(default)]
    pub supports_mcp_servers: bool,
    #[serde(default)]
    pub supports_custom_points: bool,
    #[serde(default)]
    pub unsupported_capabilities: BTreeSet<String>,
}

impl RuntimeSupportMatrix {
    /// Full support matrix used by native Rust adapters and default test fakes.
    pub fn full() -> Self {
        Self {
            supported_hooks: HookPoint::ALL.iter().copied().collect(),
            supported_middlewares: MiddlewareKind::ALL.iter().copied().collect(),
            supports_providers: true,
            supports_resources: true,
            supports_subagents: true,
            supports_session_mutations: true,
            supports_rpc_methods: true,
            supports_compaction_handler: true,
            supports_mcp_servers: true,
            supports_custom_points: true,
            unsupported_capabilities: BTreeSet::new(),
        }
    }

    /// Fails with a descriptive reason if `capability` is unsupported by this matrix.
    pub fn check_capability(&self, capability: &str) -> Result<(), String> {
        if self.unsupported_capabilities.contains(capability) {
            return Err(format!(
                "capability `{capability}` is not supported by this runtime adapter"
            ));
        }
        match capability {
            PROVIDER_REGISTER if !self.supports_providers => Err(format!(
                "capability `{capability}` is not supported by this runtime adapter"
            )),
            SUBAGENT_REGISTER if !self.supports_subagents => Err(format!(
                "capability `{capability}` is not supported by this runtime adapter"
            )),
            COMPACTION_REGISTER if !self.supports_compaction_handler => Err(format!(
                "capability `{capability}` is not supported by this runtime adapter"
            )),
            MCP_REGISTER if !self.supports_mcp_servers => Err(format!(
                "capability `{capability}` is not supported by this runtime adapter"
            )),
            SKILL_REGISTER | TEMPLATE_REGISTER | THEME_REGISTER | RESOURCE_REGISTER
                if !self.supports_resources =>
            {
                Err(format!(
                    "capability `{capability}` is not supported by this runtime adapter"
                ))
            }
            _ => Ok(()),
        }
    }

    /// Returns whether `point` is supported by this runtime adapter.
    pub fn supports_hook(&self, point: HookPoint) -> bool {
        self.supported_hooks.contains(&point)
    }

    /// Returns whether `kind` is supported by this runtime adapter.
    pub fn supports_middleware(&self, kind: MiddlewareKind) -> bool {
        self.supported_middlewares.contains(&kind)
    }
}

/// Input descriptor handed to a [`RuntimeAdapter`] to preview or load one extension.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionLoadSpec {
    pub id: String,
    pub origin: ExtensionOrigin,
    pub manifest: AbiManifest,
    pub root_dir: Option<PathBuf>,
    pub config: Value,
    pub consented_capabilities: Option<BTreeSet<String>>,
}

/// Structured failure recorded for an individual extension during preview or load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionLoadError {
    pub extension_id: String,
    pub runtime_kind: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl ExtensionLoadError {
    pub fn new(
        extension_id: impl Into<String>,
        runtime_kind: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            extension_id: extension_id.into(),
            runtime_kind: runtime_kind.into(),
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// Side-effect-free preview result containing both candidate contributions and
/// per-extension load errors so host load policies never drop diagnostics.
#[derive(Clone, Default)]
pub struct AdapterPreview {
    pub contributions: ExtensionContributionSet,
    pub load_errors: Vec<ExtensionLoadError>,
}

impl AdapterPreview {
    pub fn has_errors(&self) -> bool {
        !self.load_errors.is_empty()
    }
}

/// Reason a session start lifecycle event is being dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartReason {
    Initial,
    Reload,
    Switch,
    Resume,
}

/// Reason a session shutdown lifecycle event is being dispatched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionShutdownReason {
    #[default]
    Shutdown,
    Reload,
    Error,
}

/// Lifecycle notification dispatched to an active [`AdapterGeneration`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LifecycleEvent {
    SessionStart {
        reason: SessionStartReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    SessionShutdown {
        #[serde(default)]
        reason: SessionShutdownReason,
    },
    SessionForked {
        new_session_id: String,
    },
    SessionTreeNavigated {
        leaf_id: String,
    },
    AgentStart,
    AgentEnd {
        reason: AgentEndReason,
    },
    TurnStart {
        turn: usize,
    },
    TurnEnd {
        turn: usize,
    },
    ModelCallStart {
        model: String,
    },
    ModelCallEnd {
        message: Message,
    },
    ToolCallStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolCallEnd {
        tool_call_id: String,
        tool_name: String,
        is_error: bool,
    },
    SystemPromptAssembled {
        prompt: String,
    },
    AgentSettled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<AgentEndReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<LoomError>,
    },
    ExtensionInputResult {
        request_id: String,
        outcome: InputOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
    },
    ModelComplete {
        job_id: String,
        purpose: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Message>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<LoomError>,
    },
    SubagentSpawned {
        child_session_id: String,
        parent_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        definition: Option<String>,
        depth: usize,
    },
    SubagentProgress {
        child_session_id: String,
        phase: String,
        detail: Value,
    },
    SubagentEnded {
        child_session_id: String,
        parent_session_id: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause_reason: Option<String>,
    },
    BoardPosted {
        board_id: String,
        seq: u64,
        sender: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<String>,
    },
    TimerFired {
        timer_id: String,
        tag: String,
        payload: Value,
    },
    TaskSpawned {
        task_id: String,
    },
    TaskProgress {
        task_id: String,
        detail: Value,
    },
    TaskEnded {
        task_id: String,
        status: String,
    },
    Custom {
        name: String,
        payload: Value,
    },
}

/// Pure metadata describing a loaded or failed extension for `extension/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionRuntimeInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub origin: ExtensionOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ExtensionLoadError>,
}

/// Inter-extension bus envelope routed to an active [`AdapterGeneration`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BusEnvelope {
    pub topic: String,
    pub payload: Value,
    pub sender: String,
    pub generation: u64,
    pub scope: AbiExecutionScope,
}

/// Parameter object for [`AdapterGeneration::scoped_contributions`].
#[derive(Debug, Clone)]
pub struct ScopedContributionsRequest {
    pub scope: AbiExecutionScope,
    /// Per-extension leases bound to the returned contributions. Unlike
    /// lifecycle and bus dispatch, an empty map never falls back to leases
    /// installed via [`AdapterGeneration::set_generation_leases`].
    pub leases: BTreeMap<String, CallLease>,
}

impl ScopedContributionsRequest {
    pub fn new(scope: AbiExecutionScope) -> Self {
        Self {
            scope,
            leases: BTreeMap::new(),
        }
    }

    pub fn with_lease(mut self, extension_id: impl Into<String>, lease: CallLease) -> Self {
        self.leases.insert(extension_id.into(), lease);
        self
    }

    pub fn with_leases(mut self, leases: BTreeMap<String, CallLease>) -> Self {
        self.leases = leases;
        self
    }
}

/// Parameter object for [`AdapterGeneration::dispatch_lifecycle`].
#[derive(Clone)]
pub struct LifecycleDispatchRequest {
    pub event: LifecycleEvent,
    pub scope: AbiExecutionScope,
    /// Per-extension leases for this dispatch. When empty, adapters may fall
    /// back to leases installed via [`AdapterGeneration::set_generation_leases`].
    /// When non-empty, only leases present in this map are applied (extensions
    /// omitted from the map receive no lease).
    pub leases: BTreeMap<String, CallLease>,
    /// Type-erased RAII lease guards kept alive by adapters that enqueue
    /// asynchronous callbacks (such as `ExtensionInputResult`) so leases stay
    /// valid until the queued callback finishes and are revoked immediately on
    /// completion or shutdown.
    pub lease_guards: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for LifecycleDispatchRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleDispatchRequest")
            .field("event", &self.event)
            .field("scope", &self.scope)
            .field("leases", &self.leases)
            .field("lease_guards_len", &self.lease_guards.len())
            .finish()
    }
}

impl LifecycleDispatchRequest {
    pub fn new(event: LifecycleEvent, scope: AbiExecutionScope) -> Self {
        Self {
            event,
            scope,
            leases: BTreeMap::new(),
            lease_guards: Vec::new(),
        }
    }

    pub fn with_leases(mut self, leases: BTreeMap<String, CallLease>) -> Self {
        self.leases = leases;
        self
    }

    pub fn with_lease_guards(
        mut self,
        lease_guards: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        self.lease_guards = lease_guards;
        self
    }
}

/// Parameter object for [`AdapterGeneration::dispatch_bus`].
#[derive(Clone)]
pub struct BusDispatchRequest {
    pub envelope: BusEnvelope,
    /// Per-extension leases for this dispatch. When empty, adapters may fall
    /// back to leases installed via [`AdapterGeneration::set_generation_leases`].
    /// When non-empty, only leases present in this map are applied (extensions
    /// omitted from the map receive no lease).
    pub leases: BTreeMap<String, CallLease>,
    /// Type-erased RAII lease guards kept alive by adapters that enqueue
    /// asynchronous callbacks (such as one-way RPC `bus/deliver`) so leases
    /// stay valid until the notification scope is cleared or evicted.
    pub lease_guards: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for BusDispatchRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BusDispatchRequest")
            .field("envelope", &self.envelope)
            .field("leases", &self.leases)
            .field("lease_guards_len", &self.lease_guards.len())
            .finish()
    }
}

impl BusDispatchRequest {
    pub fn new(envelope: BusEnvelope) -> Self {
        Self {
            envelope,
            leases: BTreeMap::new(),
            lease_guards: Vec::new(),
        }
    }

    pub fn with_leases(mut self, leases: BTreeMap<String, CallLease>) -> Self {
        self.leases = leases;
        self
    }

    pub fn with_lease_guards(
        mut self,
        lease_guards: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        self.lease_guards = lease_guards;
        self
    }
}

/// Parameter object for [`RuntimeAdapter::load_generation`].
#[derive(Clone)]
pub struct LoadGenerationRequest {
    pub generation: u64,
    pub specs: Vec<ExtensionLoadSpec>,
    pub host_capabilities: BTreeSet<String>,
    pub router: Arc<dyn HostServiceRouter>,
    /// Optional host execution scope so top-level setup calls (such as
    /// `append_entry` or UI descriptors) target the real session instead of a
    /// placeholder extension scope.
    pub scope: Option<AbiExecutionScope>,
    /// Optional host-minted per-extension setup [`CallLease`] tokens valid for
    /// the duration of load-time initialization.
    pub leases: BTreeMap<String, CallLease>,
}

impl LoadGenerationRequest {
    pub fn new(
        generation: u64,
        specs: Vec<ExtensionLoadSpec>,
        host_capabilities: BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Self {
        Self {
            generation,
            specs,
            host_capabilities,
            router,
            scope: None,
            leases: BTreeMap::new(),
        }
    }

    pub fn with_scope(mut self, scope: AbiExecutionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_leases(mut self, leases: BTreeMap<String, CallLease>) -> Self {
        self.leases = leases;
        self
    }
}

/// Live generation owned by one runtime adapter.
#[async_trait]
pub trait AdapterGeneration: Send + Sync {
    fn generation(&self) -> u64;

    fn contributions(&self) -> &ExtensionContributionSet;

    fn load_errors(&self) -> &[ExtensionLoadError];

    fn scoped_contributions(
        &self,
        _request: ScopedContributionsRequest,
    ) -> ExtensionContributionSet {
        self.contributions().clone()
    }

    /// Installs long-lived generation-scoped leases on adapters that keep a
    /// shared per-extension router handle across calls.
    ///
    /// Invoked once when finalizing a generation; never called for per-scope or
    /// custom-point dispatch.
    fn set_generation_leases(&self, _leases: &BTreeMap<String, CallLease>) {}

    fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        Vec::new()
    }

    async fn dispatch_lifecycle(&self, request: LifecycleDispatchRequest) -> Result<(), LoomError>;

    async fn dispatch_bus(&self, request: BusDispatchRequest) -> Result<(), LoomError>;

    /// Evicts specific rejected extensions from a multi-extension adapter
    /// generation so they can no longer receive lifecycle, bus, or scoped
    /// contribution dispatches, shutting down any dedicated runtimes they own.
    async fn evict_extensions(
        &self,
        _extension_ids: &BTreeSet<String>,
        _grace: Duration,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError>;
}

/// Adapter bridging one execution runtime into the unified extension ABI.
#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    /// Identifier matching `manifest.runtime` (for example `"native"`, `"lua"`, `"rpc"`).
    fn runtime_kind(&self) -> &str;

    /// Declares the hooks, middlewares, capabilities, and features supported by
    /// this runtime adapter. Hosts validate manifests and contributions against
    /// this matrix before activating a generation.
    fn support_matrix(&self) -> RuntimeSupportMatrix {
        RuntimeSupportMatrix::full()
    }

    /// Side-effect-free inspection returning candidate contributions and load errors.
    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError>;

    /// Loads the requested generation wired to `request.router`, optionally
    /// targeting `request.scope` and binding per-extension setup `request.leases`.
    async fn load_generation(
        &self,
        request: LoadGenerationRequest,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;
}
