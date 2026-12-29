//! Server-level session ownership registry, multi-client fan-out, revision
//! checks, idempotency cache, authoritative interaction correlation, and
//! pure cold-read / continuation helpers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use loom_core::{
    CancellationToken, CommitSeq, ErrorKind, ExecutionFrame, ExecutionRef, LoomError,
    OperationKind, PendingInteraction,
};
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::{Notification, RpcError};
use loom_protocol::params::InteractionResolveParams;
use loom_protocol::results::{SNAPSHOT_MESSAGE_LIMIT, SessionStatus, Snapshot};
use loom_protocol::ui_descriptors::ClientUiCapabilities;
use loom_protocol::{SessionEvent, SessionInfo};
use loom_session::{Session, SessionStore};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::error::map_store_error;
use crate::runtime::{
    RuntimeShared, SessionRuntime, latest_session_model_identity, latest_session_name,
};
use crate::server::Outbound;

/// Default maximum number of `client_request_id` entries cached per session.
pub const DEFAULT_IDEMPOTENCY_CACHE_CAPACITY: usize = 256;

/// Default maximum time a durable event broadcast waits for a full subscriber
/// outbound queue before pruning that stalled subscriber.
pub const DEFAULT_BROADCAST_SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// One subscribed client connection receiving live session notifications.
#[derive(Clone)]
pub struct SubscriberHandle {
    pub outbound: mpsc::Sender<Outbound>,
    pub close: CancellationToken,
    pub ui_capabilities: ClientUiCapabilities,
}

/// Bounded per-session FIFO cache for idempotent `client_request_id` replies.
#[derive(Debug, Clone)]
pub struct IdempotencyCache {
    capacity: usize,
    order: VecDeque<String>,
    entries: HashMap<String, Value>,
}

impl Default for IdempotencyCache {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_CACHE_CAPACITY)
    }
}

impl IdempotencyCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.entries.get(key).cloned()
    }

    pub fn insert(&mut self, key: String, value: Value) {
        match self.entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.insert(value);
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let inserted_key = entry.key().clone();
                entry.insert(value);
                while self.order.len() >= self.capacity {
                    if let Some(evicted) = self.order.pop_front() {
                        self.entries.remove(&evicted);
                    }
                }
                self.order.push_back(inserted_key);
            }
        }
    }
}

type SubsessionKey = (String, String);
type SubsessionResult = Result<Value, RpcError>;
type SubsessionWatchTx = tokio::sync::watch::Sender<Option<SubsessionResult>>;
type SubsessionWatchRx = tokio::sync::watch::Receiver<Option<SubsessionResult>>;

struct SubsessionIdempotencyInner {
    capacity: usize,
    order: VecDeque<SubsessionKey>,
    entries: HashMap<SubsessionKey, Value>,
    in_flight: HashMap<SubsessionKey, (u64, SubsessionWatchTx)>,
    next_token: u64,
}

/// Separate bounded FIFO idempotency cache and in-flight coalescer for
/// parent-routed subsession prompts, keyed by `(child_session_id, client_request_id)`.
#[derive(Clone)]
pub(crate) struct SubsessionIdempotency {
    inner: Arc<StdMutex<SubsessionIdempotencyInner>>,
}

impl Default for SubsessionIdempotency {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_CACHE_CAPACITY)
    }
}

pub(crate) enum SubsessionClaim {
    Cached(Value),
    Wait(SubsessionWatchRx),
    Leader(SubsessionClaimGuard),
}

pub(crate) enum SubsessionLookup {
    Cached(Value),
    Wait(SubsessionWatchRx),
    Missing,
}

pub(crate) struct SubsessionClaimGuard {
    inner: Arc<StdMutex<SubsessionIdempotencyInner>>,
    key: SubsessionKey,
    token: u64,
    completed: bool,
}

impl SubsessionClaimGuard {
    pub(crate) fn complete_ok(mut self, value: Value) {
        self.completed = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key).map(|(_, tx)| tx)
        } else {
            None
        };
        match inner.entries.entry(self.key.clone()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.insert(value.clone());
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(value.clone());
                while inner.order.len() >= inner.capacity {
                    if let Some(evicted) = inner.order.pop_front() {
                        inner.entries.remove(&evicted);
                    }
                }
                inner.order.push_back(self.key.clone());
            }
        }
        if let Some(tx) = tx {
            let _ = tx.send(Some(Ok(value)));
        }
    }

    pub(crate) fn complete_err(mut self, err: RpcError) {
        self.completed = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key).map(|(_, tx)| tx)
        } else {
            None
        };
        if let Some(tx) = tx {
            let _ = tx.send(Some(Err(err)));
        }
    }
}

