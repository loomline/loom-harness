use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_artifacts::{BlobStore, OutputBudgetConfig, OutputBudgetMiddleware, apply_output_budget};
use loom_core::ArtifactRef;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;
use loom_core::event::{AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, MediaKind, MediaSource, Message, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

#[derive(Default)]
struct MemoryStore {
    blobs: Mutex<Vec<Vec<u8>>>,
}

#[async_trait]
impl BlobStore for MemoryStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let mut blobs = self.blobs.lock().unwrap();
        let id = format!("art-{}", blobs.len() + 1);
        let len = bytes.len();
        blobs.push(bytes);
        Ok(ArtifactRef {
            id: id.clone(),
            location: format!("memory://{id}"),
            bytes: len,
            sha256: None,
        })
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        Ok(artifact.bytes as u64)
    }

    async fn read(
        &self,
        _artifact: &ArtifactRef,
        _offset: usize,
        _limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        Ok(Vec::new())
    }
}

struct FailingStore;

#[async_trait]
impl BlobStore for FailingStore {
    async fn put(&self, _bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        Err(LoomError::session("disk full"))
    }

    async fn len(&self, _artifact: &ArtifactRef) -> Result<u64, LoomError> {
        Err(LoomError::session("disk full"))
    }

    async fn read(
        &self,
        _artifact: &ArtifactRef,
        _offset: usize,
        _limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        Err(LoomError::session("disk full"))
    }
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
fn store_error_fails_closed_within_budget_and_records_spill_error_metadata() {
    let original_text = format!("BEGIN_SENTINEL_{}_END_SENTINEL", "x".repeat(400));
    let original = ToolResult::text(original_text.clone());
    let max_chars = 140;
    let out = block_on(apply_output_budget(
        original,
        "c1",
        "big",
        max_chars,
        Some(&FailingStore),
    ));
    assert!(
        !out.is_error,
        "spill failure must not turn tool output into tool error"
    );
    let emitted = top_texts(&out.content).concat();
    assert!(
        emitted.chars().count() <= max_chars,
        "spill failure must still fail closed within max_chars={max_chars}, got {}: {emitted:?}",
        emitted.chars().count()
    );
    assert!(
        emitted.contains("artifact spill failed: disk full"),
        "expected explicit spill failure notice: {emitted:?}"
    );
    let metadata = out
        .structured_output
        .as_ref()
        .expect("spill error metadata must be recorded in structured_output");
    let spill_error = &metadata["output_budget_spill_error"];
    assert_eq!(spill_error["truncated"], json!(true));
    assert_eq!(
        spill_error["total_chars"],
        json!(original_text.chars().count())
    );
    assert_eq!(spill_error["max_output_chars"], json!(max_chars));
    assert!(
        spill_error["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("disk full")),
        "expected disk full error in metadata: {spill_error}"
    );
}

#[test]
fn store_error_preserves_existing_structured_output_and_truncates_for_agent() {
    let original_text = format!("alpha_{}_omega", "0123456789".repeat(30));
    let existing = ToolResult::text(original_text).with_structured_output(json!({"rows": 3}));
    let max_chars = 140;
    let out = block_on(apply_output_budget(
        existing,
        "c2",
        "query",
        max_chars,
        Some(&FailingStore),
    ));
    let emitted = top_texts(&out.content).concat();
    assert!(emitted.chars().count() <= max_chars, "{emitted:?}");
    assert!(emitted.contains("artifact spill failed: disk full"));
    let meta = out.structured_output.as_ref().expect("structured_output");
    assert_eq!(meta["rows"], json!(3));
    assert_eq!(meta["output_budget_spill_error"]["truncated"], json!(true));
    assert!(
        meta["output_budget_spill_error"]["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("disk full"))
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-fail-store", "big", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(BigTool))
        .middleware(Arc::new(OutputBudgetMiddleware::new(
            OutputBudgetConfig::new(80),
            Some(Arc::new(FailingStore)),
        )))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    let end_result = events.iter().find_map(|event| match event {
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            result,
            ..
        } if tool_call_id == "call-fail-store" => Some(result.clone()),
        _ => None,
    });
    let end_result = end_result.expect("ToolExecutionEnd event");
    let end_text = top_texts(&end_result.content).concat();
    assert!(
        end_text.chars().count() <= 80,
        "end result must stay <= 80 chars: {end_text:?}"
    );
    assert!(
        end_result
            .structured_output
            .as_ref()
            .and_then(|v| v["output_budget_spill_error"]["error"].as_str())
            .is_some_and(|msg| msg.contains("disk full"))
    );

    let requests = provider.requests();
    let delivered = requests[1]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "call-fail-store" => Some(content.clone()),
            _ => None,
        })
        .expect("tool result in second request");
    assert!(top_texts(&delivered).concat().chars().count() <= 80);
}

#[test]
fn store_error_preserves_non_object_structured_output_and_media_while_truncating() {
    let media = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".to_string(),
        source: MediaSource::Base64 {
            data: "ABCD".repeat(10),
        },
        name: Some("shot.png".to_string()),
    };
    let custom = ContentBlock::custom("citation", json!({"source": "doc-1"}));
    let original = ToolResult {
        content: vec![
            ContentBlock::text("FULL_MIXED_PAYLOAD_0123456789".repeat(10)),
            media.clone(),
            custom,
        ],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: Some(json!([1, 2, 3])),
    };

