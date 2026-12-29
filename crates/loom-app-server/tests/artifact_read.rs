mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{TestEnv, create_session, spawn_server_with, upload};
use serde_json::{Value, json};

fn with_bytes(base: &Value, bytes: usize) -> Value {
    let mut reference = base.clone();
    reference["bytes"] = json!(bytes);
    reference
}

#[tokio::test]
async fn artifact_read_uses_stored_length_not_client_ref_bytes() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_attachment_processor(std::sync::Arc::new(
            loom_app_server::PassthroughAttachmentProcessor,
        ));
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let committed = upload(
        &mut client,
        &session_id,
        "up",
        "hello.txt",
        "text/plain",
        b"hello world",
    )
    .await;
    let artifact_ref = committed["ref"]["ref"].clone();
    assert_eq!(artifact_ref["bytes"], 11);

    // Normal read works and reports the actual stored size.
    let normal = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 0, "limit": 100}),
        )
        .await;
    assert_eq!(normal["data_base64"], STANDARD.encode(b"hello world"));
    assert_eq!(normal["total_bytes"], 11);
    assert!(normal.get("next_offset").is_none());

    // Spoofing a larger client-side length must not advertise a next offset
    // past the real end of the blob.
    let spoofed_large = with_bytes(&artifact_ref, 100);
    let at_end = client
        .call(
            "artifact/read",
            json!({"ref": spoofed_large, "offset": 11, "limit": 4}),
        )
        .await;
    assert_eq!(at_end["data_base64"], "");
    assert_eq!(at_end["total_bytes"], 11);
    assert!(at_end.get("next_offset").is_none());

    // Spoofing a smaller client-side length must not truncate pagination.
    let spoofed_small = with_bytes(&artifact_ref, 5);
    let first = client
        .call(
            "artifact/read",
            json!({"ref": spoofed_small, "offset": 0, "limit": 4}),
        )
        .await;
    assert_eq!(first["data_base64"], STANDARD.encode(b"hell"));
    assert_eq!(first["total_bytes"], 11);
    assert_eq!(first["next_offset"], 4);
    let second = client
        .call(
            "artifact/read",
            json!({"ref": spoofed_small, "offset": 4, "limit": 4}),
        )
        .await;
    assert_eq!(second["data_base64"], STANDARD.encode(b"o wo"));
    assert_eq!(second["total_bytes"], 11);
    assert_eq!(second["next_offset"], 8);
    let tail = client
        .call(
            "artifact/read",
            json!({"ref": spoofed_small, "offset": 8, "limit": 4}),
        )
        .await;
    assert_eq!(tail["data_base64"], STANDARD.encode(b"rld"));
    assert_eq!(tail["total_bytes"], 11);
    assert!(tail.get("next_offset").is_none());

    // A missing blob still maps to storage_error with a NotFound payload.
    let missing_ref = json!({
        "id": "deadbeef",
        "location": "memory://deadbeef",
        "bytes": 3,
        "sha256": null
    });
    let missing = client
        .call_err(
            "artifact/read",
            json!({"ref": missing_ref, "offset": 0, "limit": 4}),
        )
        .await;
    assert_eq!(missing["code"], -32008);
    assert_eq!(missing["data"]["kind"], "not_found");
}
