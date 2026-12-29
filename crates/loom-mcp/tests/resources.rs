mod common;

use std::sync::Arc;

use common::{MockTransport, initialize_result};
use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, MediaSource};
use loom_mcp::{McpClient, McpResource, parse_resource_read_result};
use serde_json::{Value, json};

fn media(kind: MediaKind, media_type: &str, data: &str) -> ContentBlock {
    ContentBlock::media(
        kind,
        media_type,
        MediaSource::Base64 {
            data: data.to_string(),
        },
    )
}

#[tokio::test]
async fn list_resources_paginates_with_next_cursor() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/list");
        if params.get("cursor").and_then(Value::as_str) == Some("page-2") {
            Ok(json!({
                "resources": [
                    {
                        "uri": "file:///b.png",
                        "name": "b",
                        "description": "Second resource",
                        "mimeType": "image/png"
                    }
                ]
            }))
        } else {
            Ok(json!({
                "resources": [{"uri": "file:///a.txt"}],
                "nextCursor": "page-2"
            }))
        }
    }));
    let client = McpClient::from_transport(transport.clone()).await.unwrap();
    let resources = client.list_resources().await.unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0].uri, "file:///a.txt");
    assert_eq!(resources[0].name, None);
    assert_eq!(resources[0].description, None);
    assert_eq!(resources[0].mime_type, None);
    assert_eq!(resources[1].uri, "file:///b.png");
    assert_eq!(resources[1].name.as_deref(), Some("b"));
    assert_eq!(resources[1].description.as_deref(), Some("Second resource"));
    assert_eq!(resources[1].mime_type.as_deref(), Some("image/png"));

    let requests = transport.requests();
    assert_eq!(requests[1], ("resources/list".to_string(), json!({})));
    assert_eq!(
        requests[2],
        ("resources/list".to_string(), json!({"cursor": "page-2"}))
    );
}

#[tokio::test]
async fn list_resources_stops_on_repeated_cursor() {
    let transport = Arc::new(MockTransport::new(|method, _params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/list");
        Ok(json!({
            "resources": [{"uri": "file:///loop"}],
            "nextCursor": "same"
        }))
    }));
    let client = McpClient::from_transport(transport.clone()).await.unwrap();
    let resources = client.list_resources().await.unwrap();
    // First request has no cursor; the second sends "same", returns "same"
    // again, and the seen-set guard stops the loop.
    assert_eq!(resources.len(), 2);
    assert_eq!(transport.requests().len(), 3); // initialize + 2 list pages
}

#[tokio::test]
async fn list_resources_malformed_and_rpc_error_are_protocol_errors() {
    let transport = Arc::new(MockTransport::new(|method, _params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/list");
        Err(LoomError::tool("mcp error -32601: method not found"))
    }));
    let client = McpClient::from_transport(transport).await.unwrap();
    let err = client.list_resources().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32601: method not found");

    let malformed = Arc::new(MockTransport::new(|method, _params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        Ok(json!({"resources": "not-an-array"}))
    }));
    let client = McpClient::from_transport(malformed).await.unwrap();
    let err = client.list_resources().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    assert!(err.message.contains("invalid resources/list result"));
}

