//! External-editor target routing (composer or non-secret extension UI input)
//! and bounded scrollback snapshot helpers for fullscreen `$EDITOR` handoff.

use crate::app::{AppState, Effect, ExtensionUiControlState, Modal};

pub(super) const EXTERNAL_EDITOR_SCROLLBACK_LINES: usize = 200;

pub(super) enum ExternalEditorTarget {
    Composer,
    ExtensionUi {
        request_id: String,
        control_id: String,
        multiline: bool,
    },
}

pub(super) fn external_editor_target(state: &AppState) -> (String, ExternalEditorTarget) {
    if let Some(Modal::ExtensionUi {
        request_id,
        controls,
        focus,
        ..
    }) = state.modals.top()
        && let Some(ExtensionUiControlState::Input {
            id,
            composer,
            secret: false,
            multiline,
            ..
        }) = controls.get(*focus)
    {
        return (
            composer.expanded_text(),
            ExternalEditorTarget::ExtensionUi {
                request_id: request_id.clone(),
                control_id: id.clone(),
                multiline: *multiline,
            },
        );
    }
    (
        state.composer.expanded_text(),
        ExternalEditorTarget::Composer,
    )
}

pub(super) fn apply_external_editor_target(
    state: &mut AppState,
    target: ExternalEditorTarget,
    result: Result<String, String>,
) -> Vec<Effect> {
    match target {
        ExternalEditorTarget::Composer => state.apply_external_editor_result(result),
        ExternalEditorTarget::ExtensionUi {
            request_id,
            control_id,
            multiline,
        } => {
            match result {
                Ok(text) => {
                    let normalized = if multiline {
                        text
                    } else {
                        text.replace(['\n', '\r'], " ")
                    };
                    if let Some(Modal::ExtensionUi {
                        controls,
                        follow_focus,
                        ..
                    }) = state.modals.extension_ui_mut(&request_id)
                        && let Some(ExtensionUiControlState::Input {
                            composer,
                            secret: false,
                            ..
                        }) = controls.iter_mut().find(|c| c.id() == control_id)
                    {
                        composer.set_text_undoable(&normalized);
                        *follow_focus = true;
                        state.status_hint = None;
                    }
                }
                Err(message) => {
                    state.status_hint = Some(message);
                }
            }
            Vec::new()
        }
    }
}

pub(super) fn recent_transcript_lines(
    cells: &[crate::transcript::Cell],
    max_lines: usize,
) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let mut rev_lines: Vec<String> = Vec::new();
    let mut wrote_cell = false;
    for cell in cells.iter().rev() {
        let cached = cell.cached_lines();
        if cached.is_empty() {
            continue;
        }
        if wrote_cell {
            rev_lines.push(String::new());
            if rev_lines.len() >= max_lines {
                break;
            }
        }
        wrote_cell = true;
        for line in cached.iter().rev() {
            let mut text = String::new();
            for span in &line.spans {
                text.push_str(span.content.as_ref());
            }
            rev_lines.push(crate::width::sanitize_text(&text));
            if rev_lines.len() >= max_lines {
                break;
            }
        }
        if rev_lines.len() >= max_lines {
            break;
        }
    }
    rev_lines.reverse();
    rev_lines
}

pub(super) fn write_scrollback_snapshot(
    lines: &[String],
    writer: &mut impl std::io::Write,
) -> std::io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    for line in lines {
        writeln!(writer, "{line}")?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use crate::transcript::Transcript;
    use loom_app_client::{
        Message, SessionInfo, SessionStatus, Snapshot, SnapshotMessage, UiDocument, UiNode,
    };

    fn test_snapshot(messages: Vec<SnapshotMessage>) -> Snapshot {
        Snapshot {
            session_id: "s1".to_string(),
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
            messages,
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
        }
    }

    #[test]
    fn scrollback_snapshot_bounds_recent_lines_and_sanitizes() {
        let messages: Vec<SnapshotMessage> = (0..10)
            .map(|i| SnapshotMessage {
                entry_id: None,
                message: Message::user(format!("msg-{i}\x1b[31m")),
            })
            .collect();
        let snap = test_snapshot(messages);
        let mut transcript = Transcript::from_snapshot(&snap);
        let theme = Theme::dark();
        let _ = transcript.render_rows(80, 100, &theme, Default::default());

        let lines = recent_transcript_lines(transcript.cells(), 5);
        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|l| !l.contains('\x1b')));
        assert!(lines.last().is_some_and(|l| l.contains("msg-9")));

        let mut buf = Vec::new();
        write_scrollback_snapshot(&lines, &mut buf).expect("write");
        let output = String::from_utf8(buf).expect("utf8");
        assert_eq!(output.lines().count(), 5);
    }

    #[test]
    fn external_editor_targets_non_secret_extension_ui_input_and_flattens_single_line() {
        let mut state = AppState::from_snapshot(&test_snapshot(Vec::new()));
        let mut composer = crate::editor::Composer::new();
        composer.set_text("initial");
        state.modals.push(Modal::ExtensionUi {
            request_id: "req-1".to_string(),
            session_id: "s1".to_string(),
            extension: "ext".to_string(),
            generation: 1,
            document: UiDocument {
                title: None,
                body: vec![UiNode::Input {
                    id: "field".to_string(),
                    label: "Field".to_string(),
                    default: None,
                    placeholder: None,
                    secret: false,
                    multiline: false,
                }],
                actions: Vec::new(),
            },
            controls: vec![ExtensionUiControlState::Input {
                id: "field".to_string(),
                composer,
                secret: false,
                revealed: false,
                multiline: false,
            }],
            focus: 0,
            selected_action: 0,
            scroll: 0,
            follow_focus: false,
            submitting: false,
            error: None,
        });
        let (initial, target) = external_editor_target(&state);
        assert_eq!(initial, "initial");
        assert!(matches!(target, ExternalEditorTarget::ExtensionUi { .. }));

        let effects = apply_external_editor_target(&mut state, target, Ok("line1\nline2".into()));
        assert!(effects.is_empty());
        let Some(Modal::ExtensionUi {
            controls,
            follow_focus,
            ..
        }) = state.modals.top()
        else {
            panic!("expected extension ui modal");
        };
        assert!(*follow_focus);
        assert_eq!(controls[0].value(), serde_json::json!("line1 line2"));
    }
}
