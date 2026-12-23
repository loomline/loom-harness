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
    input: AgentInput,
    origin: SteerOrigin,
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
    Closed,
}

struct SteerRouterState {
    mode: RouterMode,
    pre_start: VecDeque<PendingSteerEntry>,
    in_flight: VecDeque<PendingSteerEntry>,
    undelivered: VecDeque<AgentInput>,
    pending_flag: Option<Arc<AtomicBool>>,
}

impl SteerRouterState {
    fn sync_pending_flag(&self) {
        if let Some(flag) = &self.pending_flag {
            let pending = !self.undelivered.is_empty()
                || self
                    .in_flight
                    .iter()
                    .any(|entry| entry.origin == SteerOrigin::User);
            flag.store(pending, Ordering::SeqCst);
        }
    }

    fn close_locked(&mut self) {
        let previous = std::mem::replace(&mut self.mode, RouterMode::Closed);
        match previous {
            RouterMode::Closed => {}
            RouterMode::PreStart => {
                for entry in self.pre_start.drain(..) {
                    if entry.origin == SteerOrigin::User {
                        self.undelivered.push_back(entry.input);
                    }
                }
                self.in_flight.clear();
            }
            RouterMode::Active(handle) => {
                handle.close();
                let raw_undelivered = handle.drain_undelivered();
                // Match each undelivered input against `in_flight` in FIFO
                // order so `SteerOrigin::Extension` entries are dropped while
                // `SteerOrigin::User` entries remain drainable.
                for input in raw_undelivered {
                    let expected = input.to_user_message();
                    let pos = if self
                        .in_flight
                        .front()
                        .is_some_and(|entry| entry.input.to_user_message() == expected)
                    {
                        Some(0)
                    } else {
                        self.in_flight
                            .iter()
                            .position(|entry| entry.input.to_user_message() == expected)
                    };
                    match pos.and_then(|index| self.in_flight.remove(index)) {
                        Some(entry) if entry.origin == SteerOrigin::User => {
                            self.undelivered.push_back(entry.input);
                        }
                        Some(_) => {}
                        // An input pushed outside the router has no extension
                        // entry backing it; keep it so nothing is lost.
                        None => self.undelivered.push_back(input),
                    }
                }
                self.pre_start.clear();
                self.in_flight.clear();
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
        if matches!(state.mode, RouterMode::Closed) {
            state.mode = RouterMode::PreStart;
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
            if !core_steer.steer(entry.input.clone()) {
                if let Some(pos) = state
                    .in_flight
                    .iter()
                    .position(|item| item.origin == entry.origin && item.input == entry.input)
                {
                    state.in_flight.remove(pos);
                }
                if entry.origin == SteerOrigin::User {
                    rejected_user.push(entry.input);
                }
            }
        }
        state.undelivered.extend(rejected_user);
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
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match &state.mode {
            RouterMode::PreStart => {
                let (input, value) = build()?;
                let entry = PendingSteerEntry {
                    input: input.clone(),
                    origin,
                };
                state.pre_start.push_back(entry.clone());
                state.in_flight.push_back(entry);
                state.sync_pending_flag();
                Ok(Some(value))
            }
            RouterMode::Active(handle) => {
                let Some((input, value)) = handle.try_steer_with(|| {
                    let (input, value) = build()?;
                    Ok((input.clone(), (input, value)))
                })?
                else {
                    return Ok(None);
                };
                state
                    .in_flight
                    .push_back(PendingSteerEntry { input, origin });
                state.sync_pending_flag();
                Ok(Some(value))
            }
            RouterMode::Closed => Ok(None),
        }
    }

    /// Returns `true` when this router can currently accept a steer.
    pub fn is_accepting(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match &state.mode {
            RouterMode::PreStart => true,
            RouterMode::Active(handle) => !handle.is_closed(),
            RouterMode::Closed => false,
        }
    }

    /// Match a delivered echoed user message against tracked in-flight steers
    /// and return its origin and original raw input. Checks the front first for
    /// exact FIFO O(1) matching, then scans for an exact match, and finally
    /// falls back to popping the front FIFO entry so steers mutated by
    /// `Hook::transform_input` still resolve in delivery order.
    pub fn consume_delivered_entry(&self, message: &Message) -> Option<DeliveredSteer> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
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
        let drained = state.undelivered.drain(..).collect();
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
