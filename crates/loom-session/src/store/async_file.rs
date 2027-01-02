//! Non-blocking background writer wrapper around [`FileSessionStore`].
//!
//! [`AsyncFileSessionStore`] offloads `DurabilityLevel::Process` JSONL writes
//! onto a single ordered background worker thread backed by a bounded queue
//! while preserving strict FIFO ordering, read-after-write consistency via flush
//! barriers, `DurabilityLevel::PowerLoss` sync durability, and fail-closed
//! background write error propagation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

use loom_core::{CommitSeq, LoomError};
use uuid::Uuid;

use crate::commit::{CommitReceipt, CommitRecord, DEFAULT_BRANCH_ID, DurabilityLevel, WriterLease};
use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::erasure::{EntryErasureRequest, EntryErasureResult};
use crate::session::Session;

use super::file::FileSessionStore;
use super::lock::{FileLockGuard, check_commit_authority, lock_file_path, session_lock};
use super::{SessionStore, SessionSummary, validate_session_id};

/// Default capacity of the bounded background writer queue.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 256;

/// Completion signal shared between the background writer thread and either
/// async callers (via [`SignalFuture`]) or sync barrier callers.
struct SignalState<T> {
    value: Option<T>,
    closed: bool,
    wakers: Vec<Waker>,
}

struct Signal<T> {
    state: Mutex<SignalState<T>>,
    ready: Condvar,
}

struct SignalSender<T> {
    signal: Arc<Signal<T>>,
    completed: bool,
}

impl<T> SignalSender<T> {
    fn complete_signal(signal: &Signal<T>, value: Option<T>) {
        let wakers = {
            let mut state = signal.state.lock().unwrap_or_else(|err| err.into_inner());
            if state.value.is_some() || (value.is_none() && state.closed) {
                return;
            }
            match value {
                Some(v) => state.value = Some(v),
                None => state.closed = true,
            }
            std::mem::take(&mut state.wakers)
        };
        signal.ready.notify_all();
        for waker in wakers {
            waker.wake();
        }
    }

    fn complete(mut self, value: T) {
        self.completed = true;
        Self::complete_signal(&self.signal, Some(value));
    }
}

impl<T> Drop for SignalSender<T> {
    fn drop(&mut self) {
        if !self.completed {
            Self::complete_signal(&self.signal, None);
        }
    }
}

impl<T> Signal<T> {
    fn channel() -> (SignalSender<T>, Arc<Self>) {
        let signal = Arc::new(Self {
            state: Mutex::new(SignalState {
                value: None,
                closed: false,
                wakers: Vec::new(),
            }),
            ready: Condvar::new(),
        });
        (
            SignalSender {
                signal: Arc::clone(&signal),
                completed: false,
            },
            signal,
        )
    }

    fn wait_blocking(&self) -> Option<T>
    where
        T: Clone,
    {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        while state.value.is_none() && !state.closed {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|err| err.into_inner());
        }
        state.value.clone()
    }
}

struct SignalFuture<T> {
    signal: Arc<Signal<T>>,
}

impl<T: Clone> Future for SignalFuture<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self
            .signal
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(value) = state.value.clone() {
            return Poll::Ready(Some(value));
        }
        if state.closed {
            return Poll::Ready(None);
        }
        if !state
            .wakers
            .iter()
            .any(|existing| existing.will_wake(cx.waker()))
        {
            state.wakers.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

/// Unconsumed background write errors keyed by session path plus a monotonic
/// epoch so callers can invalidate stale cached heads without stealing another
/// session's error.
struct SharedErrorState {
    by_path: Mutex<HashMap<PathBuf, LoomError>>,
    error_epoch: AtomicU64,
}

impl SharedErrorState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            by_path: Mutex::new(HashMap::new()),
            error_epoch: AtomicU64::new(0),
        })
    }

    fn record(&self, path: PathBuf, error: LoomError) {
        let mut map = self.by_path.lock().unwrap_or_else(|err| err.into_inner());
        map.entry(path).or_insert(error);
        drop(map);
        self.error_epoch.fetch_add(1, Ordering::Release);
    }

    fn take_path(&self, path: &Path) -> Option<LoomError> {
        self.by_path
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(path)
    }

    fn take_any(&self) -> Option<LoomError> {
        let mut map = self.by_path.lock().unwrap_or_else(|err| err.into_inner());
        let key = map.keys().next().cloned()?;
        map.remove(&key)
    }

    fn failed_paths(&self) -> HashSet<PathBuf> {
        self.by_path
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    fn epoch(&self) -> u64 {
        self.error_epoch.load(Ordering::Acquire)
    }
}

