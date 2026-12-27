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
use crate::abi::scope::{AbiExecutionScope, AbiExecutionView, CallLease};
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

/// Live generation owned by one runtime adapter.
#[async_trait]
pub trait AdapterGeneration: Send + Sync {
    fn generation(&self) -> u64;

    fn contributions(&self) -> &ExtensionContributionSet;

    fn load_errors(&self) -> &[ExtensionLoadError];

    fn set_active_scope(&self, _scope: AbiExecutionScope) {}

    fn set_active_view(&self, view: AbiExecutionView) {
        self.set_active_scope(view.scope);
    }

    fn scoped_contributions(&self, _scope: AbiExecutionScope) -> ExtensionContributionSet {
        self.contributions().clone()
    }

    fn with_call_lease(
        &self,
        scope: AbiExecutionScope,
        _lease: CallLease,
    ) -> ExtensionContributionSet {
        self.scoped_contributions(scope)
    }

    fn with_call_leases(
        &self,
        scope: AbiExecutionScope,
        _leases: &BTreeMap<String, CallLease>,
    ) -> ExtensionContributionSet {
        self.scoped_contributions(scope)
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

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError>;

    async fn dispatch_lifecycle_with_leases(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        _leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.dispatch_lifecycle(event, scope).await
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError>;

    async fn dispatch_bus_with_leases(
        &self,
        envelope: BusEnvelope,
        _leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.dispatch_bus(envelope).await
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

    /// Loads `specs` into generation `generation` wired to `router`.
    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;

    /// Loads `specs` with the host's initial session execution scope so
    /// top-level script setup calls (such as `append_entry` or UI descriptors)
    /// target the real session instead of a placeholder extension scope.
    async fn load_generation_with_scope(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        _scope: &AbiExecutionScope,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation(generation, specs, host_capabilities, router)
            .await
    }

    /// Loads `specs` with host-minted per-extension setup [`CallLease`] tokens
    /// valid for the duration of load-time initialization.
    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        _leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_with_scope(generation, specs, host_capabilities, router, scope)
            .await
    }
}
