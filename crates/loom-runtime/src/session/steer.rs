//! Session-scoped steering router decoupled from `Agent` rebuilds and optional
//! extension controllers.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{AgentInput, Message};

/// Attribution for a steering input tracked by [`SteerRouter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerOrigin {
    /// User- or host-submitted steer. Persisted as a plain user message when
    /// delivered (unless it is a subagent notification) and returned by
    /// [`SteerRouter::close_and_drain_undelivered`] when left undelivered.
    User,
    /// Extension-submitted steer (`InputDelivery::Steer`). Already persisted as
    /// an extension input entry, so it is never duplicated as a plain user
    /// message or promoted as a user follow-up.
    Extension,
}

/// Delivered steering entry matched against [`SteerRouter`]'s in-flight queue,
/// carrying both its origin and the original pre-transform raw input.
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveredSteer {
    pub origin: SteerOrigin,
    pub input: AgentInput,
}

#[derive(Clone, Debug)]
struct PendingSteerEntry {
    seq: u64,
    core_id: Option<u64>,
    input: AgentInput,
    origin: SteerOrigin,
}

#[derive(Clone, Debug)]
struct UndeliveredSteerEntry {
    seq: u64,
    input: AgentInput,
}

enum RouterMode {
    /// Between turns (before the first turn or after `begin_turn`) or during
    /// pre-start setup before `agent.start()`. Accepted steers buffer in
    /// `pre_start` and flush atomically when `attach()` runs.
    PreStart,
    /// Bound to an active `loom_core::Agent::start()` run.
    Active(loom_core::SteerHandle),
    /// The active turn has closed steering acceptance. New steers return
    /// `false`; undelivered `User` steers wait in `undelivered` until drained.
    /// Retains the closed core handle so any in-flight steers re-queued while
    /// the run tears down are still collected on subsequent drains.
    Closed(Option<loom_core::SteerHandle>),
}

struct SteerRouterState {
    mode: RouterMode,
    next_seq: u64,
    pre_start: VecDeque<PendingSteerEntry>,
    in_flight: VecDeque<PendingSteerEntry>,
    undelivered: VecDeque<UndeliveredSteerEntry>,
    pending_flag: Option<Arc<AtomicBool>>,
}

