//! Host-facing serde configuration for subagent delegation.
//!
//! These types are the transport-neutral schema for `[subagent]` and
//! `[subagents.<name>]` config tables. Hosts own loading and layering; the
//! framework owns defaults, validation, and resolution into runtime types.

use serde::{Deserialize, Serialize};

use loom_core::PermissionMode;
use loom_core::error::LoomError;

use crate::budget::RolloutBudgetConfig;
use crate::definition::SubagentDefinition;
use crate::runtime::SubagentLimits;

/// Default cap on retained in-memory background child entries.
pub const DEFAULT_MAX_BACKGROUND_CHILDREN: usize = 64;

/// What to do with a delegated child's git worktree after its run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCleanup {
    /// Leave the worktree on disk for review (default).
    #[default]
    Keep,
    /// Remove the worktree after a successful child run.
    CleanOnSuccess,
    /// Remove the worktree after the run regardless of success.
    Clean,
}

/// What to do with a delegated child's session record after its run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionCleanup {
    /// Keep the child session inspectable (default).
    #[default]
    Keep,
    /// Delete the child session after a failed or timed-out child run.
    DeleteOnFailure,
}

impl ChildSessionCleanup {
    /// Whether a failed or timed-out child session record is deleted.
    pub fn deletes_on_failure(self) -> bool {
        matches!(self, Self::DeleteOnFailure)
    }
}

/// `[subagent]`: bounds and policy for delegated child agents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubagentSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
    /// Default timeout in milliseconds for child runs whose definition omits
    /// `timeout_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_cleanup: Option<WorktreeCleanup>,
    /// Whether failed or timed-out child session records are deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_cleanup: Option<ChildSessionCleanup>,
    /// Default background execution mode when a delegation omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_background: Option<bool>,
    /// Cap on in-memory tracked background children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_background_children: Option<usize>,
    /// Shared rollout token budget for the session and its subagents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<SubagentBudgetSettings>,
}

/// `[subagent.budget]`: shared weighted token budget across the session tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentBudgetSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Fail turns when exhausted; defaults to true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforce_limit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder_at_remaining_tokens: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_token_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_token_weight: Option<f64>,
}

impl SubagentBudgetSettings {
    pub fn merged_with(&self, overlay: &Self) -> Self {
        Self {
            enabled: overlay.enabled.or(self.enabled),
            enforce_limit: overlay.enforce_limit.or(self.enforce_limit),
            limit_tokens: overlay.limit_tokens.or(self.limit_tokens),
            reminder_at_remaining_tokens: overlay
                .reminder_at_remaining_tokens
                .clone()
                .or_else(|| self.reminder_at_remaining_tokens.clone()),
            sampling_token_weight: overlay.sampling_token_weight.or(self.sampling_token_weight),
            prefill_token_weight: overlay.prefill_token_weight.or(self.prefill_token_weight),
        }
    }

    pub fn validate(&self) -> Result<(), LoomError> {
        let enabled = self.enabled.unwrap_or(false);
        if enabled && self.limit_tokens.is_none() {
            return Err(LoomError::config(
                "subagent budget limit_tokens is required when budget is enabled",
            ));
        }
        if let Some(limit_tokens) = self.limit_tokens {
            if limit_tokens == 0 {
                return Err(LoomError::config(
                    "subagent budget limit_tokens must be at least 1",
                ));
            }
            if let Some(thresholds) = &self.reminder_at_remaining_tokens {
                for &threshold in thresholds {
                    if threshold == 0 {
                        return Err(LoomError::config(
                            "subagent budget reminder threshold must be at least 1",
                        ));
                    }
                    if threshold >= limit_tokens {
                        return Err(LoomError::config(
                            "subagent budget reminder threshold must be less than limit_tokens",
                        ));
                    }
                }
            }
        } else if let Some(thresholds) = &self.reminder_at_remaining_tokens
            && thresholds.contains(&0)
        {
            return Err(LoomError::config(
                "subagent budget reminder threshold must be at least 1",
            ));
        }
        for (name, weight) in [
            ("sampling_token_weight", self.sampling_token_weight),
            ("prefill_token_weight", self.prefill_token_weight),
        ] {
            if let Some(weight) = weight
                && (!weight.is_finite() || weight < 0.0)
            {
                return Err(LoomError::config(format!(
                    "subagent budget {name} must be finite and non-negative"
                )));
            }
        }
        Ok(())
    }
}

