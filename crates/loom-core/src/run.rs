//! Per-run lifecycle handles and atomic steering queue for [`Agent`](crate::Agent).

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::stream::{BoxStream, Stream, StreamExt};

use crate::cancellation::CancellationToken;
use crate::event::AgentEvent;
use crate::execution::AgentEventEnvelope;
use crate::message::AgentInput;

struct SteerQueueState {
    queue: VecDeque<(u64, AgentInput)>,
    in_flight: VecDeque<(u64, AgentInput)>,
    /// Steer IDs acknowledged without emitting `MessageEnd` (claimed by
    /// `input.claim` or emptied by `transform_input`) so higher layers can
    /// prune their tracking queues immediately.
    discarded_ids: Vec<u64>,
    next_id: u64,
    closed: bool,
}

/// Per-run handle for injecting steering input into an active run.
///
/// Cheap to clone. Once the run closes steering acceptance at turn end or on
/// exit, [`SteerHandle::steer`] returns `false` and no further inputs are
/// accepted. Any accepted-but-undelivered inputs remain queued in arrival order
/// and can be retrieved via [`SteerHandle::drain_undelivered`].
#[derive(Clone)]
pub struct SteerHandle {
    inner: Arc<Mutex<SteerQueueState>>,
}

impl SteerHandle {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SteerQueueState {
                queue: VecDeque::new(),
                in_flight: VecDeque::new(),
                discarded_ids: Vec::new(),
                next_id: 0,
                closed: false,
            })),
        }
    }

    /// Push a steering input if this run is still accepting steers.
    /// Returns `true` if accepted, `false` if steering has closed.
    pub fn steer(&self, input: impl Into<AgentInput>) -> bool {
        self.steer_with_id(input).is_some()
    }

    /// Push a steering input and return its monotonic queue ID when accepted,
    /// or `None` if steering has closed.
    pub fn steer_with_id(&self, input: impl Into<AgentInput>) -> Option<u64> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return None;
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.queue.push_back((id, input.into()));
        Some(id)
    }

    /// Atomically check that steering is still open, invoke `build` while
    /// holding the queue lock so closing cannot race in between, and enqueue
    /// the returned input. Returns `Ok(None)` without calling `build` if
    /// steering is already closed.
    pub fn try_steer_with<T, E>(
        &self,
        build: impl FnOnce() -> Result<(AgentInput, T), E>,
    ) -> Result<Option<T>, E> {
        Ok(self.try_steer_with_id(build)?.map(|(_, value)| value))
    }

    /// Like [`Self::try_steer_with`], also returning the monotonic steer ID
    /// assigned at enqueue time so callers can correlate delivery, discard,
    /// and undelivered drain without text matching ambiguity.
    pub fn try_steer_with_id<T, E>(
        &self,
        build: impl FnOnce() -> Result<(AgentInput, T), E>,
    ) -> Result<Option<(u64, T)>, E> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Ok(None);
        }
        let (input, value) = build()?;
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.queue.push_back((id, input));
        Ok(Some((id, value)))
    }

    /// Close steering acceptance for this run. Idempotent.
    pub fn close(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
    }

    /// Returns `true` once steering acceptance has been closed.
    pub fn is_closed(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.closed
    }

    /// Returns `true` while any drained steering inputs are still unacknowledged
    /// in-flight inside the agent loop.
    pub fn has_in_flight(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !state.in_flight.is_empty()
    }

    /// Drain IDs of steers that were claimed by `input.claim` or emptied by
    /// `transform_input` without emitting `MessageEnd`.
    pub fn take_discarded_ids(&self) -> Vec<u64> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.discarded_ids)
    }

    /// Drain all accepted-but-undelivered steering inputs in arrival order.
    pub fn drain_undelivered(&self) -> Vec<AgentInput> {
        self.drain_undelivered_with_ids()
            .into_iter()
            .map(|(_, input)| input)
            .collect()
    }

    /// Drain all accepted-but-undelivered `(id, input)` steering pairs in
    /// arrival order.
    pub fn drain_undelivered_with_ids(&self) -> Vec<(u64, AgentInput)> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.queue.drain(..).collect()
    }

    /// Atomically remove an unconsumed steering input by queue ID before the
    /// agent loop drains it into the active step. Returns `None` if already
    /// drained, discarded, or unknown.
    pub fn remove(&self, id: u64) -> Option<AgentInput> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pos = state.queue.iter().position(|(item_id, _)| *item_id == id)?;
        state.queue.remove(pos).map(|(_, input)| input)
    }

    /// Return IDs of all steering inputs still waiting unconsumed in the queue
    /// in arrival order.
    pub fn queued_ids(&self) -> Vec<u64> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.queue.iter().map(|(id, _)| *id).collect()
    }

    /// Drain all currently queued steering inputs into the tracked in-flight
    /// list, preserving strict FIFO order and returning `(id, input)` pairs so
    /// each input can be acknowledged individually once delivered or discarded.
    pub(crate) fn drain_to_in_flight(&self) -> Vec<(u64, AgentInput)> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut drained = Vec::with_capacity(state.queue.len());
        while let Some((id, input)) = state.queue.pop_front() {
            state.in_flight.push_back((id, input.clone()));
            drained.push((id, input));
        }
        drained
    }

    fn remove_in_flight_locked(state: &mut SteerQueueState, id: u64) {
        if state
            .in_flight
            .front()
            .is_some_and(|(front_id, _)| *front_id == id)
        {
            state.in_flight.pop_front();
        } else if let Some(pos) = state
            .in_flight
            .iter()
            .position(|(item_id, _)| *item_id == id)
        {
            state.in_flight.remove(pos);
        }
    }

    /// Acknowledge that an in-flight steering input has been delivered via
    /// `MessageEnd` so it will not be re-queued on exit or drop.
    pub(crate) fn ack_delivered(&self, id: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::remove_in_flight_locked(&mut state, id);
    }

    /// Acknowledge that an in-flight steering input was claimed or emptied
    /// without emitting `MessageEnd`, recording its ID for host reconciliation.
    pub(crate) fn ack_discarded(&self, id: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::remove_in_flight_locked(&mut state, id);
        state.discarded_ids.push(id);
    }

    /// Returns `true` when no steering inputs are currently queued.
    pub(crate) fn is_empty(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.queue.is_empty()
    }

    /// Atomically close steering if the queue is empty. Returns `true` when
    /// closed (no steers pending), or `false` when at least one steer remains
    /// queued for another turn.
    pub(crate) fn close_if_empty(&self) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.queue.is_empty() {
            state.closed = true;
            true
        } else {
            false
        }
    }

    /// Atomically close steering and push any unacknowledged in-flight inputs
    /// back ahead of later queued inputs so arrival order is preserved for
    /// [`SteerHandle::drain_undelivered`]. Idempotent.
    pub(crate) fn close_and_requeue_in_flight(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        while let Some(item) = state.in_flight.pop_back() {
            state.queue.push_front(item);
        }
    }
}

