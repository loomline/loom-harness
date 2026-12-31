use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_artifacts::{
    Artifact, BlobStore, OutputBudgetConfig, OutputBudgetMiddleware, apply_output_budget,
};
use loom_core::ArtifactRef;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, MediaKind, MediaSource, Message, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_testing::ScriptedProvider;

#[derive(Default)]
struct MemoryStore {
    blobs: Mutex<Vec<Vec<u8>>>,
    refs: Mutex<Vec<ArtifactRef>>,
}

impl MemoryStore {
    fn artifact(&self, index: usize) -> Artifact {
        serde_json::from_slice(&self.blobs.lock().unwrap()[index]).unwrap()
    }

    fn read_artifact(&self, reference: &ArtifactRef) -> Vec<u8> {
        block_on(self.read(reference, 0, usize::MAX)).unwrap()
    }
}

#[async_trait]
impl BlobStore for MemoryStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let mut blobs = self.blobs.lock().unwrap();
        let id = format!("art-{}", blobs.len() + 1);
        let len = bytes.len();
        blobs.push(bytes);
        let reference = ArtifactRef {
            id: id.clone(),
            location: format!("memory://{id}"),
            bytes: len,
            sha256: None,
        };
        self.refs.lock().unwrap().push(reference.clone());
        Ok(reference)
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        let index = artifact
            .id
            .strip_prefix("art-")
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .ok_or_else(|| LoomError::session("bad artifact id"))?;
        let blobs = self.blobs.lock().unwrap();
        let blob = blobs
            .get(index)
            .ok_or_else(|| LoomError::session("missing artifact"))?;
        Ok(blob.len() as u64)
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        let index = artifact
            .id
            .strip_prefix("art-")
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .ok_or_else(|| LoomError::session("bad artifact id"))?;
        let blobs = self.blobs.lock().unwrap();
        let blob = blobs
            .get(index)
            .ok_or_else(|| LoomError::session("missing artifact"))?;
        let start = offset.min(blob.len());
        let end = blob.len().min(offset.saturating_add(limit));
        Ok(blob[start..end].to_vec())
    }
}

fn top_texts(blocks: &[ContentBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn under_or_at_budget_is_unchanged() {
    let original = ToolResult::text("hello");
    let out = block_on(apply_output_budget(original.clone(), "c1", "echo", 5, None));
    assert_eq!(out, original);
    let out = block_on(apply_output_budget(
        original.clone(),
        "c1",
        "echo",
        50,
        None,
    ));
    assert_eq!(out, original);
}

#[test]
fn over_budget_truncates_on_char_boundary_and_stays_within_max_chars() {
    let original = ToolResult::text("😀é汉字abc");
    assert_eq!(
        original.content[0].clone(),
        ContentBlock::text("😀é汉字abc")
    );
    // Tiny budget smaller than the receipt string: emitted notice still stays <= max_chars.
    let tiny = block_on(apply_output_budget(original, "c1", "echo", 4, None));
    assert!(!tiny.is_error);
    assert_eq!(tiny.content.len(), 1);
    let notice = match &tiny.content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    };
    assert!(
        notice.chars().count() <= 4,
        "tiny budget overflowed: {notice:?}"
    );

    // Budget large enough for preview + receipt: preview shrinks so total <= max_chars.
    let long = ToolResult::text("😀é汉字".repeat(40));
    let out = block_on(apply_output_budget(long, "c1", "echo", 80, None));
    let total_chars: usize = out
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.chars().count()),
            _ => None,
        })
        .sum();
    assert!(
        total_chars <= 80,
        "preview + receipt must fit within 80 chars, got {total_chars}: {:?}",
        out.content
    );
    let receipt = top_texts(&out.content).pop().unwrap();
    assert!(receipt.contains("[output truncated: showing "), "{receipt}");
}

