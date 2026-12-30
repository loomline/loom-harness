mod session_support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_artifacts::{
    Artifact, BlobStore, ContextHandleRef, DEFAULT_CONTEXT_READ_PAGE_BYTES, FileBlobStore,
};
use loom_compaction::estimate_content_tokens;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, Message, ModelEvent, ModelParams,
    ProjectionInput, RequestProjector, ResultCompactability, Role, SearchOutcome, StopReason,
    SystemPrompt, Tool, ToolContext, ToolExposure, ToolResult, Toolkit,
};
use loom_runtime::tools::ToolSearchTool;
use loom_runtime::{
    ClockFn, ContextFileEntry, ContextFilePolicy, ContextReadTool, ContextSearchTool,
    DEFAULT_CONTEXT_MAX_BYTES, EpochSwitchReason, HandleAccessPolicy, RuntimeHooks,
    RuntimeRequestProjector, ToolSearchIndex, load_context_files,
};
use loom_session::{
    DEFAULT_HISTORY_SEARCH_MAX_TOKENS, EntryKind, MicroCompactionConfig, SessionStore,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use session_support::{TestEnv, TestTool, bypass_config};

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test]
async fn context_read_reads_paginated_blob_and_pre_compaction_entry_and_enforces_policy() {
    let session_store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blob_store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let created = session_store.create().unwrap();
    let session_id = created.id.clone();

    let pre_entry = session_store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("pre-compaction secret-alpha-token payload"),
            },
        )
        .unwrap();
    let kept_entry = session_store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("kept recent turn"),
            },
        )
        .unwrap();
    session_store
        .append(
            &session_id,
            EntryKind::Compaction {
                summary: "summary without alpha".to_string(),
                first_kept_entry_id: Some(kept_entry.id.clone()),
                tokens_before: Some(100),
                replaces_up_to: String::new(),
            },
        )
        .unwrap();

    // Store a multi-page serialized Artifact blob.
    let full_text = "0123456789abcdef".repeat(16); // 256 bytes
    let artifact = Artifact {
        tool_call_id: "c1".to_string(),
        tool_name: "demo".to_string(),
        content: vec![ContentBlock::text(full_text.clone())],
    };
    let stored = blob_store
        .put(serde_json::to_vec(&artifact).unwrap())
        .await
        .unwrap();
    let blob_handle = format!("blob:{}", stored.id);
    let entry_handle = format!("entry:{}", pre_entry.id);

    let reader = ContextReadTool::new(
        Arc::clone(&session_store),
        Arc::new(Mutex::new(session_id.clone())),
        Some(Arc::clone(&blob_store)),
    );
    assert_eq!(reader.name(), "context_read");
    assert!(reader.is_read_only());
    assert_eq!(reader.exposure(), ToolExposure::Direct);
    assert_eq!(
        reader.spec().result_compactability,
        ResultCompactability::Compactable
    );
    assert!(reader.spec().is_result_compactable());

    // Paginated blob read across 100-byte pages with digest verification.
    let mut reconstructed = String::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        let res = reader
            .execute(
                json!({
                    "handle": blob_handle,
                    "offset": offset,
                    "limit": 100
                }),
                tool_ctx("context_read"),
            )
            .await;
        assert!(!res.is_error, "{}", text_of(&res.content));
        let parsed: Value = serde_json::from_str(&text_of(&res.content)).unwrap();
        assert_eq!(parsed["handle"], blob_handle);
        assert_eq!(parsed["verified_sha256"], stored.id);
        assert_eq!(parsed["total_bytes"], full_text.len());
        reconstructed.push_str(parsed["content"].as_str().unwrap());
        pages += 1;
        if parsed["has_more"].as_bool().unwrap() {
            offset = parsed["next_offset"].as_u64().unwrap() as usize;
        } else {
            assert!(parsed["next_offset"].is_null());
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(reconstructed, full_text);

    // Pre-compaction session entry read (paginated).
    let entry_res = reader
        .execute(
            json!({
                "handle": entry_handle,
                "offset": 0,
                "limit": 20
            }),
            tool_ctx("context_read"),
        )
        .await;
    assert!(!entry_res.is_error, "{}", text_of(&entry_res.content));
    let entry_json: Value = serde_json::from_str(&text_of(&entry_res.content)).unwrap();
    assert_eq!(entry_json["handle"], entry_handle);
    assert_eq!(entry_json["has_more"], true);
    assert_eq!(entry_json["content"], "pre-compaction secre");

    let entry_res_2 = reader
        .execute(
            json!({
                "handle": entry_handle,
                "offset": entry_json["next_offset"].as_u64().unwrap(),
                "limit": DEFAULT_CONTEXT_READ_PAGE_BYTES
            }),
            tool_ctx("context_read"),
        )
        .await;
    assert!(!entry_res_2.is_error);
    let entry_json_2: Value = serde_json::from_str(&text_of(&entry_res_2.content)).unwrap();
    assert_eq!(entry_json_2["has_more"], false);
    assert_eq!(
        format!(
            "{}{}",
            entry_json["content"].as_str().unwrap(),
            entry_json_2["content"].as_str().unwrap()
        ),
        "pre-compaction secret-alpha-token payload"
    );

    // HandleAccessPolicy allowlist denies unauthorized handles fail-closed.
    let allowed_id = stored.id.clone();
    let policy: HandleAccessPolicy = Arc::new(move |handle: &ContextHandleRef| match handle {
        ContextHandleRef::Blob(id) => id == &allowed_id,
        ContextHandleRef::SessionEntry(_) => false,
    });
    let scoped_reader = ContextReadTool::new(
        Arc::clone(&session_store),
        Arc::new(Mutex::new(session_id.clone())),
        Some(Arc::clone(&blob_store)),
    )
    .with_access_policy(policy);

    let ok_allowed = scoped_reader
        .execute(json!({"handle": blob_handle}), tool_ctx("context_read"))
        .await;
    assert!(!ok_allowed.is_error);

    let denied = scoped_reader
        .execute(json!({"handle": entry_handle}), tool_ctx("context_read"))
        .await;
    assert!(denied.is_error);
    assert_eq!(
        denied.error.as_ref().map(|e| e.kind),
        Some(ErrorKind::Permission)
    );
    assert!(text_of(&denied.content).contains("access denied"));

    // Missing BlobStore returns clear error on blob handle.
    let no_blob_reader = ContextReadTool::new(
        Arc::clone(&session_store),
        Arc::new(Mutex::new(session_id)),
        None,
    );
    let missing = no_blob_reader
        .execute(json!({"handle": blob_handle}), tool_ctx("context_read"))
        .await;
    assert!(missing.is_error);
    assert!(text_of(&missing.content).contains("blob store"));

    // Tampered file blob fails SHA-256 verification fail-closed.
    let dir = tempfile::tempdir().unwrap();
    let file_blobs = Arc::new(FileBlobStore::for_dir(dir.path().join("blobs")));
    let good = file_blobs.put(b"original payload".to_vec()).await.unwrap();
    let blob_path = dir.path().join("blobs").join(&good.id);
    std::fs::write(&blob_path, b"tampered payload").unwrap();
    let verifying_reader = ContextReadTool::new(
        Arc::clone(&session_store),
        Arc::new(Mutex::new(created.id)),
        Some(file_blobs),
    );
    let tampered = verifying_reader
        .execute(
            json!({"handle": format!("blob:{}", good.id)}),
            tool_ctx("context_read"),
        )
        .await;
    assert!(tampered.is_error);
    assert!(text_of(&tampered.content).contains("digest mismatch"));
}

