//! Unified async runtime adapter contracts.
//!
//! Native Rust, scripting VMs, and out-of-process RPC runtimes all implement
//! [`RuntimeAdapter`] and emit [`AdapterGeneration`] instances that can run
//! side-by-side in a composite host orchestrator.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::contribution::ExtensionContributionSet;
use crate::abi::manifest::AbiManifest;
use crate::abi::origin::ExtensionOrigin;
use crate::abi::scope::AbiExecutionScope;
use crate::abi::service::HostServiceRouter;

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

/// Lifecycle notification dispatched to an active [`AdapterGeneration`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LifecycleEvent {
    SessionStart { reason: SessionStartReason },
    SessionShutdown,
    SessionForked { new_session_id: String },
    SessionTreeNavigated { leaf_id: String },
    AgentSettled,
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

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError>;

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError>;

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError>;
}

/// Adapter bridging one execution runtime into the unified extension ABI.
#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    /// Identifier matching `manifest.runtime` (for example `"native"`, `"lua"`, `"rpc"`).
    fn runtime_kind(&self) -> &str;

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
}
