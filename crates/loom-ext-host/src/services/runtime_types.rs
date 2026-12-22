//! Host-owned runtime control, wake, and settings types for extension orchestration.

use std::time::Duration;

use loom_core::AgentInput;
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_CONSECUTIVE_TURNS: u32 = 16;
pub const DEFAULT_MAX_PENDING_INPUTS: usize = 64;
pub const DEFAULT_MODEL_JOB_TIMEOUT_MS: u64 = 120_000;

/// Runtime limits for extension-driven input admission and auxiliary model jobs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRuntimeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_consecutive_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pending_inputs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_job_timeout_ms: Option<u64>,
}

impl ExtensionRuntimeSettings {
    pub fn max_consecutive_turns(&self) -> u32 {
        self.max_consecutive_turns
            .unwrap_or(DEFAULT_MAX_CONSECUTIVE_TURNS)
    }

    pub fn max_pending_inputs(&self) -> usize {
        self.max_pending_inputs
            .unwrap_or(DEFAULT_MAX_PENDING_INPUTS)
    }

    pub fn model_job_timeout_ms(&self) -> u64 {
        self.model_job_timeout_ms
            .unwrap_or(DEFAULT_MODEL_JOB_TIMEOUT_MS)
    }

    pub fn model_job_timeout(&self) -> Duration {
        Duration::from_millis(self.model_job_timeout_ms())
    }

    pub fn is_default(&self) -> bool {
        self.max_consecutive_turns.is_none()
            && self.max_pending_inputs.is_none()
            && self.model_job_timeout_ms.is_none()
    }

    pub fn merged_with(&self, overlay: &Self) -> Self {
        Self {
            max_consecutive_turns: overlay.max_consecutive_turns.or(self.max_consecutive_turns),
            max_pending_inputs: overlay.max_pending_inputs.or(self.max_pending_inputs),
            model_job_timeout_ms: overlay.model_job_timeout_ms.or(self.model_job_timeout_ms),
        }
    }
}

/// One queued extension wake input taken from the host admission queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionWakeInput {
    pub input: AgentInput,
    pub queue_only: bool,
}

/// Guarded session control action requested by an extension or host controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SessionControlRequest {
    Compact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    Fork {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
    },
    SwitchSession {
        session_id: String,
    },
    NavigateTree {
        entry_id: String,
    },
    Rename {
        title: String,
    },
    Reload,
    Shutdown,
}
