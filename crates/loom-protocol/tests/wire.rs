use loom_core::{
    AgentEndReason, ArtifactRef, CompactionOutcome, CompactionTrigger, ContentBlock, ErrorKind,
    InteractionResolution, LoomError, MediaKind, MediaSource, Message, PendingInteraction,
    RetryOutcome, Role, StopReason, ToolResult, Usage,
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
        budget_units: None,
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
        },
        workspace: None,
    };
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["capabilities"]["media"][0], "image");
    assert_eq!(value["capabilities"]["streaming"]["tool_output"], true);
    assert_eq!(value["capabilities"]["methods"][0], "initialize");
    assert_eq!(value["capabilities"]["durable_journal"], true);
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
        })
        .unwrap(),
        serde_json::to_value(SessionCreateParams { model: None }).unwrap(),
        serde_json::to_value(SessionLoadParams {
            session_id: "s1".into(),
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
        })
        .unwrap(),
        serde_json::to_value(SessionCancelParams {
            session_id: "s1".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionCompactParams {
            session_id: "s1".into(),
        })
        .unwrap(),
        serde_json::to_value(InteractionResolveParams {
            interaction_id: "i1".into(),
            resolution: InteractionResolution::approved(),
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
        serde_json::to_value(SessionListParams {}).unwrap(),
        serde_json::to_value(SessionSetModelParams {
            session_id: "s1".into(),
            model: "claude-sonnet".into(),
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
        })
        .unwrap(),
        serde_json::to_value(SessionForkParams {
            session_id: "s1".into(),
            from_entry_id: Some("e1".into()),
        })
        .unwrap(),
        serde_json::to_value(SessionPlanParams {
            session_id: "s1".into(),
            active: Some(true),
        })
        .unwrap(),
        serde_json::to_value(SessionPlanParams {
            session_id: "s1".into(),
            active: None,
        })
        .unwrap(),
        serde_json::to_value(SessionSetNameParams {
            session_id: "s1".into(),
            name: "notes".into(),
        })
        .unwrap(),
        serde_json::to_value(SessionDeleteParams {
            session_id: "s1".into(),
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
    let plan: SessionPlanParams = serde_json::from_value(json!({"session_id": "s1"})).unwrap();
    assert_eq!(plan.active, None);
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

    let snapshot = Snapshot {
        session_id: "s1".into(),
        log_epoch: 3,
        seq: 9,
        status: SessionStatus::Running,
        active_turn: Some(ActiveTurn {
            turn_id: "t1".into(),
            index: 1,
        }),
        info: SessionInfo {
            name: Some("notes".into()),
            model: Some("claude".into()),
            permission_mode: Some("default".into()),
            thinking_level: Some("high".into()),
            plan: SessionPlanState {
                active: true,
                contents: Some("plan body".into()),
            },
            context: Some(ContextUsage {
                prompt_tokens: 1200,
                context_window: 200_000,
            }),
        },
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
        usage: None,
        extension_states: vec![],
    };
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["status"], "running");
    assert_eq!(value["active_turn"]["turn_id"], "t1");
    assert_eq!(value["info"]["model"], "claude");
    assert_eq!(value["info"]["plan"]["active"], true);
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
        status: SessionStatus::Idle,
        active_turn: None,
        info: SessionInfo::default(),
        messages: vec![],
        history_cursor: None,
        pending_interactions: vec![],
        usage: None,
        extension_states: vec![],
    };
    let value = serde_json::to_value(&idle).unwrap();
    assert!(value.get("active_turn").is_none());
    assert!(value.get("history_cursor").is_none());
    assert!(value.get("usage").is_none());
    assert!(value["info"].get("model").is_none());
    assert_eq!(value["info"]["plan"], json!({"active": false}));
    assert!(
        value["info"]
            .get("plan")
            .and_then(|plan| plan.get("contents"))
            .is_none()
    );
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
                context_window: 200_000,
                max_output_tokens: 8192,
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
                parent_session_id: Some("s0".into()),
            }],
        })
        .unwrap(),
        serde_json::to_value(SessionSetModelResult {
            session_id: "s1".into(),
            model: "claude-sonnet".into(),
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
        serde_json::to_value(SessionPlanResult {
            session_id: "s1".into(),
            active: true,
            plan: Some("plan body".into()),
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

fn event_params(event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "s1".into(),
        seq: 7,
        event_id: "e7".into(),
        timestamp: 1_700_000_000_000,
        event,
    }
}

#[test]
fn every_session_event_variant_roundtrips_with_wire_type_name() {
    let err = LoomError::new(ErrorKind::RateLimit, "slow down")
        .with_retryable(true)
        .with_provider_code("rate_limit_error")
        .with_phase(loom_core::ErrorPhase::Stream)
        .with_details(json!({"provider": "anthropic"}));

    let cases: Vec<(SessionEvent, &str)> = vec![
        (SessionEvent::AgentStart, "agent_start"),
        (
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            },
            "agent_end",
        ),
        (
            SessionEvent::StateChanged {
                info: SessionInfo {
                    model: Some("claude".into()),
                    ..Default::default()
                },
            },
            "state_changed",
        ),
        (
            SessionEvent::TurnStart {
                turn_id: "t1".into(),
                index: 0,
            },
            "turn_start",
        ),
        (
            SessionEvent::TurnEnd {
                turn_id: "t1".into(),
                index: 0,
                usage: Some(Usage::default()),
                stop_reason: Some(StopReason::ToolUse),
                reason: Some(AgentEndReason::Cancelled),
                context: Some(ContextUsage {
                    prompt_tokens: 50,
                    context_window: 200_000,
                }),
            },
            "turn_end",
        ),
        (
            SessionEvent::MessageStart {
                message_id: "m1".into(),
                role: Role::Assistant,
                turn_id: "t1".into(),
            },
            "message_start",
        ),
        (
            SessionEvent::MessageDelta {
                message_id: "m1".into(),
                delta: MessageDelta::TextDelta {
                    index: 0,
                    delta: "hi".into(),
                },
            },
            "message_delta",
        ),
        (
            SessionEvent::MessageEnd {
                message_id: "m1".into(),
                message: assistant_message_with_media(),
                context: Some(ContextUsage {
                    prompt_tokens: 50,
                    context_window: 200_000,
                }),
            },
            "message_end",
        ),
        (
            SessionEvent::ToolStart {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                arguments: json!({"command": "ls"}),
            },
            "tool_start",
        ),
        (
            SessionEvent::ToolUpdate {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                update: ToolUpdate::StdoutDelta {
                    delta: "out".into(),
                },
            },
            "tool_update",
        ),
        (
            SessionEvent::ToolEnd {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                result: ToolResult::text("ok"),
                is_error: false,
                error: None,
                duration_ms: Some(12),
                truncated: Some(TruncatedOutput {
                    total_bytes: 4096,
                    artifact_ref: artifact_ref(),
                }),
            },
            "tool_end",
        ),
        (
            SessionEvent::InteractionPending {
                interaction: PendingInteraction::user_input("i1", "which?"),
            },
            "interaction_pending",
        ),
        (
            SessionEvent::InteractionResolved {
                interaction_id: "i1".into(),
                resolution: InteractionResolution::answered("this"),
            },
            "interaction_resolved",
        ),
        (
            SessionEvent::RetryStart {
                attempt: 1,
                delay_ms: 500,
                reason: err.clone(),
                status_code: Some(429),
                provider_code: Some("rate_limit_error".into()),
            },
            "retry_start",
        ),
        (
            SessionEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Succeeded,
            },
            "retry_end",
        ),
        (
            SessionEvent::CompactionStart {
                trigger: CompactionTrigger::Manual,
            },
            "compaction_start",
        ),
        (
            SessionEvent::CompactionEnd {
                trigger: CompactionTrigger::Threshold {
                    estimated_tokens: 1234,
                },
                outcome: CompactionOutcome::Failed,
                error: Some(err.clone()),
                context: None,
            },
            "compaction_end",
        ),
        (
            SessionEvent::Error {
                error: err.clone(),
                turn_id: Some("t1".into()),
            },
            "error",
        ),
    ];

    for (event, type_name) in cases {
        let params = event_params(event);
        let line = to_line(&params);
        let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(value["event"]["type"], type_name);
        assert_eq!(value["session_id"], "s1");
        assert_eq!(value["seq"], 7);
        assert_eq!(value["event_id"], "e7");
        assert_eq!(value["timestamp"], 1_700_000_000_000u64);
        let decoded: SessionEventParams = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(decoded, params, "roundtrip failed for {type_name}");
    }
}

#[test]
fn optional_event_fields_are_omitted_when_none() {
    let params = event_params(SessionEvent::ToolEnd {
        tool_call_id: "c1".into(),
        tool_name: "bash".into(),
        result: ToolResult::error_kind(ErrorKind::ToolTimeout, "timed out"),
        is_error: true,
        error: None,
        duration_ms: None,
        truncated: None,
    });
    let value = serde_json::to_value(&params).unwrap();
    assert!(value["event"].get("error").is_none());
    assert!(value["event"].get("duration_ms").is_none());
    assert!(value["event"].get("truncated").is_none());
    // The nested ToolResult still carries its own structured error.
    assert_eq!(value["event"]["result"]["error"]["kind"], "tool_timeout");
    let decoded: SessionEventParams = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, params);

    let end = serde_json::to_value(event_params(SessionEvent::TurnEnd {
        turn_id: "t1".into(),
        index: 0,
        usage: None,
        stop_reason: None,
        reason: None,
        context: None,
    }))
    .unwrap();
    assert!(end["event"].get("usage").is_none());
    assert!(end["event"].get("stop_reason").is_none());
    assert!(end["event"].get("reason").is_none());
    assert!(end["event"].get("context").is_none());

    // TurnEnd deserializes without `reason` (older servers) and keeps it when set.
    let legacy_end: SessionEvent = serde_json::from_value(json!({
        "type": "turn_end",
        "turn_id": "t1",
        "index": 0
    }))
    .unwrap();
    assert_eq!(
        legacy_end,
        SessionEvent::TurnEnd {
            turn_id: "t1".into(),
            index: 0,
            usage: None,
            stop_reason: None,
            reason: None,
            context: None,
        }
    );
    let cancelled_end = serde_json::to_value(event_params(SessionEvent::TurnEnd {
        turn_id: "t1".into(),
        index: 0,
        usage: None,
        stop_reason: None,
        reason: Some(AgentEndReason::Cancelled),
        context: None,
    }))
    .unwrap();
    assert_eq!(cancelled_end["event"]["reason"], "cancelled");

    let end_compaction = serde_json::to_value(event_params(SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Overflow { attempt: 1 },
        outcome: CompactionOutcome::Skipped,
        error: None,
        context: None,
    }))
    .unwrap();
    assert!(end_compaction["event"].get("error").is_none());
    assert_eq!(end_compaction["event"]["trigger"]["type"], "overflow");
    assert_eq!(end_compaction["event"]["trigger"]["attempt"], 1);

    let retry = serde_json::to_value(event_params(SessionEvent::RetryStart {
        attempt: 2,
        delay_ms: 1000,
        reason: LoomError::provider("upstream"),
        status_code: None,
        provider_code: None,
    }))
    .unwrap();
    assert!(retry["event"].get("status_code").is_none());
    assert!(retry["event"].get("provider_code").is_none());

    let err = serde_json::to_value(event_params(SessionEvent::Error {
        error: LoomError::cancel(),
        turn_id: None,
    }))
    .unwrap();
    assert!(err["event"].get("turn_id").is_none());
}

