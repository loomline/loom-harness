//! Minimal futures-based async semaphore used to bound concurrent sub-agent
//! delegations. Zero extra dependencies and executor-agnostic: it only relies
//! on wakers, so it works on a single-threaded executor as well as a
//! multi-threaded runtime.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;

#[derive(Clone)]
pub(crate) struct Semaphore {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
}

struct State {
    available: usize,
    waiters: VecDeque<Arc<Waiter>>,
}

struct Waiter {
    inner: Mutex<WaiterInner>,
}

struct WaiterInner {
    waker: Option<Waker>,
    granted: bool,
    cancelled: bool,
}

impl Inner {
    /// Return one permit to the pool, handing it directly to the oldest
    /// non-cancelled waiter when one exists so wakeups stay FIFO-ish.
    fn release(&self) {
        let waker = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match state.waiters.pop_front() {
                    None => {
                        state.available += 1;
                        break None;
                    }
                    Some(waiter) => {
                        let mut waiter_state =
                            waiter.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if waiter_state.cancelled {
                            continue;
                        }
                        waiter_state.granted = true;
                        break waiter_state.waker.take();
                    }
                }
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Semaphore {
    pub(crate) fn new(permits: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    available: permits,
                    waiters: VecDeque::new(),
                }),
            }),
        }
    }

    pub(crate) fn acquire(&self) -> Acquire {
        Acquire {
            sem: Some(self.clone()),
            waiter: None,
            done: false,
        }
    }
}

/// Shared holder for a running child's concurrency permit so a foreground
/// nested `delegate` call can temporarily yield its parent's permit into the
/// FIFO semaphore while awaiting the child, preventing nesting deadlock.
#[derive(Clone)]
pub(crate) struct ActivePermitSlot {
    pub(crate) slot_id: u64,
    state: Arc<Mutex<ActivePermitState>>,
}

struct ActivePermitState {
    permit: Option<Permit>,
    yielded_count: usize,
}

impl ActivePermitSlot {
    pub(crate) fn new(slot_id: u64, permit: Permit) -> Self {
        Self {
            slot_id,
            state: Arc::new(Mutex::new(ActivePermitState {
                permit: Some(permit),
                yielded_count: 0,
            })),
        }
    }

    /// Release the held permit (if this is the first concurrent yield) and
    /// increment the nested-wait refcount.
    pub(crate) fn yield_permit(&self) {
        let permit = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.yielded_count = state.yielded_count.saturating_add(1);
            if state.yielded_count == 1 {
                state.permit.take()
            } else {
                None
            }
        };
        drop(permit);
    }

    /// Decrement the nested-wait refcount. Returns `true` when the caller
    /// should re-acquire a FIFO permit and pass it to [`Self::restore_permit`].
    pub(crate) fn begin_restore(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.yielded_count = state.yielded_count.saturating_sub(1);
        state.yielded_count == 0 && state.permit.is_none()
    }

    /// Store a freshly re-acquired permit back into the slot if nobody else
    /// started another yield in the meantime.
    pub(crate) fn restore_permit(&self, permit: Permit) {
        let overflow = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.yielded_count == 0 && state.permit.is_none() {
                state.permit = Some(permit);
                None
            } else {
                Some(permit)
            }
        };
        drop(overflow);
    }

    /// Take the currently held permit (if any) when the owning child finishes.
    pub(crate) fn take_permit(&self) -> Option<Permit> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.permit.take()
    }
}

/// Guard balancing one nested foreground wait against a parent's
/// [`ActivePermitSlot`]. Always await [`Self::restore`] on normal exits so the
/// parent re-acquires a FIFO permit before resuming its turn.
pub(crate) struct PermitYieldGuard {
    slot: ActivePermitSlot,
    sem: Semaphore,
    active: bool,
}

impl PermitYieldGuard {
    pub(crate) fn new(slot: ActivePermitSlot, sem: Semaphore) -> Self {
        slot.yield_permit();
        Self {
            slot,
            sem,
            active: true,
        }
    }

    /// Finish the yield and re-acquire a FIFO permit when this was the last
    /// active nested wait for the parent (unless `skip_reacquire` is true
    /// because the parent itself is cancelled/unwinding).
    pub(crate) async fn restore(mut self, skip_reacquire: bool) {
        self.active = false;
        if self.slot.begin_restore() && !skip_reacquire {
            let permit = self.sem.acquire().await;
            self.slot.restore_permit(permit);
        }
    }
}

impl Drop for PermitYieldGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let _ = self.slot.begin_restore();
        }
    }
}

/// RAII permit: dropping it returns the slot to the pool.
pub(crate) struct Permit {
    sem: Semaphore,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.sem.inner.release();
    }
}

/// Future returned by [`Semaphore::acquire`]. Dropping it while waiting
/// removes the waiter from the queue; dropping it after a permit was handed
/// over returns that permit to the pool instead of leaking it.
pub(crate) struct Acquire {
    sem: Option<Semaphore>,
    waiter: Option<Arc<Waiter>>,
    done: bool,
}

