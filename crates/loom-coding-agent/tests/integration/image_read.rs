use std::fs;
use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat};
use loom_coding_agent::render::Renderer;
use loom_coding_agent::tools::ReadTool;
use loom_core::{
    AgentEvent, CancellationToken, ContentBlock, MediaKind, MediaSource, Tool, ToolContext,
    ToolResult,
};
use serde_json::json;
use tempfile::tempdir;

fn encode_1x1(format: ImageFormat) -> Vec<u8> {
    let img = match format {
        ImageFormat::Jpeg => DynamicImage::new_rgb8(1, 1),
        _ => DynamicImage::new_rgba8(1, 1),
    };
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format)
        .expect("encode 1x1 test image");
    out
}

fn ctx() -> ToolContext {
    ToolContext {
        call_id: "1".into(),
        tool_name: "read".into(),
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
async fn read_returns_png_as_base64_media_block() {
    let dir = tempdir().unwrap();
    let bytes = encode_1x1(ImageFormat::Png);
    fs::write(dir.path().join("pixel.png"), &bytes).unwrap();
    let tool = ReadTool::new(dir.path());
    let result = tool.execute(json!({"path": "pixel.png"}), ctx()).await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(result.content.len(), 1);
    match &result.content[0] {
        ContentBlock::Media {
            kind,
            media_type,
            source,
            name,
        } => {
            assert_eq!(*kind, MediaKind::Image);
            assert_eq!(media_type, "image/png");
            assert_eq!(name.as_deref(), Some("pixel.png"));
            match source {
                MediaSource::Base64 { data } => {
                    assert_eq!(*data, STANDARD.encode(&bytes));
                    assert_eq!(STANDARD.decode(data).unwrap(), bytes);
                }
                other => panic!("expected base64 source, got {other:?}"),
            }
        }
        other => panic!("expected media block, got {other:?}"),
    }
}

#[tokio::test]
async fn read_detects_image_type_from_magic_bytes_over_extension() {
    let dir = tempdir().unwrap();
    let cases: [(&str, Vec<u8>, &str); 4] = [
        ("png.dat", encode_1x1(ImageFormat::Png), "image/png"),
        ("jpeg.dat", encode_1x1(ImageFormat::Jpeg), "image/jpeg"),
        ("gif.dat", encode_1x1(ImageFormat::Gif), "image/gif"),
        ("webp.dat", encode_1x1(ImageFormat::WebP), "image/webp"),
    ];
    let tool = ReadTool::new(dir.path());
    for (name, bytes, expected_type) in cases {
        fs::write(dir.path().join(name), &bytes).unwrap();
        let result = tool.execute(json!({"path": name}), ctx()).await;
        assert!(!result.is_error, "{name}: {result:?}");
        match &result.content[0] {
            ContentBlock::Media {
                media_type, source, ..
            } => {
                assert_eq!(media_type, expected_type, "{name}");
                assert!(matches!(source, MediaSource::Base64 { .. }), "{name}");
            }
            other => panic!("{name}: expected media block, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn read_rejects_corrupt_image_with_magic_header() {
    let dir = tempdir().unwrap();
    let corrupt = b"\x89PNG\r\n\x1a\ntruncated-garbage";
    fs::write(dir.path().join("corrupt.png"), corrupt).unwrap();
    let tool = ReadTool::new(dir.path());
    let result = tool.execute(json!({"path": "corrupt.png"}), ctx()).await;
    assert!(result.is_error, "corrupt PNG must fail decoding");
    assert_eq!(
        result.error.as_ref().map(|e| e.kind),
        Some(loom_core::ErrorKind::ToolError)
    );
}

#[tokio::test]
async fn read_does_not_treat_empty_or_invalid_image_files_as_media() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("empty.jpg"), b"").unwrap();
    fs::write(dir.path().join("fake.png"), "not an image\nline two\n").unwrap();
    fs::write(dir.path().join("garbage.jpg"), [0x00, 0x01, 0x02, 0xff]).unwrap();
    let tool = ReadTool::new(dir.path());

    let empty = tool.execute(json!({"path": "empty.jpg"}), ctx()).await;
    assert!(!empty.is_error, "{empty:?}");
    assert!(
        !empty
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Media { .. })),
        "empty jpg must not become image media: {empty:?}"
    );
    assert_eq!(text_of(&empty), "");

    let fake = tool.execute(json!({"path": "fake.png"}), ctx()).await;
    assert!(!fake.is_error, "{fake:?}");
    assert_eq!(text_of(&fake), "1: not an image\n2: line two");

    let garbage = tool.execute(json!({"path": "garbage.jpg"}), ctx()).await;
    assert!(
        !garbage
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Media { .. })),
        "invalid jpg must not become image media: {garbage:?}"
    );
}

#[tokio::test]
async fn read_rejects_oversize_image_with_tool_error() {
    let dir = tempdir().unwrap();
    let bytes = encode_1x1(ImageFormat::Png);
    fs::write(dir.path().join("big.png"), &bytes).unwrap();
    let tool = ReadTool::with_max_image_bytes(dir.path(), 16);
    let result = tool.execute(json!({"path": "big.png"}), ctx()).await;
    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains("exceeds maximum size"), "{text}");
    assert!(text.contains("big.png"), "{text}");
    let kind = result
        .error
        .as_ref()
        .map(|error| error.kind)
        .expect("structured error");
    assert_eq!(kind, loom_core::ErrorKind::ToolError);
}

#[tokio::test]
async fn read_text_files_keep_line_numbers() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("notes.txt"), "alpha\nbeta\n").unwrap();
    let tool = ReadTool::new(dir.path());
    let result = tool.execute(json!({"path": "notes.txt"}), ctx()).await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "1: alpha\n2: beta");
}

#[test]
fn renderer_shows_image_placeholder_for_media_tool_result() {
    let mut renderer = Renderer::new(Vec::new());
    renderer.render(&AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-1".to_string(),
        tool_name: "read".to_string(),
        result: ToolResult {
            content: vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Base64 {
                    data: "AAAA".to_string(),
                },
                name: Some("pixel.png".to_string()),
            }],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        },
        is_error: false,
    });
    renderer.flush();
    let output = String::from_utf8(renderer.into_inner()).unwrap();
    assert!(output.contains("[image]"), "{output}");
    assert!(!output.contains("AAAA"), "{output}");
}