impl SubagentSettings {
    pub fn resolved(&self) -> SubagentLimits {
        let defaults = SubagentLimits::default();
        SubagentLimits::new(
            self.max_concurrent.unwrap_or(defaults.max_concurrent),
            self.max_turns.unwrap_or(defaults.max_turns),
        )
        .with_max_depth(self.max_depth.unwrap_or(defaults.max_depth))
    }

    pub fn resolved_timeout_ms(&self) -> Option<u64> {
        self.timeout_ms
    }

    pub fn resolved_worktree_cleanup(&self) -> WorktreeCleanup {
        self.worktree_cleanup.unwrap_or_default()
    }

    pub fn resolved_child_session_cleanup(&self) -> ChildSessionCleanup {
        self.child_session_cleanup.unwrap_or_default()
    }

    pub fn resolved_default_background(&self) -> bool {
        self.default_background.unwrap_or(false)
    }

    pub fn resolved_max_background_children(&self) -> usize {
        self.max_background_children
            .unwrap_or(DEFAULT_MAX_BACKGROUND_CHILDREN)
    }

    /// Resolve the rollout budget config, or `None` when the budget is absent
    /// or disabled.
    pub fn resolved_budget(&self) -> Option<RolloutBudgetConfig> {
        let budget = self.budget.as_ref()?;
        if !budget.enabled.unwrap_or(false) {
            return None;
        }
        let limit_tokens = budget.limit_tokens?;
        Some(RolloutBudgetConfig {
            limit_tokens,
            enforce_limit: budget.enforce_limit.unwrap_or(true),
            reminder_at_remaining_tokens: budget
                .reminder_at_remaining_tokens
                .clone()
                .unwrap_or_default(),
            sampling_token_weight: budget.sampling_token_weight.unwrap_or(1.0),
            prefill_token_weight: budget.prefill_token_weight.unwrap_or(1.0),
        })
    }

    pub fn validate(&self) -> Result<(), LoomError> {
        for (name, value) in [
            ("max_concurrent", self.max_concurrent),
            ("max_turns", self.max_turns),
            ("max_depth", self.max_depth),
            ("max_background_children", self.max_background_children),
        ] {
            if value == Some(0) {
                return Err(LoomError::config(format!(
                    "subagent {name} must be at least 1"
                )));
            }
        }
        if self.timeout_ms == Some(0) {
            return Err(LoomError::config("subagent timeout_ms must be at least 1"));
        }
        if let Some(budget) = &self.budget {
            budget.validate()?;
        }
        Ok(())
    }

    /// Layer `overlay` over `self`: overlay fields win, and budgets merge
    /// recursively field by field.
    pub fn merged_with(&self, overlay: &Self) -> Self {
        SubagentSettings {
            max_concurrent: overlay.max_concurrent.or(self.max_concurrent),
            max_turns: overlay.max_turns.or(self.max_turns),
            max_depth: overlay.max_depth.or(self.max_depth),
            timeout_ms: overlay.timeout_ms.or(self.timeout_ms),
            worktree_cleanup: overlay.worktree_cleanup.or(self.worktree_cleanup),
            child_session_cleanup: overlay.child_session_cleanup.or(self.child_session_cleanup),
            default_background: overlay.default_background.or(self.default_background),
            max_background_children: overlay
                .max_background_children
                .or(self.max_background_children),
            budget: match (&self.budget, &overlay.budget) {
                (Some(base), Some(overlay)) => Some(base.merged_with(overlay)),
                (Some(base), None) => Some(base.clone()),
                (None, Some(overlay)) => Some(overlay.clone()),
                (None, None) => None,
            },
        }
    }
}

/// `[subagents.<name>]`: one named child definition.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinitionConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl SubagentDefinitionConfig {
    pub fn to_definition(&self, name: &str) -> SubagentDefinition {
        SubagentDefinition {
            name: name.to_string(),
            description: self.description.clone(),
            prompt: self.prompt.clone(),
            model: self.model.clone(),
            tools: self.tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            permission_mode: self.permission_mode.clone(),
            max_turns: self.max_turns,
            timeout_ms: self.timeout_ms,
        }
    }
}