type AckSender = SignalSender<Result<(), LoomError>>;
type AckSignal = Arc<Signal<Result<(), LoomError>>>;

enum WriterCommand {
    WriteLines {
        path: PathBuf,
        buffer: String,
        unleased: bool,
    },
    Flush {
        path: Option<PathBuf>,
        ack: AckSender,
    },
    Shutdown(AckSender),
}

struct WriterWorker {
    rx: mpsc::Receiver<WriterCommand>,
    errors: Arc<SharedErrorState>,
    failed_paths: HashSet<PathBuf>,
    pending_batch: Option<(PathBuf, String, bool)>,
}

impl WriterWorker {
    fn run(mut self) {
        while let Ok(cmd) = self.rx.recv() {
            if self.handle_command(cmd) {
                break;
            }
            while let Ok(next) = self.rx.try_recv() {
                if self.handle_command(next) {
                    self.flush_pending();
                    return;
                }
            }
            self.flush_pending();
        }
        self.flush_pending();
    }

    /// Handle one command; returns `true` when the worker should exit.
    fn handle_command(&mut self, cmd: WriterCommand) -> bool {
        match cmd {
            WriterCommand::WriteLines {
                path,
                buffer,
                unleased,
            } => {
                if self.failed_paths.contains(&path) {
                    return false;
                }
                match &mut self.pending_batch {
                    Some((pending_path, pending_buf, pending_unleased))
                        if *pending_path == path =>
                    {
                        pending_buf.push_str(&buffer);
                        *pending_unleased |= unleased;
                    }
                    Some(_) => {
                        self.flush_pending();
                        self.pending_batch = Some((path, buffer, unleased));
                    }
                    None => {
                        self.pending_batch = Some((path, buffer, unleased));
                    }
                }
                false
            }
            WriterCommand::Flush { path, ack } => {
                self.flush_pending();
                let result = match path {
                    Some(target) => {
                        self.failed_paths.remove(&target);
                        self.errors.take_path(&target).map_or(Ok(()), Err)
                    }
                    None => {
                        self.failed_paths.clear();
                        self.errors.take_any().map_or(Ok(()), Err)
                    }
                };
                ack.complete(result);
                false
            }
            WriterCommand::Shutdown(ack) => {
                self.flush_pending();
                self.failed_paths.clear();
                let result = self.errors.take_any().map_or(Ok(()), Err);
                ack.complete(result);
                true
            }
        }
    }

    fn flush_pending(&mut self) {
        let Some((path, buffer, unleased)) = self.pending_batch.take() else {
            return;
        };
        if self.failed_paths.contains(&path) {
            return;
        }
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let _file_lock = if unleased {
            match FileLockGuard::try_acquire(&lock_file_path(&path)) {
                Ok(guard) => Some(guard),
                Err(err) => {
                    self.failed_paths.insert(path.clone());
                    self.errors.record(path, err);
                    return;
                }
            }
        } else {
            None
        };
        if let Err(err) =
            FileSessionStore::write_append_buffer(&path, &buffer, DurabilityLevel::Process)
        {
            self.failed_paths.insert(path.clone());
            self.errors.record(path, err);
        }
    }
}