#[tokio::test]
async fn context_search_is_deferred_searches_pre_compaction_and_enforces_token_cap() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let created = store.create().unwrap();
    let session_id = created.id.clone();

    // Seed 40 pre-compaction entries each containing the search term plus ~240
    // chars of context so unconstrained hits would easily exceed 1,500 tokens.
    let mut entry_ids = Vec::new();
    for i in 0..40 {
        let entry = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user(format!(
                        "pre-compaction record #{i} needle-canary {}",
                        "payload-word ".repeat(30)
                    )),
                },
            )
            .unwrap();
        entry_ids.push(entry.id);
    }
    let kept = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("post-compaction active turn"),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::Compaction {
                summary: "short summary".to_string(),
                first_kept_entry_id: Some(kept.id),
                tokens_before: Some(4000),
                replaces_up_to: String::new(),
            },
        )
        .unwrap();

    let searcher = ContextSearchTool::new(Arc::clone(&store), Arc::new(Mutex::new(session_id)));
    assert_eq!(searcher.name(), "context_search");
    assert_eq!(searcher.exposure(), ToolExposure::Deferred);
    assert!(!searcher.default_active());
    assert!(searcher.is_read_only());
    assert_eq!(
        searcher.spec().result_compactability,
        ResultCompactability::Compactable
    );

    let res = searcher
        .execute(
            json!({
                "query": "needle-canary",
                "role": "user",
                "limit": 40
            }),
            tool_ctx("context_search"),
        )
        .await;
    assert!(!res.is_error, "{}", text_of(&res.content));
    let parsed: Value = serde_json::from_str(&text_of(&res.content)).unwrap();
    let hits = parsed["hits"].as_array().unwrap();
    assert!(!hits.is_empty(), "must find pre-compaction entries");
    assert!(
        hits.iter()
            .any(|h| h["handle"].as_str() == Some(&format!("entry:{}", entry_ids[0]))),
        "expected pre-compaction entry handle in hits"
    );

    // Verify strict 1,500-token cap across returned hits (matching
    // `search_session_history`'s per-hit token accounting) and that the cap
    // actually stopped before returning all 40 matches.
    assert!(
        hits.len() < 40,
        "1,500-token cap must truncate 40 large hits"
    );
    let total_hit_tokens: usize = hits
        .iter()
        .map(|h| {
            let text = format!(
                "{}{}{}{}",
                h["entry_id"].as_str().unwrap_or(""),
                h["handle"].as_str().unwrap_or(""),
                h["kind"].as_str().unwrap_or(""),
                h["snippet"].as_str().unwrap_or("")
            );
            estimate_content_tokens(&[ContentBlock::text(text)])
        })
        .sum();
    assert!(
        total_hit_tokens <= DEFAULT_HISTORY_SEARCH_MAX_TOKENS,
        "expected total hit tokens <= {DEFAULT_HISTORY_SEARCH_MAX_TOKENS}, got {total_hit_tokens}"
    );
}

