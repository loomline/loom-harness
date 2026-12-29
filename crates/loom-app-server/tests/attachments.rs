mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, spawn_server, spawn_server_with,
    upload,
};
use loom_app_server::attachments::sha256_hex;
use loom_core::{AgentEvent, ArtifactRef, ContentBlock, MediaKind, MediaSource};
use serde_json::{Value, json};

fn begin_params(
    session_id: &str,
    upload_id: &str,
    name: &str,
    mime: &str,
    total_bytes: usize,
    total_chunks: usize,
    sha: &str,
) -> Value {
    json!({
        "upload_id": upload_id,
        "session_id": session_id,
        "name": name,
        "mime": mime,
        "total_bytes": total_bytes,
        "total_chunks": total_chunks,
        "sha256": sha
    })
}

#[tokio::test]
async fn attachment_begin_validation_errors() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let sha = sha256_hex(b"abc");
    let session_id = create_session(&mut client).await;

    let empty_id = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "  ", "a", "image/png", 3, 1, &sha),
        )
        .await;
    assert_eq!(empty_id["code"], -32007);
    let zero_chunks = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "a", "image/png", 3, 0, &sha),
        )
        .await;
    assert_eq!(zero_chunks["code"], -32007);
    let too_many_chunks = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "a", "image/png", 3, 65, &sha),
        )
        .await;
    assert_eq!(too_many_chunks["code"], -32007);
    let too_big = client
        .call_err(
            "attachment/begin",
            begin_params(
                &session_id,
                "u1",
                "a",
                "image/png",
                20 * 1024 * 1024 + 1,
                64,
                &sha,
            ),
        )
        .await;
    assert_eq!(too_big["code"], -32007);
    let capacity = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "a", "image/png", 512 * 1024 + 1, 1, &sha),
        )
        .await;
    assert_eq!(capacity["code"], -32007);
    let bad_digest = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "a", "image/png", 3, 1, "abc"),
        )
        .await;
    assert_eq!(bad_digest["code"], -32007);
    let non_hex = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "a", "image/png", 3, 1, &"z".repeat(64)),
        )
        .await;
    assert_eq!(non_hex["code"], -32007);

    let unknown_session = client
        .call_err(
            "attachment/begin",
            begin_params("missing-session", "u1", "a", "image/png", 3, 1, &sha),
        )
        .await;
    assert_eq!(unknown_session["code"], -32002);
    let empty_name = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", " ", "image/png", 3, 1, &sha),
        )
        .await;
    assert_eq!(empty_name["code"], -32007);
    let bad_mime = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "a", "png", 3, 1, &sha),
        )
        .await;
    assert_eq!(bad_mime["code"], -32007);
    let zero_bytes = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u-empty", "a.png", "image/png", 0, 1, &sha),
        )
        .await;
    assert_eq!(zero_bytes["code"], -32007);
    assert!(
        zero_bytes["message"]
            .as_str()
            .unwrap()
            .contains("must not be empty")
    );
}