/// Lightweight in-memory head state used to validate, seal, and return accurate
/// [`CommitReceipt`]s for `DurabilityLevel::Process` writes without re-reading
/// the JSONL file from disk on every commit.
struct SessionHeadState {
    commit_seq: CommitSeq,
    writer_epoch: u64,
    branch_id: String,
    leaf: Option<EntryId>,
    branches: BTreeMap<String, Option<EntryId>>,
    entry_ids: HashSet<EntryId>,
}

impl SessionHeadState {
    fn empty() -> Self {
        Self {
            commit_seq: CommitSeq::ZERO,
            writer_epoch: 0,
            branch_id: DEFAULT_BRANCH_ID.to_string(),
            leaf: None,
            branches: BTreeMap::new(),
            entry_ids: HashSet::new(),
        }
    }

    fn from_session(session: &Session) -> Self {
        Self {
            commit_seq: session.commit_seq,
            writer_epoch: session.writer_epoch,
            branch_id: if session.branch_id.is_empty() {
                DEFAULT_BRANCH_ID.to_string()
            } else {
                session.branch_id.clone()
            },
            leaf: session.leaf.clone(),
            branches: session.branches.clone(),
            entry_ids: session
                .entries
                .iter()
                .map(|entry| entry.id.clone())
                .collect(),
        }
    }

    fn generate_entry_id(&self, staged: &[SessionEntry]) -> EntryId {
        loop {
            let id = Uuid::new_v4().simple().to_string();
            if !self.entry_ids.contains(&id) && staged.iter().all(|entry| entry.id != id) {
                return id;
            }
        }
    }

    fn apply_commit(&mut self, receipt: &CommitReceipt) {
        self.commit_seq = receipt.commit_seq;
        self.writer_epoch = self.writer_epoch.max(receipt.writer_epoch);
        self.branch_id = receipt.branch_id.clone();
        self.leaf = receipt.head.clone();
        self.branches
            .insert(receipt.branch_id.clone(), receipt.head.clone());
        for entry in &receipt.entries {
            self.entry_ids.insert(entry.id.clone());
        }
    }
}

struct StoreState {
    tx: Option<SyncSender<WriterCommand>>,
    shutting_down: bool,
    shutdown_signal: Option<AckSignal>,
    observed_error_epoch: u64,
    head_cache: BTreeMap<String, SessionHeadState>,
}

struct AsyncFileSessionStoreInner {
    inner: FileSessionStore,
    queue_capacity: usize,
    errors: Arc<SharedErrorState>,
    state: Mutex<StoreState>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncFileSessionStoreInner {
    fn lock_state(&self) -> MutexGuard<'_, StoreState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn shutdown_error() -> LoomError {
        LoomError::session("async session writer is shut down")
    }

    fn invalidate_failed_cache(&self, state: &mut StoreState) {
        let epoch = self.errors.epoch();
        if epoch != state.observed_error_epoch {
            let failed = self.errors.failed_paths();
            state
                .head_cache
                .retain(|sid, _| !failed.contains(&self.inner.session_path(sid)));
            state.observed_error_epoch = epoch;
        }
    }

    fn sync_error_for_path(
        &self,
        state: &mut StoreState,
        id: &str,
        path: &Path,
    ) -> Result<(), LoomError> {
        self.invalidate_failed_cache(state);
        if let Some(err) = self.errors.take_path(path) {
            state.head_cache.remove(id);
            state.observed_error_epoch = self.errors.epoch();
            return Err(err);
        }
        Ok(())
    }

    fn sync_any_error(&self, state: &mut StoreState) -> Result<(), LoomError> {
        self.invalidate_failed_cache(state);
        if let Some(err) = self.errors.take_any() {
            state.head_cache.clear();
            state.observed_error_epoch = self.errors.epoch();
            return Err(err);
        }
        Ok(())
    }