struct SemanticStubIndex;

impl ToolSearchIndex for SemanticStubIndex {
    fn search_and_activate(&self, toolkit: &Toolkit, query: &str, _limit: usize) -> SearchOutcome {
        if query.contains("semantic-alias") {
            let newly_active = if toolkit.activate_tool("hidden_target").unwrap_or(false) {
                vec!["hidden_target".to_string()]
            } else {
                Vec::new()
            };
            return SearchOutcome {
                matched_groups: Vec::new(),
                newly_active_tools: newly_active,
                matched_namespaces: Vec::new(),
                matched_tools: vec!["hidden_target".to_string()],
                total_matches: 1,
            };
        }
        SearchOutcome {
            matched_groups: Vec::new(),
            newly_active_tools: Vec::new(),
            matched_namespaces: Vec::new(),
            matched_tools: Vec::new(),
            total_matches: 0,
        }
    }
}

struct DeferredNamedTool(&'static str);

#[async_trait]
impl Tool for DeferredNamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "unrelated literal description"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[tokio::test]
async fn tool_search_accepts_custom_tool_search_index() {
    let toolkit = Toolkit::new(vec![Arc::new(DeferredNamedTool("hidden_target"))], vec![]);
    assert!(!toolkit.is_tool_active("hidden_target"));

    let search =
        ToolSearchTool::new(toolkit.clone()).with_search_index(Arc::new(SemanticStubIndex));
    let res = search
        .execute(json!({"query": "semantic-alias"}), tool_ctx("tool_search"))
        .await;
    assert!(!res.is_error, "{}", text_of(&res.content));
    assert!(text_of(&res.content).contains("newly activated tools: hidden_target"));
    assert!(toolkit.is_tool_active("hidden_target"));
}

fn make_tool_batch(call_id: &str, tool_name: &str, output: &str) -> Vec<Message> {
    vec![
        Message::assistant(vec![ContentBlock::tool_call(call_id, tool_name, json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            call_id,
            Some(tool_name.to_string()),
            vec![ContentBlock::text(output)],
            false,
        )]),
    ]
}

#[test]
fn projector_batch_microcompact_triggers_on_soft_limit_idle_ttl_respects_compactability_and_min_savings()
 {
    let base = Instant::now();
    let offset_secs = Arc::new(AtomicU64::new(0));
    let clock_offset = Arc::clone(&offset_secs);
    let clock: ClockFn =
        Arc::new(move || base + Duration::from_secs(clock_offset.load(Ordering::SeqCst)));

    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let created = store.create().unwrap();
    let session_id = created.id.clone();

    let mut messages = vec![Message::user("start")];
    // Batch 1: compactable tool with large output (4,000 chars -> ~1,000 tokens).
    let big_compactable = format!("HEAD_COMPACTABLE_{}_TAIL_COMPACTABLE", "c".repeat(4_000));
    let b1 = make_tool_batch("call-1", "reader_tool", &big_compactable);
    // Batch 2: protected tool with large output (4,000 chars) -> must NEVER compact!
    let big_protected = format!("HEAD_PROTECTED_{}_TAIL_PROTECTED", "p".repeat(4_000));
    let b2 = make_tool_batch("call-2", "protected_tool", &big_protected);

    let mut batch1_entry_id = String::new();
    for (idx, msg) in b1.iter().enumerate() {
        let entry = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: msg.clone(),
                },
            )
            .unwrap();
        if idx == 1 {
            batch1_entry_id = entry.id;
        }
        messages.push(msg.clone());
    }
    for msg in &b2 {
        store
            .append(
                &session_id,
                EntryKind::Message {
                    message: msg.clone(),
                },
            )
            .unwrap();
        messages.push(msg.clone());
    }
    // Keep 2 recent batches (so batches 1 & 2 become eligible once batches 3 & 4 arrive).
    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_clock(clock)
    .with_idle_cache_ttl(Some(Duration::from_secs(300)))
    .with_soft_limit_tokens(Some(100_000))
    .with_microcompact_config(MicroCompactionConfig {
        keep_batches: 2,
        max_tool_result_chars: 400,
        min_savings_tokens: 256,
        auto_pressure_enabled: true,
        min_new_batches_since_microcompact: 0,
        ..MicroCompactionConfig::default()
    });
    projector.set_tool_compactability(HashMap::from([
        ("reader_tool".to_string(), true),
        ("protected_tool".to_string(), false),
    ]));

    let prompt = SystemPrompt::default();
    let params = ModelParams::default();

    // Request 1 (t = 0s, 2 batches <= keep_batches): epoch 1, verbatim.
    let r1 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    assert_eq!(projector.last_report().unwrap().context_epoch, 1);
    assert_eq!(r1[2], messages[2]);
    assert_eq!(r1[4], messages[4]);

    // Append batches 3 and 4 so batches 1 & 2 are now older than keep_batches=2.
    for id in ["call-3", "call-4"] {
        for msg in make_tool_batch(id, "reader_tool", "small") {
            store
                .append(
                    &session_id,
                    EntryKind::Message {
                        message: msg.clone(),
                    },
                )
                .unwrap();
            messages.push(msg);
        }
    }

    // Request 2 (t = 60s < 300s TTL, tokens < soft_limit 100k): MUST stay in epoch 1 verbatim!
    offset_secs.store(60, Ordering::SeqCst);
    let r2 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let rep2 = projector.last_report().unwrap();
    assert_eq!(rep2.context_epoch, 1);
    assert_eq!(rep2.epoch_switch_reason, None);
    assert_eq!(rep2.first_unexpected_divergence, None);
    assert_eq!(rep2.microcompacted_count, 0);
    assert_eq!(
        r2[2], messages[2],
        "must not microcompact before TTL or soft_limit"
    );

    // Request 3 (t = 400s -> 340s elapsed >= 300s TTL): triggers batch microcompact -> epoch 2!
    offset_secs.store(400, Ordering::SeqCst);
    let r3 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let rep3 = projector.last_report().unwrap();
    assert_eq!(rep3.context_epoch, 2);
    assert_eq!(
        rep3.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(rep3.microcompacted_count, 1);
    assert_eq!(rep3.first_unexpected_divergence, None);

    // Batch 1 (compactable) got microcompacted with `entry:<id>` recovery handle.
    let b1_text = match &r3[2].content[0] {
        ContentBlock::ToolResult { content, .. } => text_of(content),
        other => panic!("expected tool result, got {other:?}"),
    };
    assert!(b1_text.contains("[microcompacted:"), "{b1_text}");
    assert!(
        b1_text.contains(&format!("entry:{batch1_entry_id}")),
        "expected entry handle in {b1_text}"
    );
    // Batch 2 (protected_tool) remained 100% untouched!
    assert_eq!(
        r3[4], messages[4],
        "protected tool result must not be compacted"
    );

    // Request 4 (t = 410s): within epoch 2, replays frozen override unchanged.
    offset_secs.store(410, Ordering::SeqCst);
    messages.push(Message::user("follow-up"));
    let r4 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let rep4 = projector.last_report().unwrap();
    assert_eq!(rep4.context_epoch, 2);
    assert_eq!(rep4.epoch_switch_reason, None);
    assert_eq!(rep4.first_unexpected_divergence, None);
    assert_eq!(rep4.microcompacted_count, 1);
    assert_eq!(r4[2], r3[2]);

    // Now test soft_limit_tokens trigger + min_savings_tokens skip:
    // Add batch 5 with only 450 chars (over max_tool_result_chars=400, but savings < 256 tokens)
    // followed by 2 small batches, then lower soft_limit_tokens to 100.
    for msg in make_tool_batch("call-small-over", "reader_tool", &"s".repeat(450)) {
        messages.push(msg);
    }
    for id in ["call-6", "call-7"] {
        for msg in make_tool_batch(id, "reader_tool", "tiny") {
            messages.push(msg);
        }
    }
    projector.set_soft_limit_tokens(Some(100));
    offset_secs.store(420, Ordering::SeqCst);
    let _r5 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let rep5 = projector.last_report().unwrap();
    assert_eq!(
        rep5.context_epoch, 2,
        "savings < 256 tokens must skip microcompact and keep epoch 2"
    );
    assert_eq!(rep5.epoch_switch_reason, None);

    // Now add a genuinely large batch (4,000 chars) + 2 small batches -> soft_limit triggers epoch 3!
    for msg in make_tool_batch("call-big-2", "reader_tool", &"b".repeat(4_000)) {
        store
            .append(
                &session_id,
                EntryKind::Message {
                    message: msg.clone(),
                },
            )
            .unwrap();
        messages.push(msg);
    }
    for id in ["call-8", "call-9"] {
        for msg in make_tool_batch(id, "reader_tool", "tiny") {
            store
                .append(
                    &session_id,
                    EntryKind::Message {
                        message: msg.clone(),
                    },
                )
                .unwrap();
            messages.push(msg);
        }
    }
    offset_secs.store(425, Ordering::SeqCst);
    let _r6 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let rep6 = projector.last_report().unwrap();
    assert_eq!(rep6.context_epoch, 3);
    assert_eq!(
        rep6.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert!(rep6.microcompacted_count >= 2);
}

#[test]
fn agents_md_over_32k_preserves_user_and_workspace_nearest_and_trims_outermost_first() {
    let dir = tempfile::tempdir().unwrap();
    let user_config = dir.path().join("user_config");
    let outer = dir.path().join("outer");
    let mid = outer.join("mid");
    let workspace = mid.join("ws");
    std::fs::create_dir_all(&user_config).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    std::fs::write(user_config.join("AGENTS.md"), "USER_GLOBAL_KEEP_MARKER").unwrap();
    std::fs::write(
        outer.join("AGENTS.md"),
        format!("OUTER_START_{}_OUTER_END", "O".repeat(40_000)),
    )
    .unwrap();
    std::fs::write(mid.join("AGENTS.md"), "MID_ANCESTOR_KEEP_MARKER").unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "WORKSPACE_NEAREST_KEEP_MARKER").unwrap();

    let policy = ContextFilePolicy::new([ContextFileEntry::merged_ancestors(
        "context",
        "Context",
        "AGENTS.md",
    )
    .with_max_bytes(DEFAULT_CONTEXT_MAX_BYTES)]);
    // Also verify require_trust: false still loads workspace AGENTS.md when untrusted.
    let loaded = load_context_files(&workspace, Some(&user_config), false, &policy);
    let section = loaded.section("context").expect("context section present");
    assert!(section.truncated);
    assert!(
        section.body.len() <= DEFAULT_CONTEXT_MAX_BYTES,
        "truncated body must be strictly <= 32 KiB including marker, got {}",
        section.body.len()
    );
    assert!(section.body.ends_with("\n[context truncated]"));
    assert!(
        section.body.contains("USER_GLOBAL_KEEP_MARKER"),
        "user global config must be preserved"
    );
    assert!(
        section.body.contains("MID_ANCESTOR_KEEP_MARKER"),
        "nearer ancestor must be preserved"
    );
    assert!(
        section.body.contains("WORKSPACE_NEAREST_KEEP_MARKER"),
        "workspace-nearest file must be preserved"
    );
    assert!(
        !section.body.contains("OUTER_END"),
        "outermost ancestor must be trimmed first"
    );
    // Canonical outermost-to-workspace order: user first, workspace-nearest last.
    let user_pos = section.body.find("USER_GLOBAL_KEEP_MARKER").unwrap();
    let mid_pos = section.body.find("MID_ANCESTOR_KEEP_MARKER").unwrap();
    let ws_pos = section.body.find("WORKSPACE_NEAREST_KEEP_MARKER").unwrap();
    assert!(user_pos < mid_pos && mid_pos < ws_pos);
}

