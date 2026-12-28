//! Per-tab read-only child-session side panel state and transitions.

use loom_app_client::{ClientError, SessionEventParams, SessionHistoryResult};

use crate::transcript::{NoticeLevel, Transcript};

use super::effects::Effect;
use super::state::AppState;

/// Maximum number of history messages requested for a child session.
pub const SUBAGENT_HISTORY_LIMIT: u32 = 200;

/// Loading status of the side panel history and live stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidePanelStatus {
    /// History request is in flight; matching live events are buffered.
    Loading,
    /// History loaded and live events are applied to the panel transcript.
    Ready,
    /// History request failed; live events are ignored.
    Error(String),
}

/// Read-only transcript view for one child session.
#[derive(Debug)]
pub struct SubagentSidePanel {
    /// Child session shown in the panel and targeted by live event routing.
    pub session_id: String,
    /// Current load/live status.
    pub status: SidePanelStatus,
    /// Self-contained read-only transcript with its own scroll state.
    pub transcript: Transcript,
    /// Last child event sequence applied to the panel transcript.
    pub(crate) applied_seq: Option<u64>,
    /// Matching child events received while history is still loading.
    pub(crate) buffered_events: Vec<SessionEventParams>,
    /// Generation counter for the active history request. Only outcomes with a
    /// matching `load_id` are applied so stale responses from earlier opens or
    /// reloads cannot overwrite the current panel.
    pub(crate) load_id: u64,
}

impl SubagentSidePanel {
    /// Create a panel in the loading state with an empty transcript.
    pub fn loading(session_id: impl Into<String>) -> Self {
        Self::loading_with_id(session_id, 0)
    }

    pub(crate) fn loading_with_id(session_id: impl Into<String>, load_id: u64) -> Self {
        Self {
            session_id: session_id.into(),
            status: SidePanelStatus::Loading,
            transcript: Transcript::new(),
            applied_seq: None,
            buffered_events: Vec::new(),
            load_id,
        }
    }

    /// Whether the panel is ready to apply live child events.
    pub fn is_ready(&self) -> bool {
        matches!(self.status, SidePanelStatus::Ready)
    }

    /// Apply one event after the cursor gate and advance the applied sequence.
    fn apply_live_event(&mut self, params: &SessionEventParams) -> bool {
        if self.applied_seq.is_some_and(|last| params.seq <= last) {
            return false;
        }
        let changed = self.transcript.apply_event(&params.event);
        self.applied_seq = Some(params.seq);
        changed
    }
}

