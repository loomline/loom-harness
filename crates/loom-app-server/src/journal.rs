use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind as IoErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use loom_protocol::SessionEventParams;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// Process-global fallback source for durable epochs; combined with the wall
/// clock so two runs of the same session never share an epoch.
static NEXT_DURABLE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Bounded capacity for pending journal commands before async backpressure
/// kicks in. Large enough to absorb streaming bursts without stalling turns.
const JOURNAL_QUEUE_CAPACITY: usize = 4096;

/// Journal state restored from disk when a session runtime is recreated.
pub struct JournalRestore {
    pub log_epoch: u64,
    pub seq: u64,
    pub journal: VecDeque<SessionEventParams>,
}

enum JournalCommand {
    Append(Box<SessionEventParams>),
    Flush(std::sync::mpsc::Sender<Result<(), LoomError>>),
    Shutdown,
}

struct WorkerHandle {
    tx: mpsc::Sender<JournalCommand>,
    join: JoinHandle<()>,
}

struct JournalWorker {
    dir: PathBuf,
    session_id: String,
    path: PathBuf,
    max_events: usize,
    compact_threshold: usize,
    /// Number of event lines currently present in the journal file.
    persisted: usize,
    /// Serialized JSON lines for the latest `max_events` durable events.
    tail_lines: VecDeque<String>,
    /// Reusable append handle; dropped before atomic compaction and reopened
    /// lazily on the next append.
    writer: Option<BufWriter<File>>,
    last_error: Option<LoomError>,
    rewrite_count: Arc<AtomicUsize>,
}

impl JournalWorker {
    fn ensure_writer(&mut self) -> Result<&mut BufWriter<File>, LoomError> {
        if self.writer.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|error| io_error("open", &self.path, error))?;
            self.writer = Some(BufWriter::new(file));
        }
        Ok(self.writer.as_mut().expect("writer initialized"))
    }

    fn flush_writer(&mut self) -> Result<(), LoomError> {
        if let Some(writer) = self.writer.as_mut() {
            writer
                .flush()
                .map_err(|error| io_error("flush", &self.path, error))?;
        }
        Ok(())
    }

    fn append(&mut self, params: &SessionEventParams) -> Result<(), LoomError> {
        let line = serde_json::to_string(params)
            .map_err(|error| io_error("serialize", &self.path, error))?;
        self.tail_lines.push_back(line.clone());
        while self.tail_lines.len() > self.max_events {
            self.tail_lines.pop_front();
        }
        if self.persisted >= self.compact_threshold {
            // Flush and drop the append handle before replacing the file so
            // subsequent appends open the new inode cleanly.
            let _ = self.flush_writer();
            self.writer = None;
            write_lines_atomically(&self.dir, &self.session_id, &self.tail_lines)?;
            self.persisted = self.tail_lines.len();
            self.rewrite_count.fetch_add(1, Ordering::AcqRel);
            return Ok(());
        }
        let path = self.path.clone();
        let writer = self.ensure_writer()?;
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(|error| io_error("write", &path, error))?;
        self.persisted += 1;
        Ok(())
    }

    fn handle(&mut self, cmd: JournalCommand) {
        match cmd {
            JournalCommand::Append(params) => {
                if let Err(error) = self.append(&params) {
                    self.last_error = Some(error);
                }
            }
            JournalCommand::Flush(ack) => {
                let result = self
                    .flush_writer()
                    .and_then(|()| match self.last_error.take() {
                        Some(error) => Err(error),
                        None => Ok(()),
                    });
                let _ = ack.send(result);
            }
            JournalCommand::Shutdown => {}
        }
    }
}

/// On-disk session event journal: `<dir>/<session_id>.jsonl` holds one
/// `SessionEventParams` JSON per line and `<dir>/<session_id>.epoch` holds the
/// session's `log_epoch`. Appends and atomic compactions run on a dedicated
/// ordered background worker thread so callers holding async locks never block
/// on disk I/O. Compaction uses 2x hysteresis: once persisted lines reach
/// `2 * max_events`, the file is rewritten atomically down to `max_events`.
pub struct JournalFile {
    path: PathBuf,
    closed: CancellationToken,
    shutdown: Arc<AtomicBool>,
    worker: Mutex<Option<WorkerHandle>>,
    #[cfg(test)]
    rewrite_count: Arc<AtomicUsize>,
}