impl Drop for SubsessionClaimGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key);
        }
    }
}

impl SubsessionIdempotency {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(SubsessionIdempotencyInner {
                capacity: capacity.max(1),
                order: VecDeque::new(),
                entries: HashMap::new(),
                in_flight: HashMap::new(),
                next_token: 1,
            })),
        }
    }

    pub(crate) fn lookup(
        &self,
        child_session_id: &str,
        client_request_id: &str,
    ) -> SubsessionLookup {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (child_session_id.to_string(), client_request_id.to_string());
        if let Some(cached) = inner.entries.get(&key) {
            return SubsessionLookup::Cached(cached.clone());
        }
        if let Some((_, tx)) = inner.in_flight.get(&key) {
            return SubsessionLookup::Wait(tx.subscribe());
        }
        SubsessionLookup::Missing
    }

    pub(crate) fn claim(&self, key: SubsessionKey) -> SubsessionClaim {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = inner.entries.get(&key) {
            return SubsessionClaim::Cached(cached.clone());
        }
        if let Some((_, tx)) = inner.in_flight.get(&key) {
            return SubsessionClaim::Wait(tx.subscribe());
        }
        let token = inner.next_token;
        inner.next_token = inner.next_token.wrapping_add(1).max(1);
        let (tx, _rx) = tokio::sync::watch::channel(None);
        inner.in_flight.insert(key.clone(), (token, tx));
        SubsessionClaim::Leader(SubsessionClaimGuard {
            inner: Arc::clone(&self.inner),
            key,
            token,
            completed: false,
        })
    }
}

/// Server-level registry guaranteeing at most one live [`SessionRuntime`] owner
/// per `session_id` across connections, plus multi-client notification fan-out.
pub struct SessionOwnershipRegistry {
    owners: AsyncMutex<HashMap<String, Arc<SessionRuntime>>>,
    /// Optional child `RuntimeShared` lookup table for parent-hosted child
    /// brokers that do not own a standalone `SessionRuntime`.
    child_shared: StdMutex<HashMap<String, Arc<RuntimeShared>>>,
    /// Weak handles to each session's `ExtensionUiShared` so subscriber
    /// pruning can refresh UI capabilities without acquiring `owners`.
    ui_handles: StdMutex<HashMap<String, Weak<crate::extension_ui::ExtensionUiShared>>>,
    deleting_sessions: AsyncMutex<HashSet<String>>,
    subscribers: StdMutex<HashMap<String, HashMap<u64, SubscriberHandle>>>,
    next_subscriber_id: AtomicU64,
    send_timeout: Duration,
    /// Per-child forwarded-event sequence watermarks. Server-level because a
    /// parent runtime outlives the connection that created it and fans its
    /// forwarded child events out to every subscribed connection, so
    /// `session/history` on any connection must read the same namespace.
    child_event_seqs: Arc<StdMutex<HashMap<String, u64>>>,
    /// Serializes child-event persistence/forwarding with `session/history`
    /// snapshots across every connection sharing this registry.
    child_event_sync: Arc<StdMutex<()>>,
    /// Per-session grace-period and idle cold-load reclamation timers.
    timers: Arc<crate::ownership_timers::SessionTimers>,
    /// Committed `(artifact_id, sha256) -> owner session_id` sets.
    attachment_owners: StdMutex<crate::attachment_processor::AttachmentOwnership>,
}

impl Default for SessionOwnershipRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionOwnershipRegistry {
    pub fn new() -> Self {
        Self {
            owners: AsyncMutex::new(HashMap::new()),
            child_shared: StdMutex::new(HashMap::new()),
            ui_handles: StdMutex::new(HashMap::new()),
            deleting_sessions: AsyncMutex::new(HashSet::new()),
            subscribers: StdMutex::new(HashMap::new()),
            next_subscriber_id: AtomicU64::new(1),
            send_timeout: DEFAULT_BROADCAST_SEND_TIMEOUT,
            child_event_seqs: Arc::new(StdMutex::new(HashMap::new())),
            child_event_sync: Arc::new(StdMutex::new(())),
            timers: Arc::new(crate::ownership_timers::SessionTimers::default()),
            attachment_owners: StdMutex::new(
                crate::attachment_processor::AttachmentOwnership::default(),
            ),
        }
    }

