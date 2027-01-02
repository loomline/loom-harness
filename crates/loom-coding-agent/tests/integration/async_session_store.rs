//! Integration tests verifying `loom-coding-agent` app-server wiring uses a
//! shared `AsyncFileSessionStore` by default, honors injected custom stores,
//! and flushes cleanly on shutdown.

use std::sync::Arc;

use loom_coding_agent::config::{Config, workspace_layout_for};
use loom_coding_agent::frontend::app_server::app_server_components_with_contributors;
use loom_coding_agent::session::{SessionOptions, sessions_dir};
use loom_providers::MemoryApiKeyStore;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::tempdir;

fn test_config() -> Config {
    toml::from_str(
        r#"
model = "test-model"
provider = "openai"
permission_mode = "bypass"

[models.test-model]
provider = "openai"
"#,
    )
    .expect("valid config")
}

fn isolated_options(config_dir: &std::path::Path) -> SessionOptions {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "test-key");
    SessionOptions::new()
        .with_config_dir(config_dir)
        .with_api_key_store(keys)
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions()
}

#[tokio::test]
async fn app_server_components_share_default_async_store_and_flush_on_shutdown() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let (server_config, factory) = app_server_components_with_contributors(
        workspace.clone(),
        test_config(),
        isolated_options(&config_dir),
    );
    let config_store = server_config.store.clone().expect("server store");

    let backend = factory(loom_app_server::BackendRequest::default())
        .await
        .expect("create backend");
    let created_id = backend.session_id();
    let backend_store = backend.store();
    backend_store
        .append(
            &created_id,
            EntryKind::Custom {
                namespace: Some("coding-test".to_string()),
                data: serde_json::json!({ "marker": "shared-async-store" }),
            },
        )
        .expect("append through backend store");
    let seen = config_store
        .load(&created_id)
        .expect("config store sees backend session");
    assert!(
        seen.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Custom { namespace, data }
                if namespace.as_deref() == Some("coding-test")
                    && data.get("marker").and_then(|v| v.as_str()) == Some("shared-async-store")
        )),
        "server config and session backend must share one AsyncFileSessionStore"
    );
    drop(backend);

    // Run a real app-server lifecycle (create + rename + disconnect) and verify
    // the persisted Process-durability session name is flushed and readable.
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server = tokio::spawn(async move {
        loom_app_server::serve_async(server_read, server_write, server_config, factory).await
    });

    let (client, events) = loom_app_client::connect_stream(
        client_io,
        loom_app_client::ClientConfig::new("coding-test", "1.0.0"),
    )
    .await
    .expect("connect");
    client.initialize().await.expect("initialize");
    let created = client.session_create(None).await.expect("session/create");
    let session_id = created.session_id.clone();
    client
        .session_set_name(&session_id, "persisted-async")
        .await
        .expect("session/set_name");
    drop(client);
    drop(events);
    drop(backend_store);
    drop(config_store);

    server.await.expect("server join").expect("serve_async ok");

    let expected_sessions_dir = workspace_layout_for(&workspace, Some(&config_dir))
        .state_dir()
        .join("sessions");
    let disk_store = FileSessionStore::new(expected_sessions_dir);
    let loaded = disk_store
        .load(&session_id)
        .expect("session flushed to disk after server exit");
    assert!(
        loaded.entries.iter().any(|entry| {
            matches!(
                &entry.kind,
                EntryKind::SessionMetadata { key, value, .. }
                    if key == "name" && value.as_str() == Some("persisted-async")
            )
        }),
        "expected persisted session name entry: {:?}",
        loaded.entries
    );
}

#[tokio::test]
async fn app_server_components_honor_injected_custom_session_store() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let custom_store = Arc::new(MemorySessionStore::new());
    let options = isolated_options(&config_dir).with_session_store(custom_store.clone());

    let (server_config, factory) =
        app_server_components_with_contributors(workspace.clone(), test_config(), options);
    let config_store = server_config.store.expect("server store");
    let backend = factory(loom_app_server::BackendRequest::default())
        .await
        .expect("create backend");
    let created_id = backend.session_id();
    let custom_trait: Arc<dyn SessionStore> = custom_store.clone();
    assert!(Arc::ptr_eq(&config_store, &custom_trait));
    assert!(
        !custom_store
            .entries(&created_id)
            .expect("custom store tracks backend session")
            .is_empty()
            || custom_store.load(&created_id).is_ok()
    );
    let expected_sessions_dir = workspace_layout_for(&workspace, Some(&config_dir))
        .state_dir()
        .join("sessions");
    assert!(
        !sessions_dir(&workspace).exists() && !expected_sessions_dir.exists(),
        "injected custom store must bypass creating files in sessions_dir"
    );
}
