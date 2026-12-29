use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use loom_artifacts::{BlobStore, sha256_hex};
use loom_core::{CancellationToken, ErrorKind, Message};
use loom_ext::abi::{AbiExecutionScope, ServiceError, UiBrokerBackend};
use loom_session::entry::{EntryKind, SessionEntry};
use loom_session::session::Session;
use loom_session::store::{SessionStore, SessionSummary};
use loom_testing::{MemoryBlobStore, MemorySessionStore, MockUiBroker, MockUiCall};
use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiCspPolicy,
    UiDocument, UiNode, UiResourceDeclaration,
};

fn message(text: &str) -> EntryKind {
    EntryKind::Message {
        message: Message::user(text),
    }
}

fn custom(value: &str) -> EntryKind {
    EntryKind::Custom {
        data: serde_json::json!({ "value": value }),
        namespace: None,
    }
}

#[test]
fn memory_session_store_creates_deterministic_ids_and_lists_sorted_summaries() {
    let store = MemorySessionStore::new();
    assert!(store.list().unwrap().is_empty());

    let first = store.create().unwrap();
    let second = store.create().unwrap();
    assert_eq!(first.id, "session-1");
    assert_eq!(second.id, "session-2");
    assert!(first.entries.is_empty());
    assert_eq!(first.leaf, None);

    let first_entry = store.append(&first.id, message("hello")).unwrap();
    let second_entry = store.append(&first.id, custom("x")).unwrap();
    assert_eq!(first_entry.id, "entry-1");
    assert_eq!(second_entry.id, "entry-2");
    assert_eq!(first_entry.parent_id, None);
    assert_eq!(second_entry.parent_id.as_deref(), Some("entry-1"));

    let summaries: Vec<SessionSummary> = store.sessions();
    assert_eq!(
        summaries.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["session-1", "session-2"]
    );
    assert_eq!(summaries[0].leaf.as_deref(), Some("entry-2"));
    assert_eq!(summaries[0].entry_count, 2);
    assert_eq!(summaries[0].message_count, 1);
    assert!(summaries[0].updated_at.is_some());
    assert_eq!(summaries[1].entry_count, 0);
    assert_eq!(store.list().unwrap(), summaries);

    let entries = store.entries(&first.id).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].id, "entry-1");
    assert_eq!(entries[1].parent_id.as_deref(), Some("entry-1"));
}

#[test]
fn memory_session_store_tracks_leaves_forks_and_branches() {
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    let root = store.append(&session.id, message("root")).unwrap();
    let branch_a = store.append(&session.id, message("a")).unwrap();
    let branch_b = store
        .append_from(&session.id, &root.id, message("b"))
        .unwrap();
    assert_eq!(branch_b.parent_id.as_deref(), Some(root.id.as_str()));

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.leaf.as_deref(), Some(branch_b.id.as_str()));
    assert_eq!(loaded.entries.len(), 3);
    let path: Vec<&str> = loaded
        .current_path()
        .unwrap()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(path, vec![root.id.as_str(), branch_b.id.as_str()]);

    store.set_leaf(&session.id, &branch_a.id).unwrap();
    assert_eq!(
        store.load(&session.id).unwrap().leaf.as_deref(),
        Some(branch_a.id.as_str())
    );

    let forked = store.fork(&session.id, &root.id).unwrap();
    assert_eq!(forked.leaf.as_deref(), Some(root.id.as_str()));
    assert_eq!(forked.entries.len(), 3);

    let child = store
        .fork_and_append(&session.id, &root.id, message("c"))
        .unwrap();
    assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(
        store.load(&session.id).unwrap().leaf.as_deref(),
        Some(child.id.as_str())
    );

    let expected = Some(child.id.clone());
    let checked = store
        .fork_checked(&session.id, expected.as_ref(), &root.id, Some(message("d")))
        .unwrap()
        .expect("fork_checked returns appended entry");
    assert_eq!(checked.parent_id.as_deref(), Some(root.id.as_str()));
    let checked_leaf = checked.id.clone();
    let only_move = store
        .fork_checked(&session.id, Some(&checked_leaf), &branch_a.id, None)
        .unwrap();
    assert!(only_move.is_none());
    assert_eq!(
        store.load(&session.id).unwrap().leaf.as_deref(),
        Some(branch_a.id.as_str())
    );

    let entry_one = "entry-1".to_string();
    let mismatch = store
        .fork_checked(&session.id, Some(&entry_one), &root.id, None)
        .unwrap_err();
    assert!(
        mismatch
            .to_string()
            .contains("session branch changed concurrently")
    );
}

