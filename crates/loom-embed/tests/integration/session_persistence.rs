//! Integration tests for composable `SessionPersistenceMode` and
//! `AsyncFileSessionStore` wiring in `loom-embed` (without `loom-coding-agent`).

use std::sync::Arc;

use loom_core::{AgentEndReason, Message, ModelEvent};
use loom_embed::{
    DEFAULT_WRITER_QUEUE_CAPACITY, EmbeddingBuilder, FileSessionStore, MemoryApiKeyStore,
    ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig, SessionPersistenceMode,
    SessionStore,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "embed-model",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

fn response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn base_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    }
}

fn memory_keys() -> Arc<MemoryApiKeyStore> {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    keys
}

fn file_builder(workspace: &std::path::Path, text: &'static str) -> EmbeddingBuilder {
    EmbeddingBuilder::new(workspace)
        .with_state_dir_name(".host-state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![response(text)])))
        .without_extensions()
}

#[tokio::test]
async fn async_session_store_mode_persists_resumes_and_flushes_on_close() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let default_builder = file_builder(&workspace, "first");
    assert_eq!(
        default_builder.session_persistence(),
        SessionPersistenceMode::Sync
    );

    let enabled_builder = default_builder.clone().with_async_session_store(true);
    assert_eq!(
        enabled_builder.session_persistence(),
        SessionPersistenceMode::Async {
            queue_capacity: DEFAULT_WRITER_QUEUE_CAPACITY,
        }
    );

    let builder = file_builder(&workspace, "async reply").with_async_file_session_store_capacity(8);
    assert_eq!(
        builder.session_persistence(),
        SessionPersistenceMode::Async { queue_capacity: 8 }
    );

    let mut session = builder.build_session().expect("async embedded session");
    let session_id = session.session_id().to_string();
    let reason = session
        .run_prompt("hello async")
        .await
        .expect("async session turn");
    assert_eq!(reason, AgentEndReason::Completed);

    // shutdown_async flushes pending async writes while keeping the store usable.
    session.shutdown_async().await;
    let sessions_dir = workspace.join(".host-state/sessions");
    let disk_store = FileSessionStore::new(&sessions_dir);
    let after_flush = disk_store
        .load(&session_id)
        .expect("flushed session readable from disk");
    assert!(!after_flush.entries.is_empty());

    // close drains and shuts down the builder-owned async store cleanly.
    session.close().await;

    let mut resumed = file_builder(&workspace, "resumed reply")
        .with_async_session_store(true)
        .resume_session(&session_id)
        .expect("resume async session");
    let resume_reason = resumed
        .run_prompt("follow up")
        .await
        .expect("resumed async turn");
    assert_eq!(resume_reason, AgentEndReason::Completed);
    resumed.close().await;

    let reloaded = disk_store
        .load(&session_id)
        .expect("resumed session readable after close");
    assert!(reloaded.entries.len() > after_flush.entries.len());
}

#[tokio::test]
async fn sync_session_store_mode_persists_synchronously_without_close() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let builder = file_builder(&workspace, "sync reply")
        .with_async_session_store(true)
        .with_async_session_store(false);
    assert_eq!(builder.session_persistence(), SessionPersistenceMode::Sync);

    let mut session = builder.build_session().expect("sync embedded session");
    let session_id = session.session_id().to_string();
    let reason = session
        .run_prompt("hello sync")
        .await
        .expect("sync session turn");
    assert_eq!(reason, AgentEndReason::Completed);

    // With sync persistence enabled, disk reads succeed immediately before close().
    let disk_store = FileSessionStore::new(workspace.join(".host-state/sessions"));
    let loaded = disk_store
        .load(&session_id)
        .expect("sync session immediately readable on disk");
    assert!(!loaded.entries.is_empty());
    drop(session);
}