#[test]
fn message_start_serializes_unit_variant_minimal() {
    let value = serde_json::to_value(event_params(SessionEvent::AgentStart)).unwrap();
    assert_eq!(value["event"], json!({"type": "agent_start"}));
    let value = serde_json::to_value(event_params(SessionEvent::AgentEnd {
        reason: AgentEndReason::Cancelled,
    }))
    .unwrap();
    assert_eq!(value["event"]["reason"], "cancelled");
}

#[test]
fn message_delta_wire_names_and_core_conversion() {
    use loom_core::event::MessageDelta as Core;

    let cases = [
        (
            Core::TextDelta {
                index: 0,
                delta: "a".into(),
            },
            json!({"type": "text_delta", "index": 0, "delta": "a"}),
        ),
        (
            Core::ThinkingDelta {
                index: 1,
                delta: "b".into(),
            },
            json!({"type": "thinking_delta", "index": 1, "delta": "b"}),
        ),
        (
            Core::SignatureDelta {
                index: 2,
                delta: "sig".into(),
            },
            json!({"type": "thinking_signature_delta", "index": 2, "delta": "sig"}),
        ),
        (
            Core::ToolCallStart {
                index: 3,
                id: "c1".into(),
                name: "bash".into(),
            },
            json!({"type": "tool_call_start", "index": 3, "id": "c1", "name": "bash"}),
        ),
        (
            Core::ToolCallArgsDelta {
                index: 3,
                delta: "{}".into(),
            },
            json!({"type": "tool_call_args_delta", "index": 3, "delta": "{}"}),
        ),
        (
            Core::BlockEnd { index: 4 },
            json!({"type": "block_end", "index": 4}),
        ),
    ];
    for (core, expected) in cases {
        let wire: MessageDelta = core.into();
        assert_eq!(serde_json::to_value(&wire).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<MessageDelta>(expected).unwrap(),
            wire
        );
    }

    // Protocol-owned delta rejects the core `signature_delta` name.
    assert!(
        serde_json::from_value::<MessageDelta>(
            json!({"type": "signature_delta", "index": 0, "delta": "x"})
        )
        .is_err()
    );
}

