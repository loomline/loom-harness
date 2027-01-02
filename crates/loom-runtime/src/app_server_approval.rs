//! Default runtime approval recorder and lock-free mid-turn permission mode
//! switch handle for protocol sessions.

use std::path::PathBuf;
use std::sync::Arc;

use loom_app_server::{
    ApprovalRecorder, ApprovalScopePlan, PermissionModeSwitchHandle, RememberedApproval,
};
use loom_core::{
    ApprovalMode, ErrorKind, GrantScope, InteractionKind, LoomError, PendingInteraction,
    PermissionMode, PermissionRequest,
};
use loom_policy::{PermissionRule, PolicyEngine, suggest_prefix_rules_or_exact};
use loom_session::SessionStore;

use crate::session::build_policy::{LivePermissionHandle, is_allowed_permission_mode};

/// Lock-free handle wired into [`crate::RuntimeSessionBackend`] so
/// `session/set_permission_mode` succeeds immediately even while a turn or
/// approval holds the backend lock.
pub(crate) struct SessionPermissionModeSwitchHandle {
    pub(crate) live: LivePermissionHandle,
    pub(crate) live_state: crate::session::extensions::LiveSessionState,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) session_id_shared: Arc<std::sync::Mutex<String>>,
    pub(crate) custom_modes: Vec<String>,
}

impl PermissionModeSwitchHandle for SessionPermissionModeSwitchHandle {
    fn set_permission_mode(&self, mode: &str) -> Result<String, LoomError> {
        let trimmed = mode.trim();
        if !is_allowed_permission_mode(trimmed, &self.custom_modes) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown permission mode: {trimmed}"),
            ));
        }
        let session_id = self
            .session_id_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mode = PermissionMode::new(trimmed);
        self.live
            .set_mode_atomic(mode.clone(), self.store.as_ref(), &session_id)?;
        self.live_state.set_permission_mode(&mode);
        Ok(trimmed.to_string())
    }
}

/// Default runtime approval recorder for protocol approvals, scoped by tool
/// annotations, optional workspace root, host-configured protected paths, and
/// optional live policy handle for simulation and immediate session/persistent
/// grant updates.
#[derive(Default, Clone)]
pub struct RuntimeApprovalRecorder {
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
    live: Option<LivePermissionHandle>,
    destination_label: Option<String>,
}

impl std::fmt::Debug for RuntimeApprovalRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeApprovalRecorder")
            .field("workspace_root", &self.workspace_root)
            .field("protected_paths", &self.protected_paths)
            .field("has_live", &self.live.is_some())
            .field("destination_label", &self.destination_label)
            .finish()
    }
}

impl RuntimeApprovalRecorder {
    pub fn new() -> Self {
        Self::default()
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

    pub fn with_destination_label(mut self, label: impl Into<String>) -> Self {
        self.destination_label = Some(label.into());
        self
    }

    pub(crate) fn with_live_permissions(mut self, live: LivePermissionHandle) -> Self {
        self.live = Some(live);
        self
    }

    fn build_engine(&self) -> PolicyEngine {
        if let Some(live) = &self.live {
            return live.engine();
        }
        let mut engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT));
        if let Some(root) = &self.workspace_root {
            engine = engine.with_workspace_root(root.clone());
        }
        if !self.protected_paths.is_empty() {
            engine = engine.with_protected_paths(self.protected_paths.iter().cloned());
        }
        engine
    }

    fn destination(&self) -> String {
        if let Some(label) = &self.destination_label {
            return label.clone();
        }
        if self
            .live
            .as_ref()
            .and_then(LivePermissionHandle::grant_store)
            .is_some()
        {
            "project".to_string()
        } else {
            "session".to_string()
        }
    }
}

struct NoopRememberedApproval;

impl RememberedApproval for NoopRememberedApproval {
    fn matches(&self, _request: &PermissionRequest) -> bool {
        false
    }
}

struct PermissionRuleApproval {
    rules: Vec<PermissionRule>,
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
}

