//! Generic adapter mapping [`loom_app_server::ActionAuthorizer`] checks onto
//! a [`PermissionPolicy`] or [`LivePermissionSource`].

use std::sync::Arc;

use loom_app_server::{ActionAuthorizer, PrivilegedAction, PrivilegedActionKind};
use loom_core::{
    ErrorKind, LoomError, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
};

use crate::session::build_policy::LivePermissionSource;

/// Generic [`ActionAuthorizer`] backed by a static [`PermissionPolicy`] or a
/// live [`LivePermissionSource`].
///
/// Converts each [`PrivilegedAction`] into a non-read-only
/// [`PermissionRequest`] with tool name `command:<name>` or `rpc:<method>`
/// (zero hardcoded application names) and fails closed on `Ask`, `Deny`,
/// `UserRejected`, or `TimedOut`.
pub struct PolicyPrivilegedActionAuthorizer {
    source: PolicySource,
}

enum PolicySource {
    Static {
        policy: Arc<dyn PermissionPolicy>,
        mode: PermissionMode,
    },
    Live(LivePermissionSource),
}

impl PolicyPrivilegedActionAuthorizer {
    pub fn new(policy: Arc<dyn PermissionPolicy>, mode: PermissionMode) -> Self {
        Self {
            source: PolicySource::Static { policy, mode },
        }
    }

    pub fn from_live(source: LivePermissionSource) -> Self {
        Self {
            source: PolicySource::Live(source),
        }
    }

    fn request_for(action: &PrivilegedAction, mode: PermissionMode) -> PermissionRequest {
        let prefix = match action.kind {
            PrivilegedActionKind::Command => "command",
            PrivilegedActionKind::CustomRpc => "rpc",
        };
        let tool_name = format!("{prefix}:{}", action.name);
        let call_id = format!("{prefix}:{}", action.session_id);
        let arguments = serde_json::json!({
            "kind": action.kind.as_str(),
            "name": action.name,
            "session_id": action.session_id,
            "params_summary": action.params_summary,
            "origin": action.origin,
        });
        PermissionRequest::new(call_id, tool_name, arguments, mode, false)
    }
}

impl ActionAuthorizer for PolicyPrivilegedActionAuthorizer {
    fn authorize(&self, action: &PrivilegedAction) -> Result<(), LoomError> {
        let decision = match &self.source {
            PolicySource::Static { policy, mode } => {
                let req = Self::request_for(action, mode.clone());
                policy.evaluate(&req)
            }
            PolicySource::Live(live) => {
                let mode = live.mode();
                let req = Self::request_for(action, mode.clone());
                live.evaluate_in_mode(&mode, &req)
            }
        };
        match decision {
            PermissionDecision::Allow => Ok(()),
            PermissionDecision::Ask { reason, .. } => Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "{} `{}` denied (approval required): {reason}",
                    action.kind.as_str(),
                    action.name
                ),
            )
            .with_retryable(false)),
            PermissionDecision::Deny { reason } => Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "{} `{}` denied: {reason}",
                    action.kind.as_str(),
                    action.name
                ),
            )
            .with_retryable(false)),
            PermissionDecision::UserRejected { reason } => Err(LoomError::new(
                ErrorKind::UserRejected,
                format!(
                    "{} `{}` rejected: {reason}",
                    action.kind.as_str(),
                    action.name
                ),
            )
            .with_retryable(false)),
            PermissionDecision::TimedOut { reason } => Err(LoomError::new(
                ErrorKind::ApprovalTimeout,
                format!(
                    "{} `{}` authorization timed out: {reason}",
                    action.kind.as_str(),
                    action.name
                ),
            )
            .with_retryable(false)),
        }
    }
}
