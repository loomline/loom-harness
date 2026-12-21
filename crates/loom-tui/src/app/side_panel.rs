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
}

impl SubagentSidePanel {
    /// Create a panel in the loading state with an empty transcript.
    pub fn loading(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            status: SidePanelStatus::Loading,
            transcript: Transcript::new(),
            applied_seq: None,
            buffered_events: Vec::new(),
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
    pub fn toggle_subagent_panel(&mut self) -> Vec<Effect> {
        if self.side_panel.is_some() {
            self.side_panel = None;
            return Vec::new();
        }
        let Some(session_id) = self.side_panel_target() else {
            self.transcript
                .push_notice("no related session in this transcript", NoticeLevel::Dim);
            return Vec::new();
        };
        let mut panel = SubagentSidePanel::loading(session_id.clone());
        panel
            .transcript
            .set_tool_renderers(self.transcript.tool_renderers().clone());
        self.side_panel = Some(panel);
        vec![Effect::LoadSubagentHistory { session_id }]
    }

    /// Close the side panel if one is open, leaving parent state untouched.
    pub fn close_side_panel(&mut self) -> bool {
        self.side_panel.take().is_some()
    }

    /// Apply one child-session event to the open side panel.
    ///
    /// Events for another session are ignored. While history is loading,
    /// matching events are buffered and replayed after the history result is
    /// applied; failed panels ignore live events. Ready panels ignore events at
    /// or before the last applied sequence. This only mutates panel state;
    /// parent cursor, active-turn, and transcript state are untouched.
    pub fn handle_side_panel_event(&mut self, params: &SessionEventParams) -> bool {
        let Some(panel) = self.side_panel.as_mut() else {
            return false;
        };
        if panel.session_id != params.session_id {
            return false;
        }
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
    pub(crate) fn apply_subagent_history_outcome(
        &mut self,
        session_id: &str,
        result: Result<SessionHistoryResult, ClientError>,
    ) {
        let Some(panel) = self.side_panel.as_mut() else {
            return;
        };
        if panel.session_id != session_id || !matches!(&panel.status, SidePanelStatus::Loading) {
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
