//! Lock-free backend handle accessors on [`RuntimeShared`].

use std::sync::Arc;

use crate::backend::{CommandCompleter, ModelSwitchHandle};
use crate::permission_control::PermissionModeSwitchHandle;

use super::RuntimeShared;

impl RuntimeShared {
    pub fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        self.model_switch_handle
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_model_switch_handle(&self, handle: Option<Arc<dyn ModelSwitchHandle>>) {
        *self
            .model_switch_handle
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
    }

    pub fn permission_mode_switch_handle(&self) -> Option<Arc<dyn PermissionModeSwitchHandle>> {
        self.permission_mode_switch_handle
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_permission_mode_switch_handle(
        &self,
        handle: Option<Arc<dyn PermissionModeSwitchHandle>>,
    ) {
        *self
            .permission_mode_switch_handle
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
    }

    pub fn command_completer(&self) -> Option<Arc<dyn CommandCompleter>> {
        self.command_completer
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_command_completer(&self, handle: Option<Arc<dyn CommandCompleter>>) {
        *self
            .command_completer
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
    }
}