impl AppState {
    /// Resolve the side panel target session from generic `SessionInfo.metadata`
    /// (`side_panel.session_id`) or the latest transcript session reference.
    pub fn side_panel_target(&self) -> Option<String> {
        if let Some(metadata) = self.info.metadata.get("side_panel") {
            let from_object = metadata
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .or_else(|| metadata.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let Some(id) = from_object {
                return Some(id.to_string());
            }
        }
        self.transcript.latest_child_session_id()
    }

    /// Toggle the read-only child-session side panel for this tab.
    ///
    /// Closing never touches the parent subscription. Opening targets the
    /// metadata-declared or most recent child session referenced by the
    /// transcript and requests its history; with no reference it leaves a
    /// notice and stays closed.
    pub fn toggle_child_panel(&mut self) -> Vec<Effect> {
        if self.side_panel.is_some() {
            self.side_panel = None;
            return Vec::new();
        }
        let Some(session_id) = self.side_panel_target() else {
            self.transcript
                .push_notice("no related session in this transcript", NoticeLevel::Dim);
            return Vec::new();
        };
        let load_id = self.allocate_side_panel_load_id();
        let mut panel = SubagentSidePanel::loading_with_id(session_id.clone(), load_id);
        panel
            .transcript
            .set_tool_renderers(self.transcript.tool_renderers().clone());
        self.side_panel = Some(panel);
        vec![Effect::LoadSubagentHistory {
            session_id,
            load_id,
        }]
    }

    /// Open (or toggle when `toggle_if_same` is true) the read-only side panel
    /// for an explicit child session id.
    pub(crate) fn open_side_panel_for(
        &mut self,
        session_id: String,
        toggle_if_same: bool,
    ) -> Vec<Effect> {
        if let Some(panel) = self.side_panel.as_ref()
            && panel.session_id == session_id
        {
            if toggle_if_same {
                self.side_panel = None;
            }
            return Vec::new();
        }
        let load_id = self.allocate_side_panel_load_id();
        let mut panel = SubagentSidePanel::loading_with_id(session_id.clone(), load_id);
        panel
            .transcript
            .set_tool_renderers(self.transcript.tool_renderers().clone());
        self.side_panel = Some(panel);
        vec![Effect::LoadSubagentHistory {
            session_id,
            load_id,
        }]
    }

    /// Close the side panel if one is open, leaving parent state untouched.
    pub fn close_side_panel(&mut self) -> bool {
        self.side_panel.take().is_some()
    }

    /// Re-request the open panel's child history, keeping its transcript
    /// visible while loading.
    ///
    /// The forwarded child-event sequence lives on the server, so after a
    /// reconnect (or any parent resync) the last applied sequence may belong
    /// to a previous server and would drop every newer live event. The
    /// reloaded page reseeds the gate.
    pub(crate) fn reload_side_panel(&mut self) -> Vec<Effect> {
        let Some(session_id) = self
            .side_panel
            .as_ref()
            .map(|panel| panel.session_id.clone())
        else {
            return Vec::new();
        };
        let load_id = self.allocate_side_panel_load_id();
        let Some(panel) = self.side_panel.as_mut() else {
            return Vec::new();
        };
        panel.status = SidePanelStatus::Loading;
        panel.applied_seq = None;
        panel.buffered_events.clear();
        panel.load_id = load_id;
        vec![Effect::LoadSubagentHistory {
            session_id,
            load_id,
        }]
    }

    /// Whether `params` belongs to the open panel's forwarded child stream.
    ///
    /// The parent runtime forwards child events stamped with its own log
    /// epoch and the server's per-child forwarded sequence, which is the
    /// namespace of `child_event_cursor`. A child that has its own runtime
    /// also broadcasts some events (approvals, subsession updates) to parent
    /// subscribers in its own epoch and sequence; those must not be compared
    /// with, or advance, the forwarded-event gate.
    pub fn side_panel_accepts(&self, params: &SessionEventParams) -> bool {
        let Some(panel) = self.side_panel.as_ref() else {
            return false;
        };
        panel.session_id == params.session_id
            && self
                .cursor
                .as_ref()
                .is_none_or(|cursor| cursor.log_epoch == params.log_epoch)
    }

    /// Apply one child-session event to the open side panel.
    ///
    /// Events for another session or outside the forwarded child stream (see
    /// [`Self::side_panel_accepts`]) are ignored. While history is loading,
    /// matching events are buffered and replayed after the history result is
    /// applied; failed panels ignore live events. Ready panels ignore events at
    /// or before the last applied sequence. This only mutates panel state;
    /// parent cursor, active-turn, and transcript state are untouched.
    pub fn handle_side_panel_event(&mut self, params: &SessionEventParams) -> bool {
        if !self.side_panel_accepts(params) {
            return false;
        }
        let Some(panel) = self.side_panel.as_mut() else {
            return false;
        };
        match panel.status {
            SidePanelStatus::Loading => {
                panel.buffered_events.push(params.clone());
                false
            }
            SidePanelStatus::Ready => panel.apply_live_event(params),
            SidePanelStatus::Error(_) => false,
        }
    }

    /// Fill the side panel transcript from a `session/history` outcome.
    pub(crate) fn apply_child_history_outcome(
        &mut self,
        session_id: &str,
        load_id: u64,
        result: Result<SessionHistoryResult, ClientError>,
    ) {
        let Some(panel) = self.side_panel.as_mut() else {
            return;
        };
        if panel.session_id != session_id || panel.load_id != load_id {
            return;
        }
        if !matches!(&panel.status, SidePanelStatus::Loading) {
            return;
        }
        match result {
            Ok(page) if page.session_id == session_id => {
                let renderers = panel.transcript.tool_renderers().clone();
                panel.transcript = Transcript::from_snapshot_messages(&page.messages)
                    .with_tool_renderers(renderers);
                // Events at or below the history cursor are already reflected
                // in the loaded messages; seed the cursor gate before replaying
                // buffered events so replays cannot duplicate history cells.
                panel.applied_seq = page.child_event_cursor;
                panel.status = SidePanelStatus::Ready;
                let buffered = std::mem::take(&mut panel.buffered_events);
                for event in buffered {
                    if event.session_id == panel.session_id {
                        panel.apply_live_event(&event);
                    }
                }
            }
            Ok(_) => {
                panel.buffered_events.clear();
                panel.status =
                    SidePanelStatus::Error("session history session mismatch".to_string());
            }
            Err(error) => {
                panel.buffered_events.clear();
                panel.status = SidePanelStatus::Error(error.to_string());
            }
        }
    }
}