impl SteerRouterState {
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }

    fn insert_undelivered_ordered(&mut self, seq: u64, input: AgentInput) {
        let pos = self
            .undelivered
            .iter()
            .position(|existing| existing.seq > seq)
            .unwrap_or(self.undelivered.len());
        self.undelivered
            .insert(pos, UndeliveredSteerEntry { seq, input });
    }

    fn sync_pending_flag(&self) {
        if let Some(flag) = &self.pending_flag {
            let active_in_flight_user = match &self.mode {
                RouterMode::PreStart | RouterMode::Active(_) => self
                    .in_flight
                    .iter()
                    .any(|entry| entry.origin == SteerOrigin::User),
                RouterMode::Closed(Some(handle)) => {
                    handle.has_in_flight()
                        && self
                            .in_flight
                            .iter()
                            .any(|entry| entry.origin == SteerOrigin::User)
                }
                RouterMode::Closed(None) => false,
            };
            let pending = !self.undelivered.is_empty() || active_in_flight_user;
            flag.store(pending, Ordering::SeqCst);
        }
    }

    fn reconcile_discarded_for_handle(&mut self, handle: &loom_core::SteerHandle) {
        let discarded = handle.take_discarded_ids();
        if discarded.is_empty() {
            return;
        }
        self.in_flight.retain(|entry| {
            entry
                .core_id
                .is_none_or(|core_id| !discarded.contains(&core_id))
        });
    }

    fn reconcile_discarded_locked(&mut self) {
        let handle = match &self.mode {
            RouterMode::Active(handle) | RouterMode::Closed(Some(handle)) => Some(handle.clone()),
            RouterMode::PreStart | RouterMode::Closed(None) => None,
        };
        if let Some(handle) = handle {
            self.reconcile_discarded_for_handle(&handle);
        }
        self.sync_pending_flag();
    }

    fn drain_handle_into_undelivered(&mut self, handle: &loom_core::SteerHandle) {
        self.reconcile_discarded_for_handle(handle);
        handle.close();
        let raw_undelivered = handle.drain_undelivered_with_ids();
        // Match each undelivered input against `in_flight` by exact `core_id`
        // first (avoiding text collisions across origins), falling back to
        // text match for inputs pushed outside this router. Insert into
        // `undelivered` in ascending `seq` order so earlier in-flight steers
        // always precede later queued steers.
        for (core_id, input) in raw_undelivered {
            let pos = self
                .in_flight
                .iter()
                .position(|entry| entry.core_id == Some(core_id))
                .or_else(|| {
                    let expected = input.to_user_message();
                    self.in_flight
                        .iter()
                        .position(|entry| entry.input.to_user_message() == expected)
                });
            match pos.and_then(|index| self.in_flight.remove(index)) {
                Some(entry) if entry.origin == SteerOrigin::User => {
                    self.insert_undelivered_ordered(entry.seq, entry.input);
                }
                Some(_) => {}
                // An input pushed outside the router has no extension entry
                // backing it; keep it so nothing is lost.
                None => {
                    let seq = self.alloc_seq();
                    self.insert_undelivered_ordered(seq, input);
                }
            }
        }
    }

    fn close_locked(&mut self) {
        let previous = std::mem::replace(&mut self.mode, RouterMode::Closed(None));
        match previous {
            RouterMode::Closed(Some(handle)) => {
                self.drain_handle_into_undelivered(&handle);
                self.mode = RouterMode::Closed(Some(handle));
            }
            RouterMode::Closed(None) => {}
            RouterMode::PreStart => {
                let pre_start: Vec<PendingSteerEntry> = self.pre_start.drain(..).collect();
                for entry in pre_start {
                    if entry.origin == SteerOrigin::User {
                        self.insert_undelivered_ordered(entry.seq, entry.input);
                    }
                }
                self.in_flight.clear();
            }
            RouterMode::Active(handle) => {
                self.drain_handle_into_undelivered(&handle);
                self.pre_start.clear();
                self.mode = RouterMode::Closed(Some(handle));
            }
        }
        self.sync_pending_flag();
    }
}

/// Session- or child-scoped steering router that stays valid across
/// `Agent` rebuilds (model switches, MCP readiness, extension reloads).
#[derive(Clone)]
pub struct SteerRouter {
    inner: Arc<Mutex<SteerRouterState>>,
}

