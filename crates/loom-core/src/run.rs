//! Per-run lifecycle handles and atomic steering queue for [`Agent`](crate::Agent).

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::stream::{BoxStream, Stream, StreamExt};

use crate::cancellation::CancellationToken;
use crate::event::AgentEvent;
use crate::message::AgentInput;

struct SteerQueueState {
    queue: VecDeque<AgentInput>,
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
                closed: false,
            })),
        }
    }

    /// Push a steering input if this run is still accepting steers.
    /// Returns `true` if accepted, `false` if steering has closed.
    pub fn steer(&self, input: impl Into<AgentInput>) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return false;
        }
        state.queue.push_back(input.into());
        true
    }

    /// Atomically check that steering is still open, invoke `build` while
    /// holding the queue lock so closing cannot race in between, and enqueue
    /// the returned input. Returns `Ok(None)` without calling `build` if
    /// steering is already closed.
    pub fn try_steer_with<T, E>(
        &self,
        build: impl FnOnce() -> Result<(AgentInput, T), E>,
    ) -> Result<Option<T>, E> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Ok(None);
        }
        let (input, value) = build()?;
        state.queue.push_back(input);
        Ok(Some(value))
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

    /// Drain all accepted-but-undelivered steering inputs in arrival order.
    pub fn drain_undelivered(&self) -> Vec<AgentInput> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.queue.drain(..).collect()
    }

    pub(crate) fn drain_all(&self) -> Vec<AgentInput> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.queue.drain(..).collect()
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

    /// Atomically close steering and put previously drained-but-undelivered
    /// inputs back ahead of any later accepted inputs so arrival order is
    /// preserved for [`SteerHandle::drain_undelivered`].
    pub(crate) fn close_and_requeue(&self, undelivered: Vec<AgentInput>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        for input in undelivered.into_iter().rev() {
            state.queue.push_front(input);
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
    stream: Option<BoxStream<'static, AgentEvent>>,
    control: Arc<RunControl>,
    steering: SteerHandle,
    in_flight: Arc<AtomicBool>,
}

impl RunHandle {
    pub(crate) fn new(
        stream: BoxStream<'static, AgentEvent>,
        control: Arc<RunControl>,
        steering: SteerHandle,
        in_flight: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stream: Some(stream),
            control,
            steering,
            in_flight,
        }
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
        self.control.cancel.cancel();
        self.steering.close();
        // Drop the inner stream before releasing `in_flight` so in-flight tool
        // futures and their drop guards complete synchronously before another
        // run can start on this agent.
        self.stream = None;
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

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = match self.stream.as_mut() {
            Some(stream) => stream.poll_next_unpin(cx),
            None => return Poll::Ready(None),
        };
        if matches!(poll, Poll::Ready(None)) {
            self.shutdown();
        }
        poll
    }
}