impl Future for Acquire {
    type Output = Permit;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Permit> {
        let this = self.as_mut().get_mut();
        assert!(!this.done, "semaphore acquire polled after completion");
        let sem = this
            .sem
            .as_ref()
            .expect("semaphore acquire missing handle")
            .clone();

        if let Some(waiter) = &this.waiter {
            let mut waiter_state = waiter.inner.lock().unwrap_or_else(|e| e.into_inner());
            if waiter_state.granted {
                waiter_state.waker = None;
                drop(waiter_state);
                this.done = true;
                return Poll::Ready(Permit { sem });
            }
            waiter_state.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }

        let mut state = sem.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        // Only take immediately when nobody is queued so a waiter cannot be
        // starved by a late arrival.
        if state.available > 0 && state.waiters.is_empty() {
            state.available -= 1;
            drop(state);
            this.done = true;
            return Poll::Ready(Permit { sem });
        }
        let waiter = Arc::new(Waiter {
            inner: Mutex::new(WaiterInner {
                waker: Some(cx.waker().clone()),
                granted: false,
                cancelled: false,
            }),
        });
        state.waiters.push_back(waiter.clone());
        drop(state);
        this.waiter = Some(waiter);
        Poll::Pending
    }
}

impl Drop for Acquire {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let Some(waiter) = self.waiter.take() else {
            return;
        };
        let Some(sem) = self.sem.as_ref() else {
            return;
        };
        // Lock state before the waiter so this matches `Inner::release`'s
        // ordering and the cancel/ grant decision is serialized with releases.
        let must_release = {
            let mut state = sem.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut waiter_state = waiter.inner.lock().unwrap_or_else(|e| e.into_inner());
            if waiter_state.granted {
                waiter_state.waker = None;
                true
            } else {
                waiter_state.cancelled = true;
                waiter_state.waker = None;
                state
                    .waiters
                    .retain(|candidate| !Arc::ptr_eq(candidate, &waiter));
                false
            }
        };
        if must_release {
            sem.inner.release();
        }
    }
}

/// Acquire a permit, aborting with a cancelled error if the token fires while
/// waiting. A permit that arrives in the same poll as cancellation is dropped
/// (returned to the pool) rather than reported as success.
pub(crate) async fn acquire_cancellable(
    sem: &Semaphore,
    cancel: &CancellationToken,
) -> Result<Permit, LoomError> {
    if cancel.is_cancelled() {
        return Err(LoomError::cancel());
    }
    let acquire = sem.acquire();
    let cancelled = cancel.cancelled();
    futures::pin_mut!(acquire);
    futures::pin_mut!(cancelled);
    match futures::future::select(acquire, cancelled).await {
        futures::future::Either::Left((permit, _)) => {
            if cancel.is_cancelled() {
                drop(permit);
                Err(LoomError::cancel())
            } else {
                Ok(permit)
            }
        }
        futures::future::Either::Right(((), _acquire)) => Err(LoomError::cancel()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::task::noop_waker;
    use std::task::{Context, Poll};

    fn poll_pending<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        Pin::new(future).poll(&mut cx)
    }

    #[test]
    fn permit_limits_concurrent_acquires_and_drop_releases() {
        let sem = Semaphore::new(1);
        let permit = match poll_pending(&mut sem.acquire()) {
            Poll::Ready(p) => p,
            Poll::Pending => panic!("first acquire should be ready"),
        };
        let mut second = sem.acquire();
        assert!(matches!(poll_pending(&mut second), Poll::Pending));
        drop(permit);
        assert!(matches!(poll_pending(&mut second), Poll::Ready(_)));
    }

    #[test]
    fn waiters_are_granted_in_fifo_order() {
        let sem = Semaphore::new(1);
        let first_permit = match poll_pending(&mut sem.acquire()) {
            Poll::Ready(p) => p,
            Poll::Pending => panic!("first acquire should be ready"),
        };
        let mut first_waiter = sem.acquire();
        let mut second_waiter = sem.acquire();
        assert!(matches!(poll_pending(&mut first_waiter), Poll::Pending));
        assert!(matches!(poll_pending(&mut second_waiter), Poll::Pending));

        drop(first_permit);
        let second_permit = match poll_pending(&mut first_waiter) {
            Poll::Ready(p) => p,
            Poll::Pending => panic!("oldest waiter should be granted first"),
        };
        assert!(matches!(poll_pending(&mut second_waiter), Poll::Pending));
        drop(second_permit);
        assert!(matches!(poll_pending(&mut second_waiter), Poll::Ready(_)));
    }

    #[test]
    fn dropping_waiter_before_release_keeps_permit_available() {
        let sem = Semaphore::new(1);
        let permit = match poll_pending(&mut sem.acquire()) {
            Poll::Ready(p) => p,
            Poll::Pending => panic!("first acquire should be ready"),
        };
        let mut waiter = sem.acquire();
        assert!(matches!(poll_pending(&mut waiter), Poll::Pending));
        drop(waiter);
        drop(permit);
        assert!(matches!(poll_pending(&mut sem.acquire()), Poll::Ready(_)));
    }

    #[test]
    fn dropping_waiter_after_grant_returns_permit_to_pool() {
        let sem = Semaphore::new(1);
        let permit = match poll_pending(&mut sem.acquire()) {
            Poll::Ready(p) => p,
            Poll::Pending => panic!("first acquire should be ready"),
        };
        let mut waiter = sem.acquire();
        assert!(matches!(poll_pending(&mut waiter), Poll::Pending));
        drop(permit); // grants the waiter, which is then dropped unpolled
        drop(waiter);
        assert!(matches!(poll_pending(&mut sem.acquire()), Poll::Ready(_)));
    }
}
