use crate::session_support;
use std::fs;
use std::sync::Arc;

use crate::session_support::{TestTool, bypass_config};
use loom_artifacts::{
    BlobStore, ContextHandleRef, FileBlobStore, extract_context_handle_refs, read_artifact_page,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Message, ModelEvent,
    Role, ToolContext,
};
use loom_resources::{BoundedSkillLoadCache, SkillCacheKey, SkillLoadCache};
use loom_runtime::{
    ContextToolsConfig, EpochSwitchReason, RuntimeHooks, RuntimeSession, SecurityErasureRequest,
    SessionOptions, SessionPaths,
};
use loom_session::{
    EntryKind, FileSessionStore, HistorySearchOptions, REDACTED_CONTENT_PLACEHOLDER, SessionStore,
    search_session_history,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

fn tool_call_turn(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::new(
        Role::Assistant,
        vec![ContentBlock::tool_call(call_id, name, args)],
    ))]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            ContentBlock::ToolResult { content, .. } => Some(blocks_text(content)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn blob_security_erasure_removes_artifact_survives_reopen_and_bumps_epoch() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    let sessions_dir = dir.path().join("sessions");
    let blobs_dir = dir.path().join("blobs");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let session_store = Arc::new(FileSessionStore::new(&sessions_dir));
    let blob_store = Arc::new(FileBlobStore::for_dir(&blobs_dir));
    let skill_cache = Arc::new(BoundedSkillLoadCache::new());
    skill_cache.record(SkillCacheKey::new("demo", "0".repeat(64), 0, 24_000));

    let secret_payload = format!("SECRET_SPILL_TOKEN_42 {}", "x".repeat(300));
    let mut config = bypass_config("mock-model");
    config.output_budget_chars = Some(120);

    let env = session_support::TestEnv::new();
    let resolved = env.resolved(&config, "mock-model");

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("call-spill", "dump_secret", json!({})),
        assistant_text("spilled"),
        assistant_text("post-erasure turn"),
    ]));
    let paths = SessionPaths::new(&workspace, ".state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(session_store.clone())
        .with_blob_store(blob_store.clone())
        .with_api_key_store(env.api_keys.clone());
    let hooks = RuntimeHooks::new()
        .with_base_tools([Arc::new(
            TestTool::new("dump_secret")
                .read_only()
                .result(secret_payload),
        ) as Arc<dyn loom_core::Tool>])
        .with_context_tools(ContextToolsConfig::enabled())
        .with_skill_load_cache(skill_cache.clone());

    let mut session =
        RuntimeSession::new(paths, config, resolved, Some(provider), options, hooks).unwrap();

    let mut spill_output = String::new();
    let reason = session
        .run_turn("dump secret", CancellationToken::new(), &mut |event| {
            if let AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } = event
                && tool_name == "dump_secret"
            {
                spill_output = blocks_text(&result.content);
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let handles = extract_context_handle_refs(&spill_output);
    let blob_id = handles
        .iter()
        .find_map(|h| match h {
            ContextHandleRef::Blob(id) => Some(id.clone()),
            _ => None,
        })
        .expect("spilled output must contain a blob:<sha256> handle");
    let blob_handle = format!("blob:{blob_id}");

    // Before erasure: context_read(blob:...) succeeds and returns the full secret.
    let context_read = session
        .tools()
        .iter()
        .find(|t| t.name() == "context_read")
        .cloned()
        .expect("context_read registered");
    let before_read = context_read
        .execute(json!({"handle": blob_handle}), ToolContext::default())
        .await;
    assert!(!before_read.is_error);
    assert!(blocks_text(&before_read.content).contains("SECRET_SPILL_TOKEN_42"));
    assert_eq!(skill_cache.len(), 1);
    let epoch_before = session.context_epoch();

    // Perform Tier 4 security erasure of the blob handle.
    let report = session
        .erase_for_security(
            SecurityErasureRequest::new("sensitive spill purge")
                .with_handle_str(&blob_handle)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(report.reason, "sensitive spill purge");
    assert_eq!(report.erased_blob_ids, vec![blob_id.clone()]);
    assert!(report.missing_blob_ids.is_empty());
    assert!(report.context_epoch > epoch_before);
    assert_eq!(
        skill_cache.len(),
        0,
        "security erasure must clear SkillLoadCache"
    );

    // After erasure: context_read(blob:...) and BlobStore::read fail closed with NotFound.
    let after_read = context_read
        .execute(json!({"handle": blob_handle}), ToolContext::default())
        .await;
    assert!(after_read.is_error);
    assert_eq!(after_read.error_kind_of(), Some(ErrorKind::NotFound));

    // Reopened FileBlobStore confirms durable deletion on disk.
    let reopened_blobs = FileBlobStore::for_dir(&blobs_dir);
    assert_eq!(
        read_artifact_page(&reopened_blobs, &blob_id, 0, 1024)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );

    // Next turn observes EpochSwitchReason::SecurityErasure in ContextReport.
    session
        .run_turn("follow up", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let report_after = session
        .last_context_report()
        .expect("context report emitted on post-erasure turn");
    assert_eq!(
        report_after.epoch_switch_reason,
        Some(EpochSwitchReason::SecurityErasure)
    );
    assert_eq!(report_after.context_epoch, report.context_epoch);

    // Reopened FileSessionStore retains the durable SecurityErasure audit entry.
    let reopened_sessions = FileSessionStore::new(&sessions_dir);
    let loaded = reopened_sessions.load(session.session_id()).unwrap();
    let audit = loaded
        .get(&report.audit_entry_id)
        .expect("audit entry persisted");
    assert!(matches!(
        audit.kind,
        EntryKind::SecurityErasure {
            ref reason,
            ref erased_blob_ids,
            ..
        } if reason == "sensitive spill purge" && erased_blob_ids == &vec![blob_id]
    ));
}

#[tokio::test]
async fn entry_security_erasure_purges_disk_jsonl_preserves_tool_pairing_and_bumps_epoch() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    let sessions_dir = dir.path().join("sessions");
    let blobs_dir = dir.path().join("blobs");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let session_store = Arc::new(FileSessionStore::new(&sessions_dir));
    let blob_store = Arc::new(FileBlobStore::for_dir(&blobs_dir));
    let config = bypass_config("mock-model");
    let env = session_support::TestEnv::new();
    let resolved = env.resolved(&config, "mock-model");

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_turn("call-cred", "fetch_cred", json!({})),
        assistant_text("fetched"),
        assistant_text("still working after erasure"),
    ]));
    let paths = SessionPaths::new(&workspace, ".state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(session_store.clone())
        .with_blob_store(blob_store.clone())
        .with_api_key_store(env.api_keys.clone());
    let hooks = RuntimeHooks::new()
        .with_base_tools([Arc::new(
            TestTool::new("fetch_cred")
                .read_only()
                .result("DB_PASSWORD=SUPER_SECRET_CRED_888"),
        ) as Arc<dyn loom_core::Tool>])
        .with_context_tools(ContextToolsConfig::enabled());

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider.clone()),
        options,
        hooks,
    )
    .unwrap();

    session
        .run_turn("get credential", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    let loaded_before = session.load_session().unwrap();
    let tool_entry_id = loaded_before
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::Tool => Some(entry.id.clone()),
            _ => None,
        })
        .expect("tool result entry must be persisted");

    // Verify secret is initially visible in project(), context_read(entry:...), and context_search.
    assert!(
        serde_json::to_string(&session.project().unwrap())
            .unwrap()
            .contains("SUPER_SECRET_CRED_888")
    );
    let context_read = session
        .tools()
        .iter()
        .find(|t| t.name() == "context_read")
        .cloned()
        .expect("context_read registered");
    let entry_handle = format!("entry:{tool_entry_id}");
    let read_before = context_read
        .execute(json!({"handle": entry_handle}), ToolContext::default())
        .await;
    assert!(!read_before.is_error);
    assert!(blocks_text(&read_before.content).contains("SUPER_SECRET_CRED_888"));
    assert_eq!(
        search_session_history(
            &loaded_before,
            &HistorySearchOptions::new("SUPER_SECRET_CRED_888")
        )
        .unwrap()
        .len(),
        1
    );

    let epoch_before = session.context_epoch();
    let report = session
        .erase_for_security(
            SecurityErasureRequest::new("credential exposure remediation")
                .with_entry_id(&tool_entry_id),
        )
        .await
        .unwrap();
    assert_eq!(report.erased_entry_ids, vec![tool_entry_id.clone()]);
    assert!(report.context_epoch > epoch_before);

    // Erased content is gone from project(), context_read(entry:...), context_search, and disk JSONL.
    let projected_after = serde_json::to_string(&session.project().unwrap()).unwrap();
    assert!(!projected_after.contains("SUPER_SECRET_CRED_888"));
    assert!(projected_after.contains(REDACTED_CONTENT_PLACEHOLDER));

    let read_after = context_read
        .execute(json!({"handle": entry_handle}), ToolContext::default())
        .await;
    assert!(!read_after.is_error);
    assert!(!blocks_text(&read_after.content).contains("SUPER_SECRET_CRED_888"));
    assert!(blocks_text(&read_after.content).contains(REDACTED_CONTENT_PLACEHOLDER));

    let loaded_after = session.load_session().unwrap();
    assert!(
        search_session_history(
            &loaded_after,
            &HistorySearchOptions::new("SUPER_SECRET_CRED_888")
        )
        .unwrap()
        .is_empty()
    );

    let raw_jsonl = fs::read_to_string(session_store.session_path(session.session_id())).unwrap();
    assert!(
        !raw_jsonl.contains("SUPER_SECRET_CRED_888"),
        "raw JSONL on disk must not retain erased secret"
    );
    assert!(raw_jsonl.contains("credential exposure remediation"));

    // Next model turn receives valid paired tool_call/tool_result with zero secret & SecurityErasure epoch.
    session
        .run_turn("continue safely", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let last_report = session.last_context_report().unwrap();
    assert_eq!(
        last_report.epoch_switch_reason,
        Some(EpochSwitchReason::SecurityErasure)
    );
    let last_req = provider.requests().last().unwrap().clone();
    let last_req_json = serde_json::to_string(&last_req.messages).unwrap();
    assert!(!last_req_json.contains("SUPER_SECRET_CRED_888"));
    let paired_tool_result = last_req
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                synthetic,
                ..
            } if tool_call_id == "call-cred" => Some((blocks_text(content), *synthetic)),
            _ => None,
        })
        .expect("paired tool_result must remain present");
    assert_eq!(paired_tool_result.0, REDACTED_CONTENT_PLACEHOLDER);
    assert!(!paired_tool_result.1);

    // Reopen from disk via fresh FileSessionStore to verify durable integrity.
    let reopened = FileSessionStore::new(&sessions_dir)
        .load(session.session_id())
        .unwrap();
    assert!(
        !serde_json::to_string(&reopened.project().unwrap())
            .unwrap()
            .contains("SUPER_SECRET_CRED_888")
    );
}