#[test]
fn memory_session_store_supports_transactions_and_delete() {
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    let root = store.append(&session.id, message("root")).unwrap();

    let skipped = store
        .append_transaction(&session.id, &mut |_session| Ok(None))
        .unwrap();
    assert!(skipped.is_none());
    assert_eq!(store.entries(&session.id).unwrap().len(), 1);

    let appended = store
        .append_transaction(&session.id, &mut |snapshot: &Session| {
            assert_eq!(snapshot.id, session.id);
            assert_eq!(snapshot.leaf.as_deref(), Some(root.id.as_str()));
            Ok(Some(custom("from-txn")))
        })
        .unwrap()
        .unwrap();
    assert_eq!(appended.parent_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(
        store.load(&session.id).unwrap().leaf.as_deref(),
        Some(appended.id.as_str())
    );

    let failure = store
        .append_transaction(&session.id, &mut |_| {
            Err(loom_core::LoomError::session("decide failed"))
        })
        .unwrap_err();
    assert!(failure.to_string().contains("decide failed"));
    assert_eq!(store.entries(&session.id).unwrap().len(), 2);

    store.delete(&session.id).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert!(
        store
            .load(&session.id)
            .unwrap_err()
            .to_string()
            .contains("session not found")
    );
    assert!(store.delete(&session.id).is_err());
}

#[test]
fn memory_session_store_reports_file_store_errors() {
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    let root = store.append(&session.id, message("root")).unwrap();

    for id in ["", ".", "..", "a/b", "a\\b"] {
        let error = store.load(id).unwrap_err();
        assert!(
            error.to_string().contains("invalid session id"),
            "unexpected error for {id:?}: {error}"
        );
    }

    let missing = store.load("session-99").unwrap_err();
    assert_eq!(missing.kind, ErrorKind::Session);
    assert_eq!(missing.to_string(), "session not found: session-99");

    let unknown_leaf = store
        .set_leaf(&session.id, &"missing".to_string())
        .unwrap_err();
    assert_eq!(unknown_leaf.to_string(), "unknown leaf entry: missing");

    let unknown_parent = store
        .append_from(&session.id, &"missing".to_string(), message("x"))
        .unwrap_err();
    assert_eq!(unknown_parent.to_string(), "unknown parent entry: missing");

    let unknown_fork = store.fork(&session.id, &"missing".to_string()).unwrap_err();
    assert_eq!(unknown_fork.to_string(), "unknown fork entry: missing");

    let unknown_fork_append = store
        .fork_and_append(&session.id, &"missing".to_string(), message("x"))
        .unwrap_err();
    assert_eq!(
        unknown_fork_append.to_string(),
        "unknown fork entry: missing"
    );

    let unknown_txn_parent = store
        .append_from(&session.id, &root.id, message("ok"))
        .unwrap();
    assert_eq!(
        unknown_txn_parent.parent_id.as_deref(),
        Some(root.id.as_str())
    );

    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let summary = store.list().unwrap().pop().unwrap();
    assert!(summary.updated_at.unwrap() >= before);
}

#[test]
fn memory_session_store_is_thread_safe_and_cloneable() {
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    let workers: Vec<_> = (0..8)
        .map(|worker| {
            let store = store.clone();
            let id = session.id.clone();
            std::thread::spawn(move || {
                for item in 0..10 {
                    store
                        .append(&id, message(&format!("{worker}-{item}")))
                        .unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }

    let entries: Vec<SessionEntry> = store.entries(&session.id).unwrap();
    assert_eq!(entries.len(), 80);
    let ids: std::collections::BTreeSet<&str> =
        entries.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids.len(), 80);
    let loaded = store.load(&session.id).unwrap();
    assert_eq!(loaded.current_path().unwrap().len(), 80);
    let leaf = loaded.leaf.expect("leaf set");
    assert_eq!(
        entries
            .iter()
            .find(|entry| entry.id == leaf)
            .expect("leaf exists")
            .id,
        leaf
    );
}

fn sample_handle(generation: u64) -> ExtensionUiHandle {
    ExtensionUiHandle {
        request_id: "ui-1".to_string(),
        extension: "demo".to_string(),
        generation,
    }
}

fn sample_request(extension: &str, generation: u64, title: &str) -> ExtensionUiRequest {
    ExtensionUiRequest {
        extension: extension.to_string(),
        generation,
        document: UiDocument {
            title: Some(title.to_string()),
            body: vec![UiNode::Text {
                text: "body".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        },
    }
}

fn submitted(values: &[(&str, &str)]) -> ExtensionUiResponse {
    ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: values
            .iter()
            .map(|(key, value)| ((*key).to_string(), serde_json::json!(value)))
            .collect(),
        action_id: None,
    }
}

fn cancelled() -> ExtensionUiResponse {
    ExtensionUiResponse {
        action: ExtensionUiAction::Cancelled,
        values: BTreeMap::new(),
        action_id: None,
    }
}

fn root_scope() -> AbiExecutionScope {
    AbiExecutionScope::root("session-1")
}

#[tokio::test]
async fn mock_ui_broker_records_calls_and_tracks_documents() {
    let broker = MockUiBroker::new();
    let scope = root_scope();
    let request = sample_request("demo", 3, "Initial");
    let handle = broker
        .show(&scope, "demo", request.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(handle, sample_handle(3));
    assert_eq!(handle.extension, "demo");
    assert_eq!(handle.generation, 3);
    assert_eq!(
        broker.document(&handle).unwrap().title.as_deref(),
        Some("Initial")
    );
    assert_eq!(broker.documents().len(), 1);

    let updated = UiDocument {
        title: Some("Updated".to_string()),
        body: vec![UiNode::Text {
            text: "new body".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    };
    broker
        .update(&scope, "demo", &handle, updated.clone())
        .await
        .unwrap();
    assert_eq!(broker.document(&handle), Some(updated.clone()));

    let response = broker
        .wait(&scope, "demo", &handle, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert!(response.values.is_empty());

    broker
        .close(&scope, "demo", &handle, Some("done".to_string()))
        .await
        .unwrap();
    assert!(broker.document(&handle).is_none());

    let second = broker
        .show(
            &scope,
            "other",
            sample_request("other", 4, "Second"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(second.request_id, "ui-2");
    assert_eq!(second.extension, "other");
    assert_eq!(second.generation, 4);
    assert_eq!(broker.handles(), vec![second.clone()]);
    let _ = broker
        .wait(&scope, "other", &second, CancellationToken::new())
        .await
        .unwrap();

    let calls = broker.calls();
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[0], MockUiCall::Show(request));
    assert_eq!(calls[1], MockUiCall::Update(handle.clone(), updated));
    assert_eq!(calls[2], MockUiCall::Wait(handle.clone()));
    assert_eq!(
        calls[3],
        MockUiCall::Close(handle, Some("done".to_string()))
    );
    assert_eq!(
        calls[4],
        MockUiCall::Show(sample_request("other", 4, "Second"))
    );
    assert_eq!(calls[5], MockUiCall::Wait(second));
}

#[tokio::test]
async fn mock_ui_broker_scripts_responses_in_order() {
    let broker = MockUiBroker::new()
        .with_response(submitted(&[("name", "ada")]))
        .with_response(cancelled());
    let scope = root_scope();
    let first = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "One"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let second = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "Two"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(first.request_id, "ui-1");
    assert_eq!(second.request_id, "ui-2");

    let first_response = broker
        .wait(&scope, "demo", &first, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first_response.action, ExtensionUiAction::Submitted);
    assert_eq!(first_response.values["name"], serde_json::json!("ada"));
    let second_response = broker
        .wait(&scope, "demo", &second, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(second_response.action, ExtensionUiAction::Cancelled);
    assert!(second_response.values.is_empty());

    let third = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "Three"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let third_response = broker
        .wait(&scope, "demo", &third, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(third_response, submitted(&[]));
}

#[tokio::test]
async fn mock_ui_broker_supports_error_injection_and_cancellation() {
    let broker = MockUiBroker::new()
        .with_show_error("show failed")
        .with_wait_error("wait failed");
    let scope = root_scope();
    let cancelled_token = CancellationToken::new();
    cancelled_token.cancel();
    assert!(matches!(
        broker
            .show(
                &scope,
                "demo",
                sample_request("demo", 1, "Cancelled"),
                cancelled_token.clone(),
            )
            .await
            .unwrap_err(),
        ServiceError::Cancelled
    ));

    let show_error = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "One"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(show_error, ServiceError::Internal(ref message) if message.contains("show failed")),
        "unexpected error: {show_error:?}"
    );

    let handle = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "Two"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(matches!(
        broker
            .wait(&scope, "demo", &handle, cancelled_token)
            .await
            .unwrap_err(),
        ServiceError::Cancelled
    ));
    let wait_error = broker
        .wait(&scope, "demo", &handle, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        matches!(wait_error, ServiceError::Internal(ref message) if message.contains("wait failed")),
        "unexpected error: {wait_error:?}"
    );

    // Error outcomes were consumed; the next request resolves to the default.
    let next = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "Three"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(next.request_id, "ui-2");
    assert_eq!(
        broker
            .wait(&scope, "demo", &next, CancellationToken::new())
            .await
            .unwrap(),
        submitted(&[])
    );
}

#[tokio::test]
async fn mock_ui_broker_rejects_unknown_handles_and_clone_shares_state() {
    let broker = MockUiBroker::new();
    let clone = broker.clone();
    let scope = root_scope();
    let handle = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "One"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(clone.handles(), vec![handle.clone()]);
    assert_eq!(
        clone.document(&handle).unwrap().title.as_deref(),
        Some("One")
    );
    assert_eq!(clone.calls().len(), 1);

    let unknown = ExtensionUiHandle {
        request_id: "ui-99".to_string(),
        extension: "demo".to_string(),
        generation: 1,
    };
    for error in [
        broker
            .wait(&scope, "demo", &unknown, CancellationToken::new())
            .await
            .unwrap_err(),
        broker
            .update(
                &scope,
                "demo",
                &unknown,
                UiDocument {
                    title: None,
                    body: Vec::new(),
                    actions: Vec::new(),
                },
            )
            .await
            .unwrap_err(),
        broker
            .close(&scope, "demo", &unknown, None)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, ServiceError::NotFound(ref message) if message.contains("unknown ui request: ui-99")),
            "unexpected error: {error:?}"
        );
    }
}

#[tokio::test]
async fn mock_ui_broker_close_marks_handle_closed() {
    let broker = MockUiBroker::new();
    let scope = root_scope();
    let handle = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "One"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    broker
        .close(&scope, "demo", &handle, Some("done".to_string()))
        .await
        .unwrap();
    assert!(broker.handles().is_empty());
    assert!(broker.document(&handle).is_none());

    let update_error = broker
        .update(
            &scope,
            "demo",
            &handle,
            UiDocument {
                title: Some("After close".to_string()),
                body: Vec::new(),
                actions: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(update_error, ServiceError::NotFound(ref message) if message.contains("ui request is closed")),
        "unexpected error: {update_error:?}"
    );

    let wait_error = broker
        .wait(&scope, "demo", &handle, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        matches!(wait_error, ServiceError::NotFound(ref message) if message.contains("ui request is closed")),
        "unexpected error: {wait_error:?}"
    );

    let second_close = broker
        .close(&scope, "demo", &handle, None)
        .await
        .unwrap_err();
    assert!(
        matches!(second_close, ServiceError::NotFound(ref message) if message.contains("ui request is closed")),
        "unexpected error: {second_close:?}"
    );

    let next = broker
        .show(
            &scope,
            "demo",
            sample_request("demo", 1, "Two"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(next.request_id, "ui-2");
    assert_eq!(broker.handles(), vec![next]);
}

#[tokio::test]
async fn mock_ui_broker_records_resources() {
    let broker = MockUiBroker::new();
    let scope = root_scope();
    let declaration = UiResourceDeclaration {
        uri: "ui://demo/panel".to_string(),
        extension: "demo".to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: None,
        csp: UiCspPolicy {
            script_src: Vec::new(),
            connect_src: Vec::new(),
            style_src: Vec::new(),
            img_src: Vec::new(),
        },
        permissions: Vec::new(),
    };
    broker
        .declare_resource(&scope, "demo", declaration.clone())
        .await
        .unwrap();
    assert_eq!(broker.resources(), vec![declaration.clone()]);
    broker
        .withdraw_resource(&scope, "demo", "ui://demo/panel")
        .await
        .unwrap();
    assert!(broker.resources().is_empty());
    assert_eq!(
        broker.calls(),
        vec![
            MockUiCall::DeclareResource(declaration),
            MockUiCall::WithdrawResource("ui://demo/panel".to_string()),
        ]
    );
}

#[tokio::test]
async fn memory_blob_store_matches_content_addressed_semantics() {
    let store = MemoryBlobStore::new();
    let payload = b"hello blob".to_vec();
    let digest = sha256_hex(&payload);
    let stored = store.put(payload.clone()).await.unwrap();
    assert_eq!(stored.id, digest);
    assert_eq!(stored.location, format!("memory://blobs/{digest}"));
    assert_eq!(stored.bytes, payload.len());
    assert_eq!(stored.sha256.as_deref(), Some(digest.as_str()));

    let duplicate = store.put(payload.clone()).await.unwrap();
    assert_eq!(duplicate, stored);
    assert_eq!(store.len(&stored).await.unwrap(), payload.len() as u64);
    assert_eq!(store.read(&stored, 0, 5).await.unwrap(), b"hello");
    assert_eq!(store.read(&stored, 6, 100).await.unwrap(), b"blob");
    assert!(store.read(&stored, 100, 4).await.unwrap().is_empty());
    assert!(store.read(&stored, 0, 0).await.unwrap().is_empty());

    let clone = store.clone();
    assert_eq!(clone.read(&stored, 0, 100).await.unwrap(), payload);

    let mut uppercase = stored.clone();
    uppercase.id = uppercase.id.to_ascii_uppercase();
    assert_eq!(store.len(&uppercase).await.unwrap(), payload.len() as u64);
    assert_eq!(store.read(&uppercase, 0, 2).await.unwrap(), b"he");

    let empty = store.put(Vec::new()).await.unwrap();
    assert_eq!(empty.bytes, 0);
    assert_eq!(store.len(&empty).await.unwrap(), 0);
    assert!(store.read(&empty, 0, 10).await.unwrap().is_empty());

    let missing = store
        .len(&loom_core::ArtifactRef {
            id: "0".repeat(64),
            location: "missing".to_string(),
            bytes: 0,
            sha256: None,
        })
        .await
        .unwrap_err();
    assert_eq!(missing.kind, ErrorKind::NotFound);
    assert!(missing.to_string().contains("blob not found:"));

    let invalid = store
        .read(
            &loom_core::ArtifactRef {
                id: "not-a-blob".to_string(),
                location: "invalid".to_string(),
                bytes: 0,
                sha256: None,
            },
            0,
            10,
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.kind, ErrorKind::NotFound);
    assert!(invalid.to_string().contains("blob not found: not-a-blob"));
}

#[test]
fn fixture_types_are_send_sync_and_cloneable() {
    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_clone<T: Clone>() {}
    assert_send_sync::<MemorySessionStore>();
    assert_send_sync::<MemoryBlobStore>();
    assert_send_sync::<MockUiBroker>();
    assert_clone::<MemorySessionStore>();
    assert_clone::<MemoryBlobStore>();
    assert_clone::<MockUiBroker>();

    let shared = MemoryBlobStore::default();
    let _ = Arc::new(shared);
}