#[test]
fn truncation_spans_blocks_head_first_and_drops_trailing_text() {
    let result = ToolResult {
        content: vec![
            ContentBlock::text("abc"),
            ContentBlock::hint("defgh"),
            ContentBlock::text("ignored".repeat(20)),
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let max_chars = 60;
    let out = block_on(apply_output_budget(result, "c1", "echo", max_chars, None));
    let total_chars: usize = out
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Hint { hint } => hint.chars().count(),
            _ => 0,
        })
        .sum();
    assert!(
        total_chars <= max_chars,
        "emitted chars {total_chars} exceeded {max_chars}: {:?}",
        out.content
    );
    let texts = top_texts(&out.content);
    assert!(
        texts
            .last()
            .is_some_and(|t| t.contains("[output truncated:")),
        "expected receipt block: {texts:?}"
    );
}

#[test]
fn over_budget_stores_original_content_and_reports_artifact() {
    let store = MemoryStore::default();
    let original = ToolResult::text("0123456789".repeat(30));
    let max_chars = 160;
    let out = block_on(apply_output_budget(
        original.clone(),
        "call-1",
        "big",
        max_chars,
        Some(&store),
    ));

    assert_eq!(store.blobs.lock().unwrap().len(), 1);
    assert_eq!(
        store.artifact(0),
        Artifact {
            tool_call_id: "call-1".to_string(),
            tool_name: "big".to_string(),
            content: original.content.clone(),
        }
    );
    let reference = store.refs.lock().unwrap()[0].clone();
    assert_eq!(reference.id, "art-1");
    assert_eq!(reference.location, "memory://art-1");
    assert!(reference.bytes > 0);

    let total_chars: usize = top_texts(&out.content)
        .iter()
        .map(|t| t.chars().count())
        .sum();
    assert!(
        total_chars <= max_chars,
        "preview + receipt ({total_chars}) must fit within {max_chars}: {:?}",
        out.content
    );
    let receipt = top_texts(&out.content).pop().unwrap();
    assert!(
        receipt
            .contains("handle blob:art-1; full output stored as artifact art-1 at memory://art-1"),
        "{receipt}"
    );
}

#[test]
fn nested_tool_result_truncates_recursively() {
    let result = ToolResult {
        content: vec![
            ContentBlock::text("abc"),
            ContentBlock::tool_result(
                "nested-call",
                Some("inner".to_string()),
                vec![
                    ContentBlock::text("defghij"),
                    ContentBlock::hint("klm"),
                    ContentBlock::text("trailing-inner"),
                ],
                true,
            ),
            ContentBlock::text("trailing".repeat(10)),
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let max_chars = 60;
    let out = block_on(apply_output_budget(result, "c1", "outer", max_chars, None));
    assert_eq!(out.content.len(), 3);
    assert_eq!(out.content[0], ContentBlock::text("abc"));
    match &out.content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "nested-call");
            assert_eq!(tool_name.as_deref(), Some("inner"));
            assert!(is_error);
            assert!(!content.is_empty());
        }
        other => panic!("expected nested tool result, got {other:?}"),
    }
    match &out.content[2] {
        ContentBlock::Text { text } => {
            assert!(text.starts_with("\n[output truncated: showing "));
            assert!(text.ends_with(" chars]"));
        }
        other => panic!("expected note block, got {other:?}"),
    }
}

#[test]
fn is_error_is_preserved_and_keeps_tail() {
    let original = ToolResult::error(format!("{}TAIL_OK", "0123456789".repeat(15)));
    let out = block_on(apply_output_budget(original, "c1", "failing", 80, None));
    assert!(out.is_error);
    let emitted = top_texts(&out.content).concat();
    assert!(emitted.chars().count() <= 80, "{emitted:?}");
    assert!(emitted.contains("TAIL_OK"), "{emitted:?}");
}