#[tokio::test]
async fn security_erasure_fails_closed_without_mutating_blobs_on_invalid_request() {
    let env = session_support::TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = env.start(
        bypass_config("mock-model"),
        "mock-model",
        Some(provider),
        RuntimeHooks::new(),
    );

    let stored = env
        .blob
        .put(b"MUST_SURVIVE_VALIDATION_ERROR".to_vec())
        .await
        .unwrap();

    // Empty reason rejected fail-closed.
    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("   ")
                .with_blob_id(&stored.id)
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    // Empty targets rejected fail-closed.
    let err = session
        .erase_for_security(SecurityErasureRequest::new("valid reason"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    // Unknown entry alongside a valid blob fails closed BEFORE deleting the blob.
    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("valid reason")
                .with_blob_id(&stored.id)
                .unwrap()
                .with_entry_id("nonexistent-entry"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);

    // Blob must still be intact because pre-validation failed before mutation.
    let intact = env.blob.read(&stored, 0, 1024).await.unwrap();
    assert_eq!(intact, b"MUST_SURVIVE_VALIDATION_ERROR");
}

#[tokio::test]
async fn security_erasure_rejects_fenced_writer_and_unsupported_store_before_deleting_blobs() {
    // Part A: Fenced writer lease fails closed with WriterFenced before deleting blob on disk.
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("cfg");
    let sessions_dir = dir.path().join("sessions");
    let blobs_dir = dir.path().join("blobs");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let session_store = Arc::new(FileSessionStore::new(&sessions_dir));
    let blob_store = Arc::new(FileBlobStore::for_dir(&blobs_dir));
    let config = bypass_config("mock-model");
    let env = session_support::TestEnv::new();
    let resolved = env.resolved(&config, "mock-model");

    let mut session = RuntimeSession::new(
        SessionPaths::new(&workspace, ".state").with_config_dir(&config_dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(session_store.clone())
            .with_blob_store(blob_store.clone())
            .with_api_key_store(env.api_keys.clone()),
        RuntimeHooks::new(),
    )
    .unwrap();

    let stored = blob_store
        .put(b"MUST_SURVIVE_FENCED_WRITER".to_vec())
        .await
        .unwrap();

    // Another writer takes over the session lease, fencing `session`.
    let _takeover = session_store.takeover_writer(session.session_id()).unwrap();

    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("fenced erasure")
                .with_blob_id(&stored.id)
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.kind,
        ErrorKind::Conflict,
        "fenced session must fail closed with Conflict(writer_fenced): {err}"
    );
    assert_eq!(
        err.details.as_ref().and_then(|d| d["code"].as_str()),
        Some("writer_fenced")
    );
    assert_eq!(
        blob_store.read(&stored, 0, 1024).await.unwrap(),
        b"MUST_SURVIVE_FENCED_WRITER",
        "blob must remain intact when writer lease is fenced"
    );

    // Part B: Custom SessionStore that does not support erasure fails closed before deleting blob.
    struct NoEraseSessionStore {
        inner: Arc<loom_testing::MemorySessionStore>,
    }
    impl SessionStore for NoEraseSessionStore {
        fn create(&self) -> Result<loom_session::Session, loom_core::LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<loom_session::Session, loom_core::LoomError> {
            self.inner.load(id)
        }
        fn list(&self) -> Result<Vec<loom_session::SessionSummary>, loom_core::LoomError> {
            self.inner.list()
        }
        fn append(
            &self,
            id: &str,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, loom_core::LoomError> {
            self.inner.append(id, kind)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, loom_core::LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(
            &self,
            id: &str,
            leaf: &loom_session::EntryId,
        ) -> Result<(), loom_core::LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(
            &self,
            id: &str,
            entry_id: &loom_session::EntryId,
        ) -> Result<loom_session::Session, loom_core::LoomError> {
            self.inner.fork(id, entry_id)
        }
    }

    let custom_store = Arc::new(NoEraseSessionStore {
        inner: Arc::new(loom_testing::MemorySessionStore::new()),
    });
    let mem_blobs = Arc::new(loom_testing::MemoryBlobStore::new());
    let blob2 = mem_blobs
        .put(b"MUST_SURVIVE_UNSUPPORTED_STORE".to_vec())
        .await
        .unwrap();
    let cfg2 = bypass_config("mock-model");
    let resolved2 = env.resolved(&cfg2, "mock-model");
    let mut session2 = RuntimeSession::new(
        env.paths(),
        cfg2,
        resolved2,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(custom_store)
            .with_blob_store(mem_blobs.clone())
            .with_api_key_store(env.api_keys.clone()),
        RuntimeHooks::new(),
    )
    .unwrap();

    let err = session2
        .erase_for_security(
            SecurityErasureRequest::new("unsupported store erasure")
                .with_blob_id(&blob2.id)
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Session);
    assert_eq!(
        mem_blobs.read(&blob2, 0, 1024).await.unwrap(),
        b"MUST_SURVIVE_UNSUPPORTED_STORE",
        "blob must remain intact when SessionStore does not support erasure"
    );
}

#[tokio::test]
async fn security_erasure_records_partial_audit_and_bumps_epoch_when_second_blob_fails() {
    use async_trait::async_trait;

    struct FailSecondEraseBlobStore {
        inner: Arc<loom_testing::MemoryBlobStore>,
        fail_id: String,
    }
    #[async_trait]
    impl BlobStore for FailSecondEraseBlobStore {
        async fn put(
            &self,
            bytes: Vec<u8>,
        ) -> Result<loom_core::ArtifactRef, loom_core::LoomError> {
            self.inner.put(bytes).await
        }
        async fn len(
            &self,
            artifact: &loom_core::ArtifactRef,
        ) -> Result<u64, loom_core::LoomError> {
            self.inner.len(artifact).await
        }
        async fn read(
            &self,
            artifact: &loom_core::ArtifactRef,
            offset: usize,
            limit: usize,
        ) -> Result<Vec<u8>, loom_core::LoomError> {
            self.inner.read(artifact, offset, limit).await
        }
        async fn erase(&self, id: &str) -> Result<bool, loom_core::LoomError> {
            if id.eq_ignore_ascii_case(&self.fail_id) {
                return Err(loom_core::LoomError::session(
                    "simulated I/O error on blob2",
                ));
            }
            self.inner.erase(id).await
        }
    }

    let env = session_support::TestEnv::new();
    let backing = Arc::new(loom_testing::MemoryBlobStore::new());
    let b1 = backing.put(b"FIRST_SECRET_BLOB".to_vec()).await.unwrap();
    let b2 = backing.put(b"SECOND_FAILING_BLOB".to_vec()).await.unwrap();
    let flaky_blobs = Arc::new(FailSecondEraseBlobStore {
        inner: backing.clone(),
        fail_id: b2.id.clone(),
    });
    let skill_cache = Arc::new(BoundedSkillLoadCache::new());
    skill_cache.record(SkillCacheKey::new("s", "1".repeat(64), 0, 24_000));

    let cfg = bypass_config("mock-model");
    let resolved = env.resolved(&cfg, "mock-model");
    let mut session = RuntimeSession::new(
        env.paths(),
        cfg,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]))),
        SessionOptions::new()
            .with_session_store(env.store.clone())
            .with_blob_store(flaky_blobs)
            .with_api_key_store(env.api_keys.clone()),
        RuntimeHooks::new().with_skill_load_cache(skill_cache.clone()),
    )
    .unwrap();
    let epoch_before = session.context_epoch();

    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("multi-blob purge")
                .with_blob_id(&b1.id)
                .unwrap()
                .with_blob_id(&b2.id)
                .unwrap(),
        )
        .await
        .unwrap_err();
    let details = err.details.as_ref().expect("partial erasure details");
    assert_eq!(details["erased_blob_ids"], json!([b1.id]));
    assert_eq!(details["failed_blob_ids"], json!([b2.id]));
    assert_eq!(
        skill_cache.len(),
        0,
        "SkillLoadCache must be cleared on partial blob erasure"
    );
    assert!(
        session.context_epoch() > epoch_before,
        "ContextEpoch must bump on partial blob erasure"
    );

    // Partial audit entry must be persisted for b1.
    let loaded = session.load_session().unwrap();
    assert!(loaded.entries.iter().any(|e| matches!(
        &e.kind,
        EntryKind::SecurityErasure {
            reason,
            erased_blob_ids,
            ..
        } if reason == "multi-blob purge" && erased_blob_ids == &vec![b1.id.clone()]
    )));

    session
        .run_turn("next turn", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        session.last_context_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::SecurityErasure)
    );
}