    /// Records `owner_session_id` as an authorized owner of a committed attachment.
    pub fn record_attachment_owner(
        &self,
        artifact_id: String,
        sha256: String,
        owner_session_id: String,
    ) {
        self.attachment_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(artifact_id, sha256, owner_session_id);
    }

    /// Returns `true` when `(artifact_id, sha256)` belongs to `session_id` or
    /// its `parent_session_id`.
    pub fn is_attachment_authorized(
        &self,
        artifact_id: &str,
        sha256: &str,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> bool {
        self.attachment_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_authorized(artifact_id, sha256, session_id, parent_session_id)
    }

    /// Drops `session_id` from all tracked attachment ownership sets.
    pub fn remove_session_attachments(&self, session_id: &str) {
        self.attachment_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_session(session_id);
    }

    /// Shared forwarded child-event sequence map (see the field docs).
    pub(crate) fn child_event_seqs(&self) -> Arc<StdMutex<HashMap<String, u64>>> {
        self.child_event_seqs.clone()
    }

    /// Shared child-event serializer lock (see the field docs).
    pub(crate) fn child_event_sync(&self) -> Arc<StdMutex<()>> {
        self.child_event_sync.clone()
    }

    /// Overrides how long a durable event broadcast waits for a full
    /// subscriber queue before pruning the stalled subscriber.
    pub fn with_send_timeout(mut self, timeout: Duration) -> Self {
        self.send_timeout = timeout;
        self
    }

    pub async fn lock_owners(
        &self,
    ) -> tokio::sync::MutexGuard<'_, HashMap<String, Arc<SessionRuntime>>> {
        self.owners.lock().await
    }

    pub async fn get(&self, session_id: &str) -> Option<Arc<SessionRuntime>> {
        self.owners.lock().await.get(session_id).cloned()
    }

    pub async fn insert(&self, session_id: String, runtime: Arc<SessionRuntime>) {
        self.owners.lock().await.insert(session_id, runtime);
    }

    pub async fn remove(&self, session_id: &str) -> Option<Arc<SessionRuntime>> {
        self.timers.cancel(session_id);
        self.owners.lock().await.remove(session_id)
    }

    pub(crate) fn take_timer_if_matching(&self, session_id: &str, token: u64) -> bool {
        self.timers.take_if_matching(session_id, token)
    }

    /// Cancels any pending detach or idle-reclamation timer for `session_id`.
    pub fn cancel_detach_timer(&self, session_id: &str) {
        self.timers.cancel(session_id);
    }

    /// Schedules teardown of `session_id` after `duration` if no subscriber
    /// re-attaches before the deadline.
    pub fn schedule_grace_teardown(self: &Arc<Self>, session_id: &str, duration: Duration) {
        crate::ownership_timers::spawn_reclaim_timer(
            Arc::clone(self),
            session_id.to_string(),
            duration,
            false,
            &self.timers,
            false,
        );
    }

    /// Schedules reclamation of a cold-loaded unsubscribed runtime after `ttl`
    /// if it still has zero subscribers and no active turn/compaction.
    pub fn schedule_idle_reclaim(self: &Arc<Self>, session_id: &str, ttl: Duration) {
        crate::ownership_timers::spawn_reclaim_timer(
            Arc::clone(self),
            session_id.to_string(),
            ttl,
            true,
            &self.timers,
            false,
        );
    }

    /// Extends an already-scheduled idle-reclamation timer without overwriting
    /// a `GracePeriod` teardown timer or creating one for `KeepAlive` runtimes.
    pub fn refresh_idle_reclaim_if_scheduled(self: &Arc<Self>, session_id: &str, ttl: Duration) {
        if self.timers.has_idle_timer(session_id) && self.subscriber_count(session_id) == 0 {
            crate::ownership_timers::spawn_reclaim_timer(
                Arc::clone(self),
                session_id.to_string(),
                ttl,
                true,
                &self.timers,
                true,
            );
        }
    }

    pub async fn all_runtimes(&self) -> Vec<Arc<SessionRuntime>> {
        self.owners.lock().await.values().cloned().collect()
    }

    /// Registers a child session's shared broker state when it is hosted via a
    /// parent runtime rather than a standalone owner entry.
    pub async fn register_child_shared(
        &self,
        child_session_id: String,
        shared: Arc<RuntimeShared>,
    ) {
        self.register_child_shared_sync(child_session_id, shared);
    }

