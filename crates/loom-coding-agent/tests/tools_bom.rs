use loom_coding_agent::tools::{EditTool, ReadTool};
use loom_core::{CancellationToken, ContentBlock, Tool, ToolContext, ToolResult};
use serde_json::json;
use tempfile::tempdir;

fn ctx(tool: &str) -> ToolContext {
    ToolContext {
        call_id: "1".into(),
        tool_name: tool.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn read_display_and_edit_matching_agree_on_utf8_bom() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("bom.txt");
    std::fs::write(&file, "\u{feff}fn main() {}\n").unwrap();

    let read = ReadTool::new(dir.path());
    let result = read.execute(json!({"path": "bom.txt"}), ctx("read")).await;
    assert!(!result.is_error, "{:?}", result.error);
    let displayed = text_of(&result);
    assert_eq!(
        displayed, "1: fn main() {}",
        "BOM must not be shown in line 1"
    );

    let edit = EditTool::new(dir.path());
    let result = edit
        .execute(
            json!({
                "path": "bom.txt",
                "old_string": "fn main() {}",
                "new_string": "fn other() {}"
            }),
            ctx("edit"),
        )
        .await;
    assert!(!result.is_error, "edit failed: {:?}", result.error);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "\u{feff}fn other() {}\n"
    );
}
