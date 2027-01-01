//! Paste handling, drag-and-drop file detection, and per-chip attachment removal.

use std::path::{Path, PathBuf};

use loom_app_client::{AttachmentCommitResult, ClientError, MediaKind};

use super::effects::{AttachmentChip, Effect};
use super::state::AppState;

/// Check whether `path` is a non-empty regular file whose extension and leading
/// magic bytes match a supported auto-attach media type allowed by `media`.
///
/// Text, markdown, code, and unknown extensions return `false` so pasted paths
/// stay literal text instead of uploading unsupported attachments.
pub(crate) fn is_supported_dropped_media(path: &Path, media: &[MediaKind]) -> bool {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    let expected_kind = match ext.as_deref() {
        Some("png") | Some("jpg") | Some("jpeg") | Some("gif") | Some("webp") => MediaKind::Image,
        Some("pdf") => MediaKind::File,
        _ => return false,
    };
    if !media.contains(&expected_kind) {
        return false;
    }
    let Some(header) = read_media_header(path) else {
        return false;
    };
    match ext.as_deref() {
        Some("png") => header.starts_with(b"\x89PNG\r\n\x1a\n"),
        Some("jpg") | Some("jpeg") => header.starts_with(&[0xFF, 0xD8, 0xFF]),
        Some("gif") => header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a"),
        Some("webp") => header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP",
        Some("pdf") => header.starts_with(b"%PDF-"),
        _ => false,
    }
}

fn read_media_header(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let mut buf = Vec::with_capacity(12);
    file.take(12).read_to_end(&mut buf).ok()?;
    (!buf.is_empty()).then_some(buf)
}

/// Detect whether pasted text is a single-line path (unquoted or single/double
/// quoted) pointing to an existing supported media file on disk.
///
/// Relative paths resolve against `workspace` rather than the TUI process CWD;
/// when `workspace` is `None`, relative paths are not probed.
pub(crate) fn detect_dropped_file_path_in_workspace(
    text: &str,
    workspace: Option<&str>,
    media: &[MediaKind],
) -> Option<PathBuf> {
    let trimmed_line = text.trim_end_matches(['\r', '\n']);
    if trimmed_line.contains('\n') || trimmed_line.contains('\r') {
        return None;
    }
    let trimmed = trimmed_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unquoted = if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    if unquoted.is_empty() {
        return None;
    }
    let candidate = Path::new(unquoted);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        let ws = workspace.filter(|w| !w.trim().is_empty())?;
        Path::new(ws).join(candidate)
    };
    if is_supported_dropped_media(&resolved, media) {
        return Some(resolved);
    }
    None
}

/// Convenience wrapper for tests checking absolute paths with image + PDF enabled.
#[cfg(test)]
pub(crate) fn detect_dropped_file_path(text: &str) -> Option<PathBuf> {
    detect_dropped_file_path_in_workspace(text, None, &[MediaKind::Image, MediaKind::File])
}

impl AppState {
    /// Remove the last pending attachment chip and surface a status hint.
    pub(crate) fn remove_last_attachment(&mut self) -> bool {
        let Some(chip) = self.attachments.pop() else {
            return false;
        };
        self.status_hint = Some(format!("removed attachment {}", chip.name));
        true
    }

    /// Apply an attachment upload outcome only when it belongs to the active session.
    pub(crate) fn apply_attachment_outcome(
        &mut self,
        session_id: &str,
        name: String,
        result: Result<AttachmentCommitResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        match result {
            Ok(commit) => self.attachments.push(AttachmentChip {
                attachment: commit.attachment_ref,
                name,
            }),
            Err(error) => {
                self.report_error(&format!("attach {name}"), &error);
            }
        }
    }

