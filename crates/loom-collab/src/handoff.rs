//! Domain-agnostic orchestrator successor handoff contracts.

use std::collections::BTreeMap;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::validate_safe_id;

/// Structured state descriptor passed when handing orchestration off to a
/// successor session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandoffDescriptor {
    pub from_session_id: String,
    pub scope_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub milestone_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl HandoffDescriptor {
    /// Validates required identity/summary fields and safe board identifier.
    pub fn validate(&self) -> Result<(), LoomError> {
        if self.from_session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "handoff `from_session_id` must not be empty",
            ));
        }
        validate_safe_id("scope_id", &self.scope_id)?;
        if self.summary.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "handoff `summary` must not be empty",
            ));
        }
        if let Some(board_id) = &self.board_id {
            validate_safe_id("board_id", board_id)?;
        }
        if self.constraints.iter().any(|c| c.trim().is_empty()) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "handoff `constraints` must not contain empty entries",
            ));
        }
        if self.state_refs.iter().any(|r| r.trim().is_empty()) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "handoff `state_refs` must not contain empty entries",
            ));
        }
        if self.milestone_names.iter().any(|m| m.trim().is_empty()) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "handoff `milestone_names` must not contain empty entries",
            ));
        }
        if let Some(profile) = &self.profile
            && profile.trim().is_empty()
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "handoff `profile` must not be empty when provided",
            ));
        }
        Ok(())
    }
}

/// Outcome returned when a successor session is created for a handoff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandoffResult {
    pub new_session_id: String,
    pub descriptor: HandoffDescriptor,
}

/// Host-supplied handler creating and initializing a successor session.
#[async_trait]
pub trait SessionHandoffHandler: Send + Sync {
    async fn handoff(&self, descriptor: HandoffDescriptor) -> Result<HandoffResult, LoomError>;
}