    /// Synchronously registers a child session's shared broker state so
    /// broker factories can bind `child_session_id` before emitting events.
    pub fn register_child_shared_sync(&self, child_session_id: String, shared: Arc<RuntimeShared>) {
        self.child_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(child_session_id, shared);
    }

    /// Removes a previously registered parent-hosted child broker entry.
    pub async fn remove_child_shared(&self, child_session_id: &str) -> Option<Arc<RuntimeShared>> {
        self.remove_child_shared_sync(child_session_id)
    }

    /// Synchronously removes a previously registered parent-hosted child broker entry.
    pub fn remove_child_shared_sync(&self, child_session_id: &str) -> Option<Arc<RuntimeShared>> {
        self.child_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(child_session_id)
    }

    /// Returns a parent-registered child broker [`RuntimeShared`], if any,
    /// without falling back to standalone session owners.
    pub async fn get_child_shared(&self, session_id: &str) -> Option<Arc<RuntimeShared>> {
        self.child_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    /// Returns all registered child `RuntimeShared` handles owned by `parent_session_id`.
    pub fn child_shareds_for_parent(&self, parent_session_id: &str) -> Vec<Arc<RuntimeShared>> {
        self.child_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|shared| shared.parent_session_id().as_deref() == Some(parent_session_id))
            .cloned()
            .collect()
    }

    /// Resolves the [`RuntimeShared`] for `session_id`, checking direct owners
    /// first and falling back to parent-registered child brokers.
    pub async fn get_shared(&self, session_id: &str) -> Option<Arc<RuntimeShared>> {
        if let Some(runtime) = self.get(session_id).await {
            return Some(runtime.shared.clone());
        }
        self.get_child_shared(session_id).await
    }

    /// Emits `SessionEvent::SubsessionUpdated` through each live owning runtime
    /// (parent and, when distinct and open, child) so every recipient observes
    /// its own real `log_epoch`, monotonic `seq`, and journal entry without
    /// cross-session bubbling or epoch mismatches.
    pub async fn emit_subsession_updated(
        &self,
        descriptor: loom_protocol::subsession::SubsessionDescriptor,
    ) {
        let parent_id = descriptor.parent_session_id.clone();
        let child_id = descriptor.child_session_id.clone();
        if let Some(parent_runtime) = self.get(&parent_id).await {
            parent_runtime
                .shared
                .emit_local(SessionEvent::SubsessionUpdated {
                    descriptor: descriptor.clone(),
                })
                .await;
        }
        if child_id != parent_id
            && let Some(child_runtime) = self.get(&child_id).await
        {
            child_runtime
                .shared
                .emit_local(SessionEvent::SubsessionUpdated { descriptor })
                .await;
        }
    }

    /// Updates cached active subagent count on the live owning runtime and emits
    /// a transient `active_work_updated` notification.
    pub async fn emit_subagent_active_work(&self, parent_session_id: &str, subagents: usize) {
        if let Some(parent_runtime) = self.get(parent_session_id).await {
            parent_runtime
                .shared
                .emit_subagent_active_work_sync(subagents);
        }
    }

    pub async fn is_deleting(&self, session_id: &str) -> bool {
        self.deleting_sessions.lock().await.contains(session_id)
    }

    pub async fn mark_deleting(&self, session_id: String) {
        self.deleting_sessions.lock().await.insert(session_id);
    }

    pub async fn clear_deleting(&self, session_id: &str) {
        self.deleting_sessions.lock().await.remove(session_id);
    }

    /// Registers a subscriber stream for `session_id` with no extension UI
    /// capabilities and returns its id.
    pub fn add_subscriber(
        &self,
        session_id: &str,
        outbound: mpsc::Sender<Outbound>,
        close: CancellationToken,
    ) -> u64 {
        self.add_subscriber_with_ui(session_id, outbound, close, ClientUiCapabilities::none())
    }

    /// Registers a subscriber stream for `session_id` along with its
    /// negotiated extension UI capabilities and returns its id.
    pub fn add_subscriber_with_ui(
        &self,
        session_id: &str,
        outbound: mpsc::Sender<Outbound>,
        close: CancellationToken,
        ui_capabilities: ClientUiCapabilities,
    ) -> u64 {
        let id = self.next_subscriber_id.fetch_add(1, Ordering::SeqCst);
        let mut map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(session_id.to_string()).or_default().insert(
            id,
            SubscriberHandle {
                outbound,
                close,
                ui_capabilities,
            },
        );
        self.timers.cancel(session_id);
        id
    }