    /// Whether the current composer context permits auto-attaching a pasted
    /// media path. Blocks inside `@` mentions, `/attach ` arguments, mid-word
    /// or mid-sentence pastes, and when attachments/media are disabled.
    fn auto_attach_context_allows_paste(&self) -> bool {
        if !self.capabilities.attachments || self.capabilities.media.is_empty() {
            return false;
        }
        if self.file_search.is_open() {
            return false;
        }
        let editor = self.composer.editor();
        let line_before = editor.expanded_range(editor.line_start(), editor.cursor());
        let trimmed_start = line_before.trim_start();
        if let Some(rest) = trimmed_start
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("/attach"))
            .and_then(|_| trimmed_start.get(7..))
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return false;
        }
        if line_before
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_whitespace())
        {
            return false;
        }
        true
    }

    /// Handle text flushed by non-bracketed [`crate::paste_burst::PasteBurst`].
    /// Rapid keystroke bursts never auto-attach paths as files.
    pub(crate) fn handle_burst_paste(&mut self, text: &str) -> Vec<Effect> {
        self.handle_paste_inner(text, false)
    }

    pub(super) fn handle_paste(&mut self, text: &str) -> Vec<Effect> {
        self.handle_paste_inner(text, true)
    }

    fn handle_paste_inner(&mut self, text: &str, allow_auto_attach: bool) -> Vec<Effect> {
        self.disarm_quit();
        self.status_hint = None;
        if let Some(modal) = self.modals.top_mut() {
            modal.handle_paste(text);
            return Vec::new();
        }
        if self.history_search.is_active() {
            for ch in text.chars() {
                if ch != '\n' && ch != '\r' {
                    self.history_search.push_char(ch, self.composer.history());
                }
            }
            return Vec::new();
        }
        if self.search.is_active() {
            return self.search_push_str(text);
        }
        if allow_auto_attach
            && self.auto_attach_context_allows_paste()
            && let Some(path) = detect_dropped_file_path_in_workspace(
                text,
                self.workspace.as_deref(),
                &self.capabilities.media,
            )
        {
            if self.read_only {
                return self.reject_read_only("attach file");
            }
            return vec![Effect::AttachFile { path }];
        }
        {
            let (vim, composer) = (&mut self.vim, &mut self.composer);
            composer.edit_editor(|editor| vim.prepare_paste(editor));
        }
        self.composer.insert_str(text);
        self.vim.note_paste(self.composer.editor_mut(), text);
        self.sync_palette();
        self.sync_mentions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake";
    const PDF_BYTES: &[u8] = b"%PDF-1.4\n%%EOF";

    #[test]
    fn detect_dropped_file_path_handles_unquoted_and_quoted_supported_media() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sample file.png");
        std::fs::write(&file, PNG_BYTES).expect("write");

        let raw = file.to_string_lossy().into_owned();
        assert_eq!(detect_dropped_file_path(&raw), Some(file.clone()));
        assert_eq!(
            detect_dropped_file_path(&format!("  {raw}\n")),
            Some(file.clone())
        );
        assert_eq!(
            detect_dropped_file_path(&format!("'{raw}'")),
            Some(file.clone())
        );
        assert_eq!(
            detect_dropped_file_path(&format!("\"{raw}\"")),
            Some(file.clone())
        );
        assert_eq!(detect_dropped_file_path(&format!("{raw}\nline2")), None);
        assert_eq!(
            detect_dropped_file_path(&dir.path().to_string_lossy()),
            None
        );
        assert_eq!(
            detect_dropped_file_path(&dir.path().join("missing.png").to_string_lossy()),
            None
        );
    }

    #[test]
    fn detect_dropped_file_path_skips_text_empty_spoofed_and_gated_pdf() {
        let dir = tempfile::tempdir().expect("tempdir");
        let md = dir.path().join("notes.md");
        std::fs::write(&md, b"# notes").expect("write");
        let empty_png = dir.path().join("empty.png");
        std::fs::write(&empty_png, b"").expect("write");
        let spoof_png = dir.path().join("spoof.png");
        std::fs::write(&spoof_png, b"# not a png").expect("write");
        let pdf = dir.path().join("doc.pdf");
        std::fs::write(&pdf, PDF_BYTES).expect("write");

        let ws = dir.path().to_str();
        assert_eq!(
            detect_dropped_file_path_in_workspace(
                "notes.md",
                ws,
                &[MediaKind::Image, MediaKind::File]
            ),
            None
        );
        assert_eq!(
            detect_dropped_file_path_in_workspace("empty.png", ws, &[MediaKind::Image]),
            None
        );
        assert_eq!(
            detect_dropped_file_path_in_workspace("spoof.png", ws, &[MediaKind::Image]),
            None
        );
        assert_eq!(
            detect_dropped_file_path_in_workspace("doc.pdf", ws, &[MediaKind::Image]),
            None
        );
        assert_eq!(
            detect_dropped_file_path_in_workspace(
                "doc.pdf",
                ws,
                &[MediaKind::Image, MediaKind::File]
            ),
            Some(pdf)
        );
    }

    #[test]
    fn apply_resync_clears_attachments_on_different_session() {
        let snap = loom_app_client::Snapshot {
            session_id: "s-1".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: loom_app_client::SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: loom_app_client::SessionInfo::default(),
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
        let mut state = AppState::from_snapshot(&snap);
        state.attachments.push(AttachmentChip {
            name: "a.png".to_string(),
            attachment: loom_app_client::AttachmentRef {
                artifact_ref: loom_app_client::ArtifactRef {
                    id: "blob-1".to_string(),
                    location: "memory://blob-1".to_string(),
                    bytes: 8,
                    sha256: Some("a".repeat(64)),
                },
                name: "a.png".to_string(),
                media_type: "image/png".to_string(),
                bytes: 8,
                sha256: "a".repeat(64),
                kind: MediaKind::Image,
            },
        });
        let mut other = snap;
        other.session_id = "s-2".to_string();
        other.log_epoch = 2;
        state.apply_resync(&other);
        assert!(state.attachments.is_empty());
    }

    #[test]
    fn paste_auto_attach_refused_on_read_only_tab() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("shot.png");
        std::fs::write(&file, PNG_BYTES).expect("write");

        let mut state = AppState::from_snapshot(&loom_app_client::Snapshot {
            session_id: "s-ro".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: loom_app_client::SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: loom_app_client::SessionInfo::default(),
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
        });
        state.read_only = true;
        state.capabilities.attachments = true;
        state.capabilities.media = vec![MediaKind::Image];

        let effects = state.handle_paste(&file.to_string_lossy());
        assert!(
            effects.is_empty(),
            "read-only tab must refuse paste auto-attach, got {effects:?}"
        );
        assert!(
            state
                .status_hint
                .as_deref()
                .is_some_and(|h| h.contains("read-only")),
            "expected read-only hint, got {:?}",
            state.status_hint
        );
    }
}