/// Shared per-run control flags read by the agent loop.
pub(crate) struct RunControl {
    pub(crate) cancel: CancellationToken,
    pub(crate) stop_after_batch: AtomicBool,
    pub(crate) stop_after_turn: AtomicBool,
}

impl RunControl {
    pub(crate) fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            stop_after_batch: AtomicBool::new(false),
            stop_after_turn: AtomicBool::new(false),
        }
    }
}

/// Owns a running agent event stream together with its run control and RAII
/// drop guard.
///
/// Dropping `RunHandle` synchronously cancels the run-scoped token, closes
/// steering acceptance, drops the inner event stream (cancelling any in-flight
/// tool call tokens via their own drop guards), and only then releases the
/// agent's in-flight guard.
pub struct RunHandle {
    stream: Option<BoxStream<'static, AgentEventEnvelope>>,
    control: Arc<RunControl>,
    steering: SteerHandle,
    in_flight: Arc<AtomicBool>,
    shutdown_done: bool,
}

impl RunHandle {
    pub(crate) fn new(
        stream: BoxStream<'static, AgentEventEnvelope>,
        control: Arc<RunControl>,
        steering: SteerHandle,
        in_flight: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stream: Some(stream),
            control,
            steering,
            in_flight,
            shutdown_done: false,
        }
    }

    /// Poll the next authoritative [`AgentEventEnvelope`] carrying the core
    /// loop's exact `(ExecutionRef, ExecutionFrame)` alongside the event.
    pub fn poll_next_envelope(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<AgentEventEnvelope>> {
        let poll = match self.stream.as_mut() {
            Some(stream) => stream.poll_next_unpin(cx),
            None => return Poll::Ready(None),
        };
        if matches!(poll, Poll::Ready(None)) {
            self.shutdown();
        }
        poll
    }

    /// Receive the next authoritative [`AgentEventEnvelope`] emitted by this run.
    pub async fn next_envelope(&mut self) -> Option<AgentEventEnvelope> {
        futures::future::poll_fn(|cx| Pin::new(&mut *self).poll_next_envelope(cx)).await
    }

    /// Request cancellation of this run.
    pub fn cancel(&self) {
        self.control.cancel.cancel();
    }

    /// Returns `true` if this run's token has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.control.cancel.is_cancelled()
    }

    /// Finish the current tool batch (including `ToolCallEnd` hooks and tool
    /// result messages), emit `TurnEnd` and `AgentEnd { reason: Completed }`,
    /// and exit without starting another model turn.
    pub fn stop_after_batch(&self) {
        self.control.stop_after_batch.store(true, Ordering::Release);
    }

    /// Finish the current turn cleanly (emit `TurnEnd` and
    /// `AgentEnd { reason: Completed }`) and exit without starting another
    /// model turn.
    pub fn stop_after_turn(&self) {
        self.control.stop_after_turn.store(true, Ordering::Release);
    }

    fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        self.control.cancel.cancel();
        self.steering.close();
        // Drop the inner stream before releasing `in_flight` so in-flight tool
        // futures and their drop guards complete synchronously before another
        // run can start on this agent.
        self.stream = None;
        self.steering.close_and_requeue_in_flight();
        self.in_flight.store(false, Ordering::Release);
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Stream for RunHandle {
    type Item = AgentEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.poll_next_envelope(cx)
            .map(|opt| opt.map(|env| env.event))
    }
}