    /// True when `subscriber_id` is still registered and live for `session_id`.
    pub fn has_subscriber(&self, session_id: &str, subscriber_id: u64) -> bool {
        let map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(session_id)
            .and_then(|subs| subs.get(&subscriber_id))
            .is_some_and(|sub| !sub.close.is_cancelled() && !sub.outbound.is_closed())
    }

    /// True when at least one live subscriber other than `subscriber_id` is
    /// still registered for `session_id`.
    pub fn has_other_subscribers(&self, session_id: &str, subscriber_id: Option<u64>) -> bool {
        let map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(session_id).is_some_and(|subs| {
            subs.iter().any(|(&id, sub)| {
                Some(id) != subscriber_id && !sub.close.is_cancelled() && !sub.outbound.is_closed()
            })
        })
    }

    /// Registers a weak handle to `session_id`'s `ExtensionUiShared` so
    /// subscriber pruning can refresh effective UI capabilities without
    /// acquiring the `owners` lock.
    pub(crate) fn register_ui_handle(
        &self,
        session_id: &str,
        ui: Weak<crate::extension_ui::ExtensionUiShared>,
    ) {
        self.ui_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_string(), ui);
    }

    /// Computes the union of `ClientUiCapabilities` across all currently live
    /// subscribers of `session_id`.
    pub fn effective_ui_capabilities(&self, session_id: &str) -> ClientUiCapabilities {
        let map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        effective_ui_capabilities_locked(&map, session_id)
    }

    /// Synchronizes `runtime`'s `ExtensionUiShared` capabilities with the
    /// currently attached subscribers of `session_id` without acquiring the
    /// `owners` lock.
    pub fn sync_runtime_ui_capabilities_for(&self, session_id: &str, runtime: &SessionRuntime) {
        if let Some(ui) = &runtime.extension_ui {
            self.register_ui_handle(session_id, Arc::downgrade(ui));
            ui.set_capabilities(self.effective_ui_capabilities(session_id));
        }
    }

    /// Synchronizes the owning runtime's `ExtensionUiShared` capabilities with
    /// the currently attached subscribers of `session_id`.
    pub async fn sync_runtime_ui_capabilities(&self, session_id: &str) {
        let Some(runtime) = self.get(session_id).await else {
            return;
        };
        self.sync_runtime_ui_capabilities_for(session_id, &runtime);
    }

    /// Detaches `subscriber_id` from `session_id` and returns how many
    /// subscribers remain attached to that session.
    pub fn remove_subscriber(&self, session_id: &str, subscriber_id: u64) -> usize {
        let mut map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(subs) = map.get_mut(session_id) {
            subs.remove(&subscriber_id);
            let remaining = subs.len();
            if remaining == 0 {
                map.remove(session_id);
            }
            return remaining;
        }
        0
    }

    /// Number of subscribers currently attached to `session_id`.
    pub fn subscriber_count(&self, session_id: &str) -> usize {
        let map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(session_id).map_or(0, HashMap::len)
    }

    /// Removes all subscriber handles for `session_id` (used on delete).
    pub fn clear_subscribers(&self, session_id: &str) {
        let mut map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(session_id);
        drop(map);
        self.ui_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    /// Sends a transient (non-journaled) notification to every live subscriber
    /// of `session_id` using non-blocking `try_send`. Full subscriber queues
    /// drop the transient update instead of blocking the emitter; closed or
    /// cancelled subscribers are pruned.
    pub fn broadcast_transient(&self, session_id: &str, notification: Notification) {
        let targets: Vec<(u64, SubscriberHandle)> = {
            let map = self
                .subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match map.get(session_id) {
                Some(subs) => subs.iter().map(|(id, h)| (*id, h.clone())).collect(),
                None => return,
            }
        };
        let mut dead = Vec::new();
        for (id, sub) in targets {
            if sub.close.is_cancelled() || sub.outbound.is_closed() {
                dead.push(id);
                continue;
            }
            match sub
                .outbound
                .try_send(Outbound::Notification(notification.clone()))
            {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => dead.push(id),
            }
        }
        self.prune_subscribers(
            dead.into_iter()
                .map(|id| (session_id.to_string(), id))
                .collect(),
        );
    }

    fn prune_subscribers(&self, dead: Vec<(String, u64)>) {
        if dead.is_empty() {
            return;
        }
        let mut affected = HashSet::new();
        let mut map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (session_id, id) in dead {
            if let Some(subs) = map.get_mut(&session_id)
                && subs.remove(&id).is_some()
            {
                if subs.is_empty() {
                    map.remove(&session_id);
                }
                affected.insert(session_id);
            }
        }
        if affected.is_empty() {
            return;
        }
        // Refresh effective UI capabilities while holding `subscribers` so a
        // concurrent attach cannot be overwritten by a stale snapshot, and
        // without touching `owners` (callers may hold `runtime.shared.state`).
        let mut ui_handles = self
            .ui_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for session_id in affected {
            let effective = effective_ui_capabilities_locked(&map, &session_id);
            if let Some(weak) = ui_handles.get(&session_id) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_capabilities(effective);
                } else {
                    ui_handles.remove(&session_id);
                }
            }
        }
    }

    async fn deliver_durable_targets(
        &self,
        targets: Vec<(String, u64, SubscriberHandle)>,
        notification: Notification,
    ) {
        let prepared = targets
            .into_iter()
            .map(|(session_id, id, sub)| {
                (
                    session_id,
                    id,
                    sub,
                    Outbound::Notification(notification.clone()),
                )
            })
            .collect();
        self.deliver_prepared_targets(prepared).await;
    }

    async fn deliver_prepared_targets(
        &self,
        targets: Vec<(String, u64, SubscriberHandle, Outbound)>,
    ) {
        let mut dead: Vec<(String, u64)> = Vec::new();
        let mut backpressured: Vec<(String, u64, SubscriberHandle, Outbound)> = Vec::new();
        // Pass 1: deliver to every ready subscriber immediately so one stalled
        // reader cannot delay healthy subscribers.
        for (session_id, id, sub, message) in targets {
            if sub.close.is_cancelled() || sub.outbound.is_closed() {
                dead.push((session_id, id));
                continue;
            }
            match sub.outbound.try_send(message) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(unsent)) => {
                    backpressured.push((session_id, id, sub, unsent));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    dead.push((session_id, id));
                }
            }
        }
        // Pass 2: share one bounded deadline across all full subscribers so
        // slow-but-draining readers keep strict order while stalled readers
        // cannot wedge the emitter or runtime state lock.
        if !backpressured.is_empty() {
            let deadline = tokio::time::Instant::now() + self.send_timeout;
            for (session_id, id, sub, message) in backpressured {
                let delivered = tokio::select! {
                    biased;
                    _ = sub.close.cancelled() => false,
                    res = tokio::time::timeout_at(deadline, sub.outbound.send(message)) => {
                        matches!(res, Ok(Ok(())))
                    }
                };
                if !delivered {
                    dead.push((session_id, id));
                }
            }
        }
        self.prune_subscribers(dead);
    }

    /// Fans out `notification` to every live subscriber of `session_id`,
    /// delivering to ready subscribers first, bounding backpressure waits, and
    /// pruning closed, cancelled, or stalled subscribers.
    pub async fn broadcast(&self, session_id: &str, notification: Notification) {
        self.broadcast_filtered(session_id, notification, |_| true)
            .await;
    }

    /// Fans out `notification` only to live subscribers whose negotiated
    /// [`ClientUiCapabilities`] satisfy `filter`.
    pub async fn broadcast_filtered(
        &self,
        session_id: &str,
        notification: Notification,
        filter: impl Fn(&ClientUiCapabilities) -> bool,
    ) {
        let targets: Vec<(String, u64, SubscriberHandle)> = {
            let map = self
                .subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match map.get(session_id) {
                Some(subs) => subs
                    .iter()
                    .filter(|(_, h)| filter(&h.ui_capabilities))
                    .map(|(id, h)| (session_id.to_string(), *id, h.clone()))
                    .collect(),
                None => return,
            }
        };
        self.deliver_durable_targets(targets, notification).await;
    }

    /// Fans out a per-subscriber tailored notification (preserving monotonic
    /// durable `seq` while stripping UI payloads for non-UI clients).
    pub async fn broadcast_per_subscriber(
        &self,
        session_id: &str,
        build: impl Fn(&ClientUiCapabilities) -> Notification,
    ) {
        let targets: Vec<(String, u64, SubscriberHandle, Outbound)> = {
            let map = self
                .subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match map.get(session_id) {
                Some(subs) => subs
                    .iter()
                    .map(|(id, h)| {
                        (
                            session_id.to_string(),
                            *id,
                            h.clone(),
                            Outbound::Notification(build(&h.ui_capabilities)),
                        )
                    })
                    .collect(),
                None => return,
            }
        };
        self.deliver_prepared_targets(targets).await;
    }

    /// Fans out `notification` to live subscribers of `primary` and `secondary`
    /// without delivering twice to a connection subscribed to both.
    pub async fn broadcast_to_sessions(
        &self,
        primary: &str,
        secondary: &str,
        notification: Notification,
    ) {
        if primary == secondary {
            self.broadcast(primary, notification).await;
            return;
        }
        let targets: Vec<(String, u64, SubscriberHandle)> = {
            let map = self
                .subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut seen: Vec<mpsc::Sender<Outbound>> = Vec::new();
            let mut out = Vec::new();
            for session_id in [primary, secondary] {
                if let Some(subs) = map.get(session_id) {
                    for (id, h) in subs {
                        if seen
                            .iter()
                            .any(|existing| existing.same_channel(&h.outbound))
                        {
                            continue;
                        }
                        seen.push(h.outbound.clone());
                        out.push((session_id.to_string(), *id, h.clone()));
                    }
                }
            }
            out
        };
        self.deliver_durable_targets(targets, notification).await;
    }
}

