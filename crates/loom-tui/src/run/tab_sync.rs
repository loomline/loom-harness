//! Per-tab session-switch accounting and the bounded event buffer used while
//! a switch, reload, resync, or resubscribe is in flight.
//!
//! Invariant: `Tab::pending_switches` counts switch effects (`OpenSession`,
//! `ReloadTranscript`, `ResyncTranscript`) whose outcome has not been applied
//! yet. Every such effect yields exactly one outcome of its own variant, even
//! when its connection is gone, so the count always returns to zero. Events
//! that arrive while the count is non-zero (or while the tab resubscribes)
//! are buffered and replayed only once nothing is in flight, so they apply on
//! top of the newest snapshot instead of being lost or applied to the wrong
//! session.

use std::collections::VecDeque;

use loom_app_client::{
    ClientEvent, ExtensionUiCloseParams, ExtensionUiShowParams, ExtensionUiUpdateParams,
    SessionEventParams,
};

use crate::app::{Effect, RpcOutcome};

use super::shell::{Shell, Tab, UnsubscribeTask};

/// Maximum events buffered per tab. A switch that stalls while a session
/// streams would otherwise grow the buffer without bound; past this limit the
/// buffered session events are dropped and replaced by one resync.
pub(crate) const TAB_EVENT_BUFFER_CAPACITY: usize = 4096;

/// One event held back while a tab switch is in flight.
#[derive(Debug, Clone)]
pub(crate) enum BufferedEvent {
    Session(Box<SessionEventParams>),
    /// Child-envelope approval or subsession updates routed to a parent tab
    /// without touching the parent's durable cursor.
    ChildSession(Box<SessionEventParams>),
    /// Extension UI events are not part of the durable log and are not
    /// recoverable from a snapshot, so they survive buffer overflow.
    ExtensionUiShow(ExtensionUiShowParams),
    ExtensionUiUpdate(ExtensionUiUpdateParams),
    ExtensionUiClose(ExtensionUiCloseParams),
}

impl BufferedEvent {
    fn is_extension_ui(&self) -> bool {
        matches!(
            self,
            Self::ExtensionUiShow(_) | Self::ExtensionUiUpdate(_) | Self::ExtensionUiClose(_)
        )
    }
}

/// Bounded FIFO of [`BufferedEvent`]s with an overflow marker.
#[derive(Debug, Default)]
pub(crate) struct EventBuffer {
    events: VecDeque<BufferedEvent>,
    overflowed: bool,
}

impl EventBuffer {
    /// Buffer a session event; on overflow, drop buffered session events and
    /// remember that a resync is required instead.
    pub(crate) fn push_session(&mut self, params: SessionEventParams) {
        if self.overflowed {
            return;
        }
        if self.events.len() >= TAB_EVENT_BUFFER_CAPACITY {
            self.events.retain(BufferedEvent::is_extension_ui);
            self.overflowed = true;
            return;
        }
        self.events
            .push_back(BufferedEvent::Session(Box::new(params)));
    }

    /// Buffer a child-envelope event destined for a parent tab.
    pub(crate) fn push_child_session(&mut self, params: SessionEventParams) {
        if self.overflowed {
            return;
        }
        if self.events.len() >= TAB_EVENT_BUFFER_CAPACITY {
            self.events.retain(BufferedEvent::is_extension_ui);
            self.overflowed = true;
            return;
        }
        self.events
            .push_back(BufferedEvent::ChildSession(Box::new(params)));
    }

    /// Buffer an extension UI request; dropped only when the buffer is full
    /// of other extension UI requests.
    pub(crate) fn push_extension_ui_show(&mut self, params: ExtensionUiShowParams) {
        if self.events.len() >= TAB_EVENT_BUFFER_CAPACITY {
            return;
        }
        self.events
            .push_back(BufferedEvent::ExtensionUiShow(params));
    }

    /// Buffer an extension UI update in FIFO order relative to show/close.
    pub(crate) fn push_extension_ui_update(&mut self, params: ExtensionUiUpdateParams) {
        if self.events.len() >= TAB_EVENT_BUFFER_CAPACITY {
            return;
        }
        self.events
            .push_back(BufferedEvent::ExtensionUiUpdate(params));
    }

    /// Buffer an extension UI close in FIFO order relative to show/update.
    pub(crate) fn push_extension_ui_close(&mut self, params: ExtensionUiCloseParams) {
        if self.events.len() >= TAB_EVENT_BUFFER_CAPACITY {
            return;
        }
        self.events
            .push_back(BufferedEvent::ExtensionUiClose(params));
    }