#[tokio::test]
async fn staging_chunks_commit_idempotency_and_abort() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_attachment_processor(std::sync::Arc::new(
            loom_app_server::PassthroughAttachmentProcessor,
        ));
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    let sha = sha256_hex(b"abc");
    let session_id = create_session(&mut client).await;

    let begin = client
        .call(
            "attachment/begin",
            begin_params(&session_id, "u1", "pic.png", "image/png", 3, 2, &sha),
        )
        .await;
    assert_eq!(begin["upload_id"], "u1");
    assert_eq!(begin["state"], "staging");
    assert_eq!(begin["next_chunk_index"], 0);

    // Identical metadata (digest comparison is case-insensitive) is idempotent.
    let repeat = client
        .call(
            "attachment/begin",
            begin_params(
                &session_id,
                "u1",
                "pic.png",
                "image/png",
                3,
                2,
                &sha.to_uppercase(),
            ),
        )
        .await;
    assert_eq!(repeat, begin);
    // Different metadata under the same upload id is an attachment error.
    let mismatch = client
        .call_err(
            "attachment/begin",
            begin_params(&session_id, "u1", "other.png", "image/png", 3, 2, &sha),
        )
        .await;
    assert_eq!(mismatch["code"], -32007);

    // Chunk errors.
    let unknown = client
        .call_err(
            "attachment/chunk",
            json!({"upload_id": "nope", "chunk_index": 0, "data_base64": "YQ=="}),
        )
        .await;
    assert_eq!(unknown["code"], -32007);
    let out_of_range = client
        .call_err(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 2, "data_base64": "YQ=="}),
        )
        .await;
    assert_eq!(out_of_range["code"], -32007);
    let bad_base64 = client
        .call_err(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": "!!!"}),
        )
        .await;
    assert_eq!(bad_base64["code"], -32007);
    let too_large_payload = STANDARD.encode(vec![0u8; 512 * 1024 + 1]);
    let too_large = client
        .call_err(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": too_large_payload}),
        )
        .await;
    assert_eq!(too_large["code"], -32007);

    let chunk = client
        .call(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": STANDARD.encode(b"ab")}),
        )
        .await;
    assert_eq!(chunk["upload_id"], "u1");
    assert_eq!(chunk["next_chunk_index"], 1);
    // Identical retry is fine; different data for a stored chunk is not.
    let same = client
        .call(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": STANDARD.encode(b"ab")}),
        )
        .await;
    assert_eq!(same["next_chunk_index"], 1);
    let different = client
        .call_err(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": STANDARD.encode(b"zz")}),
        )
        .await;
    assert_eq!(different["code"], -32007);

    // Missing chunk fails commit.
    let missing = client
        .call_err("attachment/commit", json!({"upload_id": "u1"}))
        .await;
    assert_eq!(missing["code"], -32007);
    assert!(
        missing["message"]
            .as_str()
            .unwrap()
            .contains("missing chunk 1")
    );

    client
        .call(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 1, "data_base64": STANDARD.encode(b"c")}),
        )
        .await;
    let committed = client
        .call("attachment/commit", json!({"upload_id": "u1"}))
        .await;
    let attachment_ref = &committed["ref"];
    assert_eq!(attachment_ref["ref"]["id"], sha);
    assert_eq!(attachment_ref["ref"]["location"], format!("memory://{sha}"));
    assert_eq!(attachment_ref["ref"]["bytes"], 3);
    assert_eq!(attachment_ref["ref"]["sha256"], sha);
    assert_eq!(attachment_ref["name"], "pic.png");
    assert_eq!(attachment_ref["media_type"], "image/png");
    assert_eq!(attachment_ref["bytes"], 3);
    assert_eq!(attachment_ref["sha256"], sha);
    assert_eq!(attachment_ref["kind"], "image");

    // Idempotent commit and begin report the committed state.
    let recommit = client
        .call("attachment/commit", json!({"upload_id": "u1"}))
        .await;
    assert_eq!(recommit, committed);
    let rebegin = client
        .call(
            "attachment/begin",
            begin_params(&session_id, "u1", "pic.png", "image/png", 3, 2, &sha),
        )
        .await;
    assert_eq!(rebegin["state"], "committed");
    assert_eq!(rebegin["ref"], committed["ref"]);
    assert!(rebegin.get("next_chunk_index").is_none());

    let chunk_after_commit = client
        .call_err(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": STANDARD.encode(b"ab")}),
        )
        .await;
    assert_eq!(chunk_after_commit["code"], -32007);

    let aborted = client
        .call("attachment/abort", json!({"upload_id": "u1"}))
        .await;
    assert_eq!(aborted, json!({}));
    let commit_after_abort = client
        .call_err("attachment/commit", json!({"upload_id": "u1"}))
        .await;
    assert_eq!(commit_after_abort["code"], -32007);
}

