//! File-backed persistent prompt history store for the coding-agent TUI.
//!
//! Stores JSONL strings under `<state_dir>/tui_history.jsonl`, bounded to the
//! most recent entries and ignoring empty or whitespace-only prompts.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use loom_tui::PromptHistoryStore;

/// Maximum number of prompt history entries persisted in `tui_history.jsonl`.
pub const DEFAULT_TUI_HISTORY_LIMIT: usize = 200;

/// Append-only JSONL history store with bounded atomic compaction.
#[derive(Debug, Clone)]
pub struct FilePromptHistoryStore {
    path: PathBuf,
    max_entries: usize,
}

impl FilePromptHistoryStore {
    /// Create a history store at `path` retaining the last [`DEFAULT_TUI_HISTORY_LIMIT`] entries.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_limit(path, DEFAULT_TUI_HISTORY_LIMIT)
    }

    /// Create a history store at `path` retaining at most `max_entries` entries.
    pub fn with_limit(path: impl Into<PathBuf>, max_entries: usize) -> Self {
        Self {
            path: path.into(),
            max_entries: max_entries.max(1),
        }
    }

    /// Path to the backing JSONL file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_entries(&self) -> Vec<String> {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<String>(trimmed)
                && !entry.trim().is_empty()
            {
                entries.push(entry);
            }
        }
        entries
    }

    fn write_entries_atomic(&self, entries: &[String]) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let tmp_name = format!(
            ".{}.tmp-{}",
            self.path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("tui_history.jsonl"),
            std::process::id()
        );
        let tmp_path = self
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(tmp_name);
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            for entry in entries {
                let encoded = serde_json::to_string(entry)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                writeln!(file, "{encoded}")?;
            }
            file.flush()?;
        }
        fs::rename(&tmp_path, &self.path)
    }
}

impl PromptHistoryStore for FilePromptHistoryStore {
    fn load(&self) -> Vec<String> {
        let mut entries = self.read_entries();
        if entries.len() > self.max_entries {
            let excess = entries.len() - self.max_entries;
            entries.drain(0..excess);
        }
        entries
    }

    fn append(&self, entry: &str) {
        if entry.trim().is_empty() {
            return;
        }
        let mut entries = self.read_entries();
        if entries.last().map(String::as_str) == Some(entry) {
            return;
        }
        if entries.len() < self.max_entries {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
                && fs::create_dir_all(parent).is_err()
            {
                return;
            }
            let Ok(encoded) = serde_json::to_string(entry) else {
                return;
            };
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                let _ = writeln!(file, "{encoded}");
                return;
            }
        }
        entries.push(entry.to_string());
        if entries.len() > self.max_entries {
            let excess = entries.len() - self.max_entries;
            entries.drain(0..excess);
        }
        let _ = self.write_entries_atomic(&entries);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_store_ignores_blank_and_deduplicates_consecutive_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FilePromptHistoryStore::new(dir.path().join("nested/tui_history.jsonl"));
        store.append("");
        store.append("   \n\t  ");
        store.append("first prompt");
        store.append("first prompt");
        store.append("second\nmultiline");
        store.append("first prompt");
        assert_eq!(
            store.load(),
            vec!["first prompt", "second\nmultiline", "first prompt"]
        );
    }

    #[test]
    fn history_store_bounds_entries_to_last_max_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tui_history.jsonl");
        let store = FilePromptHistoryStore::with_limit(&path, 5);
        for index in 0..8 {
            store.append(&format!("entry-{index}"));
        }
        assert_eq!(
            store.load(),
            vec!["entry-3", "entry-4", "entry-5", "entry-6", "entry-7"]
        );
        let raw = fs::read_to_string(&path).expect("read history file");
        assert_eq!(raw.lines().count(), 5);
    }

    #[test]
    fn history_store_skips_malformed_lines_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tui_history.jsonl");
        fs::write(&path, "\"valid\"\nnot-json\n\"  \"\n123\n\"last\"\n").expect("write");
        let store = FilePromptHistoryStore::new(&path);
        assert_eq!(store.load(), vec!["valid", "last"]);
    }
}
