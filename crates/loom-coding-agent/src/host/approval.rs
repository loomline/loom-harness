//! Always-allow approval recording for harness runtime sessions.
//!
//! The app-server records `approved_always` decisions through an
//! [`ApprovalRecorder`]. Coding-agent approvals append an annotation-scoped
//! allow rule to the user config and queue the same rule for the next session
//! policy rebuild.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_app_server::{ApprovalRecorder, RememberedApproval};
use loom_core::{ErrorKind, InteractionKind, LoomError, PendingInteraction, PermissionRequest};
use loom_policy::PermissionRule;

use crate::config;

struct PermissionRuleMatcher {
    rules: Vec<PermissionRule>,
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
}

impl RememberedApproval for PermissionRuleMatcher {
    fn matches(&self, request: &PermissionRequest) -> bool {
        if request.approval_mode == loom_core::ApprovalMode::UserOnce {
            return false;
        }
        let mut engine = loom_policy::PolicyEngine::with_rules(
            loom_core::PermissionMode::new(loom_core::PermissionMode::DONT_ASK),
            self.rules.clone(),
        );
        if let Some(root) = &self.workspace_root {
            engine = engine.with_workspace_root(root.clone());
        }
        if !self.protected_paths.is_empty() {
            engine = engine.with_protected_paths(self.protected_paths.iter().cloned());
        }
        let mut eval_req = request.clone();
        eval_req.mode = loom_core::PermissionMode::new(loom_core::PermissionMode::DONT_ASK);
        eval_req.is_read_only = false;
        eval_req.annotations.read_only_hint = false;
        matches!(
            loom_core::PermissionPolicy::evaluate(&engine, &eval_req),
            loom_core::PermissionDecision::Allow
        )
    }
}

/// Persists always-allow approvals into the user config and queues the rule so
/// a host applies it through [`loom_runtime::RuntimeSession::add_permission_rules`]
/// without holding a mutable session borrow during approval handling.
pub struct CodingApprovalRecorder {
    user_config_path: Arc<Mutex<PathBuf>>,
    pending_rules: Arc<Mutex<Vec<PermissionRule>>>,
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
}

impl CodingApprovalRecorder {
    pub fn new(
        user_config_path: impl Into<PathBuf>,
        pending_rules: Arc<Mutex<Vec<PermissionRule>>>,
    ) -> Self {
        Self {
            user_config_path: Arc::new(Mutex::new(user_config_path.into())),
            pending_rules,
            workspace_root: None,
            protected_paths: Vec::new(),
        }
    }

    /// Recorder whose config path tracks a shared slot, so a host retargeting
    /// its user config after construction keeps persisting to the new file.
    pub(crate) fn with_shared_path(
        user_config_path: Arc<Mutex<PathBuf>>,
        pending_rules: Arc<Mutex<Vec<PermissionRule>>>,
    ) -> Self {
        Self {
            user_config_path,
            pending_rules,
            workspace_root: None,
            protected_paths: Vec::new(),
        }
    }

    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    pub fn with_protected_paths(
        mut self,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.protected_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    pub fn pending_rules(&self) -> Arc<Mutex<Vec<PermissionRule>>> {
        Arc::clone(&self.pending_rules)
    }

    fn user_config_path(&self) -> PathBuf {
        self.user_config_path
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl ApprovalRecorder for CodingApprovalRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        let InteractionKind::ToolApproval {
            tool_name,
            arguments,
            annotations,
            ..
        } = &interaction.kind
        else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "only tool approvals can be remembered",
            ));
        };
        let request = PermissionRequest::new(
            &interaction.id,
            tool_name,
            arguments.clone(),
            loom_core::PermissionMode::new(loom_core::PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone());
        let rules = crate::permission::scoped_always_allow_rules_checked(
            &request,
            self.workspace_root.as_deref(),
            &self.protected_paths,
        )
        .map_err(|reason| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("no scoped always-allow rule available for tool `{tool_name}`: {reason}"),
            )
            .with_retryable(false)
        })?;
        let mut pending = self
            .pending_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Repeated decisions in one runtime must not append duplicate rules to
        // the user config file.
        for rule in &rules {
            if !pending.contains(rule) {
                config::append_permission_rule(&self.user_config_path(), rule)?;
                pending.push(rule.clone());
            }
        }
        drop(pending);
        Ok(Arc::new(PermissionRuleMatcher {
            rules,
            workspace_root: self.workspace_root.clone(),
            protected_paths: self.protected_paths.clone(),
        }))
    }

    fn remember_tool_approval_with_scope(
        &self,
        interaction: &PendingInteraction,
        scope: &loom_core::GrantScope,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        match scope {
            loom_core::GrantScope::Session { .. } => {
                let InteractionKind::ToolApproval {
                    tool_name,
                    arguments,
                    annotations,
                    ..
                } = &interaction.kind
                else {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        "only tool approvals can be remembered",
                    ));
                };
                let request = PermissionRequest::new(
                    &interaction.id,
                    tool_name,
                    arguments.clone(),
                    loom_core::PermissionMode::new(loom_core::PermissionMode::DEFAULT),
                    false,
                )
                .with_annotations(annotations.clone());
                let rules = crate::permission::scoped_always_allow_rules_checked(
                    &request,
                    self.workspace_root.as_deref(),
                    &self.protected_paths,
                )
                .map_err(|reason| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "no scoped always-allow rule available for tool `{tool_name}`: {reason}"
                        ),
                    )
                    .with_retryable(false)
                })?;
                Ok(Arc::new(PermissionRuleMatcher {
                    rules,
                    workspace_root: self.workspace_root.clone(),
                    protected_paths: self.protected_paths.clone(),
                }))
            }
            loom_core::GrantScope::RuleAmendment { .. }
            | loom_core::GrantScope::Persistent { .. } => self.remember_tool_approval(interaction),
            loom_core::GrantScope::Once | loom_core::GrantScope::Deny { .. } => {
                Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "grant scope cannot be recorded as a remembered approval",
                ))
            }
        }
    }

    fn always_allow_unavailable_reason(&self, interaction: &PendingInteraction) -> Option<String> {
        let InteractionKind::ToolApproval {
            tool_name,
            arguments,
            annotations,
            ..
        } = &interaction.kind
        else {
            return Some("only tool approvals can be remembered".to_string());
        };
        let request = PermissionRequest::new(
            &interaction.id,
            tool_name,
            arguments.clone(),
            loom_core::PermissionMode::new(loom_core::PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone());
        crate::permission::scoped_always_allow_rules_checked(
            &request,
            self.workspace_root.as_deref(),
            &self.protected_paths,
        )
        .err()
        .map(|reason| reason.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::ToolAnnotations;
    use serde_json::json;

    #[test]
    fn remembered_rule_matcher_never_matches_unrelated_readonly_tool() {
        let matcher = PermissionRuleMatcher {
            rules: vec![
                PermissionRule::new("bash", loom_core::PermissionDecision::allow())
                    .with_command("cargo test *"),
            ],
            workspace_root: None,
            protected_paths: Vec::new(),
        };
        let readonly_req = PermissionRequest::new(
            "call-ro",
            "read",
            json!({"path": ".env"}),
            loom_core::PermissionMode::new(loom_core::PermissionMode::DEFAULT),
            true,
        )
        .with_annotations(ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        });
        assert!(!matcher.matches(&readonly_req));
    }
}
