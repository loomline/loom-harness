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

struct PermissionRuleMatcher(PermissionRule);

impl RememberedApproval for PermissionRuleMatcher {
    fn matches(&self, request: &PermissionRequest) -> bool {
        self.0.matches(request)
    }
}

/// Persists always-allow approvals into the user config and queues the rule so
/// a host applies it through [`loom_runtime::RuntimeSession::add_permission_rules`]
/// without holding a mutable session borrow during approval handling.
pub struct CodingApprovalRecorder {
    user_config_path: Arc<Mutex<PathBuf>>,
    pending_rules: Arc<Mutex<Vec<PermissionRule>>>,
}

impl CodingApprovalRecorder {
    pub fn new(
        user_config_path: impl Into<PathBuf>,
        pending_rules: Arc<Mutex<Vec<PermissionRule>>>,
    ) -> Self {
        Self {
            user_config_path: Arc::new(Mutex::new(user_config_path.into())),
            pending_rules,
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
        }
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
        let rule = crate::permission::always_allow_rule(tool_name, arguments, annotations);
        let mut pending = self
            .pending_rules
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Repeated decisions in one runtime must not append duplicate rules to
        // the user config file.
        if !pending.contains(&rule) {
            config::append_permission_rule(&self.user_config_path(), &rule)?;
            pending.push(rule.clone());
        }
        drop(pending);
        Ok(Arc::new(PermissionRuleMatcher(rule)))
    }
}