    fn enqueue_flush_locked(
        &self,
        state: &mut StoreState,
        target: Option<(&str, &Path)>,
    ) -> Result<Option<AckSignal>, LoomError> {
        match target {
            Some((id, _)) => {
                state.head_cache.remove(id);
            }
            None => state.head_cache.clear(),
        }
        let Some(tx) = state.tx.as_ref() else {
            if let Some(signal) = state.shutdown_signal.as_ref() {
                return Ok(Some(Arc::clone(signal)));
            }
            match target {
                Some((id, path)) => self.sync_error_for_path(state, id, path)?,
                None => self.sync_any_error(state)?,
            }
            return Ok(None);
        };
        let (ack_tx, ack_rx) = Signal::channel();
        let cmd = WriterCommand::Flush {
            path: target.map(|(_, path)| path.to_path_buf()),
            ack: ack_tx,
        };
        if tx.send(cmd).is_err() {
            state.tx = None;
            if let Some(signal) = state.shutdown_signal.as_ref() {
                return Ok(Some(Arc::clone(signal)));
            }
            match target {
                Some((id, path)) => self.sync_error_for_path(state, id, path)?,
                None => self.sync_any_error(state)?,
            }
            return Ok(None);
        }
        Ok(Some(ack_rx))
    }

    fn flush_barrier_locked(
        &self,
        state: &mut StoreState,
        target: Option<(&str, &Path)>,
    ) -> Result<(), LoomError> {
        let Some(signal) = self.enqueue_flush_locked(state, target)? else {
            return Ok(());
        };
        let result = signal
            .wait_blocking()
            .unwrap_or_else(|| Err(Self::shutdown_error()));
        state.observed_error_epoch = self.errors.epoch();
        match target {
            Some((id, _)) => {
                state.head_cache.remove(id);
            }
            None => state.head_cache.clear(),
        }
        result
    }

    fn require_open_and_flush_locked(
        &self,
        state: &mut StoreState,
        target: Option<(&str, &Path)>,
    ) -> Result<(), LoomError> {
        if state.shutting_down {
            return Err(Self::shutdown_error());
        }
        self.flush_barrier_locked(state, target)
    }

    fn begin_shutdown(&self) -> Result<Option<AckSignal>, LoomError> {
        let mut state = self.lock_state();
        state.shutting_down = true;
        state.head_cache.clear();
        if let Some(existing) = state.shutdown_signal.as_ref() {
            return Ok(Some(Arc::clone(existing)));
        }
        let Some(tx) = state.tx.take() else {
            self.sync_any_error(&mut state)?;
            return Err(Self::shutdown_error());
        };
        let (ack_tx, ack_rx) = Signal::channel();
        // Send explicit Shutdown before dropping `tx` so queued records up to
        // shutdown are drained deterministically; only publish the signal once
        // the worker queue accepts the command.
        let send_ok = tx.send(WriterCommand::Shutdown(ack_tx)).is_ok();
        drop(tx);
        if !send_ok {
            self.sync_any_error(&mut state)?;
            return Err(Self::shutdown_error());
        }
        state.shutdown_signal = Some(Arc::clone(&ack_rx));
        Ok(Some(ack_rx))
    }

