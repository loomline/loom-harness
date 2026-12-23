//! Concrete [`ExecutionServices`] facade attached to runtime invocations.

use std::collections::BTreeMap;
use std::sync::Arc;

use loom_artifacts::ScopedArtifactFacade;
use loom_core::ExecutionServices;
use serde_json::Value;

use crate::services::Clock;

/// Host-configurable implementation of [`ExecutionServices`] carrying an
/// optional [`ScopedArtifactFacade`], injected clock, and bounded host metadata.
#[derive(Clone)]
pub struct RuntimeExecutionServices {
    service_name: String,
    clock: Arc<dyn Clock>,
    artifacts: Option<Arc<ScopedArtifactFacade>>,
    metadata: BTreeMap<String, Value>,
}

impl RuntimeExecutionServices {
    pub fn new(service_name: impl Into<String>, clock: Arc<dyn Clock>) -> Self {
        Self {
            service_name: service_name.into(),
            clock,
            artifacts: None,
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_artifacts(mut self, artifacts: Option<Arc<ScopedArtifactFacade>>) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub fn with_metadata(mut self, metadata: BTreeMap<String, Value>) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn artifacts(&self) -> Option<&Arc<ScopedArtifactFacade>> {
        self.artifacts.as_ref()
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn metadata(&self) -> &BTreeMap<String, Value> {
        &self.metadata
    }
}

impl ExecutionServices for RuntimeExecutionServices {
    fn service_name(&self) -> &str {
        &self.service_name
    }

    fn now_unix_ms(&self) -> Option<u64> {
        Some(self.clock.now_unix_ms())
    }
}