/// Computes the union of `ClientUiCapabilities` across all live subscribers
/// while the caller already holds the `subscribers` lock.
fn effective_ui_capabilities_locked(
    map: &HashMap<String, HashMap<u64, SubscriberHandle>>,
    session_id: &str,
) -> ClientUiCapabilities {
    let mut effective = ClientUiCapabilities::none();
    if let Some(subs) = map.get(session_id) {
        for sub in subs.values() {
            if sub.close.is_cancelled() || sub.outbound.is_closed() {
                continue;
            }
            effective
                .slots
                .extend(sub.ui_capabilities.slots.iter().copied());
            effective.modals |= sub.ui_capabilities.modals;
            effective.rich_ui |= sub.ui_capabilities.rich_ui;
            if sub.ui_capabilities.supports_resources() {
                effective.ui_resources = true;
            }
        }
    }
    effective
}

/// Validates an optional optimistic-concurrency `expected_revision` against the
/// session's current canonical `CommitSeq`. Fails closed with a `Conflict` error
/// (`details.code = "stale_revision"`) on mismatch.
pub fn check_expected_revision(
    store: &dyn SessionStore,
    session_id: &str,
    expected: Option<CommitSeq>,
) -> Result<CommitSeq, RpcError> {
    let session = store.load(session_id).map_err(map_store_error)?;
    let current = session.commit_seq;
    if let Some(expected_rev) = expected
        && expected_rev != current
    {
        let err = LoomError::new(
            ErrorKind::Conflict,
            format!("stale revision for session {session_id}: expected {expected_rev}, current {current}"),
        )
        .with_details(json!({
            "code": "stale_revision",
            "session_id": session_id,
            "expected": expected_rev.as_u64(),
            "current": current.as_u64(),
        }));
        return Err(RpcError::with_error_info(error_codes::CONFLICT, err));
    }
    Ok(current)
}