impl Default for SteerRouter {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SteerRouter {
    pub fn new(pending_flag: Option<Arc<AtomicBool>>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SteerRouterState {
                mode: RouterMode::PreStart,
                next_seq: 0,
                pre_start: VecDeque::new(),
                in_flight: VecDeque::new(),
                undelivered: VecDeque::new(),
                pending_flag,
            })),
        }
    }

    /// Attach or replace the shared flag reporting pending user steering.
    pub fn set_pending_flag(&self, pending_flag: Option<Arc<AtomicBool>>) {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.pending_flag = pending_flag;
        state.sync_pending_flag();
    }

    /// Return a cloneable handle routing steers through this router.
    pub fn handle(&self) -> SteerHandle {
        SteerHandle {
            router: self.clone(),
        }
    }

    /// Re-open steering acceptance for a new turn if the previous turn closed
    /// it. Steers already buffered in `PreStart` mode are preserved.
    pub fn begin_turn(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(state.mode, RouterMode::Closed(_)) {
            state.mode = RouterMode::PreStart;
            state.in_flight.clear();
        }
        state.undelivered.clear();
        state.sync_pending_flag();
    }

    /// Bind a freshly started `loom_core::SteerHandle` and atomically flush any
    /// steers buffered during pre-start setup.
    pub fn attach(&self, core_steer: loom_core::SteerHandle) {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let buffered: Vec<PendingSteerEntry> = state.pre_start.drain(..).collect();
        let mut rejected_user = Vec::new();
        for entry in buffered {
            if let Some(core_id) = core_steer.steer_with_id(entry.input.clone()) {
                if let Some(tracked) = state
                    .in_flight
                    .iter_mut()
                    .find(|item| item.seq == entry.seq)
                {
                    tracked.core_id = Some(core_id);
                }
            } else {
                if let Some(pos) = state
                    .in_flight
                    .iter()
                    .position(|item| item.seq == entry.seq)
                {
                    state.in_flight.remove(pos);
                }
                if entry.origin == SteerOrigin::User {
                    rejected_user.push((entry.seq, entry.input));
                }
            }
        }
        for (seq, input) in rejected_user {
            state.insert_undelivered_ordered(seq, input);
        }
        state.mode = RouterMode::Active(core_steer);
        state.sync_pending_flag();
    }

    /// Enqueue a steer with explicit origin attribution. Returns `false` when
    /// steering acceptance for the active turn has closed.
    pub fn steer_with_origin(&self, input: AgentInput, origin: SteerOrigin) -> bool {
        matches!(
            self.try_steer_with_origin(origin, || Ok::<_, std::convert::Infallible>((input, ()))),
            Ok(Some(()))
        )
    }

    /// Atomically verify that steering is open, invoke `build` while holding
    /// the router (and underlying `loom_core::SteerHandle` when active) lock,
    /// and enqueue the returned input. Returns `Ok(None)` without calling
    /// `build` once steering acceptance has closed.
    pub fn try_steer_with_origin<T, E>(
        &self,
        origin: SteerOrigin,
        build: impl FnOnce() -> Result<(AgentInput, T), E>,
    ) -> Result<Option<T>, E> {
        Ok(self
            .try_steer_with_seq(origin, build)?
            .map(|(_, value)| value))
    }

    /// Enqueue a steer with explicit origin attribution and return its
    /// monotonic router sequence number when accepted.
    pub fn steer_with_seq(&self, input: AgentInput, origin: SteerOrigin) -> Option<u64> {
        self.try_steer_with_seq(origin, || Ok::<_, std::convert::Infallible>((input, ())))
            .ok()
            .flatten()
            .map(|(seq, ())| seq)
    }

    /// Like [`Self::try_steer_with_origin`], also returning the monotonic
    /// router sequence number assigned at enqueue time.
    pub fn try_steer_with_seq<T, E>(
        &self,
        origin: SteerOrigin,
        build: impl FnOnce() -> Result<(AgentInput, T), E>,
    ) -> Result<Option<(u64, T)>, E> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match &state.mode {
            RouterMode::PreStart => {
                let (input, value) = build()?;
                let seq = state.alloc_seq();
                let entry = PendingSteerEntry {
                    seq,
                    core_id: None,
                    input: input.clone(),
                    origin,
                };
                state.pre_start.push_back(entry.clone());
                state.in_flight.push_back(entry);
                state.sync_pending_flag();
                Ok(Some((seq, value)))
            }
            RouterMode::Active(handle) => {
                let handle = handle.clone();
                let Some((core_id, (input, value))) = handle.try_steer_with_id(|| {
                    let (input, value) = build()?;
                    Ok((input.clone(), (input, value)))
                })?
                else {
                    return Ok(None);
                };
                let seq = state.alloc_seq();
                state.in_flight.push_back(PendingSteerEntry {
                    seq,
                    core_id: Some(core_id),
                    input,
                    origin,
                });
                state.sync_pending_flag();
                Ok(Some((seq, value)))
            }
            RouterMode::Closed(_) => Ok(None),
        }
    }

    /// Atomically remove an unconsumed user steer identified by its router
    /// sequence number. Returns `None` if already drained into the active
    /// step, discarded, closed, or unknown.
    pub fn dequeue_by_seq(&self, seq: u64) -> Option<AgentInput> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match &state.mode {
            RouterMode::PreStart => {
                let pos = state
                    .pre_start
                    .iter()
                    .position(|entry| entry.seq == seq && entry.origin == SteerOrigin::User)?;
                let removed = state.pre_start.remove(pos)?;
                if let Some(in_flight_pos) =
                    state.in_flight.iter().position(|entry| entry.seq == seq)
                {
                    state.in_flight.remove(in_flight_pos);
                }
                state.sync_pending_flag();
                Some(removed.input)
            }
            RouterMode::Active(handle) => {
                let handle = handle.clone();
                state.reconcile_discarded_for_handle(&handle);
                let pos = state
                    .in_flight
                    .iter()
                    .position(|entry| entry.seq == seq && entry.origin == SteerOrigin::User)?;
                let core_id = state.in_flight[pos].core_id?;
                let _ = handle.remove(core_id)?;
                let removed = state.in_flight.remove(pos)?;
                state.sync_pending_flag();
                Some(removed.input)
            }
            RouterMode::Closed(_) => None,
        }
    }

    /// Returns monotonic sequence numbers for user steers still waiting
    /// unconsumed in the queue (after reconciling discarded IDs).
    pub fn queued_user_seqs(&self) -> Vec<u64> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match &state.mode {
            RouterMode::PreStart => state
                .pre_start
                .iter()
                .filter(|entry| entry.origin == SteerOrigin::User)
                .map(|entry| entry.seq)
                .collect(),
            RouterMode::Active(handle) => {
                let handle = handle.clone();
                state.reconcile_discarded_for_handle(&handle);
                state.sync_pending_flag();
                let queued_core_ids = handle.queued_ids();
                state
                    .in_flight
                    .iter()
                    .filter(|entry| {
                        entry.origin == SteerOrigin::User
                            && entry
                                .core_id
                                .is_some_and(|core_id| queued_core_ids.contains(&core_id))
                    })
                    .map(|entry| entry.seq)
                    .collect()
            }
            RouterMode::Closed(_) => Vec::new(),
        }
    }

    /// Reconcile any steers claimed or emptied inside `loom-core` without
    /// emitting `MessageEnd`, pruning them from `in_flight` and updating
    /// `pending_flag` immediately.
    pub fn sync_from_core(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.reconcile_discarded_locked();
    }

    /// Returns `true` when this router can currently accept a steer.
    pub fn is_accepting(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match &state.mode {
            RouterMode::PreStart => true,
            RouterMode::Active(handle) => !handle.is_closed(),
            RouterMode::Closed(_) => false,
        }
    }

    /// Match a delivered echoed user message against tracked in-flight steers
    /// and return its origin and original raw input. Checks the front first for
    /// exact FIFO O(1) matching, then scans for an exact match, and finally
    /// falls back to popping the front FIFO entry so steers mutated by
    /// `Hook::transform_input` still resolve in delivery order.
    pub fn consume_delivered_entry(&self, message: &Message) -> Option<DeliveredSteer> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.reconcile_discarded_locked();
        let pos = if state
            .in_flight
            .front()
            .is_some_and(|entry| entry.input.to_user_message() == *message)
        {
            Some(0)
        } else {
            state
                .in_flight
                .iter()
                .position(|entry| entry.input.to_user_message() == *message)
                .or_else(|| (!state.in_flight.is_empty()).then_some(0))
        };
        let delivered = pos
            .and_then(|index| state.in_flight.remove(index))
            .map(|entry| DeliveredSteer {
                origin: entry.origin,
                input: entry.input,
            });
        state.sync_pending_flag();
        delivered
    }

    /// Match a delivered echoed user message against tracked in-flight steers
    /// and return its origin.
    pub fn consume_delivered(&self, message: &Message) -> Option<SteerOrigin> {
        self.consume_delivered_entry(message)
            .map(|entry| entry.origin)
    }

    /// Close steering acceptance and stash any undelivered `User` steers until
    /// [`Self::close_and_drain_undelivered`] or [`Self::begin_turn`] runs.
    pub fn close_and_stash(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.close_locked();
    }

    /// Atomically close steering acceptance and drain all accepted-but-
    /// undelivered `User` steers in arrival order.
    pub fn close_and_drain_undelivered(&self) -> Vec<AgentInput> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.close_locked();
        let drained = state
            .undelivered
            .drain(..)
            .map(|entry| entry.input)
            .collect();
        state.sync_pending_flag();
        drained
    }

    /// Clear all queued/in-flight/undelivered steers and return to `PreStart`
    /// mode (used on session switch and reset).
    pub fn reset(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let RouterMode::Active(handle) = &state.mode {
            handle.close();
        }
        state.mode = RouterMode::PreStart;
        state.pre_start.clear();
        state.in_flight.clear();
        state.undelivered.clear();
        state.sync_pending_flag();
    }
}