    fn join_worker(&self) {
        if let Some(handle) = self
            .join_handle
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_and_enqueue_process_commit(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        branch_id: &str,
        entries: Vec<EntryKind>,
        parent_id: Option<&EntryId>,
        expected_revision: Option<CommitSeq>,
        unknown_parent_label: &str,
    ) -> Result<CommitReceipt, LoomError> {
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(Self::shutdown_error());
        }
        let path = self.inner.session_path(id);
        self.sync_error_for_path(&mut state, id, &path)?;
        if !branch_id.is_empty() && branch_id.trim().is_empty() {
            return Err(LoomError::session("commit branch_id must not be blank"));
        }

        let needs_load = !state.head_cache.contains_key(id);
        if needs_load {
            self.flush_barrier_locked(&mut state, Some((id, &path)))?;
            let lock = session_lock(&path);
            let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
            let (session, contents, valid_bytes, force_rewrite) =
                self.inner.load_for_mutation(id)?;
            let needs_normalize = force_rewrite
                || valid_bytes != contents.len()
                || (!contents.is_empty() && !contents.ends_with('\n'));
            if needs_normalize {
                drop(_guard);
                return self.inner.commit_batch(
                    id,
                    lease,
                    branch_id,
                    entries,
                    parent_id,
                    expected_revision,
                    DurabilityLevel::Process,
                );
            }
            state
                .head_cache
                .insert(id.to_string(), SessionHeadState::from_session(&session));
        }
        if state.tx.is_none() {
            return Err(Self::shutdown_error());
        }

        let head = state
            .head_cache
            .get(id)
            .expect("head state populated above");
        let writer_epoch = {
            let lock = session_lock(&path);
            let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
            let (writer_epoch, _file_lock) =
                check_commit_authority(&path, head.writer_epoch, lease.map(|l| l.writer_epoch))?;
            writer_epoch
        };
        if let Some(expected) = expected_revision
            && head.commit_seq != expected
        {
            return Err(LoomError::stale_revision(format!(
                "expected revision {expected}, found {}",
                head.commit_seq
            )));
        }

        let effective_branch = if branch_id.is_empty() {
            if head.branch_id.is_empty() {
                DEFAULT_BRANCH_ID
            } else {
                head.branch_id.as_str()
            }
        } else {
            branch_id
        };
        let branch_head = if effective_branch == head.branch_id {
            head.leaf.clone()
        } else {
            head.branches.get(effective_branch).cloned().flatten()
        };
        let mut current_parent = match parent_id {
            Some(pid) => {
                if !head.entry_ids.contains(pid) {
                    return Err(LoomError::session(format!("{unknown_parent_label}: {pid}")));
                }
                Some(pid.clone())
            }
            None => {
                if let Some(leaf) = branch_head.as_deref()
                    && !head.entry_ids.contains(leaf)
                {
                    return Err(LoomError::session(format!(
                        "leaf references unknown entry: {leaf}"
                    )));
                }
                branch_head.clone()
            }
        };

        let mut new_entries = Vec::with_capacity(entries.len());
        for kind in entries {
            let entry_id = head.generate_entry_id(&new_entries);
            let entry = SessionEntry::new(entry_id, current_parent, kind);
            current_parent = Some(entry.id.clone());
            new_entries.push(entry);
        }

        let new_head = if new_entries.is_empty() {
            current_parent
        } else {
            new_entries.last().map(|entry| entry.id.clone())
        };
        let commit_seq = head.commit_seq.next();
        let _commit_span = tracing::info_span!(
            loom_core::observability::SPAN_SESSION_COMMIT,
            session_id = %id,
            branch_id = %effective_branch,
            commit_seq = commit_seq.as_u64(),
            entry_count = new_entries.len(),
        )
        .entered();
        let commit = CommitRecord::new(
            commit_seq,
            writer_epoch,
            effective_branch,
            new_head.clone(),
            &new_entries,
            DurabilityLevel::Process,
        );

        let mut buffer = String::new();
        for entry in &new_entries {
            buffer.push_str(&entry.to_json_line());
            buffer.push('\n');
        }
        buffer.push_str(&commit.to_json_line());
        buffer.push('\n');

        let receipt = CommitReceipt {
            commit_seq,
            writer_epoch,
            branch_id: effective_branch.to_string(),
            head: new_head,
            entries: new_entries,
        };

        let Some(tx) = state.tx.as_ref() else {
            return Err(Self::shutdown_error());
        };
        if tx
            .send(WriterCommand::WriteLines {
                path,
                buffer,
                unleased: lease.is_none(),
            })
            .is_err()
        {
            state.tx = None;
            return Err(Self::shutdown_error());
        }

        state
            .head_cache
            .get_mut(id)
            .expect("head state populated above")
            .apply_commit(&receipt);
        Ok(receipt)
    }
}

impl Drop for AsyncFileSessionStoreInner {
    fn drop(&mut self) {
        let _ = self.begin_shutdown().map(|signal| {
            if let Some(signal) = signal {
                let _ = signal.wait_blocking();
            }
        });
        self.join_worker();
    }
}

