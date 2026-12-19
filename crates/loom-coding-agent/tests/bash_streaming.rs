use loom_coding_agent::tools::BashTool;
use loom_core::{CancellationToken, Tool, ToolContext, ToolResult, ToolUpdateSender};
use serde_json::{Value, json};
use tempfile::tempdir;

fn streaming_ctx() -> (
    ToolContext,
    futures::channel::mpsc::UnboundedReceiver<Value>,
) {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let ctx = ToolContext {
        call_id: "call-1".into(),
        tool_name: "bash".into(),
        cancel: CancellationToken::new(),
        updates: Some(ToolUpdateSender::new(tx)),
        nested_depth: 0,
    };
    (ctx, rx)
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn kind_of(update: &Value) -> &str {
    update["kind"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn bash_streams_stdout_and_stderr_deltas_without_losing_output() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, mut updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "printf 'out-one'; printf 'err-one' 1>&2; printf 'out-two'"}),
            ctx,
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let final_text = text_of(&result);
    // stdout and stderr arrive through separate pipes, so the combined text may
    // interleave them; per-stream ordering is asserted on the deltas below.
    for piece in ["out-one", "out-two", "err-one"] {
        assert!(
            final_text.contains(piece),
            "missing {piece:?} in {final_text:?}"
        );
    }

    let mut stdout = String::new();
    let mut stderr = String::new();
    while let Ok(update) = updates.try_recv() {
        match kind_of(&update) {
            "stdout_delta" => stdout.push_str(update["delta"].as_str().unwrap_or_default()),
            "stderr_delta" => stderr.push_str(update["delta"].as_str().unwrap_or_default()),
            other => panic!("unexpected update kind: {other}"),
        }
    }
    assert_eq!(stdout, "out-oneout-two");
    assert_eq!(stderr, "err-one");
}

#[tokio::test]
async fn bash_streams_incrementally_across_time() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, mut updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "printf 'first'; sleep 0.08; printf 'second'"}),
            ctx,
        )
        .await;
    assert!(!result.is_error, "{result:?}");

    let mut deltas = Vec::new();
    while let Ok(update) = updates.try_recv() {
        if kind_of(&update) == "stdout_delta" {
            deltas.push(update["delta"].as_str().unwrap_or_default().to_string());
        }
    }
    assert_eq!(deltas.concat(), "firstsecond");
    assert!(
        deltas.len() >= 2,
        "expected the coalescing window to flush before exit: {deltas:?}"
    );
    assert_eq!(text_of(&result), "firstsecond");
}

#[tokio::test]
async fn bash_streams_split_multibyte_utf8_without_replacement_chars() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, mut updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "printf '\\303'; sleep 0.12; printf '\\251'"}),
            ctx,
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(text_of(&result), "é");

    let mut streamed = String::new();
    while let Ok(update) = updates.try_recv() {
        if kind_of(&update) == "stdout_delta" {
            streamed.push_str(update["delta"].as_str().unwrap_or_default());
        }
    }
    assert_eq!(streamed, "é");
    assert!(
        !streamed.contains('\u{FFFD}'),
        "got replacement char: {streamed:?}"
    );
}

#[tokio::test]
async fn bash_streams_large_output_past_flush_threshold() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, mut updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "head -c 20000 /dev/zero | tr '\\0' 'a'"}),
            ctx,
        )
        .await;
    assert!(!result.is_error);
    let final_text = text_of(&result);
    assert_eq!(final_text.chars().count(), 20_000);

    let mut streamed = String::new();
    let mut chunks = 0;
    while let Ok(update) = updates.try_recv() {
        if kind_of(&update) == "stdout_delta" {
            streamed.push_str(update["delta"].as_str().unwrap_or_default());
            chunks += 1;
        }
    }
    assert_eq!(streamed.chars().count(), 20_000);
    assert!(chunks > 1, "large output should flush more than once");
}

#[tokio::test]
async fn bash_final_output_keeps_tail_and_spills_full_output() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "head -c 40000 /dev/zero | tr '\\0' 'a'"}),
            ctx,
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let final_text = text_of(&result);
    let prefix = "... (output truncated; full output: ";
    assert!(final_text.starts_with(prefix), "{final_text}");
    let rest = final_text.strip_prefix(prefix).unwrap();
    let (path, body) = rest.split_once(")\n").expect("marker close");
    let full = std::fs::read_to_string(path).expect("full output file");
    assert_eq!(full.chars().count(), 40_000);
    assert_eq!(body.chars().count(), 30_000);
    assert!(body.chars().all(|ch| ch == 'a'));
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn bash_without_update_channel_still_returns_output() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let ctx = ToolContext {
        call_id: "call-2".into(),
        tool_name: "bash".into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    };
    let result = tool.execute(json!({"command": "printf hi"}), ctx).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "hi");
}

#[tokio::test]
async fn bash_completes_when_background_descendant_keeps_pipes_open() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tool.execute(json!({"command": "(sleep 10) & echo done"}), ctx),
    )
    .await
    .expect("bash must not wait for a background descendant holding its pipes");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "background descendant must not keep the tool open"
    );
    assert!(!result.is_error, "{result:?}");
    assert_eq!(text_of(&result), "done");
}

#[tokio::test]
async fn bash_timeout_includes_partial_output() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "printf 'partial-before-timeout'; sleep 5", "timeout": 1}),
            ctx,
        )
        .await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("timed out"), "{text}");
    assert!(text.contains("partial-before-timeout"), "{text}");
}

#[tokio::test]
async fn bash_cancel_includes_partial_output() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let cancel = ctx.cancel.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let result = tool
        .execute(
            json!({"command": "printf 'partial-before-cancel'; sleep 5"}),
            ctx,
        )
        .await;
    handle.await.unwrap();
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("cancelled"), "{text}");
    assert!(text.contains("partial-before-cancel"), "{text}");
}

#[tokio::test]
async fn bash_cancel_while_running_stops_child() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let cancel = ctx.cancel.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let started = std::time::Instant::now();
    let result = tool.execute(json!({"command": "sleep 5"}), ctx).await;
    handle.await.unwrap();
    assert!(result.is_error);
    assert!(text_of(&result).contains("cancelled"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "cancelled command must not wait for the child"
    );
}

#[tokio::test]
async fn bash_preserves_stdout_stderr_arrival_order() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "printf A; sleep 0.1; printf B 1>&2; sleep 0.1; printf C; sleep 0.1; printf D 1>&2"}),
            ctx,
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(text_of(&result), "ABCD");
}

#[tokio::test]
async fn bash_streaming_updates_are_bounded_by_output_budget() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, mut updates) = streaming_ctx();
    let result = tool
        .execute(
            json!({"command": "head -c 100000 /dev/zero | tr '\\0' 'b'"}),
            ctx,
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let mut streamed = String::new();
    while let Ok(update) = updates.try_recv() {
        if kind_of(&update) == "stdout_delta" {
            streamed.push_str(update["delta"].as_str().unwrap_or_default());
        }
    }
    assert!(
        streamed.chars().count() <= 30_000 + "... (output truncated)".chars().count(),
        "streamed updates exceeded the output cap: {} chars",
        streamed.chars().count()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bash_reports_signal_exit_as_128_plus_signal() {
    let dir = tempdir().unwrap();
    let tool = BashTool::new(dir.path());
    let (ctx, _updates) = streaming_ctx();
    let result = tool.execute(json!({"command": "kill -TERM $$"}), ctx).await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("(exit code 143)"), "got: {text}");
}