impl Drop for JournalFile {
    fn drop(&mut self) {
        self.close();
    }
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

fn epoch_temp_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.epoch.tmp"))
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

fn next_epoch_after(previous: Option<u64>) -> u64 {
    let candidate = fresh_epoch();
    match previous {
        Some(prev) => candidate.max(prev.saturating_add(1)),
        None => candidate,
    }
}

fn write_epoch_atomically(dir: &Path, session_id: &str, epoch: u64) -> Result<(), LoomError> {
    let path = epoch_path(dir, session_id);
    let temp = epoch_temp_path(dir, session_id);
    {
        let mut file = File::create(&temp).map_err(|error| io_error("create", &temp, error))?;
        file.write_all(format!("{epoch}\n").as_bytes())
            .map_err(|error| io_error("write", &temp, error))?;
        file.flush()
            .map_err(|error| io_error("flush", &temp, error))?;
        let _ = file.sync_all();
    }
    fs::rename(&temp, &path).map_err(|error| io_error("replace", &path, error))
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

fn write_lines_atomically(
    dir: &Path,
    session_id: &str,
    lines: &VecDeque<String>,
) -> Result<(), LoomError> {
    let path = journal_path(dir, session_id);
    let temp = temp_path(dir, session_id);
    {
        let file = File::create(&temp).map_err(|error| io_error("create", &temp, error))?;
        let mut writer = BufWriter::new(file);
        for line in lines {
            writer
                .write_all(line.as_bytes())
                .and_then(|()| writer.write_all(b"\n"))
                .map_err(|error| io_error("write", &temp, error))?;
        }
        writer
            .flush()
            .map_err(|error| io_error("flush", &temp, error))?;
    }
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
        epoch_temp_path(dir, session_id),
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
        let previous_epoch = match fs::read_to_string(&epoch_file) {
            Ok(contents) => contents
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|epoch| *epoch != 0),
            Err(error) if error.kind() == IoErrorKind::NotFound => None,
            Err(error) => return Err(io_error("read", &epoch_file, error)),
        };
        // Rotate to a strictly greater epoch on every open/restart so an
        // unflushed pre-crash tail can never roll `seq` back under the same
        // `log_epoch`.
        let log_epoch = next_epoch_after(previous_epoch);
        write_epoch_atomically(dir, session_id, log_epoch)?;

        let path = journal_path(dir, session_id);
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == IoErrorKind::NotFound => String::new(),
            Err(error) => return Err(io_error("read", &path, error)),
        };
        let mut entries: VecDeque<SessionEventParams> = VecDeque::new();
        let mut tail_lines: VecDeque<String> = VecDeque::new();
        let mut valid_count = 0usize;
        let mut malformed = false;
        for line in contents.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionEventParams>(line) {
                Ok(params) => {
                    entries.push_back(params);
                    tail_lines.push_back(line.to_string());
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
            tail_lines.pop_front();
        }
        let needs_rewrite = malformed
            || valid_count > entries.len()
            || (!contents.is_empty() && !contents.ends_with('\n'));
        if needs_rewrite {
            write_lines_atomically(dir, session_id, &tail_lines)?;
        }
        let persisted = entries.len();
        let restore = JournalRestore {
            log_epoch,
            seq,
            journal: entries,
        };
        let rewrite_count = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel::<JournalCommand>(JOURNAL_QUEUE_CAPACITY);
        let mut worker = JournalWorker {
            dir: dir.to_path_buf(),
            session_id: session_id.to_string(),
            path: path.clone(),
            max_events,
            compact_threshold: max_events.saturating_mul(2),
            persisted,
            tail_lines,
            writer: None,
            last_error: None,
            #[cfg(test)]
            rewrite_count: Arc::clone(&rewrite_count),
            #[cfg(not(test))]
            rewrite_count,
        };
        let worker_shutdown = Arc::clone(&shutdown);
        let join = thread::Builder::new()
            .name(format!("loom-journal-{session_id}"))
            .spawn(move || {
                while let Some(cmd) = rx.blocking_recv() {
                    worker.handle(cmd);
                    while let Ok(next) = rx.try_recv() {
                        worker.handle(next);
                    }
                    if let Err(error) = worker.flush_writer() {
                        worker.last_error = Some(error);
                    }
                    // Exit once a shutdown signal arrives and the current batch
                    // has been drained, even if a stray sender clone is still
                    // unwinding from a full-queue backpressure wait.
                    if worker_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                }
                let _ = worker.flush_writer();
            })
            .map_err(|error| io_error("spawn worker for", &path, error))?;
        Ok((
            Self {
                path,
                closed: CancellationToken::new(),
                shutdown,
                worker: Mutex::new(Some(WorkerHandle { tx, join })),
                #[cfg(test)]
                rewrite_count,
            },
            restore,
        ))
    }