/// Validates supplied authoritative correlation fields on
/// `interaction/resolve` against the persisted pending interaction.
pub fn verify_interaction_correlation(
    pending: &PendingInteraction,
    params: &InteractionResolveParams,
) -> Result<(), RpcError> {
    if let Some(expected_session) = &pending.session_id
        && expected_session != &params.session_id
    {
        return Err(RpcError::invalid_params(format!(
            "interaction session mismatch: expected {expected_session}, got {}",
            params.session_id
        )));
    }
    if let Some(supplied) = &params.invocation_id
        && pending.invocation_id.as_deref() != Some(supplied.as_str())
    {
        return Err(RpcError::invalid_params(format!(
            "interaction invocation_id mismatch for {}",
            params.interaction_id
        )));
    }
    if let Some(supplied) = &params.operation_id
        && pending.operation_id.as_deref() != Some(supplied.as_str())
    {
        return Err(RpcError::invalid_params(format!(
            "interaction operation_id mismatch for {}",
            params.interaction_id
        )));
    }
    if let Some(supplied) = params.attempt
        && pending.attempt != Some(supplied)
    {
        return Err(RpcError::invalid_params(format!(
            "interaction attempt mismatch for {}",
            params.interaction_id
        )));
    }
    if let Some(supplied) = &params.argument_digest
        && pending.argument_digest.as_deref() != Some(supplied.as_str())
    {
        return Err(RpcError::invalid_params(format!(
            "interaction argument_digest mismatch for {}",
            params.interaction_id
        )));
    }
    Ok(())
}