    let out = block_on(apply_output_budget(
        original,
        "c-mixed",
        "mixed",
        120,
        Some(&FailingStore),
    ));
    assert!(!out.is_error);
    assert!(
        out.content.contains(&media),
        "zero-cost media block must survive spill failure truncation"
    );
    let emitted = top_texts(&out.content).concat();
    assert!(emitted.chars().count() <= 120, "{emitted:?}");
    assert!(emitted.contains("artifact spill failed: disk full"));
    let meta = out
        .structured_output
        .as_ref()
        .expect("structured_output must be present");
    assert_eq!(meta["value"], json!([1, 2, 3]));
    assert_eq!(meta["output_budget_spill_error"]["truncated"], json!(true));
    assert!(
        meta["output_budget_spill_error"]["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("disk full"))
    );
}

#[test]
fn truncated_output_and_receipt_fit_within_max_chars_across_ascii_utf8_and_tiny_budgets() {
    let store = MemoryStore::default();
    let ascii = "abcdefghij".repeat(80);
    let utf8 = "😀é汉字".repeat(120);

    for payload in [&ascii, &utf8] {
        for max_chars in [0usize, 1, 5, 16, 40, 80, 140, 220, 400] {
            let out_no_store = block_on(apply_output_budget(
                ToolResult::text(payload.clone()),
                "c1",
                "tool",
                max_chars,
                None,
            ));
            let chars_no_store: usize = top_texts(&out_no_store.content)
                .iter()
                .map(|t| t.chars().count())
                .sum();
            assert!(
                chars_no_store <= max_chars,
                "no-store output ({chars_no_store}) exceeded max_chars={max_chars}"
            );

            let out_store = block_on(apply_output_budget(
                ToolResult::text(payload.clone()),
                "c1",
                "tool",
                max_chars,
                Some(&store),
            ));
            let chars_store: usize = top_texts(&out_store.content)
                .iter()
                .map(|t| t.chars().count())
                .sum();
            assert!(
                chars_store <= max_chars,
                "store output ({chars_store}) exceeded max_chars={max_chars}"
            );

            let out_fail = block_on(apply_output_budget(
                ToolResult::text(payload.clone()),
                "c1",
                "tool",
                max_chars,
                Some(&FailingStore),
            ));
            let chars_fail: usize = top_texts(&out_fail.content)
                .iter()
                .map(|t| t.chars().count())
                .sum();
            assert!(
                chars_fail <= max_chars,
                "spill-fail output ({chars_fail}) exceeded max_chars={max_chars}"
            );
        }
    }
}