    fn sender(&self) -> Option<mpsc::Sender<JournalCommand>> {
        if self.closed.is_cancelled() {
            return None;
        }
        self.worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|handle| handle.tx.clone())
    }

    /// Stops accepting new writes, flushes previously queued entries on the
    /// worker thread, and waits for the worker to exit so subsequent file
    /// removal cannot race with late writes.
    pub fn close(&self) {
        self.closed.cancel();
        self.shutdown.store(true, Ordering::Release);
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            // Wake the worker if it is parked in `blocking_recv()` even when a
            // stray `Sender` clone is still alive. If the queue is full, the
            // worker is not parked and will observe `shutdown` after draining
            // the current batch.
            let _ = handle.tx.try_send(JournalCommand::Shutdown);
            drop(handle.tx);
            let _ = handle.join.join();
        }
    }

    /// Waits for all previously enqueued appends to be written and flushed,
    /// returning any I/O error reported by the worker.
    pub fn flush(&self) -> Result<(), LoomError> {
        let Some(tx) = self.sender() else {
            return Ok(());
        };
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        let cmd = JournalCommand::Flush(ack_tx);
        match tx.try_send(cmd) {
            Ok(()) => {}
            Err(TrySendError::Closed(_)) => return Ok(()),
            Err(TrySendError::Full(cmd)) => {
                if tokio::runtime::Handle::try_current().is_err() {
                    if tx.blocking_send(cmd).is_err() {
                        return Ok(());
                    }
                } else {
                    return Err(io_error("enqueue flush for", &self.path, "queue full"));
                }
            }
        }
        ack_rx.recv().unwrap_or(Ok(()))
    }

    /// Enqueues one event line for ordered background persistence without
    /// blocking tokio worker threads.
    pub async fn record_async(&self, params: SessionEventParams) -> Result<(), LoomError> {
        let Some(tx) = self.sender() else {
            return Ok(());
        };
        match tx.try_send(JournalCommand::Append(Box::new(params))) {
            Ok(()) | Err(TrySendError::Closed(_)) => Ok(()),
            Err(TrySendError::Full(cmd)) => {
                tokio::select! {
                    biased;
                    _ = self.closed.cancelled() => Ok(()),
                    _ = tx.send(cmd) => Ok(()),
                }
            }
        }
    }

    /// Enqueues one event line for ordered background persistence. The
    /// `_journal` argument is retained for signature compatibility; the worker
    /// maintains its own bounded tail internally.
    pub fn record(
        &self,
        params: &SessionEventParams,
        _journal: &VecDeque<SessionEventParams>,
    ) -> Result<(), LoomError> {
        let Some(tx) = self.sender() else {
            return Ok(());
        };
        match tx.try_send(JournalCommand::Append(Box::new(params.clone()))) {
            Ok(()) | Err(TrySendError::Closed(_)) => Ok(()),
            Err(TrySendError::Full(cmd)) => {
                if tokio::runtime::Handle::try_current().is_err() {
                    let _ = tx.blocking_send(cmd);
                    Ok(())
                } else {
                    Err(io_error("enqueue", &self.path, "queue full"))
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn rewrite_count(&self) -> usize {
        self.rewrite_count.load(Ordering::Acquire)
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
        file.flush().expect("flush");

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
        drop(file);

        let (_file, restore) = JournalFile::open(dir.path(), "session-1", 10).expect("reopen");
        assert_eq!(restore.seq, 2);
        assert_eq!(restore.journal.len(), 2);
    }

    #[test]
    fn compaction_uses_hysteresis_and_recovers_latest_max_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let max_events = 8usize;
        let (file, restore) = JournalFile::open(dir.path(), "session-1", max_events).expect("open");
        let mut journal = restore.journal;

        // Recording up to 2 * max_events events must only append with zero rewrites.
        for seq in 1..=(max_events * 2) as u64 {
            let entry = params(seq);
            journal.push_back(entry.clone());
            file.record(&entry, &journal).expect("record");
        }
        file.flush().expect("flush");
        assert_eq!(file.rewrite_count(), 0);

        // One more event crosses 2 * max_events and triggers exactly one rewrite
        // back down to max_events.
        let trigger = params((max_events * 2 + 1) as u64);
        journal.push_back(trigger.clone());
        file.record(&trigger, &journal).expect("record");
        file.flush().expect("flush");
        assert_eq!(file.rewrite_count(), 1);

        // Next max_events - 1 events stay pure appends without rewriting again.
        for offset in 2..=max_events as u64 {
            let entry = params((max_events * 2) as u64 + offset);
            journal.push_back(entry.clone());
            file.record(&entry, &journal).expect("record");
        }
        file.flush().expect("flush");
        assert_eq!(file.rewrite_count(), 1);

        // Reopen recovers the exact latest max_events entries in order.
        drop(file);
        let total = (max_events * 3) as u64;
        let (_file, restore) =
            JournalFile::open(dir.path(), "session-1", max_events).expect("reopen");
        assert_eq!(restore.seq, total);
        let recovered_seqs: Vec<u64> = restore.journal.iter().map(|p| p.seq).collect();
        let expected_seqs: Vec<u64> = ((total - max_events as u64 + 1)..=total).collect();
        assert_eq!(recovered_seqs, expected_seqs);
    }

    #[tokio::test]
    async fn async_record_flushes_ordered_entries_on_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (file, _restore) = JournalFile::open(dir.path(), "session-1", 5).expect("open");
        for seq in 1..=14u64 {
            file.record_async(params(seq)).await.expect("record_async");
        }
        file.close();
        let (_file, restore) = JournalFile::open(dir.path(), "session-1", 5).expect("reopen");
        assert_eq!(restore.seq, 14);
        let recovered_seqs: Vec<u64> = restore.journal.iter().map(|p| p.seq).collect();
        assert_eq!(recovered_seqs, vec![10, 11, 12, 13, 14]);
    }

    #[test]
    fn close_completes_when_stray_sender_clone_exists_while_worker_is_idle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (file, _restore) = JournalFile::open(dir.path(), "session-1", 5).expect("open");
        let stray_tx = file.sender().expect("live sender");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let closer = thread::spawn(move || {
            file.close();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("JournalFile::close must not deadlock when a stray Sender exists");
        closer.join().expect("closer thread");
        drop(stray_tx);
    }

    #[test]
    fn reopen_advances_log_epoch_monotonically_even_when_persisted_seq_lags() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (file, first) = JournalFile::open(dir.path(), "session-1", 10).expect("open");
        let first_epoch = first.log_epoch;
        let mut journal = first.journal;
        // Persist seq 1..=2 while simulating a pre-crash broadcast through seq 5.
        for seq in 1..=2u64 {
            let entry = params(seq);
            journal.push_back(entry.clone());
            file.record(&entry, &journal).expect("record");
        }
        file.flush().expect("flush");
        let pre_crash_broadcast_seq = 5u64;
        drop(file);

        let (_reopened, second) = JournalFile::open(dir.path(), "session-1", 10).expect("reopen");
        assert!(
            second.log_epoch > first_epoch,
            "reopen must strictly advance log_epoch ({} <= {})",
            second.log_epoch,
            first_epoch
        );
        assert!(second.seq < pre_crash_broadcast_seq);
        let persisted_epoch: u64 = std::fs::read_to_string(epoch_path(dir.path(), "session-1"))
            .expect("read epoch file")
            .trim()
            .parse()
            .expect("parse epoch");
        assert_eq!(persisted_epoch, second.log_epoch);

        // Even if the on-disk epoch is ahead of the current wall clock, reopen
        // still moves strictly past it.
        let future_epoch = second.log_epoch.saturating_add(1_000_000);
        std::fs::write(
            epoch_path(dir.path(), "session-1"),
            format!("{future_epoch}\n"),
        )
        .expect("seed future epoch");
        let (_reopened_again, third) =
            JournalFile::open(dir.path(), "session-1", 10).expect("reopen again");
        assert!(
            third.log_epoch > future_epoch,
            "reopen must advance past persisted future epoch ({} <= {})",
            third.log_epoch,
            future_epoch
        );
    }
}