#[tokio::test]
async fn runtime_session_wires_soft_limit_and_toolkit_compactability_for_batch_microcompact() {
    let env = TestEnv::new();
    // 6,000 chars (~1,500 tokens) exceeds soft_limit (1,200 tokens for a 2,000-token window).
    let big_output = "R".repeat(6_000);
    // 7 tool batches + final reply; tiny context window so soft_limit fires mid-epoch.
    let mut responses = vec![vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call("c0", "big_ro", json!({}))],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    })]];
    for i in 1..=6 {
        responses.push(vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                format!("c{i}"),
                "small_ro",
                json!({}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })]);
    }
    responses.push(vec![ModelEvent::Message(Message::assistant_text("done"))]);
    let provider = Arc::new(ScriptedProvider::new(responses));

    let mut config = bypass_config("small-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    // context_window = 2_900, max_output_tokens = 500 + safety_margin = 512 -> input_limit = 1_888 -> soft_limit = 1_604 tokens.
    model_cfg.context_window = Some(2_900);
    model_cfg.max_output_tokens = Some(500);
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(
            TestTool::new("big_ro").read_only().result(big_output),
        ))
        .with_tool(Arc::new(
            TestTool::new("small_ro")
                .read_only()
                .result("ok".to_string()),
        ))
        .with_microcompact_config(MicroCompactionConfig {
            min_savings_tokens: 256,
            auto_pressure_enabled: true,
            ..MicroCompactionConfig::default()
        })
        .with_context_read(true)
        .with_context_search(true);

    let mut session = env.start(config, "small-win", Some(provider.clone()), hooks);
    // context_read is active (Direct); context_search is Deferred (inactive until tool_search).
    assert!(session.toolkit().is_tool_active("context_read"));
    assert!(!session.toolkit().is_tool_active("context_search"));
    assert!(session.toolkit().is_tool_active("tool_search"));

    let reason = session
        .run_turn("run batches", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let report = session.last_context_report().unwrap();
    assert_eq!(report.context_epoch, 2);
    assert!(report.microcompacted_count >= 1);

    // Check that the last provider request received microcompacted c0 with entry handle.
    let last_req = provider.requests().last().unwrap().clone();
    let first_tool_result = last_req
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "c0" => Some(text_of(content)),
            _ => None,
        })
        .unwrap();
    assert!(
        first_tool_result.contains("[microcompacted:") && first_tool_result.contains("entry:"),
        "{first_tool_result}"
    );
}