#[tokio::test]
async fn commit_checks_assembled_size_and_digest_and_infers_media_kind() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_attachment_processor(std::sync::Arc::new(
            loom_app_server::PassthroughAttachmentProcessor,
        ));
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    // Assembled length mismatch.
    let sha_abc = sha256_hex(b"abc");
    client
        .call(
            "attachment/begin",
            begin_params(&session_id, "u1", "a.png", "image/png", 4, 1, &sha_abc),
        )
        .await;
    client
        .call(
            "attachment/chunk",
            json!({"upload_id": "u1", "chunk_index": 0, "data_base64": STANDARD.encode(b"abc")}),
        )
        .await;
    let size_error = client
        .call_err("attachment/commit", json!({"upload_id": "u1"}))
        .await;
    assert_eq!(size_error["code"], -32007);
    assert!(
        size_error["message"]
            .as_str()
            .unwrap()
            .contains("assembled")
    );

    // Digest mismatch.
    let wrong_sha = sha256_hex(b"zzzz");
    client
        .call(
            "attachment/begin",
            begin_params(&session_id, "u2", "b.png", "image/png", 4, 1, &wrong_sha),
        )
        .await;
    client
        .call(
            "attachment/chunk",
            json!({"upload_id": "u2", "chunk_index": 0, "data_base64": STANDARD.encode(b"abcd")}),
        )
        .await;
    let digest_error = client
        .call_err("attachment/commit", json!({"upload_id": "u2"}))
        .await;
    assert_eq!(digest_error["code"], -32007);
    assert!(digest_error["message"].as_str().unwrap().contains("sha256"));

    // Media kind inference for audio, video, and generic files.
    for (upload_id, mime, expected) in [
        ("u3", "audio/mpeg", "audio"),
        ("u4", "video/mp4", "video"),
        ("u5", "application/pdf", "file"),
    ] {
        let bytes = upload_id.as_bytes();
        let sha = sha256_hex(bytes);
        client
            .call(
                "attachment/begin",
                begin_params(&session_id, upload_id, "f", mime, bytes.len(), 1, &sha),
            )
            .await;
        client
            .call(
                "attachment/chunk",
                json!({
                    "upload_id": upload_id,
                    "chunk_index": 0,
                    "data_base64": STANDARD.encode(bytes)
                }),
            )
            .await;
        let result = client
            .call("attachment/commit", json!({"upload_id": upload_id}))
            .await;
        assert_eq!(result["ref"]["kind"], expected);
    }
}

#[tokio::test]
async fn artifact_read_slices_clamps_and_maps_storage_errors() {
    let env = TestEnv::new(vec![]);
    let mut config = env
        .server_config()
        .with_attachment_processor(std::sync::Arc::new(
            loom_app_server::PassthroughAttachmentProcessor,
        ));
    config.max_artifact_read_bytes = 4;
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

    let first = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 0, "limit": 100}),
        )
        .await;
    // Limit is clamped to max_artifact_read_bytes.
    assert_eq!(first["data_base64"], STANDARD.encode(b"hell"));
    assert_eq!(first["total_bytes"], 11);
    assert_eq!(first["next_offset"], 4);

    let second = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 4, "limit": 100}),
        )
        .await;
    assert_eq!(second["data_base64"], STANDARD.encode(b"o wo"));
    assert_eq!(second["next_offset"], 8);

    let tail = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 8, "limit": 100}),
        )
        .await;
    assert_eq!(tail["data_base64"], STANDARD.encode(b"rld"));
    assert_eq!(tail["total_bytes"], 11);
    assert!(tail.get("next_offset").is_none());

    // Offset at or beyond EOF returns empty data with no next offset.
    let beyond = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 11, "limit": 4}),
        )
        .await;
    assert_eq!(beyond["data_base64"], "");
    assert!(beyond.get("next_offset").is_none());

    // Zero limit returns no bytes and no progress offset.
    let zero = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 0, "limit": 0}),
        )
        .await;
    assert_eq!(zero["data_base64"], "");
    assert!(zero.get("next_offset").is_none());

    // Missing artifact maps to storage_error (-32008) with LoomError data.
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

fn prompt_attachment_content(committed: &Value) -> Value {
    let mut item = committed["ref"].as_object().expect("ref object").clone();
    item.insert("type".to_string(), Value::String("attachment".to_string()));
    Value::Object(item)
}