#[test]
fn custom_blocks_are_kept_and_count_toward_budget() {
    let result = ToolResult {
        content: vec![
            ContentBlock::custom("citation", json!({"a": 1})),
            ContentBlock::text("0123456789".repeat(10)),
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    // "citation" = 8 chars + `{"a":1}` = 7 chars => 15 chars consumed.
    // Receipt is ~43 chars, leaving space for the Custom block + preview <= 80.
    let max_chars = 80;
    let out = block_on(apply_output_budget(result, "c1", "custom", max_chars, None));
    assert_eq!(
        out.content[0],
        ContentBlock::custom("citation", json!({"a": 1}))
    );
    let emitted_chars: usize = out
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Custom { kind, data } => {
                kind.chars().count() + data.to_string().chars().count()
            }
            _ => 0,
        })
        .sum();
    assert!(emitted_chars <= max_chars, "{emitted_chars} > {max_chars}");
    assert!(
        top_texts(&out.content)
            .last()
            .is_some_and(|t| t.contains("[output truncated: showing "))
    );
}

#[test]
fn single_custom_over_budget_emits_explicit_marker_and_artifact_receipt() {
    let store = MemoryStore::default();
    let result = ToolResult {
        content: vec![ContentBlock::custom(
            "citation",
            json!({"body": "x".repeat(300)}),
        )],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let max_chars = 220;
    let out = block_on(apply_output_budget(
        result,
        "c1",
        "custom",
        max_chars,
        Some(&store),
    ));
    let texts = top_texts(&out.content);
    let combined = texts.concat();
    assert!(
        combined.chars().count() <= max_chars,
        "combined ({}) exceeded max_chars={max_chars}: {combined:?}",
        combined.chars().count()
    );
    assert!(
        combined.contains("custom content omitted; kind=citation;"),
        "expected explicit omitted marker for Custom block: {combined:?}"
    );
    assert!(
        combined.contains("handle blob:art-1"),
        "expected artifact receipt handle: {combined:?}"
    );
}

#[test]
fn oversized_custom_emits_explicit_marker_in_mixed_blocks_within_budget() {
    let result = ToolResult {
        content: vec![
            ContentBlock::text("aaa"),
            ContentBlock::custom("citation", json!({"body": "y".repeat(200)})),
            ContentBlock::text("0123456789"),
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let max_chars = 140;
    let out = block_on(apply_output_budget(result, "c1", "mixed", max_chars, None));
    let combined = top_texts(&out.content).concat();
    assert!(
        combined.chars().count() <= max_chars,
        "combined ({}) exceeded {max_chars}: {combined:?}",
        combined.chars().count()
    );
    assert!(
        combined.contains("custom content omitted; kind=citation;"),
        "expected explicit omitted marker: {combined:?}"
    );
}

#[test]
fn custom_at_cap_is_unchanged_without_artifact() {
    let store = MemoryStore::default();
    let result = ToolResult {
        content: vec![
            ContentBlock::text("abc"),
            ContentBlock::custom("citation", json!({"a": 1})),
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    // "abc" = 3 chars + custom 15 chars => exactly the 18-char cap.
    let out = block_on(apply_output_budget(
        result.clone(),
        "c1",
        "custom",
        18,
        Some(&store),
    ));
    assert_eq!(out, result);
    assert!(store.blobs.lock().unwrap().is_empty());
}

#[test]
fn nested_oversized_custom_block_emits_marker_within_budget() {
    let result = ToolResult {
        content: vec![
            ContentBlock::text("ab"),
            ContentBlock::tool_result(
                "nested-call",
                Some("inner".to_string()),
                vec![
                    ContentBlock::custom("citation", json!({"body": "z".repeat(120)})),
                    ContentBlock::text("cdefghijkl"),
                ],
                false,
            ),
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let max_chars = 140;
    let out = block_on(apply_output_budget(result, "c1", "outer", max_chars, None));
    match &out.content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } => {
            assert_eq!(tool_call_id, "nested-call");
            assert!(
                content.iter().any(
                    |b| matches!(b, ContentBlock::Text { text } if text.contains("custom content omitted; kind=citation;"))
                ),
                "expected omitted marker inside nested tool result: {content:?}"
            );
        }
        other => panic!("expected nested tool result, got {other:?}"),
    }
    assert!(
        top_texts(&out.content)
            .last()
            .is_some_and(|t| t.contains("[output truncated: showing "))
    );
}

struct BigTool;

#[async_trait]
impl Tool for BigTool {
    fn name(&self) -> &str {
        "big"
    }

    fn description(&self) -> &str {
        "returns a large payload"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("x".repeat(400))
    }
}

#[test]
fn agent_truncates_tool_output_and_records_artifact() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-1", "big", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let store = Arc::new(MemoryStore::default());
    let max_chars = 160;
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(BigTool))
        .middleware(Arc::new(OutputBudgetMiddleware::new(
            OutputBudgetConfig::new(max_chars),
            Some(store.clone()),
        )))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        }
    )));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let tool_result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name: Some(name),
                content,
                is_error,
                ..
            } if name == "big" => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("tool result present in second request");
    assert!(!tool_result.1);
    let texts = top_texts(&tool_result.0);
    assert_eq!(texts.len(), 2);
    let emitted_chars: usize = texts.iter().map(|t| t.chars().count()).sum();
    assert!(
        emitted_chars <= max_chars,
        "preview + receipt ({emitted_chars}) exceeded max_chars={max_chars}"
    );

    let artifacts = store.blobs.lock().unwrap();
    assert_eq!(artifacts.len(), 1);
    drop(artifacts);
    let artifact = store.artifact(0);
    assert_eq!(artifact.tool_call_id, "call-1");
    assert_eq!(artifact.tool_name, "big");
    assert_eq!(artifact.content, vec![ContentBlock::text("x".repeat(400))]);
    let reference = store.refs.lock().unwrap()[0].clone();
    let full = store.read_artifact(&reference);
    let partial = block_on(store.read(&reference, 5, 4)).unwrap();
    assert_eq!(partial, full[5..9].to_vec());
    assert!(
        texts[1].contains(&format!(
            "handle blob:art-1; full output stored as artifact art-1 at memory://art-1 ({} bytes)",
            reference.bytes
        )),
        "{}",
        texts[1]
    );
}