#[tokio::test]
async fn read_resource_maps_text_and_media_blocks() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/read");
        match params["uri"].as_str() {
            Some("file:///hello.txt") => Ok(json!({
                "contents": [
                    {"uri": "file:///hello.txt", "mimeType": "text/plain", "text": "hello"}
                ]
            })),
            Some("file:///pic.png") => Ok(json!({
                "contents": [
                    {"uri": "file:///pic.png", "mimeType": "image/png", "blob": "aGVsbG8="}
                ]
            })),
            Some("file:///doc.pdf") => Ok(json!({
                "contents": [
                    {"uri": "file:///doc.pdf", "mimeType": "application/pdf", "blob": "JVBERi0="}
                ]
            })),
            Some("file:///mixed") => Ok(json!({
                "contents": [
                    {"uri": "file:///mixed", "text": "note"},
                    {"uri": "file:///mixed", "mimeType": "audio/wav", "blob": "aGk="},
                    {"uri": "file:///mixed", "mimeType": "video/mp4", "blob": "dmlk"},
                    {"uri": "file:///mixed", "mimeType": "application/octet-stream", "blob": "Ymlu"}
                ]
            })),
            Some("file:///blob-no-mime") => Ok(json!({
                "contents": [{"uri": "file:///blob-no-mime", "blob": "aGk="}]
            })),
            other => panic!("unexpected uri {other:?}"),
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();

    let text = client.read_resource("file:///hello.txt").await.unwrap();
    assert_eq!(text, vec![ContentBlock::text("hello")]);

    let image = client.read_resource("file:///pic.png").await.unwrap();
    assert_eq!(
        image,
        vec![media(MediaKind::Image, "image/png", "aGVsbG8=")]
    );

    let pdf = client.read_resource("file:///doc.pdf").await.unwrap();
    assert_eq!(
        pdf,
        vec![media(MediaKind::File, "application/pdf", "JVBERi0=")]
    );

    let mixed = client.read_resource("file:///mixed").await.unwrap();
    assert_eq!(
        mixed,
        vec![
            ContentBlock::text("note"),
            media(MediaKind::Audio, "audio/wav", "aGk="),
            media(MediaKind::Video, "video/mp4", "dmlk"),
            media(MediaKind::File, "application/octet-stream", "Ymlu"),
        ]
    );

    // The spec marks mimeType optional on blob contents; fall back to a
    // generic binary media type instead of rejecting the read.
    let no_mime = client.read_resource("file:///blob-no-mime").await.unwrap();
    assert_eq!(
        no_mime,
        vec![media(MediaKind::File, "application/octet-stream", "aGk=")]
    );
}

#[tokio::test]
async fn read_resource_rejects_malformed_results() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/read");
        match params["uri"].as_str() {
            Some("missing-contents") => Ok(json!({})),
            Some("bad-contents") => Ok(json!({"contents": "nope"})),
            Some("both") => Ok(json!({
                "contents": [{"uri": "x", "mimeType": "text/plain", "text": "hi", "blob": "aGk="}]
            })),
            Some("neither") => Ok(json!({"contents": [{"uri": "x"}]})),
            Some("non-object") => Ok(json!({"contents": ["raw"]})),
            Some("bad-text") => Ok(json!({"contents": [{"uri": "x", "text": 7}]})),
            Some("bad-blob") => Ok(json!({
                "contents": [{"uri": "x", "mimeType": "image/png", "blob": 7}]
            })),
            Some("remote-error") => Err(LoomError::tool("mcp error -32000: boom")),
            other => panic!("unexpected uri {other:?}"),
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();

    let err = client.read_resource("missing-contents").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    assert!(
        err.message.contains("missing contents array"),
        "{}",
        err.message
    );

    let err = client.read_resource("bad-contents").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("contents must be an array"));

    let err = client.read_resource("both").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    assert!(
        err.message
            .contains("resource content has both text and blob"),
        "{}",
        err.message
    );

    let err = client.read_resource("neither").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("missing text or blob"));

    let err = client.read_resource("non-object").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("content entry must be an object"));

    let err = client.read_resource("bad-text").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("text content must be a string"));

    let err = client.read_resource("bad-blob").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("blob content must be a string"));

    let err = client.read_resource("remote-error").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.retryable);
    assert_eq!(err.message, "mcp error -32000: boom");
}

