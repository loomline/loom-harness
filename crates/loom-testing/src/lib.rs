//! Offline test doubles shared by workspace crates.
//!
//! - [`ScriptedProvider`] scripts model event batches and records requests.
//! - [`MemorySessionStore`] implements `loom_session::SessionStore` in memory
//!   with deterministic ids matching `FileSessionStore` semantics.
//! - [`MemoryBlobStore`] implements `loom_artifacts::BlobStore` in memory with
//!   SHA-256 content keys matching `FileBlobStore` semantics.
//! - [`MockUiBroker`] implements `loom_ext::abi::UiBrokerBackend` with recorded
//!   calls, deterministic request ids, and scripted responses or errors.
//! - [`run_session_store_conformance`] and
//!   [`run_file_session_store_crash_conformance`] verify canonical store invariants.
//! - [`FullMetadataProbeTool`], [`assert_tool_delegates_all`], and
//!   [`assert_tool_delegates_all_except`] verify `Tool` decorator delegation.

pub mod cache_sim;
pub mod extension_conformance;
mod memory_blob;
mod memory_session;
mod mock_ui;
pub mod session_conformance;
pub mod tool_delegation_conformance;

use std::collections::VecDeque;
use std::sync::Mutex;

use loom_core::error::LoomError;
use loom_core::event::ModelEvent;
use loom_core::provider::{ModelProvider, ModelRequest, ModelStream};

pub use cache_sim::{
    CacheSimulationReport, TurnCacheStats, WireProviderFormat, simulate_wire_cache,
};
pub use extension_conformance::{
    ExtensionConformanceReport, assert_conformance_byte_identical,
    run_hook_and_middleware_conformance,
};
pub use memory_blob::MemoryBlobStore;
pub use memory_session::MemorySessionStore;
pub use mock_ui::{MockUiBroker, MockUiCall};
pub use session_conformance::{
    run_file_session_store_crash_conformance, run_session_store_conformance,
};
pub use tool_delegation_conformance::{
    ALL_DELEGATED_TOOL_METHODS, FullMetadataProbeTool, assert_tool_delegates_all,
    assert_tool_delegates_all_except,
};

/// Scripted [`ModelProvider`] returning queued event batches in order and
/// recording every received request for assertions.
pub struct ScriptedProvider {
    name: String,
    responses: Mutex<VecDeque<Vec<ModelEvent>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    pub fn new(responses: Vec<Vec<ModelEvent>>) -> Self {
        Self::named("scripted", responses)
    }

    pub fn named(name: impl Into<String>, responses: Vec<Vec<ModelEvent>>) -> Self {
        Self {
            name: name.into(),
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn remaining_responses(&self) -> usize {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl ModelProvider for ScriptedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request);
        let events = self
            .responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| {
                vec![ModelEvent::Error(LoomError::provider(
                    "no scripted response",
                ))]
            });
        Box::pin(futures::stream::iter(events))
    }
}