/// Handle for queueing steering input into a session's active or starting turn.
///
/// Survives `Agent` rebuilds because it delegates through [`SteerRouter`].
#[derive(Clone)]
pub struct SteerHandle {
    router: SteerRouter,
}

impl SteerHandle {
    /// Queue steering input for the active (or starting) turn. Returns `true`
    /// if accepted, or `false` once steering acceptance has closed.
    pub fn steer(&self, input: impl Into<AgentInput>) -> bool {
        self.router
            .steer_with_origin(input.into(), SteerOrigin::User)
    }

    /// Queue steering input and return its monotonic sequence number when
    /// accepted, or `None` once steering acceptance has closed.
    pub fn steer_with_seq(&self, input: impl Into<AgentInput>) -> Option<u64> {
        self.router.steer_with_seq(input.into(), SteerOrigin::User)
    }

    /// Atomically remove an unconsumed user steer identified by its sequence
    /// number before the agent loop drains it.
    pub fn dequeue_by_seq(&self, seq: u64) -> Option<AgentInput> {
        self.router.dequeue_by_seq(seq)
    }

    /// Return sequence numbers of user steers still waiting unconsumed.
    pub fn queued_user_seqs(&self) -> Vec<u64> {
        self.router.queued_user_seqs()
    }

    /// Queue an extension-originated steer (`InputDelivery::Steer`). Returns
    /// `true` if accepted, or `false` once steering acceptance has closed.
    pub fn steer_extension(&self, input: impl Into<AgentInput>) -> bool {
        self.router
            .steer_with_origin(input.into(), SteerOrigin::Extension)
    }