#[test]
fn tool_update_wire_names() {
    let cases = [
        (
            ToolUpdate::StdoutDelta {
                delta: "line\n".into(),
            },
            json!({"kind": "stdout_delta", "delta": "line\n"}),
        ),
        (
            ToolUpdate::StderrDelta {
                delta: "err".into(),
            },
            json!({"kind": "stderr_delta", "delta": "err"}),
        ),
        (
            ToolUpdate::Progress {
                data: json!({"current": 1, "total": 3}),
            },
            json!({"kind": "progress", "data": {"current": 1, "total": 3}}),
        ),
    ];
    for (update, expected) in cases {
        assert_eq!(serde_json::to_value(&update).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<ToolUpdate>(expected).unwrap(),
            update
        );
    }
}

#[test]
fn session_event_notification_wraps_params() {
    let params = event_params(SessionEvent::AgentStart);
    let notification = Notification::new(methods::SESSION_EVENT)
        .with_params(serde_json::to_value(&params).unwrap());
    let line = to_line(&notification);
    let incoming = parse_incoming(line.trim_end());
    match incoming {
        Incoming::Notification(parsed) => {
            assert_eq!(parsed.method, "session/event");
            let params: SessionEventParams =
                serde_json::from_value(parsed.params.unwrap()).unwrap();
            assert_eq!(params, self::event_params(SessionEvent::AgentStart));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn media_message_end_roundtrip_preserves_media() {
    let params = event_params(SessionEvent::MessageEnd {
        message_id: "m2".into(),
        message: Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: "c1".into(),
                tool_name: Some("read".into()),
                content: vec![
                    ContentBlock::text("file"),
                    ContentBlock::Media {
                        kind: MediaKind::Image,
                        media_type: "image/png".into(),
                        source: MediaSource::Base64 {
                            data: "iVBORw0KGgo=".into(),
                        },
                        name: Some("cat.png".into()),
                    },
                ],
                is_error: false,
            }],
        ),
        context: None,
    });
    let line = to_line(&params);
    assert_eq!(line.matches('\n').count(), 1);
    let decoded: SessionEventParams = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(decoded, params);
}
