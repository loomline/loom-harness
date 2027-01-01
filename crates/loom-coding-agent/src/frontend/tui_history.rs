//! File-backed persistent prompt history store for the coding-agent TUI.
//!
//! Stores JSONL strings under `<state_dir>/tui_history.jsonl`, bounded to the
//! most recent entries and ignoring empty or whitespace-only prompts.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use loom_tui::{HistoryEntry, PromptHistoryStore};

/// Maximum number of prompt history entries persisted in `tui_history.jsonl`.
pub const DEFAULT_TUI_HISTORY_LIMIT: usize = 200;

/// Maximum number of bytes read from `tui_history.jsonl` per load/append check.
const MAX_HISTORY_FILE_BYTES: u64 = 2 * 1024 * 1024;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

fn tighten_permissions(file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = file;
}

fn open_read_nofollow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn open_append_nofollow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn is_symlink_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn path_is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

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

    fn read_entries(&self) -> Vec<HistoryEntry> {
        let Ok(file) = open_read_nofollow(&self.path) else {
            return Vec::new();
        };
        let mut buf = Vec::new();
        if file
            .take(MAX_HISTORY_FILE_BYTES)
            .read_to_end(&mut buf)
            .is_err()
        {
            return Vec::new();
        }
        let raw = String::from_utf8_lossy(&buf);
        let mut entries = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<HistoryEntry>(trimmed) {
                let entry = HistoryEntry::from_atoms(entry.atoms);
                if !entry.is_blank() {
                    entries.push(entry);
                }
            } else if let Ok(legacy) = serde_json::from_str::<String>(trimmed)
                && !legacy.trim().is_empty()
            {
                entries.push(HistoryEntry::from_plain_text(&legacy));
            }
        }
        entries
    }

    fn write_entries_atomic(&self, entries: &[HistoryEntry]) -> std::io::Result<()> {
        if path_is_symlink(&self.path) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write prompt history through symlink",
            ));
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let base_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tui_history.jsonl");
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let mut last_err = None;
        let mut created = None;
        for _ in 0..16 {
            let nonce = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
            let tmp_path = dir.join(format!(".{base_name}.tmp-{}-{nonce}", std::process::id()));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&tmp_path) {
                Ok(file) => {
                    created = Some((tmp_path, file));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        let (tmp_path, mut file) = created.ok_or_else(|| {
            last_err.unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "failed to allocate unique temp file for prompt history",
                )
            })
        })?;
        let write_result = (|| -> std::io::Result<()> {
            for entry in entries {
                let encoded = serde_json::to_string(entry)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                writeln!(file, "{encoded}")?;
            }
            file.flush()?;
            tighten_permissions(&file);
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

impl PromptHistoryStore for FilePromptHistoryStore {
    fn load(&self) -> Vec<HistoryEntry> {
        let mut entries = self.read_entries();
        if entries.len() > self.max_entries {
            let excess = entries.len() - self.max_entries;
            entries.drain(0..excess);
        }
        entries
    }

    fn append(&self, entry: &HistoryEntry) {
        let entry = HistoryEntry::from_atoms(entry.atoms.clone());
        if entry.is_blank() {
            return;
        }
        if path_is_symlink(&self.path) {
            return;
        }
        let mut entries = self.read_entries();
        if entries.last() == Some(&entry) {
            return;
        }
        if entries.len() < self.max_entries {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
                && fs::create_dir_all(parent).is_err()
            {
                return;
            }
            let Ok(encoded) = serde_json::to_string(&entry) else {
                return;
            };
            match open_append_nofollow(&self.path) {
                Ok(mut file) => {
                    tighten_permissions(&file);
                    let _ = writeln!(file, "{encoded}");
                    return;
                }
                Err(err) if is_symlink_error(&err) => return,
                Err(_) => {}
            }
        }
        entries.push(entry);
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
    use loom_protocol::TriggerKind;
    use loom_tui::{Atom, PasteBlock};

    fn entry(text: &str) -> HistoryEntry {
        HistoryEntry::from_plain_text(text)
    }

    #[test]
    fn history_store_ignores_blank_and_deduplicates_consecutive_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FilePromptHistoryStore::new(dir.path().join("nested/tui_history.jsonl"));
        store.append(&entry(""));
        store.append(&entry("   \n\t  "));
        store.append(&entry("first prompt"));
        store.append(&entry("first prompt"));
        store.append(&entry("second\nmultiline"));
        store.append(&entry("first prompt"));
        let loaded: Vec<String> = store.load().into_iter().map(|e| e.plain_text()).collect();
        assert_eq!(
            loaded,
            vec!["first prompt", "second\nmultiline", "first prompt"]
        );
    }

    #[test]
    fn history_store_bounds_entries_to_last_max_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tui_history.jsonl");
        let store = FilePromptHistoryStore::with_limit(&path, 5);
        for index in 0..8 {
            store.append(&entry(&format!("entry-{index}")));
        }
        let loaded: Vec<String> = store.load().into_iter().map(|e| e.plain_text()).collect();
        assert_eq!(
            loaded,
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
        let loaded: Vec<String> = store.load().into_iter().map(|e| e.plain_text()).collect();
        assert_eq!(loaded, vec!["valid", "last"]);
    }

    #[test]
    fn history_store_round_trips_structured_atoms_and_reads_legacy_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tui_history.jsonl");
        fs::write(&path, "\"legacy prompt\"\n").expect("write legacy");
        let store = FilePromptHistoryStore::new(&path);
        let structured = HistoryEntry::from_atoms(vec![
            Atom::Paste(PasteBlock::new(7, "/quit\nsecond line")),
            Atom::Text(" ".to_string()),
            Atom::Mention {
                kind: TriggerKind::Subsession,
                id: "child-1".to_string(),
                label: "worker".to_string(),
                insert_text: "@worker:".to_string(),
            },
        ]);
        store.append(&structured);
        let loaded = store.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].plain_text(), "legacy prompt");
        assert_eq!(loaded[1], structured);
    }

    #[cfg(unix)]
    #[test]
    fn history_store_enforces_0600_permissions_on_create_and_existing_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let created_path = dir.path().join("created.jsonl");
        let created_store = FilePromptHistoryStore::with_limit(&created_path, 2);
        created_store.append(&entry("first"));
        let mode = fs::metadata(&created_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Trigger atomic compaction and verify permissions stay 0600.
        created_store.append(&entry("second"));
        created_store.append(&entry("third"));
        let mode = fs::metadata(&created_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Existing loose-permission file is tightened to 0600 on append.
        let existing_path = dir.path().join("existing.jsonl");
        fs::write(&existing_path, "\"old\"\n").unwrap();
        fs::set_permissions(&existing_path, fs::Permissions::from_mode(0o644)).unwrap();
        let existing_store = FilePromptHistoryStore::new(&existing_path);
        existing_store.append(&entry("new"));
        let mode = fs::metadata(&existing_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn history_store_rejects_symlinks_on_load_and_append() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.jsonl");
        fs::write(&target, "\"secret\"\n").unwrap();
        let link = dir.path().join("tui_history.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let store = FilePromptHistoryStore::with_limit(&link, 2);
        assert!(
            store.load().is_empty(),
            "symlink must not be followed on load"
        );
        store.append(&entry("should-not-write"));
        store.append(&entry("should-not-compact-1"));
        store.append(&entry("should-not-compact-2"));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "\"secret\"\n",
            "symlink target must remain untouched"
        );
    }
}
