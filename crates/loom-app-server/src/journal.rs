use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind as IoErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_protocol::SessionEventParams;

/// Process-global fallback source for durable epochs; combined with the wall
/// clock so two runs of the same session never share an epoch.
static NEXT_DURABLE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Journal state restored from disk when a session runtime is recreated.
pub struct JournalRestore {
    pub log_epoch: u64,
    pub seq: u64,
    pub journal: VecDeque<SessionEventParams>,
}

struct WriterState {
    /// Number of event lines currently present in the journal file.
    persisted: usize,
    /// Set when the session is deleted so late events cannot recreate files.
    closed: bool,
}

/// On-disk session event journal: `<dir>/<session_id>.jsonl` holds one
/// `SessionEventParams` JSON per line and `<dir>/<session_id>.epoch` holds the
/// session's `log_epoch`. It is bounded to `max_events` lines; exceeding the
/// bound rewrites the file atomically with the retained tail.
pub struct JournalFile {
    path: PathBuf,
    max_events: usize,
    writer: Mutex<WriterState>,
}

fn journal_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.jsonl"))
}

fn epoch_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.epoch"))
}

fn temp_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.jsonl.tmp"))
}

fn fresh_epoch() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let counter = NEXT_DURABLE_EPOCH.fetch_add(1, Ordering::SeqCst);
    let epoch = nanos.wrapping_add(counter);
    if epoch == 0 { 1 } else { epoch }
}

fn io_error(action: &str, path: &Path, error: impl std::fmt::Display) -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        format!(
            "failed to {action} journal file {}: {error}",
            path.display()
        ),
    )
    .with_phase(ErrorPhase::Session)
}

fn write_entries_atomically(
    dir: &Path,
    session_id: &str,
    entries: &VecDeque<SessionEventParams>,
) -> Result<(), LoomError> {
    let path = journal_path(dir, session_id);
    let temp = temp_path(dir, session_id);
    let mut buffer = String::new();
    for params in entries {
        let line =
            serde_json::to_string(params).map_err(|error| io_error("serialize", &path, error))?;
        buffer.push_str(&line);
        buffer.push('\n');
    }
    fs::write(&temp, buffer.as_bytes()).map_err(|error| io_error("write", &temp, error))?;
    fs::rename(&temp, &path).map_err(|error| io_error("replace", &path, error))
}

/// Removes the journal and epoch files for a deleted session. Missing files
/// and removal failures are ignored: a stale journal file must not fail the
/// session delete response.
pub fn remove_files(dir: &Path, session_id: &str) {
    for path in [
        journal_path(dir, session_id),
        epoch_path(dir, session_id),
        temp_path(dir, session_id),
    ] {
        let _ = fs::remove_file(path);
    }
}

impl JournalFile {
    /// Opens or creates the journal for `session_id`, restoring the persisted
    /// epoch, seq, and bounded event tail. Malformed lines are treated as a
    /// truncated tail: parsing stops at the first bad line and the file is
    /// rewritten with the valid prefix so later appends stay readable.
    pub fn open(
        dir: &Path,
        session_id: &str,
        max_events: usize,
    ) -> Result<(Self, JournalRestore), LoomError> {
        let max_events = max_events.max(1);
        fs::create_dir_all(dir).map_err(|error| io_error("create directory for", dir, error))?;

        let epoch_file = epoch_path(dir, session_id);
        let log_epoch = match fs::read_to_string(&epoch_file) {
            Ok(contents) => contents
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|epoch| *epoch != 0),
            Err(error) if error.kind() == IoErrorKind::NotFound => None,
            Err(error) => return Err(io_error("read", &epoch_file, error)),
        };
        let log_epoch = match log_epoch {
            Some(epoch) => epoch,
            None => {
                let epoch = fresh_epoch();
                fs::write(&epoch_file, format!("{epoch}\n"))
                    .map_err(|error| io_error("write", &epoch_file, error))?;
                epoch
            }
        };