#[tokio::test]
async fn context_read_clamps_unbounded_limit_to_max_page_bytes_for_blob_and_entry() {
    let session_store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blob_store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
    let created = session_store.create().unwrap();
    let session_id = created.id.clone();

    let large_payload = "é".repeat(32 * 1024); // 64 KiB of 2-byte UTF-8 chars
    assert_eq!(large_payload.len(), 64 * 1024);

    let entry = session_store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user(large_payload.clone()),
            },
        )
        .unwrap();
    let stored = blob_store
        .put(large_payload.as_bytes().to_vec())
        .await
        .unwrap();

    let reader = ContextReadTool::new(
        Arc::clone(&session_store),
        Arc::new(Mutex::new(session_id)),
        Some(Arc::clone(&blob_store)),
    );

    // Blob read with huge limit=1_000_000 MUST clamp to DEFAULT_CONTEXT_READ_PAGE_BYTES (16 KiB).
    let blob_res = reader
        .execute(
            json!({
                "handle": format!("blob:{}", stored.id),
                "offset": 0,
                "limit": 1_000_000
            }),
            tool_ctx("context_read"),
        )
        .await;
    assert!(!blob_res.is_error, "{}", text_of(&blob_res.content));
    let blob_json: Value = serde_json::from_str(&text_of(&blob_res.content)).unwrap();
    let blob_content = blob_json["content"].as_str().unwrap();
    assert!(
        blob_content.len() <= DEFAULT_CONTEXT_READ_PAGE_BYTES,
        "blob read bypassed 16 KiB page cap: returned {} bytes",
        blob_content.len()
    );
    assert_eq!(blob_json["has_more"], true);
    let blob_next = blob_json["next_offset"].as_u64().unwrap() as usize;
    assert!(blob_next > 0 && blob_next <= DEFAULT_CONTEXT_READ_PAGE_BYTES);
    assert!(large_payload.is_char_boundary(blob_next));

    // Entry read with huge limit=1_000_000 MUST also clamp to DEFAULT_CONTEXT_READ_PAGE_BYTES.
    let entry_res = reader
        .execute(
            json!({
                "handle": format!("entry:{}", entry.id),
                "offset": 0,
                "limit": 1_000_000
            }),
            tool_ctx("context_read"),
        )
        .await;
    assert!(!entry_res.is_error, "{}", text_of(&entry_res.content));
    let entry_json: Value = serde_json::from_str(&text_of(&entry_res.content)).unwrap();
    let entry_content = entry_json["content"].as_str().unwrap();
    assert!(
        entry_content.len() <= DEFAULT_CONTEXT_READ_PAGE_BYTES,
        "entry read bypassed 16 KiB page cap: returned {} bytes",
        entry_content.len()
    );
    assert_eq!(entry_json["has_more"], true);
    let entry_next = entry_json["next_offset"].as_u64().unwrap() as usize;
    assert!(entry_next > 0 && entry_next <= DEFAULT_CONTEXT_READ_PAGE_BYTES);
    assert!(large_payload.is_char_boundary(entry_next));
}