    /// Atomically verify steering is open, invoke `build` under the steering
    /// lock (for example to persist an `ExtensionInput` entry only when the
    /// steer is actually accepted), and enqueue the returned input.
    pub fn try_steer_extension_with<T, E>(
        &self,
        build: impl FnOnce() -> Result<(AgentInput, T), E>,
    ) -> Result<Option<T>, E> {
        self.router
            .try_steer_with_origin(SteerOrigin::Extension, build)
    }

    /// Returns `true` when this handle can currently accept steering input.
    pub fn is_accepting(&self) -> bool {
        self.router.is_accepting()
    }

    /// Close steering acceptance and stash any undelivered user steers.
    pub fn close(&self) {
        self.router.close_and_stash();
    }

    /// Close steering acceptance and drain all accepted-but-undelivered user
    /// steers in arrival order.
    pub fn drain_undelivered(&self) -> Vec<AgentInput> {
        self.router.close_and_drain_undelivered()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dequeue_by_seq_removes_pre_start_steer_without_flushing() {
        let flag = Arc::new(AtomicBool::new(false));
        let router = SteerRouter::new(Some(flag.clone()));
        let handle = router.handle();
        let s1 = handle.steer_with_seq("first").unwrap();
        let s2 = handle.steer_with_seq("second").unwrap();
        assert_eq!(handle.queued_user_seqs(), vec![s1, s2]);
        assert!(flag.load(Ordering::SeqCst));

        let removed = handle.dequeue_by_seq(s1).expect("pre-start steer removed");
        assert_eq!(removed.to_user_message(), Message::user("first"));
        assert_eq!(handle.queued_user_seqs(), vec![s2]);
        assert!(handle.dequeue_by_seq(s1).is_none());

        let drained = handle.drain_undelivered();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].to_user_message(), Message::user("second"));
        assert!(handle.queued_user_seqs().is_empty());
        assert!(!flag.load(Ordering::SeqCst));
    }
}