        let path = journal_path(dir, session_id);
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == IoErrorKind::NotFound => String::new(),
            Err(error) => return Err(io_error("read", &path, error)),
        };
        let mut entries: VecDeque<SessionEventParams> = VecDeque::new();
        let mut valid_count = 0usize;
        let mut malformed = false;
        for line in contents.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionEventParams>(line) {
                Ok(params) => {
                    entries.push_back(params);
                    valid_count += 1;
                }
                Err(_) => {
                    malformed = true;
                    break;
                }
            }
        }
        let seq = entries.back().map(|params| params.seq).unwrap_or(0);
        while entries.len() > max_events {
            entries.pop_front();
        }
        let needs_rewrite = malformed
            || valid_count > entries.len()
            || (!contents.is_empty() && !contents.ends_with('\n'));
        if needs_rewrite {
            write_entries_atomically(dir, session_id, &entries)?;
        }
        let persisted = entries.len();
        let restore = JournalRestore {
            log_epoch,
            seq,
            journal: entries,
        };
        Ok((
            Self {
                path,
                max_events,
                writer: Mutex::new(WriterState {
                    persisted,
                    closed: false,
                }),
            },
            restore,
        ))
    }

    /// Stops further writes, waiting for any in-flight append to finish.
    pub fn close(&self) {
        let mut state = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
    }

    /// Appends one event line, rewriting the file atomically with the bounded
    /// `journal` tail once the persisted count has reached the limit.
    pub fn record(
        &self,
        params: &SessionEventParams,
        journal: &VecDeque<SessionEventParams>,
    ) -> Result<(), LoomError> {
        let mut state = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return Ok(());
        }
        if state.persisted >= self.max_events {
            let Some(dir) = self.path.parent() else {
                return Err(io_error("locate", &self.path, "no parent directory"));
            };
            let session_id = self
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".jsonl"))
                .ok_or_else(|| io_error("locate", &self.path, "unexpected journal name"))?;
            write_entries_atomically(dir, session_id, journal)?;
            state.persisted = journal.len();
            return Ok(());
        }
        let line = serde_json::to_string(params)
            .map_err(|error| io_error("serialize", &self.path, error))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| io_error("open", &self.path, error))?;
        let mut content = line;
        content.push('\n');
        file.write_all(content.as_bytes())
            .map_err(|error| io_error("write", &self.path, error))?;
        file.flush()
            .map_err(|error| io_error("flush", &self.path, error))?;
        state.persisted += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::AgentEndReason;
    use loom_protocol::SessionEvent;

    fn params(seq: u64) -> SessionEventParams {
        SessionEventParams {
            session_id: "session-1".to_string(),
            log_epoch: 1,
            seq,
            event_id: format!("event-{seq}"),
            timestamp: seq,
            execution: None,
            frame: None,
            event: SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
        }
    }

    #[test]
    fn seq_restores_from_only_persisted_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (file, restore) = JournalFile::open(dir.path(), "session-1", 10).expect("open");
        let mut journal = restore.journal;
        let first = params(1);
        journal.push_back(first.clone());
        file.record(&first, &journal).expect("record");
        drop(file);
        let (_file, restore) = JournalFile::open(dir.path(), "session-1", 10).expect("reopen");
        assert_eq!(restore.seq, 1);
        assert_eq!(restore.journal.len(), 1);
    }

    #[test]
    fn append_after_missing_trailing_newline_keeps_each_event_on_its_own_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = serde_json::to_string(&params(1)).expect("serialize");
        std::fs::write(dir.path().join("session-1.jsonl"), first.as_bytes()).expect("seed journal");

        let (file, restore) = JournalFile::open(dir.path(), "session-1", 10).expect("open");
        assert_eq!(restore.seq, 1);
        let mut journal = restore.journal;
        let second = params(2);
        journal.push_back(second.clone());
        file.record(&second, &journal).expect("record");

        let contents =
            std::fs::read_to_string(dir.path().join("session-1.jsonl")).expect("read journal");
        assert!(contents.ends_with('\n'), "journal must end with newline");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "each event must stay on its own line: {contents:?}"
        );
        for line in lines {
            serde_json::from_str::<SessionEventParams>(line).expect("valid journal line");
        }

        let (_file, restore) = JournalFile::open(dir.path(), "session-1", 10).expect("reopen");
        assert_eq!(restore.seq, 2);
        assert_eq!(restore.journal.len(), 2);
    }
}
