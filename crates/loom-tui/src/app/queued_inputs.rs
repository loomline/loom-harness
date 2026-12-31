//! Authoritative queued input actions and RPC outcome handling.

use loom_app_client::{ClientError, SessionDequeueInputResult, methods};

use super::effects::{AttachmentChip, Effect};
use super::state::AppState;

impl AppState {
    /// Emit `Effect::DequeueInput` for the last queued prompt when supported.
    pub(crate) fn request_dequeue_last_input(&mut self) -> Vec<Effect> {
        if self.read_only {
            return self.reject_read_only("dequeue");
        }
        if !self.method_supported(methods::SESSION_DEQUEUE_INPUT) {
            self.status_hint = Some("input queue dequeue is not supported".to_string());
            return Vec::new();
        }
        let Some(last) = self.queued_inputs.last() else {
            self.status_hint = Some("no queued input to restore".to_string());
            return Vec::new();
        };
        vec![Effect::DequeueInput {
            session_id: self.session_id.clone(),
            input_id: last.id.clone(),
        }]
    }

    /// Apply the result of `session/dequeue_input`, restoring any removed
    /// draft without discarding newer composer text.
    pub(crate) fn apply_input_dequeued(
        &mut self,
        session_id: &str,
        input_id: &str,
        result: Result<SessionDequeueInputResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.report_error("dequeue input", &error);
                return Vec::new();
            }
        };
        let Some(item) = outcome.removed else {
            self.queued_inputs.retain(|entry| entry.id != input_id);
            self.status_hint = Some("queued input already delivered".to_string());
            return Vec::new();
        };
        self.queued_inputs.retain(|entry| entry.id != item.id);
        if self.composer.is_empty() {
            if !item.text.is_empty() {
                self.composer.set_text_undoable(&item.text);
            }
        } else if !item.text.is_empty() {
            self.composer
                .prepend_text_preserving_atoms(&format!("{}\n", item.text));
        }
        if !item.attachments.is_empty() {
            let mut restored: Vec<AttachmentChip> = item
                .attachments
                .into_iter()
                .map(|attachment| AttachmentChip {
                    name: attachment.name.clone(),
                    attachment,
                })
                .collect();
            restored.append(&mut self.attachments);
            self.attachments = restored;
        }
        self.vim.note_non_vim_edit(self.composer.editor_mut());
        self.status_hint = Some("restored queued input".to_string());
        self.sync_palette();
        self.sync_mentions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::{Atom, MentionAtom};
    use loom_app_client::{
        QueuedInputItem, SessionInfo, SessionStatus, Snapshot, StreamingBehavior, TriggerKind,
    };

    fn test_state() -> AppState {
        let snapshot = Snapshot {
            session_id: "sess-1".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        };
        AppState::from_snapshot(&snapshot)
    }

    fn queued(id: &str, text: &str) -> QueuedInputItem {
        QueuedInputItem {
            id: id.to_string(),
            text: text.to_string(),
            behavior: StreamingBehavior::FollowUp,
            attachment_count: 0,
            attachments: Vec::new(),
            created_at_ms: 0,
        }
    }

    #[test]
    fn dequeue_into_non_empty_composer_preserves_paste_mention_and_undo() {
        let mut state = test_state();
        state.queued_inputs = vec![queued("q-1", "queued prompt")];
        state.composer.insert_str("draft ");
        state
            .composer
            .insert_str("line1\nline2\nline3\nline4\nline5");
        let end = state.composer.cursor();
        state.composer.replace_range_with_mention(
            end,
            end,
            MentionAtom {
                kind: TriggerKind::Subsession,
                id: "child-1".to_string(),
                label: "worker".to_string(),
                insert_text: "@worker:".to_string(),
            },
        );
        let before_atoms = state.composer.atoms().to_vec();

        let _ = state.apply_input_dequeued(
            "sess-1",
            "q-1",
            Ok(SessionDequeueInputResult {
                removed: Some(queued("q-1", "queued prompt")),
            }),
        );
        assert!(
            state
                .composer
                .expanded_text()
                .starts_with("queued prompt\ndraft ")
        );
        assert!(
            state
                .composer
                .atoms()
                .iter()
                .any(|atom| matches!(atom, Atom::Paste(_)))
        );
        assert!(
            state
                .composer
                .atoms()
                .iter()
                .any(|atom| matches!(atom, Atom::Mention { id, .. } if id == "child-1"))
        );
        assert!(state.composer.undo());
        assert_eq!(state.composer.atoms(), before_atoms.as_slice());
    }

    #[test]
    fn dequeue_into_empty_composer_is_undoable() {
        let mut state = test_state();
        state.queued_inputs = vec![queued("q-2", "restored")];
        let _ = state.apply_input_dequeued(
            "sess-1",
            "q-2",
            Ok(SessionDequeueInputResult {
                removed: Some(queued("q-2", "restored")),
            }),
        );
        assert_eq!(state.composer.expanded_text(), "restored");
        assert!(state.composer.undo());
        assert!(state.composer.is_empty());
    }
}