#[tokio::test]
async fn security_erasure_still_bumps_epoch_when_rebuild_hook_rejects_commit() {
    use loom_runtime::session::{RebuildHook, RebuildView};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct RejectNextRebuildHook {
        reject: Arc<AtomicBool>,
    }
    impl RebuildHook for RejectNextRebuildHook {
        fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), loom_core::LoomError> {
            if self.reject.swap(false, Ordering::SeqCst) {
                return Err(loom_core::LoomError::config("simulated rebuild rejection"));
            }
            Ok(())
        }
    }

    let env = session_support::TestEnv::new();
    let reject = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("first"),
        assistant_text("second"),
    ]));
    let mut session = env.start(
        bypass_config("mock-model"),
        "mock-model",
        Some(provider),
        RuntimeHooks::new().with_rebuild_hook(Arc::new(RejectNextRebuildHook {
            reject: Arc::clone(&reject),
        })),
    );
    session
        .run_turn(
            "hello SECRET_REBUILD_TEST",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let entry_id = session
        .load_session()
        .unwrap()
        .entries
        .iter()
        .find_map(|e| match &e.kind {
            EntryKind::Message { message }
                if serde_json::to_string(message)
                    .unwrap()
                    .contains("SECRET_REBUILD_TEST") =>
            {
                Some(e.id.clone())
            }
            _ => None,
        })
        .unwrap();

    let epoch_before = session.context_epoch();
    reject.store(true, Ordering::SeqCst);
    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("erase with rebuild failure").with_entry_id(&entry_id),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(
        session.context_epoch() > epoch_before,
        "ContextEpoch must still bump to SecurityErasure even when rebuild fails"
    );

    session
        .run_turn(
            "after failed rebuild",
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(
        session.last_context_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::SecurityErasure)
    );
}

