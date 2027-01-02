use super::*;
use loom_protocol::ui::UiNode;

fn test_request(session_id: &str) -> ExtensionUiRequest {
    ExtensionUiRequest {
        session_id: session_id.to_string(),
        extension: "ext-test".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Prompt".to_string()),
            body: vec![UiNode::Text {
                text: "Pick".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        },
    }
}

#[tokio::test]
async fn show_emit_failure_and_concurrent_close_session_leave_no_leaked_prompt_count() {
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(loom_session::FileSessionStore::new(
        tempfile::tempdir().unwrap().path(),
    ));
    let session_id = store.create().unwrap().id;
    let (tx, mut rx) = mpsc::channel(8);
    let close = CancellationToken::new();
    let runtime = Arc::new(crate::runtime::RuntimeShared::new(
        session_id.clone(),
        store,
        tx.clone(),
        8,
    ));
    let shared = Arc::new(ExtensionUiShared::new(tx, close, Duration::from_secs(30)));
    shared.set_capabilities(ClientUiCapabilities::all());
    shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));

    // Drain outbound concurrently while racing `show` and `close_session`.
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    for _ in 0..50 {
        let s1 = Arc::clone(&shared);
        let s2 = Arc::clone(&shared);
        let sid1 = session_id.clone();
        let sid2 = session_id.clone();
        let (show_res, ()) = tokio::join!(
            s1.show(test_request(&sid1)),
            s2.close_session(&sid2, "cancelled"),
        );
        let _ = show_res;
    }
    shared.close_session(&session_id, "final").await;
    assert_eq!(runtime.pending_ui_prompt_count(), 0);

    // Emit failure (outbound channel closed) also cleans up pending_ui_prompt_ids.
    drop(drain);
    let (dead_tx, dead_rx) = mpsc::channel(1);
    drop(dead_rx);
    let dead_shared = Arc::new(ExtensionUiShared::new(
        dead_tx,
        CancellationToken::new(),
        Duration::from_secs(30),
    ));
    dead_shared.set_capabilities(ClientUiCapabilities::all());
    dead_shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));
    let err = dead_shared
        .show(test_request(&session_id))
        .await
        .expect_err("closed outbound must fail show");
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert_eq!(runtime.pending_ui_prompt_count(), 0);
}

#[tokio::test]
async fn show_and_close_session_under_contended_state_lock_leaves_no_leaked_prompt() {
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(loom_session::FileSessionStore::new(
        tempfile::tempdir().unwrap().path(),
    ));
    let session_id = store.create().unwrap().id;
    let (tx, mut rx) = mpsc::channel(8);
    let close = CancellationToken::new();
    let runtime = Arc::new(crate::runtime::RuntimeShared::new(
        session_id.clone(),
        store,
        tx.clone(),
        8,
    ));
    let shared = Arc::new(ExtensionUiShared::new(tx, close, Duration::from_secs(30)));
    shared.set_capabilities(ClientUiCapabilities::all());
    shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    // Hold `runtime.state` so `show`'s `open_ui_prompt` blocks on the lock.
    // Before the ordering fix, `show` inserted into `registry.pending` first,
    // so `close_session` would remove the request and run `close_ui_prompt`
    // (no-op) before `open_ui_prompt` ran, leaking `ext_ui:<id>` permanently.
    let state_guard = runtime.state.lock().await;
    let show_shared = Arc::clone(&shared);
    let show_sid = session_id.clone();
    let show_task = tokio::spawn(async move { show_shared.show(test_request(&show_sid)).await });
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    let close_shared = Arc::clone(&shared);
    let close_sid = session_id.clone();
    let close_task =
        tokio::spawn(async move { close_shared.close_session(&close_sid, "cancelled").await });
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    drop(state_guard);
    let _ = show_task.await.unwrap();
    close_task.await.unwrap();
    shared.close_session(&session_id, "final").await;
    assert_eq!(runtime.pending_ui_prompt_count(), 0);
    drop(drain);
}