/// Composable [`SessionStore`] that wraps [`FileSessionStore`] with a bounded
/// background writer thread for `DurabilityLevel::Process` commits.
///
/// Cloning shares the same background worker and in-memory head cache. All
/// reads, metadata queries, deletions, erasures, lease operations, forks, and
/// `DurabilityLevel::PowerLoss` commits act as flush barriers.
#[derive(Clone)]
pub struct AsyncFileSessionStore {
    shared: Arc<AsyncFileSessionStoreInner>,
}

impl std::fmt::Debug for AsyncFileSessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncFileSessionStore")
            .field("root", &self.shared.inner.root())
            .field("queue_capacity", &self.shared.queue_capacity)
            .finish()
    }
}

impl AsyncFileSessionStore {
    /// Create a store rooted at `root` using [`DEFAULT_WRITER_QUEUE_CAPACITY`].
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_capacity(root, DEFAULT_WRITER_QUEUE_CAPACITY)
    }

    /// Create a store rooted at `root` with a bounded writer queue of
    /// `queue_capacity.max(1)` commands.
    pub fn with_capacity(root: impl Into<PathBuf>, queue_capacity: usize) -> Self {
        Self::from_file_store(FileSessionStore::new(root), queue_capacity)
    }

    /// Wrap an existing [`FileSessionStore`] with a bounded background writer.
    pub fn from_file_store(inner: FileSessionStore, queue_capacity: usize) -> Self {
        let capacity = queue_capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<WriterCommand>(capacity);
        let errors = SharedErrorState::new();
        let worker = WriterWorker {
            rx,
            errors: Arc::clone(&errors),
            failed_paths: HashSet::new(),
            pending_batch: None,
        };
        let join = thread::Builder::new()
            .name("loom-session-writer".to_string())
            .spawn(move || worker.run())
            .expect("spawn loom-session-writer thread");
        Self {
            shared: Arc::new(AsyncFileSessionStoreInner {
                inner,
                queue_capacity: capacity,
                errors,
                state: Mutex::new(StoreState {
                    tx: Some(tx),
                    shutting_down: false,
                    shutdown_signal: None,
                    observed_error_epoch: 0,
                    head_cache: BTreeMap::new(),
                }),
                join_handle: Mutex::new(Some(join)),
            }),
        }
    }

    pub fn inner(&self) -> &FileSessionStore {
        &self.shared.inner
    }

    pub fn root(&self) -> &Path {
        self.shared.inner.root()
    }

    pub fn session_path(&self, id: &str) -> PathBuf {
        self.shared.inner.session_path(id)
    }

    pub fn queue_capacity(&self) -> usize {
        self.shared.queue_capacity
    }

    /// Wait asynchronously until every previously enqueued write has been
    /// written and flushed to the OS page cache, surfacing any background write
    /// error.
    pub async fn flush(&self) -> Result<(), LoomError> {
        let signal = {
            let mut state = self.shared.lock_state();
            self.shared.enqueue_flush_locked(&mut state, None)?
        };
        let Some(signal) = signal else {
            return Ok(());
        };
        let result = SignalFuture { signal }
            .await
            .unwrap_or_else(|| Err(AsyncFileSessionStoreInner::shutdown_error()));
        let mut state = self.shared.lock_state();
        state.observed_error_epoch = self.shared.errors.epoch();
        state.head_cache.clear();
        result
    }

    /// Synchronous counterpart to [`Self::flush`].
    pub fn flush_blocking(&self) -> Result<(), LoomError> {
        let mut state = self.shared.lock_state();
        self.shared.flush_barrier_locked(&mut state, None)
    }

    /// Stop accepting new writes, drain all queued commits, and return any
    /// latched background write error without blocking an async executor.
    pub async fn shutdown(&self) -> Result<(), LoomError> {
        let Some(signal) = self.shared.begin_shutdown()? else {
            return Ok(());
        };
        SignalFuture { signal }
            .await
            .unwrap_or_else(|| Err(AsyncFileSessionStoreInner::shutdown_error()))
    }

    /// Synchronous counterpart to [`Self::shutdown`] that also joins the
    /// background writer thread.
    pub fn shutdown_blocking(&self) -> Result<(), LoomError> {
        let signal = self.shared.begin_shutdown()?;
        let result = match signal {
            Some(signal) => signal
                .wait_blocking()
                .unwrap_or_else(|| Err(AsyncFileSessionStoreInner::shutdown_error())),
            None => Ok(()),
        };
        self.shared.join_worker();
        result
    }
}

