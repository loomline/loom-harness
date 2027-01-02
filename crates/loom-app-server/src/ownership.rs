//! Server-level session ownership registry, multi-client fan-out, revision
//! checks, idempotency cache, authoritative interaction correlation, and
//! pure cold-read / continuation helpers.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use loom_core::CancellationToken;
use loom_protocol::SessionEvent;
use loom_protocol::jsonrpc::Notification;
use loom_protocol::ui_descriptors::ClientUiCapabilities;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::runtime::{RuntimeShared, SessionRuntime};
use crate::server::Outbound;

pub use crate::ownership_correlation::{
    apply_interaction_timeout, check_expected_revision, cold_read_snapshot, event_correlation,
    verify_interaction_correlation,
};
pub use crate::ownership_idempotency::{DEFAULT_IDEMPOTENCY_CACHE_CAPACITY, IdempotencyCache};
pub(crate) use crate::ownership_idempotency::{
    ServerIdempotencyCache, ServerIdempotencyClaim, SubsessionClaim, SubsessionIdempotency,
    SubsessionLookup, wait_server_idempotent,
};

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
    deleting_sessions: AsyncMutex<HashMap<String, u64>>,
    next_delete_token: AtomicU64,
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
    pub(crate) timers: Arc<crate::ownership_timers::SessionTimers>,
    /// Committed `(artifact_id, sha256) -> owner session_id` sets.
    attachment_owners: StdMutex<crate::attachment_processor::AttachmentOwnership>,
    /// Bounded server-wide idempotency cache keyed by
    /// `(method, session_id, client_request_id)`.
    idempotency: ServerIdempotencyCache,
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
            deleting_sessions: AsyncMutex::new(HashMap::new()),
            next_delete_token: AtomicU64::new(1),
            subscribers: StdMutex::new(HashMap::new()),
            next_subscriber_id: AtomicU64::new(1),
            send_timeout: DEFAULT_BROADCAST_SEND_TIMEOUT,
            child_event_seqs: Arc::new(StdMutex::new(HashMap::new())),
            child_event_sync: Arc::new(StdMutex::new(())),
            timers: Arc::new(crate::ownership_timers::SessionTimers::default()),
            attachment_owners: StdMutex::new(
                crate::attachment_processor::AttachmentOwnership::default(),
            ),
            idempotency: ServerIdempotencyCache::default(),
        }
    }

    /// Looks up a cached reply for `(method, session_id, client_request_id)`.
    pub fn get_idempotent(
        &self,
        method: &str,
        session_id: &str,
        client_request_id: &str,
    ) -> Option<serde_json::Value> {
        self.idempotency.get(method, session_id, client_request_id)
    }

    /// Atomically claims an idempotent server-scoped request slot, coalescing
    /// concurrent in-flight duplicates behind the leader's result.
    pub(crate) fn claim_idempotent(
        &self,
        method: &str,
        session_id: &str,
        client_request_id: String,
    ) -> ServerIdempotencyClaim {
        self.idempotency
            .claim(method, session_id, client_request_id)
    }

    /// Caches a successful reply for `(method, session_id, client_request_id)`.
    pub fn insert_idempotent(
        &self,
        method: &str,
        session_id: &str,
        client_request_id: String,
        value: serde_json::Value,
    ) {
        self.idempotency
            .insert(method, session_id, client_request_id, value);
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

    /// Re-arms an idle reclamation timer only when no subscriber is attached
    /// and no timer (in particular `TimerKind::Grace`) is already installed.
    pub(crate) fn schedule_idle_reclaim_if_unowned_and_not_grace(
        self: &Arc<Self>,
        session_id: &str,
        ttl: Duration,
    ) -> bool {
        let map = self
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.get(session_id).is_some_and(|subs| !subs.is_empty()) {
            return false;
        }
        crate::ownership_timers::spawn_idle_reclaim_if_absent(
            Arc::clone(self),
            session_id.to_string(),
            ttl,
            &self.timers,
        )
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

    /// True when `shared` is currently registered as a parent-hosted child
    /// broker handle in `child_shared`.
    pub(crate) fn is_parent_hosted_child_shared(&self, shared: &Arc<RuntimeShared>) -> bool {
        self.child_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&shared.session_id)
            .is_some_and(|child_shared| Arc::ptr_eq(child_shared, shared))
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
        self.deleting_sessions.lock().await.contains_key(session_id)
    }

    pub async fn mark_deleting(&self, session_id: String) {
        self.deleting_sessions.lock().await.insert(session_id, 0);
    }

    /// Atomically marks `session_id` as deleting if no other delete owns it,
    /// returning an ownership token for [`Self::clear_deleting_owned`].
    pub async fn try_mark_deleting(&self, session_id: String) -> Option<u64> {
        let mut deleting = self.deleting_sessions.lock().await;
        if deleting.contains_key(&session_id) {
            return None;
        }
        let token = self.next_delete_token.fetch_add(1, Ordering::SeqCst).max(1);
        deleting.insert(session_id, token);
        Some(token)
    }

    pub async fn clear_deleting(&self, session_id: &str) {
        self.deleting_sessions.lock().await.remove(session_id);
    }

    /// Atomically marks `session_id` as deleting if no other delete owns it,
    /// returning an RAII guard that clears only its own tombstone.
    pub async fn try_claim_deleting(self: &Arc<Self>, session_id: String) -> Option<DeletingGuard> {
        let token = self.try_mark_deleting(session_id.clone()).await?;
        Some(DeletingGuard {
            registry: Arc::clone(self),
            session_id,
            token,
            cleared: false,
        })
    }

    /// Clears the deleting tombstone only when `token` still owns it.
    pub async fn clear_deleting_owned(&self, session_id: &str, token: u64) {
        let mut deleting = self.deleting_sessions.lock().await;
        if deleting.get(session_id) == Some(&token) {
            deleting.remove(session_id);
        }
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

/// RAII owner of a `deleting_sessions` tombstone so only the active delete
/// owner can clear it and aborted deletes never leak the tombstone.
pub struct DeletingGuard {
    registry: Arc<SessionOwnershipRegistry>,
    session_id: String,
    token: u64,
    cleared: bool,
}

impl DeletingGuard {
    pub async fn clear(mut self) {
        self.cleared = true;
        self.registry
            .clear_deleting_owned(&self.session_id, self.token)
            .await;
    }
}

impl Drop for DeletingGuard {
    fn drop(&mut self) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        if let Ok(mut deleting) = self.registry.deleting_sessions.try_lock() {
            if deleting.get(&self.session_id) == Some(&self.token) {
                deleting.remove(&self.session_id);
            }
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let registry = Arc::clone(&self.registry);
            let session_id = self.session_id.clone();
            let token = self.token;
            handle.spawn(async move {
                registry.clear_deleting_owned(&session_id, token).await;
            });
        }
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