#[tokio::test]
async fn cancelling_show_mid_open_ui_prompt_leaves_no_orphaned_prompt() {
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(loom_session::FileSessionStore::new(
        tempfile::tempdir().unwrap().path(),
    ));
    let session_id = store.create().unwrap().id;
    // Capacity-1 outbound channel with no reader, pre-filled so
    // `open_ui_prompt` -> `emit_raw_locked` -> `outbound.send().await` suspends.
    let (tx, _rx) = mpsc::channel(1);
    tx.try_send(Outbound::Notification(Notification::new("filler")))
        .unwrap();
    let runtime = Arc::new(crate::runtime::RuntimeShared::new(
        session_id.clone(),
        store,
        tx.clone(),
        8,
    ));
    let shared = Arc::new(ExtensionUiShared::new(
        tx,
        CancellationToken::new(),
        Duration::from_secs(30),
    ));
    shared.set_capabilities(ClientUiCapabilities::all());
    shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));

    let show_shared = Arc::clone(&shared);
    let show_sid = session_id.clone();
    let show_task = tokio::spawn(async move { show_shared.show(test_request(&show_sid)).await });

    // Wait until `open_ui_prompt` has inserted the prompt key and suspended on send.
    tokio::time::timeout(Duration::from_secs(2), async {
        while runtime.pending_ui_prompt_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("show must enter open_ui_prompt and suspend on backpressure");

    show_task.abort();
    let _ = show_task.await;

    assert_eq!(runtime.pending_ui_prompt_count(), 0);
    assert!(shared.lock_registry().pending.is_empty());
}

#[tokio::test]
async fn update_refreshes_pending_prompt_document_for_reconnect_snapshots() {
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(ExtensionUiShared::new(
        tx,
        CancellationToken::new(),
        Duration::from_secs(30),
    ));
    shared.set_capabilities(ClientUiCapabilities::all());
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let handle = shared
        .show(test_request("session-1"))
        .await
        .expect("show succeeds");
    let updated_doc = UiDocument {
        title: Some("Updated Prompt".to_string()),
        body: vec![UiNode::Text {
            text: "New content".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    };
    shared
        .update(&handle, updated_doc.clone())
        .await
        .expect("update succeeds");

    let pending = shared.pending_prompts("session-1");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id, handle.request_id);
    assert_eq!(pending[0].document, updated_doc);
    drop(drain);
}

#[tokio::test]
async fn cross_extension_and_cross_generation_and_cross_session_handle_ops_rejected() {
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(ExtensionUiShared::new(
        tx,
        CancellationToken::new(),
        Duration::from_secs(30),
    ));
    shared.set_capabilities(ClientUiCapabilities::all());
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let real = shared
        .show(test_request("session-a"))
        .await
        .expect("show succeeds");
    let doc = UiDocument {
        title: Some("Hijack".to_string()),
        body: vec![UiNode::Text {
            text: "nope".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    };

    for spoofed in [
        ExtensionUiHandle {
            extension: "other-ext".to_string(),
            ..real.clone()
        },
        ExtensionUiHandle {
            generation: real.generation + 1,
            ..real.clone()
        },
        ExtensionUiHandle {
            session_id: "session-b".to_string(),
            ..real.clone()
        },
    ] {
        assert!(shared.update(&spoofed, doc.clone()).await.is_err());
        assert!(shared.wait(&spoofed).await.is_err());
        shared
            .close(&spoofed, Some("spoof".to_string()))
            .await
            .expect("close with foreign handle is a no-op");
        assert_eq!(shared.pending_prompts("session-a").len(), 1);
        assert_eq!(
            shared.pending_prompts("session-a")[0]
                .document
                .title
                .as_deref(),
            Some("Prompt")
        );
    }

    // Real owner can still update and close.
    shared
        .update(&real, doc)
        .await
        .expect("owner update succeeds");
    shared
        .close(&real, Some("done".to_string()))
        .await
        .expect("owner close succeeds");
    assert!(shared.pending_prompts("session-a").is_empty());
    drop(drain);
}

#[tokio::test]
async fn show_fails_fast_on_unsubscribed_session_with_ownership_registry() {
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(
        ExtensionUiShared::new(tx, CancellationToken::new(), Duration::from_secs(30))
            .with_ownership(ownership),
    );
    shared.set_capabilities(ClientUiCapabilities::all());
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let err = shared
        .show(test_request("cold-session"))
        .await
        .expect_err("show must fail fast when no subscriber is attached");
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert!(shared.pending_prompts("cold-session").is_empty());
    drop(drain);
}

#[tokio::test]
async fn close_session_direct_does_not_broadcast_to_other_ownership_subscribers() {
    let ownership = Arc::new(crate::ownership::SessionOwnershipRegistry::new());
    let (old_tx, mut old_rx) = mpsc::channel(8);
    let (new_tx, mut new_rx) = mpsc::channel(8);
    let old_close = CancellationToken::new();
    let _old_sub = ownership.add_subscriber_with_ui(
        "shared-session",
        old_tx.clone(),
        old_close.clone(),
        ClientUiCapabilities::all(),
    );

    let (dummy_tx, _dummy_rx) = mpsc::channel(1);
    let shared = Arc::new(
        ExtensionUiShared::new(dummy_tx, CancellationToken::new(), Duration::from_secs(30))
            .with_ownership(Arc::clone(&ownership)),
    );
    shared.set_capabilities(ClientUiCapabilities::all());
    let handle = shared
        .show(test_request("shared-session"))
        .await
        .expect("show succeeds with attached subscriber");
    // Drain the show notification from old subscriber.
    let _ = old_rx.try_recv();

    // Simulate a concurrently attached new client on the same session id.
    let _new_sub = ownership.add_subscriber_with_ui(
        "shared-session",
        new_tx,
        CancellationToken::new(),
        ClientUiCapabilities::all(),
    );

    shared
        .close_session_direct("shared-session", "unsubscribed", &old_tx, &old_close, true)
        .await;

    // Old client receives the close; new client does NOT.
    match old_rx.try_recv() {
        Ok(Outbound::Notification(n)) => {
            assert_eq!(n.method, methods::EXTENSION_UI_CLOSE);
            assert_eq!(n.params.unwrap()["request_id"], handle.request_id);
        }
        other => panic!("expected close notification on unsubscribing client, got {other:?}"),
    }
    assert!(
        new_rx.try_recv().is_err(),
        "new subscriber must not receive stale close"
    );
}

#[tokio::test]
async fn close_session_clears_finished_waiters_left_after_resolve() {
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(ExtensionUiShared::new(
        tx,
        CancellationToken::new(),
        Duration::from_secs(30),
    ));
    shared.set_capabilities(ClientUiCapabilities::all());
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let handle = shared.show(test_request("s-leak")).await.expect("show");
    assert_eq!(shared.lock_registry().waiters.len(), 1);
    let resolved = shared
        .resolve(
            "s-leak",
            &handle.request_id,
            ExtensionUiResponse {
                action: loom_protocol::ui::ExtensionUiAction::Cancelled,
                action_id: None,
                values: BTreeMap::new(),
            },
        )
        .expect("resolve");
    assert!(resolved);
    // close_session removes finished waiters even when pending is already empty.
    shared.close_session("s-leak", "done").await;
    assert!(
        shared.lock_registry().waiters.is_empty(),
        "finished waiter must be cleared on close_session"
    );
    drop(drain);
}

#[tokio::test]
async fn mismatched_handle_cannot_consume_finished_buffered_waiter() {
    let (tx, mut rx) = mpsc::channel(8);
    let shared = Arc::new(ExtensionUiShared::new(
        tx,
        CancellationToken::new(),
        Duration::from_secs(30),
    ));
    shared.set_capabilities(ClientUiCapabilities::all());
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let real = shared.show(test_request("session-a")).await.expect("show");
    let resolved = shared
        .resolve(
            "session-a",
            &real.request_id,
            ExtensionUiResponse {
                action: loom_protocol::ui::ExtensionUiAction::Cancelled,
                action_id: None,
                values: BTreeMap::new(),
            },
        )
        .expect("resolve");
    assert!(resolved);
    // pending is now removed while the finished waiter remains buffered.
    assert!(shared.lock_registry().pending.is_empty());
    assert_eq!(shared.lock_registry().waiters.len(), 1);

    for spoofed in [
        ExtensionUiHandle {
            extension: "other-ext".to_string(),
            ..real.clone()
        },
        ExtensionUiHandle {
            generation: real.generation + 1,
            ..real.clone()
        },
        ExtensionUiHandle {
            session_id: "session-b".to_string(),
            ..real.clone()
        },
    ] {
        let err = shared
            .wait(&spoofed)
            .await
            .expect_err("mismatched handle must not consume finished waiter");
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
        assert_eq!(shared.lock_registry().waiters.len(), 1);
    }

    let response = shared
        .wait(&real)
        .await
        .expect("owning handle can still consume finished waiter");
    assert_eq!(
        response.action,
        loom_protocol::ui::ExtensionUiAction::Cancelled
    );
    drop(drain);
}