impl RememberedApproval for PermissionRuleApproval {
    fn matches(&self, request: &PermissionRequest) -> bool {
        if request.approval_mode == ApprovalMode::UserOnce {
            return false;
        }
        let mut engine = PolicyEngine::with_rules(
            PermissionMode::new(PermissionMode::DONT_ASK),
            self.rules.clone(),
        );
        if let Some(root) = &self.workspace_root {
            engine = engine.with_workspace_root(root.clone());
        }
        if !self.protected_paths.is_empty() {
            engine = engine.with_protected_paths(self.protected_paths.iter().cloned());
        }
        let mut eval_req = request.clone();
        eval_req.mode = PermissionMode::new(PermissionMode::DONT_ASK);
        eval_req.is_read_only = false;
        eval_req.annotations.read_only_hint = false;
        matches!(
            loom_core::PermissionPolicy::evaluate(&engine, &eval_req),
            loom_core::PermissionDecision::Allow
        )
    }
}

impl ApprovalRecorder for RuntimeApprovalRecorder {
    fn suggest_approval_scopes(&self, request: &PermissionRequest) -> ApprovalScopePlan {
        if request.approval_mode == ApprovalMode::UserOnce {
            return ApprovalScopePlan::once_only(Some(
                "Requires single-use human confirmation".to_string(),
            ));
        }
        let engine = self.build_engine();
        match suggest_prefix_rules_or_exact(request, &engine, &[]) {
            Ok(suggestion) => {
                let summary = suggestion.labels.join(" && ");
                let mut scopes = vec![
                    GrantScope::Once,
                    GrantScope::Session {
                        key: summary.clone(),
                    },
                ];
                if self
                    .live
                    .as_ref()
                    .and_then(LivePermissionHandle::grant_store)
                    .is_some()
                {
                    scopes.push(GrantScope::Persistent {
                        rule: summary,
                        destination: self.destination(),
                    });
                }
                ApprovalScopePlan::with_scopes(scopes, suggestion.labels)
            }
            Err(reason) => ApprovalScopePlan::once_only(Some(reason.to_string())),
        }
    }

    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        if interaction.approval_mode == ApprovalMode::UserOnce {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "single-use approval cannot create a reusable rule",
            )
            .with_retryable(false));
        }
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
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone())
        .with_execution_scope(
            interaction.execution_scope.clone().unwrap_or_default(),
            interaction.execution_scope_label.clone(),
        );
        let engine = self.build_engine();
        let rules = suggest_prefix_rules_or_exact(&request, &engine, &[])
            .map_err(|reason| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "no scoped always-allow rule available for tool `{tool_name}`: {reason}"
                    ),
                )
                .with_retryable(false)
            })?
            .rules;
        if let Some(live) = &self.live {
            live.add_persistent_rules(&rules)?;
            // RuntimePermissionPolicy is the single authoritative evaluator so
            // live overlays and subsequent Ask/Deny rules are never bypassed.
            return Ok(Arc::new(NoopRememberedApproval));
        }
        Ok(Arc::new(PermissionRuleApproval {
            rules,
            workspace_root: self.workspace_root.clone(),
            protected_paths: self.protected_paths.clone(),
        }))
    }

    fn remember_tool_approval_with_scope(
        &self,
        interaction: &PendingInteraction,
        scope: &GrantScope,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        if matches!(scope, GrantScope::Once | GrantScope::Deny { .. }) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "grant scope cannot be recorded as a remembered approval",
            )
            .with_retryable(false));
        }
        if interaction.approval_mode == ApprovalMode::UserOnce {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "single-use approval cannot create a reusable rule",
            )
            .with_retryable(false));
        }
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
        let mut request = PermissionRequest::new(
            &interaction.id,
            tool_name,
            arguments.clone(),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone());
        if let Some(exec_scope) = &interaction.execution_scope {
            request = request.with_execution_scope(
                exec_scope.clone(),
                interaction.execution_scope_label.clone(),
            );
        }
        let engine = self.build_engine();
        let rules = suggest_prefix_rules_or_exact(&request, &engine, &[])
            .map_err(|reason| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "no scoped always-allow rule available for tool `{tool_name}`: {reason}"
                    ),
                )
                .with_retryable(false)
            })?
            .rules;
        if let Some(live) = &self.live {
            match scope {
                GrantScope::Session { .. } => {
                    let cache = live.session_grants();
                    let fp = live.policy_fingerprint();
                    let exec_scope = interaction.execution_scope.as_deref();
                    for rule in &rules {
                        cache.insert_rule(rule.clone(), exec_scope, &fp);
                    }
                    // RuntimePermissionPolicy is the single authoritative evaluator
                    // enforcing (policy_fingerprint, execution_scope) isolation.
                    return Ok(Arc::new(NoopRememberedApproval));
                }
                GrantScope::Persistent { .. } | GrantScope::RuleAmendment { .. } => {
                    live.add_persistent_rules(&rules)?;
                    return Ok(Arc::new(NoopRememberedApproval));
                }
                GrantScope::Once | GrantScope::Deny { .. } => {
                    unreachable!("GrantScope::Once and Deny are rejected before rule derivation")
                }
            }
        }
        Ok(Arc::new(PermissionRuleApproval {
            rules,
            workspace_root: self.workspace_root.clone(),
            protected_paths: self.protected_paths.clone(),
        }))
    }

    fn always_allow_unavailable_reason(&self, interaction: &PendingInteraction) -> Option<String> {
        if interaction.approval_mode == ApprovalMode::UserOnce {
            return Some("Requires single-use human confirmation".to_string());
        }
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
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations.clone());
        let engine = self.build_engine();
        suggest_prefix_rules_or_exact(&request, &engine, &[])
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
    fn remembered_rule_approval_never_matches_unrelated_readonly_tool() {
        let approval = PermissionRuleApproval {
            rules: vec![
                PermissionRule::new("run_cmd", loom_core::PermissionDecision::allow())
                    .with_command("cargo test *"),
            ],
            workspace_root: None,
            protected_paths: Vec::new(),
        };
        let readonly_req = PermissionRequest::new(
            "call-ro",
            "read_file",
            json!({"path": ".env"}),
            PermissionMode::new(PermissionMode::DEFAULT),
            true,
        )
        .with_annotations(ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        });
        assert!(!approval.matches(&readonly_req));
    }

    #[test]
    fn remember_tool_approval_with_live_policy_returns_noop_for_overlays_and_ask_rules() {
        use crate::permission::PermissionOverlayFn;
        use crate::permission_grants::SessionGrantCache;
        use crate::session::build_policy::{LivePermissionHandle, LivePermissionPolicyState};
        use loom_core::PermissionDecision;

        let overlay = Arc::new(PermissionOverlayFn(|req: &PermissionRequest, base, _| {
            if req.tool_name == "run_cmd" {
                PermissionDecision::ask("overlay requires approval")
            } else {
                base
            }
        }));
        let live = LivePermissionHandle::new(
            LivePermissionPolicyState::new(
                PermissionMode::new(PermissionMode::DEFAULT),
                Vec::new(),
                PathBuf::from("/workspace"),
                Vec::new(),
                None,
            ),
            SessionGrantCache::new(),
            Some(overlay),
            None,
        );
        let recorder = RuntimeApprovalRecorder::new()
            .with_workspace_root("/workspace")
            .with_live_permissions(live.clone());
        let annotations = ToolAnnotations {
            shell_command_arg: Some("command".to_string()),
            ..ToolAnnotations::default()
        };
        let interaction = PendingInteraction::new(
            "call-1",
            InteractionKind::ToolApproval {
                call_id: "call-1".to_string(),
                tool_name: "run_cmd".to_string(),
                arguments: json!({"command": "cargo test"}),
                annotations: annotations.clone(),
                reason: Some("needs approval".to_string()),
            },
        );
        let req = PermissionRequest::new(
            "call-1",
            "run_cmd",
            json!({"command": "cargo test"}),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        )
        .with_annotations(annotations);

        let remembered = recorder.remember_tool_approval(&interaction).unwrap();
        assert!(!remembered.matches(&req));
        assert!(matches!(
            loom_core::PermissionPolicy::evaluate(&live.policy(), &req),
            PermissionDecision::Ask { .. }
        ));

        // Even with a restrictive Ask rule added later, the returned handle stays a no-op.
        let ask_rule = PermissionRule::new("run_cmd", PermissionDecision::ask("ask again"));
        live.add_persistent_rules(&[ask_rule]).unwrap();
        assert!(!remembered.matches(&req));
    }

    #[test]
    fn remember_tool_approval_propagates_control_char_and_simulation_rejections() {
        use crate::permission_grants::SessionGrantCache;
        use crate::session::build_policy::{LivePermissionHandle, LivePermissionPolicyState};
        use loom_core::PermissionDecision;

        let annotations = ToolAnnotations {
            shell_command_arg: Some("command".to_string()),
            ..ToolAnnotations::default()
        };

        // Control chars (\x1b) must be rejected in both remember methods.
        let control_interaction = PendingInteraction::new(
            "call-esc",
            InteractionKind::ToolApproval {
                call_id: "call-esc".to_string(),
                tool_name: "run_cmd".to_string(),
                arguments: json!({"command": "echo \x1b[31mhi"}),
                annotations: annotations.clone(),
                reason: Some("needs approval".to_string()),
            },
        );
        let recorder = RuntimeApprovalRecorder::new().with_workspace_root("/workspace");
        let err = recorder
            .remember_tool_approval(&control_interaction)
            .err()
            .expect("control chars must be rejected");
        assert!(
            err.message.contains("control characters"),
            "unexpected error: {}",
            err.message
        );
        let scoped_err = recorder
            .remember_tool_approval_with_scope(
                &control_interaction,
                &GrantScope::Session {
                    key: "echo".to_string(),
                },
            )
            .err()
            .expect("control chars must be rejected with scope");
        assert!(
            scoped_err.message.contains("control characters"),
            "unexpected error: {}",
            scoped_err.message
        );

        // Explicit Ask rule causing SimulationFailed must be rejected in both methods.
        let ask_rule = PermissionRule::new("run_cmd", PermissionDecision::ask("always confirm"))
            .with_command("cargo test*");
        let live = LivePermissionHandle::new(
            LivePermissionPolicyState::new(
                PermissionMode::new(PermissionMode::DEFAULT),
                vec![ask_rule],
                PathBuf::from("/workspace"),
                Vec::new(),
                None,
            ),
            SessionGrantCache::new(),
            None,
            None,
        );
        let live_recorder = RuntimeApprovalRecorder::new()
            .with_workspace_root("/workspace")
            .with_live_permissions(live);
        let sim_interaction = PendingInteraction::new(
            "call-sim",
            InteractionKind::ToolApproval {
                call_id: "call-sim".to_string(),
                tool_name: "run_cmd".to_string(),
                arguments: json!({"command": "cargo test --lib"}),
                annotations,
                reason: Some("explicit ask rule".to_string()),
            },
        );
        let sim_err = live_recorder
            .remember_tool_approval(&sim_interaction)
            .err()
            .expect("simulation failure must be rejected");
        assert!(
            sim_err.message.contains("policy simulation"),
            "unexpected error: {}",
            sim_err.message
        );
        let sim_scoped_err = live_recorder
            .remember_tool_approval_with_scope(
                &sim_interaction,
                &GrantScope::Session {
                    key: "cargo test".to_string(),
                },
            )
            .err()
            .expect("simulation failure must be rejected with scope");
        assert!(
            sim_scoped_err.message.contains("policy simulation"),
            "unexpected error: {}",
            sim_scoped_err.message
        );
    }

    #[test]
    fn remember_tool_approval_with_scope_rejects_once_and_deny() {
        use crate::permission_grants::SessionGrantCache;
        use crate::session::build_policy::{LivePermissionHandle, LivePermissionPolicyState};

        let annotations = ToolAnnotations {
            shell_command_arg: Some("command".to_string()),
            ..ToolAnnotations::default()
        };
        let interaction = PendingInteraction::new(
            "call-reject-scope",
            InteractionKind::ToolApproval {
                call_id: "call-reject-scope".to_string(),
                tool_name: "run_cmd".to_string(),
                arguments: json!({"command": "cargo test"}),
                annotations,
                reason: Some("needs approval".to_string()),
            },
        );
        let live = LivePermissionHandle::new(
            LivePermissionPolicyState::new(
                PermissionMode::new(PermissionMode::DEFAULT),
                Vec::new(),
                PathBuf::from("/workspace"),
                Vec::new(),
                None,
            ),
            SessionGrantCache::new(),
            None,
            None,
        );
        let recorders = [
            RuntimeApprovalRecorder::new().with_workspace_root("/workspace"),
            RuntimeApprovalRecorder::new()
                .with_workspace_root("/workspace")
                .with_live_permissions(live),
        ];
        for recorder in &recorders {
            for scope in [GrantScope::Once, GrantScope::Deny { rule: None }] {
                let err = recorder
                    .remember_tool_approval_with_scope(&interaction, &scope)
                    .err()
                    .expect("Once and Deny scopes must be rejected");
                assert_eq!(err.kind, ErrorKind::InvalidRequest);
                assert!(!err.retryable);
                assert_eq!(
                    err.message,
                    "grant scope cannot be recorded as a remembered approval"
                );
            }
        }
    }
}