#[cfg(feature = "tasks")]
#[tokio::test]
async fn security_erasure_rejects_busy_session_without_mutating_blobs_or_entries() {
    use futures::future::BoxFuture;
    use loom_core::LoomError;
    use loom_tasks::{
        LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskCancelReason, TaskExit,
        TaskOutcome, TaskOutputSink, TaskRegistry, TaskSpec,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct PendingRunningTask {
        stopped: Arc<AtomicBool>,
        done: Arc<tokio::sync::Notify>,
    }
    impl RunningTask for PendingRunningTask {
        fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
            let stopped = Arc::clone(&self.stopped);
            let done = Arc::clone(&self.done);
            Box::pin(async move {
                done.notified().await;
                if stopped.load(Ordering::SeqCst) {
                    Ok(TaskOutcome::Cancelled(TaskCancelReason::Requested))
                } else {
                    Ok(TaskOutcome::Exited(TaskExit::ok()))
                }
            })
        }
        fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
            let stopped = Arc::clone(&self.stopped);
            let done = Arc::clone(&self.done);
            Box::pin(async move {
                stopped.store(true, Ordering::SeqCst);
                done.notify_waiters();
                Ok(())
            })
        }
    }

    struct PendingBackend {
        done: Arc<tokio::sync::Notify>,
    }
    impl TaskBackend for PendingBackend {
        fn spawn(
            &self,
            _spec: TaskSpec,
            _cancel: CancellationToken,
            _sink: TaskOutputSink,
        ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
            let done = Arc::clone(&self.done);
            Box::pin(async move {
                Ok(Box::new(PendingRunningTask {
                    stopped: Arc::new(AtomicBool::new(false)),
                    done,
                }) as Box<dyn RunningTask>)
            })
        }
    }

    let env = session_support::TestEnv::new();
    let done = Arc::new(tokio::sync::Notify::new());
    let registry = Arc::new(TaskRegistry::new(Arc::new(PendingBackend {
        done: Arc::clone(&done),
    })));
    let cfg = bypass_config("mock-model");
    let resolved = env.resolved(&cfg, "mock-model");
    let mut session = RuntimeSession::new(
        env.paths(),
        cfg,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(env.store.clone())
            .with_blob_store(env.blob.clone())
            .with_api_key_store(env.api_keys.clone())
            .with_task_registry(registry.clone()),
        RuntimeHooks::new(),
    )
    .unwrap();

    let stored = env
        .blob
        .put(b"MUST_SURVIVE_BUSY_SESSION".to_vec())
        .await
        .unwrap();
    let entry = session
        .store()
        .append(
            session.session_id(),
            EntryKind::Message {
                message: Message::user("BUSY_ENTRY_SECRET"),
            },
        )
        .unwrap();

    let _task = registry
        .spawn(TaskSpec::new(
            session.session_id(),
            "test",
            "bg-work",
            json!({}),
            LaunchAuthorityDescriptor::new(session.session_id(), "bg", "sha256:0", 1),
        ))
        .await
        .unwrap();
    assert!(!session.is_session_idle());

    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("busy erasure")
                .with_blob_id(&stored.id)
                .unwrap()
                .with_entry_id(&entry.id),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("busy"), "unexpected error: {err}");

    assert_eq!(
        env.blob.read(&stored, 0, 1024).await.unwrap(),
        b"MUST_SURVIVE_BUSY_SESSION"
    );
    assert!(
        serde_json::to_string(&session.project().unwrap())
            .unwrap()
            .contains("BUSY_ENTRY_SECRET")
    );

    done.notify_waiters();
    session.shutdown();
}

