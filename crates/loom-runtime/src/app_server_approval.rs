//! Default runtime approval recorder for protocol `approved_always`
//! resolutions, scoped by tool annotations, optional workspace root, and
//! host-configured protected paths.

use std::path::PathBuf;
use std::sync::Arc;

use loom_app_server::{ApprovalRecorder, RememberedApproval};
use loom_core::{
    ErrorKind, InteractionKind, LoomError, PendingInteraction, PermissionMode, PermissionRequest,
};
use loom_policy::PermissionRule;

/// Default runtime approval recorder for protocol `approved_always`
/// resolutions. It builds an annotation-scoped allow rule matcher that the
/// app-server keeps for the session connection; hosts that persist approvals
/// across processes inject a different recorder through
/// [`crate::RuntimeSessionBackend::with_approval_recorder`].
#[derive(Debug, Default, Clone)]
pub struct RuntimeApprovalRecorder {
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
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
}

struct PermissionRuleApproval {
    rules: Vec<PermissionRule>,
    workspace_root: Option<PathBuf>,
    protected_paths: Vec<String>,
}

impl RememberedApproval for PermissionRuleApproval {
    fn matches(&self, request: &PermissionRequest) -> bool {
        let mut engine = loom_policy::PolicyEngine::with_rules(
            PermissionMode::new(PermissionMode::DONT_ASK),
            self.rules.clone(),
        );
        if let Some(root) = &self.workspace_root {
            engine = engine.with_workspace_root(root.clone());
        }
        if !self.protected_paths.is_empty() {
            engine = engine.with_protected_paths(self.protected_paths.iter().cloned());
        }
        matches!(
            loom_core::PermissionPolicy::evaluate(&engine, request),
            loom_core::PermissionDecision::Allow
        )
    }
}

impl ApprovalRecorder for RuntimeApprovalRecorder {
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
            PermissionMode::new(PermissionMode::DEFAULT),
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
        Ok(Arc::new(PermissionRuleApproval {
            rules,
            workspace_root: self.workspace_root.clone(),
            protected_paths: self.protected_paths.clone(),
        }))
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
            PermissionMode::new(PermissionMode::DEFAULT),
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
