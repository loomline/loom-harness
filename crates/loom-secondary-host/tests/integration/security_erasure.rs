//! Secondary-host verification for Tier 4 security erasure without
//! `loom-coding-agent`.

use std::sync::Arc;

use loom_artifacts::{BlobStore, ContextHandleRef, read_artifact_page};
use loom_core::{CancellationToken, ErrorKind, Message, ModelEvent, ToolContext};
use loom_runtime::{
    ContextToolsConfig, EnvKeys, EpochSwitchReason, ProviderModelConfig, ProviderSettings,
    RuntimeConfig, RuntimeHooks, RuntimeSession, SecurityErasureRequest, SessionOptions,
    SessionPaths, no_env, resolve_model, try_build_catalog_with_base,
};
use loom_session::{EntryKind, REDACTED_CONTENT_PLACEHOLDER};
use loom_subagent::{ScopedBlobStore, ScopedHandlePolicy};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

#[tokio::test]
async fn secondary_host_performs_security_erasure_and_enforces_scoped_blob_erase() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "mock".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("MOCK_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "secondary-model".to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                supports_images: None,
                reasoning: None,
                prompt_caching: None,
                supports_tool_call: None,
                pricing: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    config.model = Some("secondary-model".to_string());
    config.permission_mode = Some("bypass".to_string());

    let catalog =
        try_build_catalog_with_base(&config, loom_providers::ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("SEC_M", "SEC_P", "SEC_U"),
        "secondary-model",
        &no_env,
    )
    .unwrap();

    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("noted"))],
        vec![ModelEvent::Message(Message::assistant_text("after purge"))],
    ]));

    let mut session = RuntimeSession::new(
        SessionPaths::new(&workspace, ".secondary-state"),
        config,
        resolved,
        Some(provider),
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(blobs.clone()),
        RuntimeHooks::new().with_context_tools(ContextToolsConfig::enabled()),
    )
    .unwrap();

    let secret_blob = blobs
        .put(b"SECONDARY_HOST_SECRET_BLOB".to_vec())
        .await
        .unwrap();
    session
        .run_turn(
            "remember SECONDARY_HOST_SECRET_TEXT",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();

    let loaded = session.load_session().unwrap();
    let user_entry_id = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message }
                if serde_json::to_string(message)
                    .unwrap()
                    .contains("SECONDARY_HOST_SECRET_TEXT") =>
            {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .expect("user message entry persisted");

    let report = session
        .erase_for_security(
            SecurityErasureRequest::new("secondary host policy purge")
                .with_blob_id(&secret_blob.id)
                .unwrap()
                .with_entry_id(&user_entry_id),
        )
        .await
        .unwrap();
    assert_eq!(report.erased_blob_ids, vec![secret_blob.id.clone()]);
    assert_eq!(report.erased_entry_ids, vec![user_entry_id.clone()]);

    assert_eq!(
        read_artifact_page(blobs.as_ref(), &secret_blob.id, 0, 1024)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    let projected = serde_json::to_string(&session.project().unwrap()).unwrap();
    assert!(!projected.contains("SECONDARY_HOST_SECRET_TEXT"));
    assert!(projected.contains(REDACTED_CONTENT_PLACEHOLDER));

    let context_read = session
        .tools()
        .iter()
        .find(|t| t.name() == "context_read")
        .cloned()
        .expect("context_read registered");
    let read_blob = context_read
        .execute(
            json!({"handle": format!("blob:{}", secret_blob.id)}),
            ToolContext::default(),
        )
        .await;
    assert!(read_blob.is_error);
    assert_eq!(read_blob.error_kind_of(), Some(ErrorKind::NotFound));

    session
        .run_turn("next turn", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        session.last_context_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::SecurityErasure)
    );

    // ScopedBlobStore enforces handle allowlist on erase() fail-closed.
    let parent_only = blobs.put(b"PARENT_ONLY_SECRET".to_vec()).await.unwrap();
    let granted = blobs.put(b"CHILD_GRANTED_BLOB".to_vec()).await.unwrap();
    let policy = ScopedHandlePolicy::new();
    policy.allow_handle(ContextHandleRef::Blob(granted.id.clone()));
    let scoped = ScopedBlobStore::new(blobs.clone(), policy);

    let denied = scoped.erase(&parent_only.id).await.unwrap_err();
    assert_eq!(denied.kind, ErrorKind::Permission);
    assert_eq!(
        blobs.read(&parent_only, 0, 64).await.unwrap(),
        b"PARENT_ONLY_SECRET"
    );

    assert!(scoped.erase(&granted.id).await.unwrap());
    assert_eq!(
        blobs.read(&granted, 0, 64).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
}
