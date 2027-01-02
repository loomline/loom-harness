//! Pre-registration buffer for `OpenSessionInNewTab` so live `session/event`
//! and `extension/ui/{show,update,close}` notifications arriving between
//! `session/subscribe` and tab installation are replayed instead of dropped.

use std::collections::HashMap;

use loom_app_client::{
    ExtensionUiCloseParams, ExtensionUiShowParams, ExtensionUiUpdateParams, SessionEventParams,
};

const MAX_PENDING_OPEN_EVENTS: usize = 1024;

/// Notification buffered while a new tab's `session/subscribe` is in flight.
#[derive(Debug, Clone)]
pub(crate) enum PendingOpenNotification {
    Session(Box<SessionEventParams>),
    ExtensionUiShow(ExtensionUiShowParams),
    ExtensionUiUpdate(ExtensionUiUpdateParams),
    ExtensionUiClose(ExtensionUiCloseParams),
}

struct PendingOpenEntry {
    ref_count: usize,
    events: Vec<PendingOpenNotification>,
}

/// Tracks in-flight `OpenSessionInNewTab` requests keyed by `(connection_id, session_id)`.
#[derive(Default)]
pub(crate) struct PendingOpenBuffers {
    entries: HashMap<(String, String), PendingOpenEntry>,
}

impl PendingOpenBuffers {
    pub(crate) fn register(&mut self, connection_id: &str, session_id: &str) {
        let key = (connection_id.to_string(), session_id.to_string());
        let entry = self.entries.entry(key).or_insert_with(|| PendingOpenEntry {
            ref_count: 0,
            events: Vec::new(),
        });
        entry.ref_count = entry.ref_count.saturating_add(1);
    }

    pub(crate) fn buffer_session(
        &mut self,
        connection_id: &str,
        params: &SessionEventParams,
    ) -> bool {
        let key = (connection_id.to_string(), params.session_id.clone());
        let Some(entry) = self.entries.get_mut(&key) else {
            return false;
        };
        if entry.events.len() < MAX_PENDING_OPEN_EVENTS {
            entry
                .events
                .push(PendingOpenNotification::Session(Box::new(params.clone())));
        }
        true
    }

    pub(crate) fn buffer_extension_ui_show(
        &mut self,
        connection_id: &str,
        params: &ExtensionUiShowParams,
    ) -> bool {
        let key = (connection_id.to_string(), params.session_id.clone());
        let Some(entry) = self.entries.get_mut(&key) else {
            return false;
        };
        if entry.events.len() < MAX_PENDING_OPEN_EVENTS {
            entry
                .events
                .push(PendingOpenNotification::ExtensionUiShow(params.clone()));
        }
        true
    }

    pub(crate) fn buffer_extension_ui_update(
        &mut self,
        connection_id: &str,
        params: &ExtensionUiUpdateParams,
    ) {
        for ((conn, _), entry) in &mut self.entries {
            if conn != connection_id {
                continue;
            }
            if let Some(PendingOpenNotification::ExtensionUiShow(show)) =
                entry.events.iter_mut().find(|ev| {
                    matches!(
                        ev,
                        PendingOpenNotification::ExtensionUiShow(show)
                            if show.request_id == params.request_id
                    )
                })
            {
                show.document = params.document.clone();
                continue;
            }
            // Merge in place when an earlier update for the same request is
            // already buffered, including for snapshot-seeded prompts where no
            // Show notification was ever seen.
            if let Some(PendingOpenNotification::ExtensionUiUpdate(existing)) =
                entry.events.iter_mut().find(|ev| {
                    matches!(
                        ev,
                        PendingOpenNotification::ExtensionUiUpdate(update)
                            if update.request_id == params.request_id
                    )
                })
            {
                existing.document = params.document.clone();
                continue;
            }
            if entry.events.len() < MAX_PENDING_OPEN_EVENTS {
                entry
                    .events
                    .push(PendingOpenNotification::ExtensionUiUpdate(params.clone()));
            }
        }
    }

    pub(crate) fn buffer_extension_ui_close(
        &mut self,
        connection_id: &str,
        params: &ExtensionUiCloseParams,
    ) {
        for ((conn, _), entry) in &mut self.entries {
            if conn != connection_id {
                continue;
            }
            let has_show = entry.events.iter().any(|ev| {
                matches!(
                    ev,
                    PendingOpenNotification::ExtensionUiShow(show)
                        if show.request_id == params.request_id
                )
            });
            if has_show {
                // Prune matching Show/Update entries in place so a closed modal
                // cannot be resurrected even when the buffer is at capacity.
                entry.events.retain(|ev| match ev {
                    PendingOpenNotification::ExtensionUiShow(show) => {
                        show.request_id != params.request_id
                    }
                    PendingOpenNotification::ExtensionUiUpdate(update) => {
                        update.request_id != params.request_id
                    }
                    PendingOpenNotification::Session(_)
                    | PendingOpenNotification::ExtensionUiClose(_) => true,
                });
                continue;
            }
            // Snapshot-seeded prompt: no Show is in the buffer, so drop any
            // superseded Update and record Close for replay after the snapshot
            // seeds the modal.
            entry.events.retain(|ev| {
                !matches!(
                    ev,
                    PendingOpenNotification::ExtensionUiUpdate(update)
                        if update.request_id == params.request_id
                )
            });
            let already_closed = entry.events.iter().any(|ev| {
                matches!(
                    ev,
                    PendingOpenNotification::ExtensionUiClose(close)
                        if close.request_id == params.request_id
                )
            });
            if !already_closed && entry.events.len() < MAX_PENDING_OPEN_EVENTS {
                entry
                    .events
                    .push(PendingOpenNotification::ExtensionUiClose(params.clone()));
            }
        }
    }

    pub(crate) fn take(
        &mut self,
        connection_id: &str,
        session_id: &str,
    ) -> Vec<PendingOpenNotification> {
        let key = (connection_id.to_string(), session_id.to_string());
        self.entries
            .remove(&key)
            .map(|entry| entry.events)
            .unwrap_or_default()
    }

    pub(crate) fn release(&mut self, connection_id: &str, session_id: &str) {
        let key = (connection_id.to_string(), session_id.to_string());
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.ref_count = entry.ref_count.saturating_sub(1);
            if entry.ref_count == 0 {
                self.entries.remove(&key);
            }
        }
    }
}