/// Store that attaches a content hash to every stored artifact.
struct ShaStore {
    inner: MemoryStore,
}

#[async_trait]
impl BlobStore for ShaStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let mut reference = self.inner.put(bytes).await?;
        reference.sha256 = Some("sha-abc123".into());
        self.inner.refs.lock().unwrap().last_mut().unwrap().sha256 = reference.sha256.clone();
        Ok(reference)
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        self.inner.len(artifact).await
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        self.inner.read(artifact, offset, limit).await
    }

    async fn erase(&self, id: &str) -> Result<bool, LoomError> {
        self.inner.erase(id).await
    }
}

#[test]
fn blob_store_roundtrip_preserves_media_error_and_sha256() {
    let store = ShaStore {
        inner: MemoryStore::default(),
    };
    let media = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".into(),
        source: MediaSource::Base64 {
            data: "A".repeat(5000),
        },
        name: None,
    };
    let original_error = LoomError::tool("tool failed");
    let original = ToolResult {
        content: vec![
            ContentBlock::text(format!("{}TAIL_ERR", "0123456789".repeat(25))),
            media.clone(),
        ],
        is_error: true,
        synthetic: false,
        error: Some(original_error.clone()),
        failure: None,
        structured_output: None,
    };
    let max_chars = 180;
    let out = block_on(apply_output_budget(
        original.clone(),
        "call-1",
        "big",
        max_chars,
        Some(&store),
    ));

    // Media costs 0 chars, so it is retained untouched and not split; error
    // truncation prioritizes trailing characters within total budget.
    let texts = top_texts(&out.content);
    let total_chars: usize = texts.iter().map(|t| t.chars().count()).sum();
    assert!(total_chars <= max_chars, "{total_chars} > {max_chars}");
    assert!(texts[0].contains("TAIL_ERR"), "{}", texts[0]);
    assert_eq!(out.content[1], media);
    assert_eq!(out.content.len(), 3);
    // Error and is_error survive truncation.
    assert!(out.is_error);
    assert_eq!(out.error, Some(original_error));
    let note = match &out.content[2] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("expected note, got {other:?}"),
    };
    let reference = store.inner.refs.lock().unwrap()[0].clone();
    assert_eq!(reference.sha256.as_deref(), Some("sha-abc123"));
    assert!(note.contains("art-1"));
    assert!(note.contains("memory://art-1"));
    assert!(note.contains(&format!("({} bytes)", reference.bytes)));

    // Full store roundtrip: read returns bytes that decode to the original
    // Artifact, including the media block and full untruncated text.
    let full = block_on(store.read(&reference, 0, usize::MAX)).unwrap();
    let artifact: Artifact = serde_json::from_slice(&full).unwrap();
    assert_eq!(artifact.tool_call_id, "call-1");
    assert_eq!(artifact.tool_name, "big");
    assert_eq!(artifact.content, original.content);
    let partial = block_on(store.read(&reference, 0, 8)).unwrap();
    assert_eq!(partial, full[..8].to_vec());
}

