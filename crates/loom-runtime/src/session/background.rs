//! Generic wake-notifier and branch-change dispatch helpers for
//! [`RuntimeSession`].

use std::sync::Arc;

use super::RuntimeSession;

impl RuntimeSession {
    /// Rebind host background hooks and attached task notifications to this
    /// session's leased [`SessionStore`](loom_session::SessionStore) so
    /// background persistence writes under the active writer lease.
    pub(crate) fn bind_background_store(&self) {
        if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
            hook.set_store(Arc::clone(&self.store));
        }
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry
            && let Some(notifications) = registry.notifications()
        {
            notifications.set_store(Arc::clone(&self.store));
        }
    }

    /// Register a wake notifier forwarded to the host
    /// [`BackgroundInputHook`](super::BackgroundInputHook), attached
    /// `TaskRegistry` notifications, and the extension runtime.
    pub fn set_wake_notifier(&self, notifier: Arc<dyn Fn() + Send + Sync>) {
        if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
            hook.set_wake_notifier(Some(notifier.clone()));
        }
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry
            && let Some(notifications) = registry.notifications()
        {
            notifications.set_waker(Some(notifier.clone()));
        }
        #[cfg(feature = "extensions")]
        if let Some(controller) = &self.extension_controller {
            controller.admitter.set_waker(Some(notifier.clone()));
            controller.session_log.set_waker(Some(notifier));
        }
        #[cfg(not(any(feature = "extensions", feature = "tasks")))]
        let _ = notifier;
    }

    /// Notify attached tasks and host background hooks that the active branch
    /// for `session_id` changed (or that this runtime switched away when
    /// `new_head` is `None`).
    pub(crate) async fn notify_branch_changed(&self, session_id: &str, new_head: Option<&str>) {
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry {
            let _ = registry.cancel_branch(session_id).await;
        }
        if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
            hook.on_branch_changed(session_id, new_head);
        }
    }

    /// Synchronous counterpart to [`Self::notify_branch_changed`] for
    /// [`Self::switch_session_sync`].
    pub(crate) fn notify_branch_changed_sync(&self, session_id: &str, new_head: Option<&str>) {
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry {
            let _ = registry.cancel_branch_sync(session_id);
        }
        if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
            hook.on_branch_changed(session_id, new_head);
        }
    }
}