#[tokio::test]
async fn security_erasure_clears_cache_bumps_epoch_and_reports_erased_blobs_when_entry_erasure_fails()
 {
    struct FailEraseEntriesStore {
        inner: Arc<loom_testing::MemorySessionStore>,
    }
    impl SessionStore for FailEraseEntriesStore {
        fn create(&self) -> Result<loom_session::Session, loom_core::LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<loom_session::Session, loom_core::LoomError> {
            self.inner.load(id)
        }
        fn list(&self) -> Result<Vec<loom_session::SessionSummary>, loom_core::LoomError> {
            self.inner.list()
        }
        fn append(
            &self,
            id: &str,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, loom_core::LoomError> {
            self.inner.append(id, kind)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, loom_core::LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(
            &self,
            id: &str,
            leaf: &loom_session::EntryId,
        ) -> Result<(), loom_core::LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(
            &self,
            id: &str,
            entry_id: &loom_session::EntryId,
        ) -> Result<loom_session::Session, loom_core::LoomError> {
            self.inner.fork(id, entry_id)
        }
        fn preflight_erasure(
            &self,
            id: &str,
            lease: Option<&loom_session::WriterLease>,
            request: &loom_session::EntryErasureRequest,
        ) -> Result<(), loom_core::LoomError> {
            self.inner.preflight_erasure(id, lease, request)
        }
        fn erase_entries(
            &self,
            _id: &str,
            _lease: Option<&loom_session::WriterLease>,
            _request: loom_session::EntryErasureRequest,
        ) -> Result<loom_session::EntryErasureResult, loom_core::LoomError> {
            Err(
                loom_core::LoomError::new(ErrorKind::Conflict, "simulated fenced lease race")
                    .with_details(json!({ "code": "writer_fenced" })),
            )
        }
    }

    let env = session_support::TestEnv::new();
    let store = Arc::new(FailEraseEntriesStore {
        inner: env.store.clone(),
    });
    let b1 = env
        .blob
        .put(b"ERASED_BEFORE_STORE_FAIL".to_vec())
        .await
        .unwrap();
    let missing_blob = "a".repeat(64);
    let skill_cache = Arc::new(BoundedSkillLoadCache::new());
    skill_cache.record(SkillCacheKey::new("demo", "2".repeat(64), 0, 24_000));

    let cfg = bypass_config("mock-model");
    let resolved = env.resolved(&cfg, "mock-model");
    let mut session = RuntimeSession::new(
        env.paths(),
        cfg,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]))),
        SessionOptions::new()
            .with_session_store(store)
            .with_blob_store(env.blob.clone())
            .with_api_key_store(env.api_keys.clone()),
        RuntimeHooks::new().with_skill_load_cache(skill_cache.clone()),
    )
    .unwrap();
    let epoch_before = session.context_epoch();

    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("fenced race after blob delete")
                .with_blob_id(&b1.id)
                .unwrap()
                .with_blob_id(&missing_blob)
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    let details = err
        .details
        .as_ref()
        .expect("error details must be populated");
    assert_eq!(details["code"], "writer_fenced");
    assert_eq!(details["erased_blob_ids"], json!([b1.id]));
    assert_eq!(details["missing_blob_ids"], json!([missing_blob]));
    assert_eq!(
        skill_cache.len(),
        0,
        "SkillLoadCache must be cleared when blobs were already deleted"
    );
    assert!(
        session.context_epoch() > epoch_before,
        "ContextEpoch must bump when blobs were already deleted"
    );
    assert_eq!(
        env.blob.read(&b1, 0, 1024).await.unwrap_err().kind,
        ErrorKind::NotFound
    );

    session
        .run_turn("post-failure turn", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        session.last_context_report().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::SecurityErasure)
    );
}