#[test]
fn media_only_result_is_free_under_budget() {
    let store = MemoryStore::default();
    let media = ContentBlock::Media {
        kind: MediaKind::Audio,
        media_type: "audio/mpeg".into(),
        source: MediaSource::Base64 {
            data: "B".repeat(100_000),
        },
        name: Some("clip.mp3".into()),
    };
    let original = ToolResult {
        content: vec![media.clone()],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let out = block_on(apply_output_budget(
        original.clone(),
        "c1",
        "listen",
        10,
        Some(&store),
    ));
    assert_eq!(out, original);
    assert!(store.blobs.lock().unwrap().is_empty());
}

#[test]
fn file_blob_store_len_reports_stored_size_and_maps_missing_to_not_found() {
    let root = std::env::temp_dir().join(format!("loom-artifacts-len-{}", uuid::Uuid::new_v4()));
    let store = loom_artifacts::FileBlobStore::for_dir(root.clone());
    let reference = block_on(store.put(b"hello".to_vec())).unwrap();
    assert_eq!(block_on(store.len(&reference)).unwrap(), 5);
    // A client-spoofed ref.bytes does not change the reported size.
    let spoofed = ArtifactRef {
        bytes: 999,
        ..reference.clone()
    };
    assert_eq!(block_on(store.len(&spoofed)).unwrap(), 5);

    let missing = ArtifactRef {
        id: "0".repeat(64),
        location: String::new(),
        bytes: 99,
        sha256: None,
    };
    let error = block_on(store.len(&missing)).unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::NotFound);

    let invalid = ArtifactRef {
        id: "../escape".to_string(),
        location: String::new(),
        bytes: 99,
        sha256: None,
    };
    let error = block_on(store.len(&invalid)).unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::NotFound);
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn file_blob_store_normalizes_uppercase_artifact_ids() {
    let root = std::env::temp_dir().join(format!("loom-artifacts-upper-{}", uuid::Uuid::new_v4()));
    let store = loom_artifacts::FileBlobStore::for_dir(root.clone());
    let reference = block_on(store.put(b"hello".to_vec())).unwrap();
    assert_eq!(reference.id, reference.id.to_ascii_lowercase());
    let upper = ArtifactRef {
        id: reference.id.to_ascii_uppercase(),
        ..reference.clone()
    };

    assert_eq!(block_on(store.len(&upper)).unwrap(), 5);
    assert_eq!(block_on(store.read(&upper, 1, 3)).unwrap(), b"ell".to_vec());
    assert_eq!(
        block_on(store.read(&upper, 0, usize::MAX)).unwrap(),
        b"hello".to_vec()
    );
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn file_blob_store_for_layout_honors_custom_state_dir() {
    use loom_layout::WorkspaceLayout;

    let workspace =
        std::env::temp_dir().join(format!("loom-artifacts-layout-{}", uuid::Uuid::new_v4()));
    let layout = WorkspaceLayout::new(&workspace, ".custom");
    let store = loom_artifacts::FileBlobStore::for_layout(&layout);
    let reference = block_on(store.put(b"hello".to_vec())).unwrap();
    assert!(reference.location.contains(".custom"));
    assert!(!reference.location.contains(".loom"));
    assert_eq!(
        reference.location,
        workspace
            .join(".custom")
            .join("blobs")
            .join(&reference.id)
            .display()
            .to_string()
    );
    std::fs::remove_dir_all(workspace).ok();
}

#[test]
fn nested_error_result_truncation_preserves_structure_and_tail_within_budget() {
    use loom_core::{ErrorKind, FailureOrigin, SideEffectState, ToolFailure};

    let failure = ToolFailure::new(
        FailureOrigin::Tool,
        ErrorKind::ToolError,
        false,
        SideEffectState::Unknown,
    )
    .with_code("exit_nonzero")
    .with_hint("check the failing command");

    let media = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".into(),
        source: MediaSource::Base64 {
            data: "AAAA".repeat(20),
        },
        name: Some("trace.png".into()),
    };

    let nested_first = ContentBlock::ToolResult {
        tool_call_id: "inner-1".into(),
        tool_name: Some("step_one".into()),
        content: vec![ContentBlock::text("EARLIER_NOISE_".repeat(20))],
        is_error: true,
        synthetic: false,
        failure: None,
    };
    let nested_root_cause = ContentBlock::ToolResult {
        tool_call_id: "inner-2".into(),
        tool_name: Some("step_two".into()),
        content: vec![
            ContentBlock::text("HEADER_CONTEXT_".repeat(10)),
            media.clone(),
            ContentBlock::text("ROOT_CAUSE_BOOM"),
        ],
        is_error: true,
        synthetic: true,
        failure: Some(failure.clone()),
    };
    let original = ToolResult {
        content: vec![nested_first, nested_root_cause],
        is_error: true,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };

    let max_chars = 160;
    let out = block_on(apply_output_budget(
        original, "outer", "runner", max_chars, None,
    ));
    assert!(out.is_error);

    // Strip the trailing "[output truncated: ...]" note block added by apply_output_budget.
    let body = &out.content[..out.content.len() - 1];
    assert!(
        matches!(body.first(), Some(ContentBlock::Text { text }) if text.contains("earlier output omitted")),
        "expected omission marker at front of truncated error body: {body:?}"
    );
    let kept_nested = body.iter().find_map(|block| match block {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content,
            is_error,
            synthetic,
            failure: f,
        } if tool_call_id == "inner-2" => Some((tool_name, content, *is_error, *synthetic, f)),
        _ => None,
    });
    let (tool_name, content, is_error, synthetic, kept_failure) =
        kept_nested.expect("nested root-cause ToolResult structure must be preserved");
    assert_eq!(tool_name.as_deref(), Some("step_two"));
    assert!(is_error);
    assert!(synthetic);
    assert_eq!(kept_failure.as_ref(), Some(&failure));
    assert!(
        content.contains(&media),
        "zero-cost media block must survive"
    );
    assert!(
        content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("ROOT_CAUSE_BOOM"))),
        "trailing root cause text must survive: {content:?}"
    );

    fn count_chars(blocks: &[ContentBlock]) -> usize {
        blocks
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } => text.chars().count(),
                ContentBlock::Hint { hint } => hint.chars().count(),
                ContentBlock::ToolResult { content, .. } => count_chars(content),
                _ => 0,
            })
            .sum()
    }
    assert!(
        count_chars(body) <= max_chars,
        "truncated error body including omission marker must stay within max_chars={max_chars}, got {}",
        count_chars(body)
    );
}

#[test]
fn nested_error_result_small_budget_never_exceeds_max_chars() {
    let original = ToolResult {
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "inner".into(),
            tool_name: Some("cmd".into()),
            content: vec![ContentBlock::text("012345678901234567890123456789")],
            is_error: true,
            synthetic: true,
            failure: None,
        }],
        is_error: true,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let out = block_on(apply_output_budget(original, "outer", "runner", 10, None));
    let total_chars: usize = out
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => text.chars().count(),
            _ => 0,
        })
        .sum();
    assert!(
        total_chars <= 10,
        "exceeded max_chars=10: {:?}",
        out.content
    );
}