#[test]
fn resource_serde_and_parsing_helper() {
    let resource: McpResource = serde_json::from_value(json!({"uri": "file:///a"})).unwrap();
    assert_eq!(resource.uri, "file:///a");
    assert_eq!(resource.name, None);
    assert_eq!(resource.description, None);
    assert_eq!(resource.mime_type, None);

    let resource: McpResource = serde_json::from_value(json!({
        "uri": "file:///b",
        "name": "b",
        "description": "desc",
        "mimeType": "text/plain"
    }))
    .unwrap();
    let encoded = serde_json::to_value(&resource).unwrap();
    assert_eq!(
        encoded,
        json!({
            "uri": "file:///b",
            "name": "b",
            "description": "desc",
            "mimeType": "text/plain"
        })
    );

    let blocks = parse_resource_read_result(json!({
        "contents": [{"uri": "file:///a", "text": "hello"}]
    }))
    .unwrap();
    assert_eq!(blocks, vec![ContentBlock::text("hello")]);

    let empty = parse_resource_read_result(json!({"contents": []})).unwrap();
    assert!(empty.is_empty());

    let err = parse_resource_read_result(json!([])).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert_eq!(err.phase, Some(ErrorPhase::Protocol));
    assert!(err.message.contains("expected an object"));
}

#[tokio::test]
async fn read_resource_decodes_text_mime_blobs_as_text() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/read");
        match params["uri"].as_str() {
            Some("file:///note.txt") => Ok(json!({
                "contents": [
                    {"uri": "file:///note.txt", "mimeType": "text/plain; charset=utf-8", "blob": "aGVsbG8="}
                ]
            })),
            Some("file:///data.json") => Ok(json!({
                "contents": [
                    {"uri": "file:///data.json", "mimeType": "application/json", "blob": "eyJhIjoxfQ=="}
                ]
            })),
            other => panic!("unexpected uri {other:?}"),
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();

    let note = client.read_resource("file:///note.txt").await.unwrap();
    assert_eq!(note, vec![ContentBlock::text("hello")]);

    let data = client.read_resource("file:///data.json").await.unwrap();
    assert_eq!(data, vec![ContentBlock::text("{\"a\":1}")]);
}

#[tokio::test]
async fn read_resource_decodes_json_suffix_and_xml_text_blobs() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/read");
        match params["uri"].as_str() {
            Some("file:///api") => Ok(json!({
                "contents": [
                    {"uri": "file:///api", "mimeType": "application/vnd.api+json", "blob": "e30="}
                ]
            })),
            Some("file:///feed") => Ok(json!({
                "contents": [
                    {"uri": "file:///feed", "mimeType": "application/atom+xml", "blob": "PGZlZWQvPg=="}
                ]
            })),
            other => panic!("unexpected uri {other:?}"),
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();
    assert_eq!(
        client.read_resource("file:///api").await.unwrap(),
        vec![ContentBlock::text("{}")]
    );
    assert_eq!(
        client.read_resource("file:///feed").await.unwrap(),
        vec![ContentBlock::text("<feed/>")]
    );
}

#[tokio::test]
async fn list_resources_sorts_paginated_results_deterministically_by_uri() {
    let transport = Arc::new(MockTransport::new(|method, params| {
        if method == "initialize" {
            return Ok(initialize_result("mock", "0.1.0"));
        }
        assert_eq!(method, "resources/list");
        if params.get("cursor").and_then(Value::as_str) == Some("page-2") {
            Ok(json!({
                "resources": [
                    {"uri": "file:///a.txt", "name": "b"},
                    {"uri": "file:///b.txt", "name": "b"}
                ]
            }))
        } else {
            Ok(json!({
                "resources": [
                    {"uri": "file:///z.txt", "name": "z"},
                    {"uri": "file:///a.txt", "name": "a"}
                ],
                "nextCursor": "page-2"
            }))
        }
    }));
    let client = McpClient::from_transport(transport).await.unwrap();
    let resources = client.list_resources().await.unwrap();
    let ordered: Vec<(&str, Option<&str>)> = resources
        .iter()
        .map(|r| (r.uri.as_str(), r.name.as_deref()))
        .collect();
    assert_eq!(
        ordered,
        vec![
            ("file:///a.txt", Some("a")),
            ("file:///a.txt", Some("b")),
            ("file:///b.txt", Some("b")),
            ("file:///z.txt", Some("z")),
        ]
    );
}