#[tokio::test]
async fn prompt_attachment_builds_media_block_and_validates_blob() {
    let env = TestEnv::new(vec![RunBehavior::Script(vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd {
            message: assistant_with_usage("ok", None),
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed,
        },
    ])]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let bytes = b"\x89PNG\r\n\x1a\nfake image bytes";
    let committed = upload(
        &mut client,
        &session_id,
        "img-1",
        "pic.png",
        "image/png",
        bytes,
    )
    .await;
    let attachment_ref = &committed["ref"];
    let ref_id = attachment_ref["ref"]["id"].as_str().unwrap().to_string();
    let expected_artifact = ArtifactRef {
        id: ref_id.clone(),
        location: format!("memory://{ref_id}"),
        bytes: bytes.len(),
        sha256: Some(ref_id.clone()),
    };

    let prompt = client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [
                    {"type": "text", "text": "describe this"},
                    prompt_attachment_content(&committed)
                ],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert!(prompt["turn_id"].is_string());
    let events = client.until_agent_end().await;

    // The backend received a Media artifact block.
    let inputs = env.inputs();
    assert_eq!(inputs.len(), 1);
    assert_eq!(
        inputs[0].content,
        vec![
            ContentBlock::text("describe this"),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Artifact(expected_artifact.clone()),
                name: Some("pic.png".to_string()),
            }
        ]
    );

    // The user message end event carries the same media block.
    let user_message = events
        .iter()
        .find_map(|params| match &params.event {
            loom_protocol::SessionEvent::MessageEnd { message, .. }
                if message.role == loom_core::Role::User =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("user message end");
    assert_eq!(
        user_message.content,
        vec![
            ContentBlock::text("describe this"),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Artifact(expected_artifact.clone()),
                name: Some("pic.png".to_string()),
            }
        ]
    );

    // Artifact read returns the uploaded bytes.
    let read = client
        .call(
            "artifact/read",
            json!({"ref": expected_artifact, "offset": 0, "limit": 1024}),
        )
        .await;
    assert_eq!(
        STANDARD
            .decode(read["data_base64"].as_str().unwrap())
            .unwrap(),
        bytes
    );

    // A prompt attachment whose blob is missing is rejected.
    let mut bogus = attachment_ref.clone();
    bogus["ref"]["id"] = json!("missing-blob");
    bogus["ref"]["location"] = json!("memory://missing-blob");
    bogus["ref"]["bytes"] = json!(4);
    bogus["ref"]["sha256"] = json!("missing-blob");
    let mut bogus_content = bogus.as_object().unwrap().clone();
    bogus_content.insert("type".to_string(), Value::String("attachment".to_string()));
    let missing = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [Value::Object(bogus_content.clone())],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(missing["code"], -32007);

    // An unregistered session is reported before attachment blob validation.
    let unregistered = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": "unregistered-session",
                "content": [Value::Object(bogus_content)],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(unregistered["code"], -32002);
}

#[tokio::test]
async fn default_processor_rejects_unsupported_mime_and_spoofed_headers() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    for (upload_id, name, mime, bytes) in [
        ("bad-md", "notes.md", "text/markdown", b"# hello".as_slice()),
        ("bad-txt", "notes.txt", "text/plain", b"hello".as_slice()),
        (
            "bad-bin",
            "blob.bin",
            "application/octet-stream",
            b"\x00\x01\x02".as_slice(),
        ),
        (
            "spoof-png",
            "fake.png",
            "image/png",
            b"# not actually a png".as_slice(),
        ),
        (
            "spoof-pdf",
            "fake.pdf",
            "application/pdf",
            b"not actually a pdf".as_slice(),
        ),
    ] {
        let sha = sha256_hex(bytes);
        client
            .call(
                "attachment/begin",
                begin_params(&session_id, upload_id, name, mime, bytes.len(), 1, &sha),
            )
            .await;
        client
            .call(
                "attachment/chunk",
                json!({
                    "upload_id": upload_id,
                    "chunk_index": 0,
                    "data_base64": STANDARD.encode(bytes)
                }),
            )
            .await;
        let err = client
            .call_err("attachment/commit", json!({"upload_id": upload_id}))
            .await;
        assert_eq!(err["code"], -32007, "expected rejection for {upload_id}");
    }
}

#[tokio::test]
async fn prompt_rejects_attachment_owned_by_another_session() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_a = create_session(&mut client).await;
    let session_b = create_session(&mut client).await;
    let bytes = b"\x89PNG\r\n\x1a\nowned-by-a";
    let committed = upload(
        &mut client,
        &session_a,
        "img-a",
        "a.png",
        "image/png",
        bytes,
    )
    .await;

    let err = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_b,
                "content": [prompt_attachment_content(&committed)],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(err["code"], -32007);
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("does not belong to session")
    );
}
