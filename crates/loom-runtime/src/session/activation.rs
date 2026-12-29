//! Branch-aware persistence for active tool groups and individually activated
//! tools stored in `SessionMetadata("toolkit", "activation")`.

use loom_core::{LoomError, Toolkit};
use loom_session::{Session, session_metadata_value, set_session_metadata};
use serde::{Deserialize, Serialize};

use super::RuntimeSession;

pub const TOOLKIT_METADATA_NAMESPACE: &str = "toolkit";
pub const TOOLKIT_ACTIVATION_KEY: &str = "activation";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedToolkitActivation {
    #[serde(default)]
    pub(crate) groups: Vec<String>,
    #[serde(default)]
    pub(crate) tools: Vec<String>,
}

pub(crate) fn normalize_names(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

pub(crate) fn read_persisted_activation(session: &Session) -> (Vec<String>, Vec<String>) {
    let Some(value) =
        session_metadata_value(session, TOOLKIT_METADATA_NAMESPACE, TOOLKIT_ACTIVATION_KEY)
    else {
        return (Vec::new(), Vec::new());
    };
    let Ok(parsed) = serde_json::from_value::<PersistedToolkitActivation>(value) else {
        return (Vec::new(), Vec::new());
    };
    (
        normalize_names(parsed.groups),
        normalize_names(parsed.tools),
    )
}

fn persisted_activation_matches(session: &Session, groups: &[String], tools: &[String]) -> bool {
    let Some(value) =
        session_metadata_value(session, TOOLKIT_METADATA_NAMESPACE, TOOLKIT_ACTIVATION_KEY)
    else {
        return false;
    };
    let Ok(parsed) = serde_json::from_value::<PersistedToolkitActivation>(value) else {
        return false;
    };
    normalize_names(parsed.groups) == groups && normalize_names(parsed.tools) == tools
}

impl RuntimeSession {
    /// Active tool group names on the current toolkit (sorted for determinism).
    pub fn activated_groups(&self) -> Vec<String> {
        normalize_names(self.toolkit.active_groups())
    }

    /// Individually activated tool names on the current toolkit (sorted).
    pub fn activated_tools(&self) -> Vec<String> {
        self.toolkit.extra_active_tools()
    }

    /// Sync in-memory activation tracking from the current toolkit and persist
    /// `SessionMetadata("toolkit", "activation")` when the effective set
    /// changed relative to the last tracked or persisted state.
    pub fn sync_toolkit_activation(&mut self) -> Result<bool, LoomError> {
        let groups = normalize_names(self.toolkit.active_groups());
        let tools = normalize_names(self.toolkit.extra_active_tools());
        let changed_in_memory = groups != self.activated_groups || tools != self.activated_tools;
        if !changed_in_memory {
            return Ok(false);
        }
        self.activated_groups = groups.clone();
        self.activated_tools = tools.clone();

        let session = self.load_session()?;
        if persisted_activation_matches(&session, &groups, &tools) {
            return Ok(false);
        }
        let payload = serde_json::to_value(PersistedToolkitActivation { groups, tools })
            .map_err(|err| LoomError::session(format!("serialize toolkit activation: {err}")))?;
        set_session_metadata(
            self.store.as_ref(),
            &self.session_id,
            TOOLKIT_METADATA_NAMESPACE,
            TOOLKIT_ACTIVATION_KEY,
            payload,
        )?;
        Ok(true)
    }

    /// Reload activation state from the active branch's
    /// `SessionMetadata("toolkit", "activation")` and rebuild the agent on a
    /// fresh toolkit so activations from another branch do not leak across
    /// `switch_leaf` or `fork`.
    pub(crate) fn restore_activation_from_store_and_rebuild(&mut self) -> Result<(), LoomError> {
        let session = self.load_session()?;
        let prev_mode = self.live_permission_mode();
        self.restore_permission_mode_from_session(&session);
        let (groups, tools) = read_persisted_activation(&session);
        let old_groups = std::mem::replace(&mut self.activated_groups, groups);
        let old_tools = std::mem::replace(&mut self.activated_tools, tools);
        let old_toolkit =
            std::mem::replace(&mut self.toolkit, Toolkit::new(Vec::new(), Vec::new()));
        #[cfg(feature = "extensions")]
        let old_tool_control = self
            .extension_controller
            .as_ref()
            .map(|c| c.tool_registry.state_for(&self.session_id));
        #[cfg(feature = "extensions")]
        super::tool_control::sync_tool_control_toolkit(
            self.extension_controller.as_ref(),
            &self.session_id,
            &old_toolkit,
            self.store.as_ref(),
            true,
        );
        if let Err(error) = self.rebuild_agent() {
            self.permission_mode = prev_mode.clone();
            self.live_permissions.set_mode(prev_mode);
            self.activated_groups = old_groups;
            self.activated_tools = old_tools;
            #[cfg(feature = "extensions")]
            if let Some(controller) = self.extension_controller.as_ref() {
                controller.tool_registry.register_toolkit(
                    &self.session_id,
                    old_toolkit.clone(),
                    old_tool_control,
                );
            }
            self.toolkit = old_toolkit;
            self.refresh_extension_scope();
            return Err(error);
        }
        #[cfg(feature = "extensions")]
        super::tool_control::sync_tool_control_toolkit(
            self.extension_controller.as_ref(),
            &self.session_id,
            &self.toolkit,
            self.store.as_ref(),
            false,
        );
        Ok(())
    }
}
