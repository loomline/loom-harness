//! Authoritative queued input actions and RPC outcome handling.

use loom_app_client::{ClientError, SessionDequeueInputResult, methods};

use super::effects::{AttachmentChip, Effect};
use super::state::AppState;

impl AppState {
    /// Emit `Effect::DequeueInput` for the last queued prompt when supported.
    pub(crate) fn request_dequeue_last_input(&mut self) -> Vec<Effect> {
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
                self.composer.set_text(&item.text);
            }
        } else if !item.text.is_empty() {
            let existing = self.composer.expanded_text();
            self.composer
                .set_text(&format!("{}\n{existing}", item.text));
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
