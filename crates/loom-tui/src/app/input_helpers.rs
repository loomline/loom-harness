//! Paste handling, drag-and-drop file detection, and per-chip attachment removal.

use std::path::{Path, PathBuf};

use super::effects::Effect;
use super::state::AppState;

/// Detect whether pasted text is a single-line path (unquoted or single/double
/// quoted) pointing to an existing regular file on disk.
pub(crate) fn detect_dropped_file_path(text: &str) -> Option<PathBuf> {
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
    if candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    None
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

    pub(super) fn handle_paste(&mut self, text: &str) -> Vec<Effect> {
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
        if let Some(path) = detect_dropped_file_path(text) {
            return vec![Effect::AttachFile { path }];
        }
        self.vim.prepare_paste(self.composer.editor_mut());
        self.composer.insert_str(text);
        self.vim.note_paste(self.composer.editor_mut(), text);
        self.sync_palette();
        self.sync_mentions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_dropped_file_path_handles_unquoted_and_quoted_regular_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sample file.png");
        std::fs::write(&file, b"png").expect("write");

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
}
