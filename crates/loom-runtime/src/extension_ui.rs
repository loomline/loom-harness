//! Shared UI broker slot installed by an app-server host for a session.
//!
//! Extension UI services read the slot at call time so a broker installed
//! after session creation is observed immediately; sessions without a broker
//! fail closed with `ServiceError::ServiceUnavailable`.

use std::sync::Arc;

use loom_app_server::ExtensionUiBroker as HostExtensionUiBroker;

use crate::slot::SharedSlot;

/// Shared slot holding the host broker for one session. `None` means no UI
/// transport is attached (headless, direct session, or before the app-server
/// installs its broker).
pub type ExtensionUiSlot = SharedSlot<Arc<dyn HostExtensionUiBroker>>;

/// Creates an empty UI broker slot for a new session.
pub fn extension_ui_slot() -> ExtensionUiSlot {
    ExtensionUiSlot::empty()
}