#[tokio::test]
async fn custom_session_store_takes_precedence_over_async_persistence_mode() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let custom_store = Arc::new(MemorySessionStore::new());
    let builder = file_builder(&workspace, "custom reply")
        .with_async_file_session_store_capacity(4)
        .with_session_store(custom_store.clone());

    let mut session = builder.build_session().expect("custom store session");
    let session_id = session.session_id().to_string();
    let reason = session
        .run_prompt("hello custom")
        .await
        .expect("custom store turn");
    assert_eq!(reason, AgentEndReason::Completed);
    session.close().await;

    assert!(
        !custom_store
            .entries(&session_id)
            .expect("custom store entries")
            .is_empty()
    );
    assert!(
        !workspace.join(".host-state/sessions").exists(),
        "custom SessionStore must bypass file/async-file store creation"
    );
}

#[tokio::test]
async fn in_memory_builder_ignores_async_file_store_option() {
    let store = Arc::new(MemorySessionStore::new());
    let builder = EmbeddingBuilder::in_memory()
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(store.clone())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![response("mem ok")])))
        .with_async_session_store(true);

    let mut session = builder.build_session().expect("in-memory session");
    let session_id = session.session_id().to_string();
    let reason = session.run_prompt("hi").await.expect("in-memory turn");
    assert_eq!(reason, AgentEndReason::Completed);
    session.close().await;

    assert!(!store.entries(&session_id).unwrap().is_empty());
}

#[cfg(feature = "app-server")]
#[tokio::test]
async fn serve_app_server_async_shares_async_store_and_flushes_on_eof() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let builder =
        file_builder(&workspace, "served reply").with_async_file_session_store_capacity(8);

    // ServerConfig and backend factory created via build_app_server_async share
    // the exact same underlying store (RuntimeSession wraps its store in
    // LeasedSessionStore, so verify read-after-write visibility across both).
    let (server_config, factory) = builder
        .build_app_server_async()
        .expect("build_app_server_async");
    let config_store = server_config.store.expect("server store");
    let backend = factory(loom_embed::BackendRequest::default())
        .await
        .expect("backend");
    let created_id = backend.session_id();
    let backend_store = backend.store();
    backend_store
        .append(
            &created_id,
            loom_session::EntryKind::Custom {
                namespace: Some("host".to_string()),
                data: serde_json::json!({ "marker": "shared-store" }),
            },
        )
        .expect("append through backend store");
    let seen = config_store
        .load(&created_id)
        .expect("config store sees backend session");
    assert!(
        seen.entries.iter().any(|entry| matches!(
            &entry.kind,
            loom_session::EntryKind::Custom { namespace, data }
                if namespace.as_deref() == Some("host")
                    && data.get("marker").and_then(|v| v.as_str()) == Some("shared-store")
        )),
        "app-server config and backend must share one AsyncFileSessionStore"
    );
    drop(backend_store);
    drop(backend);
    drop(factory);
    drop(config_store);

    // Full serve_app_server_async lifecycle flushes queued Process-durability writes on EOF.
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server_task = tokio::spawn(async move {
        builder
            .serve_app_server_async(server_read, server_write)
            .await
    });

    let (client, events) = loom_app_client::connect_stream(
        client_io,
        loom_app_client::ClientConfig::new("test-host", "1.0.0"),
    )
    .await
    .expect("connect client");
    client.initialize().await.expect("initialize");
    let created = client.session_create(None).await.expect("create session");
    let session_id = created.session_id.clone();
    client
        .session_set_name(&session_id, "async-served")
        .await
        .expect("set session name");
    drop(client);
    drop(events);

    server_task
        .await
        .expect("server task join")
        .expect("serve_app_server_async exit");

    let disk_store = FileSessionStore::new(workspace.join(".host-state/sessions"));
    let loaded = disk_store
        .load(&session_id)
        .expect("served session flushed on shutdown");
    assert!(
        loaded.entries.iter().any(|entry| {
            matches!(
                &entry.kind,
                loom_session::EntryKind::SessionMetadata { key, value, .. }
                    if key == "name" && value.as_str() == Some("async-served")
            )
        }),
        "expected flushed session name entry: {:?}",
        loaded.entries
    );
}