    pub(crate) fn clear(&mut self) {
        self.events.clear();
        self.overflowed = false;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.events.len()
    }

    /// True when there is nothing to replay and no resync is owed.
    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty() && !self.overflowed
    }

    #[cfg(test)]
    pub(crate) fn overflowed(&self) -> bool {
        self.overflowed
    }

    fn take(&mut self) -> (VecDeque<BufferedEvent>, bool) {
        let overflowed = std::mem::replace(&mut self.overflowed, false);
        (std::mem::take(&mut self.events), overflowed)
    }
}

/// Shell-side effects of applying one RPC outcome to a tab.
pub(crate) struct TabRpcApplied {
    pub effects: Vec<Effect>,
    pub unsubscribe: Option<UnsubscribeTask>,
}

pub(crate) fn is_switch_outcome(outcome: &RpcOutcome) -> bool {
    matches!(
        outcome,
        RpcOutcome::Opened(_) | RpcOutcome::Reloaded { .. } | RpcOutcome::Resynced { .. }
    )
}

impl Tab {
    /// Whether live events must be buffered rather than applied.
    pub(crate) fn buffers_events(&self) -> bool {
        self.pending_switches > 0 || self.resubscribing
    }

    /// Replay buffered events once no switch or resubscribe is in flight.
    ///
    /// Session events apply through the state's cursor gate (events for a
    /// session the tab no longer shows are ignored there). Extension UI
    /// requests apply only for the tab's current session. An overflowed
    /// buffer requests one resync instead of replaying a partial stream.
    pub(crate) fn drain_buffered_if_settled(&mut self) -> Vec<Effect> {
        if self.buffers_events() {
            return Vec::new();
        }
        let (events, overflowed) = self.buffered_events.take();
        let mut effects = Vec::new();
        for event in events {
            match event {
                BufferedEvent::Session(params) => {
                    effects.extend(self.state.handle_session_event(&params));
                }
                BufferedEvent::ChildSession(params) => {
                    let _ = self.state.handle_child_session_event(&params);
                }
                BufferedEvent::ExtensionUiShow(params) => {
                    if params.session_id == self.state.session_id {
                        effects.extend(
                            self.state
                                .handle_client_event(ClientEvent::ExtensionUiShow(params)),
                        );
                    }
                }
                BufferedEvent::ExtensionUiUpdate(params) => {
                    effects.extend(
                        self.state
                            .handle_client_event(ClientEvent::ExtensionUiUpdate(params)),
                    );
                }
                BufferedEvent::ExtensionUiClose(params) => {
                    effects.extend(
                        self.state
                            .handle_client_event(ClientEvent::ExtensionUiClose(params)),
                    );
                }
            }
        }
        if overflowed {
            effects.extend(self.state.request_resync());
        }
        effects
    }
}

impl Shell {
    /// Apply one RPC outcome to the tab `tab_id`, completing switch
    /// accounting for switch outcomes.
    ///
    /// After a switch that changed the tab's session, the previous session is
    /// unsubscribed unless another tab on the same connection still shows it;
    /// the connection holds one subscription per session regardless of how
    /// many tabs display it.
    pub(crate) fn apply_tab_rpc(
        &mut self,
        tab_id: u64,
        outcome: RpcOutcome,
    ) -> Option<TabRpcApplied> {
        let index = self.tab_index_by_id(tab_id)?;
        let active = self.active;
        let is_switch = is_switch_outcome(&outcome);
        let is_child_history = matches!(&outcome, RpcOutcome::ChildSessionHistory { .. });
        let tab = &mut self.tabs[index];
        let previous_session = tab.state.session_id.clone();
        let mut effects = tab.state.apply_rpc(outcome);
        if is_switch {
            tab.pending_switches = tab.pending_switches.saturating_sub(1);
            effects.extend(tab.drain_buffered_if_settled());
        }
        if index != active && !is_child_history {
            tab.unread = true;
        }
        let mut unsubscribe = None;
        if is_switch {
            let connection_id = self.tabs[index].connection_id.clone();
            let session_id = self.tabs[index].state.session_id.clone();
            self.drop_watcher(&connection_id, &session_id);
            if session_id != previous_session
                && self
                    .tab_for_session(&connection_id, &previous_session)
                    .is_none()
            {
                // Same policy as closing an idle-or-busy tab without cancel:
                // a busy session is detached by a watcher once it goes idle.
                unsubscribe = Some(UnsubscribeTask {
                    connection_id,
                    session_id: previous_session,
                    is_watcher: false,
                    wait_on_busy: true,
                    cancel: false,
                });
            }
        }
        Some(TabRpcApplied {
            effects,
            unsubscribe,
        })
    }
}
