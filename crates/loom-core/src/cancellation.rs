use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

#[derive(Default)]
struct State {
    cancelled: bool,
    next_waiter_id: u64,
    wakers: Vec<(u64, Waker)>,
    children: Vec<Weak<Inner>>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("Inner")
            .field("cancelled", &state.cancelled)
            .field("wakers", &state.wakers.len())
            .field("children", &state.children.len())
            .finish()
    }
}

impl Inner {
    fn cancel(&self) {
        let (wakers, children) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancelled {
                return;
            }
            state.cancelled = true;
            let wakers = std::mem::take(&mut state.wakers);
            let children = std::mem::take(&mut state.children);
            (wakers, children)
        };
        for (_, waker) in wakers {
            waker.wake();
        }
        for child in children {
            if let Some(child) = child.upgrade() {
                child.cancel();
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    inner: Arc<Inner>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    /// Returns `true` when both handles refer to the same underlying token.
    pub fn same_token(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn cancelled(&self) -> Cancelled<'_> {
        Cancelled {
            inner: &self.inner,
            waiter_id: None,
        }
    }

    pub fn child_token(&self) -> CancellationToken {
        let child = CancellationToken::new();
        let parent_cancelled = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancelled {
                true
            } else {
                state.children.retain(|child| child.strong_count() > 0);
                state.children.push(Arc::downgrade(&child.inner));
                false
            }
        };
        if parent_cancelled {
            child.cancel();
        }
        child
    }
}

pub struct Cancelled<'a> {
    inner: &'a Inner,
    waiter_id: Option<u64>,
}

impl Unpin for Cancelled<'_> {}

impl fmt::Debug for Cancelled<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cancelled").finish()
    }
}

impl Future for Cancelled<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = this.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled {
            return Poll::Ready(());
        }
        if let Some(id) = this.waiter_id {
            match state
                .wakers
                .iter_mut()
                .find(|(waiter_id, _)| *waiter_id == id)
            {
                Some((_, waker)) => {
                    if !waker.will_wake(cx.waker()) {
                        *waker = cx.waker().clone();
                    }
                }
                None => state.wakers.push((id, cx.waker().clone())),
            }
        } else {
            let id = state.next_waiter_id;
            state.next_waiter_id = state.next_waiter_id.wrapping_add(1);
            state.wakers.push((id, cx.waker().clone()));
            this.waiter_id = Some(id);
        }
        Poll::Pending
    }
}

impl Drop for Cancelled<'_> {
    fn drop(&mut self) {
        let Some(id) = self.waiter_id.take() else {
            return;
        };
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.cancelled {
            state.wakers.retain(|(waiter_id, _)| *waiter_id != id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Waker};

    fn poll_once(fut: &mut Pin<Box<Cancelled<'_>>>) -> Poll<()> {
        let mut cx = Context::from_waker(Waker::noop());
        fut.as_mut().poll(&mut cx)
    }

    #[test]
    fn dropped_waiters_do_not_leak_wakers() {
        let token = CancellationToken::new();
        {
            let mut fut = Box::pin(token.cancelled());
            assert!(poll_once(&mut fut).is_pending());
            assert_eq!(token.inner.state.lock().unwrap().wakers.len(), 1);
        }
        assert_eq!(
            token.inner.state.lock().unwrap().wakers.len(),
            0,
            "dropping a waiter must unregister its waker"
        );
    }

    #[test]
    fn repeated_polls_of_one_waiter_register_once() {
        let token = CancellationToken::new();
        let mut fut = Box::pin(token.cancelled());
        assert!(poll_once(&mut fut).is_pending());
        assert!(poll_once(&mut fut).is_pending());
        assert_eq!(token.inner.state.lock().unwrap().wakers.len(), 1);
        drop(fut);
        assert_eq!(token.inner.state.lock().unwrap().wakers.len(), 0);
    }

    #[test]
    fn dropped_children_are_pruned_instead_of_accumulating() {
        let parent = CancellationToken::new();
        for _ in 0..100 {
            let child = parent.child_token();
            drop(child);
        }
        assert!(
            parent.inner.state.lock().unwrap().children.len() <= 1,
            "dead child tokens must not accumulate"
        );

        let live = parent.child_token();
        for _ in 0..100 {
            let dead = parent.child_token();
            drop(dead);
        }
        assert!(
            parent.inner.state.lock().unwrap().children.len() <= 2,
            "only live children plus at most the most recent dead weak should remain"
        );
        drop(live);
    }

    #[test]
    fn cancellation_wakes_waiters_and_clears_bookkeeping() {
        let token = CancellationToken::new();
        let mut fut = Box::pin(token.cancelled());
        assert!(poll_once(&mut fut).is_pending());
        token.cancel();
        assert!(matches!(poll_once(&mut fut), Poll::Ready(())));
        assert!(token.inner.state.lock().unwrap().wakers.is_empty());
    }
}
