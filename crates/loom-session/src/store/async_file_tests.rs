use std::task::{Wake, Waker};

use super::*;

struct FlagWaker(std::sync::atomic::AtomicBool);

impl Wake for FlagWaker {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn dropped_signal_sender_wakes_blocking_and_async_waiters_with_none() {
    let (tx_blocking, rx_blocking) = Signal::<Result<(), LoomError>>::channel();
    let rx_thread = Arc::clone(&rx_blocking);
    let waiter = thread::spawn(move || rx_thread.wait_blocking());
    drop(tx_blocking);
    assert!(waiter.join().unwrap().is_none());

    let (tx_async, rx_async) = Signal::<Result<(), LoomError>>::channel();
    let flag = Arc::new(FlagWaker(std::sync::atomic::AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&flag));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(SignalFuture { signal: rx_async });
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    drop(tx_async);
    assert!(flag.0.load(Ordering::Acquire));
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(None)));
}

#[test]
fn begin_shutdown_with_closed_worker_channel_errors_without_hanging() {
    let root = std::env::temp_dir().join(format!(
        "loom-async-closed-channel-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let (tx, rx) = mpsc::sync_channel::<WriterCommand>(1);
    drop(rx);
    let store = AsyncFileSessionStore {
        shared: Arc::new(AsyncFileSessionStoreInner {
            inner: FileSessionStore::new(root),
            queue_capacity: 1,
            errors: SharedErrorState::new(),
            state: Mutex::new(StoreState {
                tx: Some(tx),
                shutting_down: false,
                shutdown_signal: None,
                observed_error_epoch: 0,
                head_cache: BTreeMap::new(),
            }),
            join_handle: Mutex::new(None),
        }),
    };

    let first = store.shared.begin_shutdown();
    assert!(first.is_err(), "closed worker channel must fail shutdown");
    let second = store.shared.begin_shutdown();
    assert!(
        second.is_err(),
        "repeated shutdown on closed channel must not hang or latch an empty signal"
    );
    // Drop runs immediately without hanging on an uncompletable signal.
    drop(store);
}