impl SessionStore for AsyncFileSessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        let mut state = self.shared.lock_state();
        if state.shutting_down {
            return Err(AsyncFileSessionStoreInner::shutdown_error());
        }
        let session = self.shared.inner.create()?;
        state
            .head_cache
            .insert(session.id.clone(), SessionHeadState::empty());
        Ok(session)
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .flush_barrier_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        let mut state = self.shared.lock_state();
        self.shared.flush_barrier_locked(&mut state, None)?;
        self.shared.inner.list()
    }

    fn supports_writer_leases(&self) -> bool {
        self.shared.inner.supports_writer_leases()
    }

    fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.acquire_writer(id)
    }

    fn takeover_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.takeover_writer(id)
    }

    fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
        validate_session_id(&lease.session_id)?;
        let path = self.session_path(&lease.session_id);
        let mut state = self.shared.lock_state();
        self.shared
            .flush_barrier_locked(&mut state, Some((&lease.session_id, &path)))?;
        self.shared.inner.release_writer(lease)
    }

    fn current_writer_epoch(&self, id: &str) -> Result<u64, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .flush_barrier_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.current_writer_epoch(id)
    }

    fn commit_batch(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        branch_id: &str,
        entries: Vec<EntryKind>,
        parent_id: Option<&EntryId>,
        expected_revision: Option<CommitSeq>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        validate_session_id(id)?;
        if let Some(lease) = lease
            && lease.session_id != id
        {
            return Err(LoomError::writer_fenced(format!(
                "writer lease is for session `{}`, not `{id}`",
                lease.session_id
            )));
        }
        if durability == DurabilityLevel::PowerLoss {
            let path = self.session_path(id);
            let mut state = self.shared.lock_state();
            self.shared
                .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
            return self.shared.inner.commit_batch(
                id,
                lease,
                branch_id,
                entries,
                parent_id,
                expected_revision,
                durability,
            );
        }
        self.shared.stage_and_enqueue_process_commit(
            id,
            lease,
            branch_id,
            entries,
            parent_id,
            expected_revision,
            "unknown parent entry",
        )
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        let mut receipt = self.commit_batch(
            id,
            None,
            "",
            vec![kind],
            None,
            None,
            DurabilityLevel::Process,
        )?;
        Ok(receipt.entries.pop().expect("single entry committed"))
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        let mut receipt = self.commit_batch(
            id,
            None,
            "",
            vec![kind],
            Some(parent_id),
            None,
            DurabilityLevel::Process,
        )?;
        Ok(receipt.entries.pop().expect("single entry committed"))
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        validate_session_id(id)?;
        self.shared.stage_and_enqueue_process_commit(
            id,
            None,
            "",
            Vec::new(),
            Some(leaf),
            None,
            "unknown leaf entry",
        )?;
        Ok(())
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.fork(id, entry_id)
    }

    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.fork_and_append(id, entry_id, kind)
    }

    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared
            .inner
            .fork_checked(id, expected_leaf, entry_id, kind)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.append_transaction(id, decide)
    }

    fn preflight_erasure(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: &EntryErasureRequest,
    ) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.preflight_erasure(id, lease, request)
    }

    fn erase_entries(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: EntryErasureRequest,
    ) -> Result<EntryErasureResult, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.erase_entries(id, lease, request)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let mut state = self.shared.lock_state();
        self.shared
            .require_open_and_flush_locked(&mut state, Some((id, &path)))?;
        self.shared.inner.delete(id)
    }
}

#[cfg(test)]
#[path = "async_file_tests.rs"]
mod tests;