#[tokio::test]
async fn context_search_enforces_token_cap_on_actual_serialized_escape_heavy_json() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let created = store.create().unwrap();
    let session_id = created.id.clone();

    // Seed 30 entries filled with JSON-escape-heavy characters (`"`, `\`, `\n`, `\t`, Unicode).
    let escape_heavy = "\"\\\n\t😀".repeat(60);
    for i in 0..30 {
        store
            .append(
                &session_id,
                EntryKind::Message {
                    message: Message::user(format!("escape-needle #{i} {escape_heavy}")),
                },
            )
            .unwrap();
    }

    let searcher = ContextSearchTool::new(Arc::clone(&store), Arc::new(Mutex::new(session_id)));
    let res = searcher
        .execute(
            json!({
                "query": "escape-needle",
                "limit": 30
            }),
            tool_ctx("context_search"),
        )
        .await;
    assert!(!res.is_error, "{}", text_of(&res.content));
    let raw_output = text_of(&res.content);
    let actual_output_tokens = estimate_content_tokens(&[ContentBlock::text(raw_output.clone())]);
    assert!(
        actual_output_tokens <= DEFAULT_HISTORY_SEARCH_MAX_TOKENS,
        "serialized context_search output estimated {actual_output_tokens} tokens > cap {DEFAULT_HISTORY_SEARCH_MAX_TOKENS}"
    );
    let parsed: Value = serde_json::from_str(&raw_output).expect("valid JSON output");
    let hits = parsed["hits"].as_array().unwrap();
    assert_eq!(parsed["count"].as_u64().unwrap() as usize, hits.len());
    assert!(
        !hits.is_empty(),
        "must still return matching hits within budget"
    );
}
