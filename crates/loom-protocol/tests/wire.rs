use loom_core::{
    ArtifactRef, ContentBlock, InteractionResolution, MediaKind, MediaSource, Message,
    PendingInteraction, Role, StopReason, Usage,
};
use loom_protocol::*;
use serde_json::json;

fn artifact_ref() -> ArtifactRef {
    ArtifactRef {
        id: "blob-1".into(),
        location: ".loom/blobs/blob-1".into(),
        bytes: 42,
        sha256: Some("deadbeef".into()),
    }
}

fn assistant_message_with_media() -> Message {
    let mut message = Message::new(
        Role::Assistant,
        vec![
            ContentBlock::thinking("hmm"),
            ContentBlock::text("see image"),
            ContentBlock::media(
                MediaKind::Image,
                "image/png",
                MediaSource::Artifact(artifact_ref()),
            ),
        ],
    );
    message.usage = Some(Usage {
        input_tokens: 10,
        output_tokens: 20,
        cache_read_input_tokens: Some(1),
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    message.stop_reason = Some(StopReason::EndTurn);
    message
}

#[test]
fn initialize_roundtrip_and_capabilities_defaults() {
    let params = InitializeParams {
        client_info: ClientInfo {
            name: "loom-tui".into(),
            version: "0.1.0".into(),
        },
        protocol_version: PROTOCOL_VERSION,
        capabilities: Some(json!({"experimental": true})),
    };
    let line = to_line(&params);
    let parsed: InitializeParams = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(parsed, params);
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(value["client_info"]["name"], "loom-tui");
    assert_eq!(value["protocol_version"], 1);

    let result = InitializeResult {
        server_info: ServerInfo {
            name: "loom".into(),
            version: "0.1.0".into(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: EXTENSION_API_VERSION,
        capabilities: ServerCapabilities {
            attachments: true,
            streaming: StreamingCapabilities {
                text: true,
                thinking: true,
                tool_input: true,
                tool_output: true,
            },
            media: vec![MediaKind::Image],
            steering: vec!["steer".into(), "follow_up".into()],
            compaction_events: true,
            retry_events: true,
            methods: vec!["initialize".into(), "model/list".into()],
            durable_journal: true,
            ui_descriptors: vec!["status".into(), "render".into()],
            ui_rich_documents: true,
            ui_resources: true,
            permission_modes: Vec::new(),
            permission_mode_descriptors: Vec::new(),
            approval_recorder: true,
            input_queue: true,
            tasks: true,
        },
        workspace: None,
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["capabilities"]["media"][0], "image");
    assert_eq!(value["capabilities"]["streaming"]["tool_output"], true);
    assert_eq!(value["capabilities"]["methods"][0], "initialize");
    assert_eq!(value["capabilities"]["durable_journal"], true);
    assert_eq!(value["capabilities"]["approval_recorder"], true);
    assert!(value.get("workspace").is_none());
    let roundtrip: InitializeResult = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, result);

    // Missing capability fields deserialize to false/empty, including the
    // newer method list and durable journal flag for old servers.
    let sparse: ServerCapabilities =
        serde_json::from_value(json!({"attachments": true, "compaction_events": true})).unwrap();
    assert!(sparse.attachments);
    assert!(sparse.compaction_events);
    assert!(!sparse.streaming.text);
    assert!(sparse.media.is_empty());
    assert!(!sparse.retry_events);
    assert!(sparse.methods.is_empty());
    assert!(!sparse.durable_journal);
}

#[test]
fn session_params_roundtrip() {
    let cases = [
        serde_json::to_value(SessionCreateParams {
            model: Some("claude-sonnet".into()),
            cwd: None,
            profile: None,
        })
        .unwrap(),
        serde_json::to_value(SessionCreateParams {
            model: None,
            cwd: None,
            profile: None,
        })
        .unwrap(),
        serde_json::to_value(SessionLoadParams {
            session_id: "s1".into(),
            cwd: None,
        })
        .unwrap(),
        serde_json::to_value(SessionSubscribeParams {
            session_id: "s1".into(),
            after_seq: Some(4),
            log_epoch: Some(2),
        })
        .unwrap(),
        serde_json::to_value(SessionResumeParams {
            session_id: "s1".into(),
            after_seq: 4,
            log_epoch: 2,
        })
        .unwrap(),
        serde_json::to_value(SessionPromptParams {
            session_id: "s1".into(),
            parent_session_id: None,
            content: vec![
                PromptContent::Text {
                    text: "look".into(),
                },
                PromptContent::Attachment {
                    attachment: AttachmentRef {
                        artifact_ref: artifact_ref(),
                        name: "cat.png".into(),
                        media_type: "image/png".into(),
                        bytes: 42,
                        sha256: "abc".into(),
                        kind: MediaKind::Image,
                    },
                },
            ],
            streaming_behavior: StreamingBehavior::Steer,
            client_request_id: None,
            expected_revision: None,
        })
        .unwrap(),
        serde_json::to_value(SessionPromptParams {
            session_id: "child-1".into(),
            parent_session_id: Some("parent-1".into()),
            content: vec![PromptContent::Text { text: "hi".into() }],
            streaming_behavior: StreamingBehavior::Steer,
            client_request_id: None,
            expected_revision: None,
        })
        .unwrap(),
        serde_json::to_value(SessionCancelParams {
            session_id: "s1".into(),
            parent_session_id: None,
        })
        .unwrap(),
        serde_json::to_value(SessionCancelParams {
            session_id: "child-1".into(),
            parent_session_id: Some("parent-1".into()),
        })
        .unwrap(),
        serde_json::to_value(SessionCompactParams {
            session_id: "s1".into(),
            instructions: Some("preserve decisions".into()),
            client_request_id: None,
            expected_revision: None,
        })
        .unwrap(),
        serde_json::to_value(InteractionResolveParams {
            session_id: "s1".into(),
            interaction_id: "i1".into(),
            resolution: InteractionResolution::approved(),
            invocation_id: "inv-1".into(),
            operation_id: "op-1".into(),
            attempt: 1,
            argument_digest: "sha256:abc".into(),
        })
        .unwrap(),
        serde_json::to_value(AttachmentBeginParams {
            upload_id: "u1".into(),
            session_id: "s1".into(),
            name: "cat.png".into(),
            mime: "image/png".into(),
            total_bytes: 1024,
            total_chunks: 2,
            sha256: "abc".into(),
        })
        .unwrap(),
        serde_json::to_value(AttachmentChunkParams {
            upload_id: "u1".into(),
            chunk_index: 0,
            data_base64: "AAAA".into(),
        })
        .unwrap(),
        serde_json::to_value(AttachmentCommitParams {
            upload_id: "u1".into(),
        })
        .unwrap(),
        serde_json::to_value(AttachmentAbortParams {
            upload_id: "u1".into(),
        })
        .unwrap(),
        serde_json::to_value(ArtifactReadParams {
            artifact_ref: artifact_ref(),
            offset: 0,
            limit: 16,
        })
        .unwrap(),
        serde_json::to_value(ModelListParams { session_id: None }).unwrap(),
        serde_json::to_value(ModelListParams {
            session_id: Some("s1".into()),
        })
        .unwrap(),
        serde_json::to_value(SessionListParams::default()).unwrap(),
        serde_json::to_value(SessionSetModelParams {
            session_id: "s1".into(),
            model: "claude-sonnet".into(),
            provider: None,
            save_as_default: false,
        })
        .unwrap(),
        serde_json::to_value(SessionSetPermissionModeParams {
            session_id: "s1".into(),
            mode: "accept-edits".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionSetThinkingParams {
            session_id: "s1".into(),
            level: "high".into(),
            save_as_default: false,
        })
        .unwrap(),
        serde_json::to_value(SessionForkParams {
            session_id: "s1".into(),
            from_entry_id: Some("e1".into()),
            profile: None,
            client_request_id: None,
            expected_revision: None,
        })
        .unwrap(),
        serde_json::to_value(SessionSetNameParams {
            session_id: "s1".into(),
            name: "notes".into(),
            client_request_id: None,
            expected_revision: None,
        })
        .unwrap(),
        serde_json::to_value(SessionDeleteParams {
            session_id: "s1".into(),
            client_request_id: None,
            expected_revision: None,
        })
        .unwrap(),
    ];
    for value in cases {
        // Every params object roundtrips through JSON unchanged.
        let value: serde_json::Value = value;
        let text = serde_json::to_string(&value).unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, value);
    }

    let prompt: SessionPromptParams = serde_json::from_value(json!({
        "session_id": "s1",
        "content": [
            {"type": "text", "text": "hi"},
            {
                "type": "attachment",
                "ref": {"id": "blob-1", "location": ".loom/blobs/blob-1", "bytes": 42},
                "name": "cat.png",
                "media_type": "image/png",
                "bytes": 42,
                "sha256": "abc",
                "kind": "image"
            }
        ],
        "streaming_behavior": "follow_up"
    }))
    .unwrap();
    assert_eq!(prompt.streaming_behavior, StreamingBehavior::FollowUp);
    assert_eq!(
        prompt.content[1],
        PromptContent::Attachment {
            attachment: AttachmentRef {
                artifact_ref: ArtifactRef {
                    id: "blob-1".into(),
                    location: ".loom/blobs/blob-1".into(),
                    bytes: 42,
                    sha256: None,
                },
                name: "cat.png".into(),
                media_type: "image/png".into(),
                bytes: 42,
                sha256: "abc".into(),
                kind: MediaKind::Image,
            }
        }
    );
    let serialized = serde_json::to_value(PromptContent::Attachment {
        attachment: AttachmentRef {
            artifact_ref: ArtifactRef {
                id: "blob-1".into(),
                location: ".loom/blobs/blob-1".into(),
                bytes: 42,
                sha256: None,
            },
            name: "cat.png".into(),
            media_type: "image/png".into(),
            bytes: 42,
            sha256: "abc".into(),
            kind: MediaKind::Image,
        },
    })
    .unwrap();
    assert_eq!(serialized["type"], "attachment");
    assert_eq!(serialized["ref"]["id"], "blob-1");
    assert_eq!(serialized["name"], "cat.png");
    assert_eq!(serialized["media_type"], "image/png");
    assert_eq!(serialized["bytes"], 42);
    assert_eq!(serialized["sha256"], "abc");
    assert_eq!(serialized["kind"], "image");
    assert!(serialized.get("attachment").is_none());

    let read: ArtifactReadParams = serde_json::from_value(json!({
        "ref": {"id": "blob-1", "location": "loc", "bytes": 1},
        "offset": 3,
        "limit": 9
    }))
    .unwrap();
    assert_eq!(read.artifact_ref.id, "blob-1");
    assert_eq!(read.offset, 3);

    let create: SessionCreateParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(create, SessionCreateParams::default());

    // Defaultable list params and optional fields.
    let model_list: ModelListParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(model_list, ModelListParams::default());
    let session_list: SessionListParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(session_list, SessionListParams::default());
    let fork: SessionForkParams = serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(fork.from_entry_id, None);
}

#[test]
fn session_info_without_metadata_roundtrips() {
    let minimal: SessionInfo = serde_json::from_value(json!({})).unwrap();
    assert_eq!(minimal, SessionInfo::default());
    assert!(minimal.metadata.is_empty());
    assert_eq!(serde_json::to_value(&minimal).unwrap(), json!({}));

    let value = json!({
        "metadata": {"app": "assistant", "count": 2}
    });
    let info: SessionInfo = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(info.metadata["app"], json!("assistant"));
    assert_eq!(serde_json::to_value(&info).unwrap(), value);
}

#[test]
fn results_roundtrip_and_wire_names() {
    let attachment = AttachmentRef {
        artifact_ref: artifact_ref(),
        name: "cat.png".into(),
        media_type: "image/png".into(),
        bytes: 42,
        sha256: "abc".into(),
        kind: MediaKind::Image,
    };

    let mut info = SessionInfo::default();
    info.name = Some("notes".into());
    info.model = Some("claude".into());
    info.permission_mode = Some("default".into());
    info.thinking_level = Some("high".into());
    info.context = Some(ContextUsage {
        prompt_tokens: 1200,
        context_window: 200_000,
        ..Default::default()
    });
    info.metadata.insert("host".into(), json!("notes"));
    let snapshot = Snapshot {
        session_id: "s1".into(),
        log_epoch: 3,
        seq: 9,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Running,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: Some(ActiveTurn {
            turn_id: "t1".into(),
            index: 1,
        }),
        active_work: None,
        tasks: Vec::new(),
        info,
        messages: vec![SnapshotMessage {
            entry_id: Some("e1".into()),
            message: assistant_message_with_media(),
        }],
        history_cursor: Some("e1".into()),
        pending_interactions: vec![PendingInteraction::tool_approval(
            "i1",
            "call-1",
            "bash",
            json!({"command": "ls"}),
            None,
        )],
        pending_ui_prompt_count: 1,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: vec![],
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    };
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["status"], "running");
    assert_eq!(value["active_turn"]["turn_id"], "t1");
    assert_eq!(value["info"]["model"], "claude");
    assert_eq!(value["info"]["metadata"]["host"], "notes");
    assert_eq!(value["info"]["context"]["prompt_tokens"], 1200);
    assert_eq!(value["messages"][0]["entry_id"], "e1");
    assert_eq!(value["history_cursor"], "e1");
    assert_eq!(
        value["messages"][0]["message"]["content"][2]["type"],
        "media"
    );
    assert_eq!(
        value["pending_interactions"][0]["kind"]["type"],
        "tool_approval"
    );
    let roundtrip: Snapshot = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, snapshot);

    let idle = Snapshot {
        session_id: "s1".into(),
        log_epoch: 0,
        seq: 0,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: vec![],
        history_cursor: None,
        pending_interactions: vec![],
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: vec![],
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    };
    let value = serde_json::to_value(&idle).unwrap();
    assert!(value.get("active_turn").is_none());
    assert!(value.get("history_cursor").is_none());
    assert!(value.get("usage").is_none());
    assert!(value["info"].get("model").is_none());
    assert_eq!(value["info"], json!({}));
    assert!(value["info"].get("plan").is_none());
    assert!(value["info"].get("metadata").is_none());
    assert_eq!(serde_json::from_value::<Snapshot>(value).unwrap(), idle);

    let results = [
        serde_json::to_value(SessionIdResult {
            session_id: "s1".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionLoadResult {
            snapshot: snapshot.clone(),
        })
        .unwrap(),
        serde_json::to_value(SessionSubscribeResult {
            snapshot: snapshot.clone(),
            replayed: true,
        })
        .unwrap(),
        serde_json::to_value(SessionPromptResult {
            turn_id: Some("t1".into()),
            queued: false,
        })
        .unwrap(),
        serde_json::to_value(SessionPromptResult {
            turn_id: None,
            queued: true,
        })
        .unwrap(),
        serde_json::to_value(SessionCancelResult {
            status: CancelStatus::NoActiveTurn,
        })
        .unwrap(),
        serde_json::to_value(SessionCompactResult {
            status: CompactStatus::Skipped,
        })
        .unwrap(),
        serde_json::to_value(InteractionResolveResult {
            interaction_id: "i1".into(),
            status: InteractionResolveStatus::AlreadyResolved,
        })
        .unwrap(),
        serde_json::to_value(AttachmentBeginResult {
            upload_id: "u1".into(),
            state: AttachmentBeginState::Committed,
            next_chunk_index: None,
            attachment_ref: Some(attachment.clone()),
        })
        .unwrap(),
        serde_json::to_value(AttachmentChunkResult {
            upload_id: "u1".into(),
            next_chunk_index: 1,
        })
        .unwrap(),
        serde_json::to_value(AttachmentCommitResult {
            attachment_ref: attachment.clone(),
        })
        .unwrap(),
        serde_json::to_value(AttachmentAbortResult {}).unwrap(),
        serde_json::to_value(ArtifactReadResult {
            data_base64: "AAAA".into(),
            total_bytes: 4,
            next_offset: Some(4),
        })
        .unwrap(),
        serde_json::to_value(ModelListResult {
            models: vec![ModelSummary {
                id: "claude-sonnet".into(),
                provider: "anthropic".into(),
                api: None,
                context_window: 200_000,
                max_output_tokens: 8192,
                capabilities: None,
                pricing: None,
                base_url_override: None,
                context_window_overridden: None,
            }],
        })
        .unwrap(),
        serde_json::to_value(SessionListResult {
            sessions: vec![SessionListEntry {
                session_id: "s1".into(),
                name: Some("notes".into()),
                leaf: Some("e2".into()),
                entry_count: 3,
                message_count: 2,
                updated_at: Some(1_700_000_000_000),
                model: Some("claude-sonnet".into()),
                last_user_message: Some("hi".into()),
                status: Some("idle".into()),
                resumable: false,
                relationship: Some(loom_protocol::results::SessionRelationship {
                    parent_session_id: Some("s0".into()),
                    kind: None,
                }),
                subsession: None,
            }],
        })
        .unwrap(),
        serde_json::to_value(SessionSetModelResult {
            session_id: "s1".into(),
            model: "claude-sonnet".into(),
            provider: None,
        })
        .unwrap(),
        serde_json::to_value(SessionSetPermissionModeResult {
            session_id: "s1".into(),
            mode: "accept-edits".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionSetThinkingResult {
            session_id: "s1".into(),
            thinking_level: "high".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionForkResult {
            session_id: "s1".into(),
            leaf: Some("e1".into()),
        })
        .unwrap(),
        serde_json::to_value(SessionSetNameResult {
            session_id: "s1".into(),
            name: "notes".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionDeleteResult {
            session_id: "s1".into(),
            deleted: true,
        })
        .unwrap(),
    ];
    for value in results {
        let text = serde_json::to_string(&value).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            value
        );
    }

    // Verify wire names for renamed `ref` fields and snake_case statuses.
    let attachment_value = serde_json::to_value(&attachment).unwrap();
    assert!(attachment_value.get("ref").is_some());
    assert!(attachment_value.get("artifact_ref").is_none());
    assert_eq!(attachment_value["kind"], "image");

    let begin = serde_json::to_value(AttachmentBeginResult {
        upload_id: "u1".into(),
        state: AttachmentBeginState::Committed,
        next_chunk_index: None,
        attachment_ref: Some(attachment.clone()),
    })
    .unwrap();
    assert_eq!(begin["state"], "committed");
    assert_eq!(begin["ref"]["ref"]["id"], "blob-1");
    assert!(begin.get("next_chunk_index").is_none());

    let commit = serde_json::to_value(AttachmentCommitResult {
        attachment_ref: attachment.clone(),
    })
    .unwrap();
    assert_eq!(commit["ref"]["name"], "cat.png");

    let cancel: SessionCancelResult =
        serde_json::from_value(json!({"status": "no_active_turn"})).unwrap();
    assert_eq!(cancel.status, CancelStatus::NoActiveTurn);
    let compact: SessionCompactResult =
        serde_json::from_value(json!({"status": "compacted"})).unwrap();
    assert_eq!(compact.status, CompactStatus::Compacted);
    let interaction: InteractionResolveResult =
        serde_json::from_value(json!({"interaction_id": "i1", "status": "unknown"})).unwrap();
    assert_eq!(interaction.status, InteractionResolveStatus::Unknown);

    let read: ArtifactReadResult = serde_json::from_value(json!({
        "data_base64": "AAAA",
        "total_bytes": 4
    }))
    .unwrap();
    assert_eq!(read.next_offset, None);

    let prompt_result: SessionPromptResult =
        serde_json::from_value(json!({"queued": true})).unwrap();
    assert_eq!(prompt_result.turn_id, None);

    // AttachmentRef with `ref` key deserializes.
    let decoded: AttachmentRef = serde_json::from_value(json!({
        "ref": {"id": "blob-1", "location": "loc", "bytes": 1, "sha256": "x"},
        "name": "a.txt",
        "media_type": "text/plain",
        "bytes": 1,
        "sha256": "x",
        "kind": "file"
    }))
    .unwrap();
    assert_eq!(decoded.kind, MediaKind::File);
    assert_eq!(decoded.artifact_ref.id, "blob-1");
}

#[test]
fn session_set_model_and_session_info_carry_optional_provider() {
    let params_json = json!({
        "session_id": "s1",
        "model": "shared-model",
        "provider": "provider-b"
    });
    let params: SessionSetModelParams = serde_json::from_value(params_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&params).unwrap(), params_json);

    let result_json = json!({
        "session_id": "s1",
        "model": "shared-model",
        "provider": "provider-b"
    });
    let result: SessionSetModelResult = serde_json::from_value(result_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&result).unwrap(), result_json);

    let info_json = json!({
        "model": "shared-model",
        "provider": "provider-b"
    });
    let info: SessionInfo = serde_json::from_value(info_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&info).unwrap(), info_json);
}