/// Computes `remaining_timeout_ms` for a pending interaction given its deadline.
/// Returns `None` if the interaction has already expired.
pub fn apply_interaction_timeout(
    mut interaction: PendingInteraction,
    deadline: Option<Instant>,
    now: Instant,
) -> Option<PendingInteraction> {
    if let Some(deadline) = deadline {
        if now >= deadline {
            return None;
        }
        interaction.remaining_timeout_ms = Some(deadline.duration_since(now).as_millis() as u64);
    }
    Some(interaction)
}

/// Derives authoritative `(ExecutionRef, ExecutionFrame)` correlation metadata
/// for an emitted `SessionEventParams`.
pub fn event_correlation(
    session_id: &str,
    active_turn_id: Option<&str>,
    event: &SessionEvent,
) -> (ExecutionRef, ExecutionFrame) {
    let invocation_id = match event {
        SessionEvent::TurnStart { turn_id, .. }
        | SessionEvent::TurnEnd { turn_id, .. }
        | SessionEvent::MessageStart { turn_id, .. } => turn_id.clone(),
        SessionEvent::Error {
            turn_id: Some(turn_id),
            ..
        } => turn_id.clone(),
        _ => active_turn_id.unwrap_or("").to_string(),
    };
    let mut exec_ref = ExecutionRef::new(session_id, "agent", invocation_id.clone());
    let frame = match event {
        SessionEvent::TurnStart { index, .. } | SessionEvent::TurnEnd { index, .. } => {
            ExecutionFrame::Step {
                index: *index as u32,
            }
        }
        SessionEvent::ToolStart { tool_call_id, .. }
        | SessionEvent::ToolUpdate { tool_call_id, .. }
        | SessionEvent::ToolEnd { tool_call_id, .. } => {
            exec_ref.operation_id = Some(tool_call_id.clone());
            ExecutionFrame::Operation {
                kind: OperationKind::Tool,
                attempt: 1,
            }
        }
        SessionEvent::RetryStart { attempt, .. } | SessionEvent::RetryEnd { attempt, .. } => {
            ExecutionFrame::ModelAttempt {
                model_call_id: invocation_id,
                attempt: *attempt,
            }
        }
        _ => ExecutionFrame::Invocation,
    };
    (exec_ref, frame)
}

/// Performs a pure cold read of `session_id` directly from `store`: creates no
/// live runtime owner, acquires no writer lease, and produces no side effects.
pub fn cold_read_snapshot(
    store: &dyn SessionStore,
    session_id: &str,
) -> Result<Snapshot, RpcError> {
    let session = store.load(session_id).map_err(map_store_error)?;
    build_cold_snapshot(&session)
}

fn build_cold_snapshot(session: &Session) -> Result<Snapshot, RpcError> {
    let mut entries = session.project_client_entries().map_err(map_store_error)?;
    crate::translate::sanitize_projected_messages(&mut entries);
    let (messages, history_cursor) = crate::runtime::preview_and_bound_messages(
        entries,
        SNAPSHOT_MESSAGE_LIMIT,
        crate::runtime::TRANSCRIPT_PAGE_BYTE_BUDGET,
    );
    let pending_interactions: Vec<loom_core::PendingInteraction> =
        loom_session::pending_interactions(session)
            .map_err(map_store_error)?
            .into_iter()
            .map(|interaction| {
                if interaction.session_id.is_none() {
                    interaction.with_session_id(&session.id)
                } else {
                    interaction
                }
            })
            .collect();
    let extension_states =
        crate::runtime::extension_state_snapshots(session).map_err(map_store_error)?;
    let mut info = SessionInfo::default();
    info.name = latest_session_name(session);
    let (model, provider) = latest_session_model_identity(session);
    info.model = model;
    info.provider = provider;
    Ok(Snapshot {
        session_id: session.id.clone(),
        log_epoch: 0,
        seq: 0,
        commit_seq: session.commit_seq,
        writer_epoch: session.writer_epoch,
        branch_id: Some(session.branch_id.clone()),
        head: session.leaf.clone(),
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: crate::runtime::has_abandoned_invocation(session),
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info,
        messages,
        history_cursor,
        pending_ui_prompt_count: pending_interactions.len(),
        pending_extension_ui: Vec::new(),
        pending_interactions,
        usage: None,
        extension_states,
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    })
}
