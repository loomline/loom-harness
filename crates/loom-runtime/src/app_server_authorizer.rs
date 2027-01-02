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
                let req = Self::request_for(action, live.mode());
                live.evaluate(&req)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::permission::PermissionOverlayFn;
    use crate::permission_grants::SessionGrantCache;
    use crate::session::build_policy::{LivePermissionHandle, LivePermissionPolicyState};

    #[test]
    fn live_authorizer_enforces_permission_overlay_for_privileged_actions() {
        let overlay = Arc::new(PermissionOverlayFn(
            |req: &PermissionRequest, base, _| match req.tool_name.as_str() {
                "command:restricted" => PermissionDecision::deny("blocked by overlay"),
                "rpc:admin.mutate" => PermissionDecision::ask("overlay requires approval"),
                _ => base,
            },
        ));
        let live = LivePermissionHandle::new(
            LivePermissionPolicyState::new(
                PermissionMode::new(PermissionMode::BYPASS),
                Vec::new(),
                PathBuf::from("/workspace"),
                Vec::new(),
                None,
            ),
            SessionGrantCache::new(),
            Some(overlay),
            None,
        );
        let authorizer = PolicyPrivilegedActionAuthorizer::from_live(live.source());

        let denied_cmd = PrivilegedAction {
            kind: PrivilegedActionKind::Command,
            name: "restricted".to_string(),
            session_id: "sess-1".to_string(),
            params_summary: None,
            origin: Some("rpc".to_string()),
        };
        let err = authorizer.authorize(&denied_cmd).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);
        assert!(err.message.contains("blocked by overlay"), "{err}");

        let asked_rpc = PrivilegedAction {
            kind: PrivilegedActionKind::CustomRpc,
            name: "admin.mutate".to_string(),
            session_id: "sess-1".to_string(),
            params_summary: None,
            origin: Some("rpc".to_string()),
        };
        let err = authorizer.authorize(&asked_rpc).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Permission);
        assert!(err.message.contains("approval required"), "{err}");

        let allowed_cmd = PrivilegedAction {
            kind: PrivilegedActionKind::Command,
            name: "safe".to_string(),
            session_id: "sess-1".to_string(),
            params_summary: None,
            origin: Some("rpc".to_string()),
        };
        assert!(authorizer.authorize(&allowed_cmd).is_ok());
    }
}
