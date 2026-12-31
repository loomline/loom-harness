use crate::app_server_support;
use loom_testing::ScriptedProvider;
use std::sync::Arc;

use crate::app_server_support::{
    attachment_prompt_content, create_session, spawn_server, test_config, text_prompt,
    text_response, tool_call_response, upload,
};
use loom_core::{AgentEndReason, ContentBlock, Message, ModelEvent, StopReason, Usage};
use loom_protocol::SessionEvent;
use loom_protocol::events::MessageDelta as ProtocolDelta;
use serde_json::{Value, json};
use tempfile::tempdir;

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

#[tokio::test]
async fn handshake_streaming_prompt_persistence_and_replay() {
    let (_dir, ws) = workspace();
    let mut final_message = Message::assistant_text("hello");
    final_message.stop_reason = Some(StopReason::EndTurn);
    final_message.usage = Some(Usage {
        input_tokens: 12,
        output_tokens: 3,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::ThinkingDelta {
            index: 0,
            delta: "plan".to_string(),
        },
        ModelEvent::SignatureDelta {
            index: 0,
            delta: "sig".to_string(),
        },
        ModelEvent::TextDelta {
            index: 1,
            delta: "hel".to_string(),
        },
        ModelEvent::TextDelta {
            index: 1,
            delta: "lo".to_string(),
        },
        ModelEvent::BlockEnd { index: 1 },
        ModelEvent::Message(final_message),
    ]]));
    let (mut client, _handle) = spawn_server(&ws, test_config(), Some(provider.clone()));
    let init = client.initialize().await;
    assert_eq!(init["protocol_version"], 1);
    assert_eq!(init["server_info"]["name"], "loom-app-server");

    let session_id = create_session(&mut client).await;
    let prompt = client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hi there", "follow_up"),
        )
        .await;
    let turn_id = prompt["turn_id"].as_str().expect("turn id").to_string();
    assert_eq!(prompt["queued"], false);
    let events = client.until_agent_end().await;

    let seqs: Vec<u64> = events.iter().map(|params| params.seq).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    let ids: std::collections::HashSet<&str> = events
        .iter()
        .map(|params| params.event_id.as_str())
        .collect();
    assert_eq!(ids.len(), events.len());
    for params in &events {
        assert_eq!(params.session_id, session_id);
        assert!(params.timestamp > 0);
    }

    let user_start = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageStart {
                message_id,
                role,
                turn_id: tid,
            } if *role == loom_core::Role::User => Some((message_id.clone(), tid.clone())),
            _ => None,
        })
        .expect("user message_start");
    assert_eq!(user_start.1, turn_id);
    let user_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } if message.role == loom_core::Role::User => {
                Some((message_id.clone(), message.clone()))
            }
            _ => None,
        })
        .expect("user message_end");
    assert_eq!(user_end.0, user_start.0);
    assert_eq!(user_end.1.content, vec![ContentBlock::text("hi there")]);

    assert_eq!(events[0].event, SessionEvent::AgentStart);
    match &events[1].event {
        SessionEvent::TurnStart {
            turn_id: tid,
            index,
        } => {
            assert_eq!(tid, &turn_id);
            // The coding-agent loop numbers turns from 1.
            assert_eq!(*index, 1);
        }
        other => panic!("expected turn_start, got {other:?}"),
    }
    assert!(
        matches!(
            &events[2].event,
            SessionEvent::MessageStart {
                message_id,
                role: loom_core::Role::User,
                turn_id: tid,
            } if message_id == &user_start.0 && tid == &turn_id
        ),
        "expected post-commit user message_start at events[2], got {:?}",
        events[2].event
    );
    assert!(
        matches!(
            &events[3].event,
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } if message_id == &user_end.0 && message.role == loom_core::Role::User
        ),
        "expected post-commit user message_end at events[3], got {:?}",
        events[3].event
    );
    let (assistant_id, assistant_start_turn) = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageStart {
                message_id,
                role,
                turn_id: tid,
            } if *role == loom_core::Role::Assistant => Some((message_id.clone(), tid.clone())),
            _ => None,
        })
        .expect("assistant message_start");
    assert_eq!(assistant_start_turn, turn_id);

    let mut deltas = Vec::new();
    for params in &events {
        if let SessionEvent::MessageDelta { message_id, delta } = &params.event {
            assert_eq!(message_id, &assistant_id);
            deltas.push(delta.clone());
        }
    }
    assert_eq!(
        deltas,
        vec![
            ProtocolDelta::ThinkingDelta {
                index: 0,
                delta: "plan".into()
            },
            ProtocolDelta::ThinkingSignatureDelta {
                index: 0,
                delta: "sig".into()
            },
            ProtocolDelta::TextDelta {
                index: 1,
                delta: "hel".into()
            },
            ProtocolDelta::TextDelta {
                index: 1,
                delta: "lo".into()
            },
            ProtocolDelta::BlockEnd { index: 1 },
        ]
    );

    let message_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } if message.role == loom_core::Role::Assistant => {
                Some((message_id.clone(), message.clone()))
            }
            _ => None,
        })
        .expect("assistant message_end");
    assert_eq!(message_end.0, assistant_id);
    assert_eq!(message_end.1.content, vec![ContentBlock::text("hello")]);
    assert_eq!(message_end.1.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(
        message_end.1.usage.map(|usage| usage.prompt_tokens()),
        Some(12)
    );

    let turn_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::TurnEnd {
                usage,
                stop_reason,
                reason,
                ..
            } => Some((*usage, stop_reason.clone(), reason.clone())),
            _ => None,
        })
        .expect("turn_end");
    assert_eq!(turn_end.0.map(|usage| usage.prompt_tokens()), Some(12));
    assert_eq!(turn_end.1, Some(StopReason::EndTurn));
    assert_eq!(turn_end.2, None);
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );

    // Provider saw the rendered system prompt and the user input.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].system.as_deref().is_some_and(|s| !s.is_empty()));
    assert_eq!(requests[0].model, "test-model");
    assert_eq!(
        requests[0].messages[0].content,
        vec![ContentBlock::text("hi there")]
    );

    // Snapshot reflects the persisted transcript.
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot = &loaded["snapshot"];
    assert_eq!(snapshot["status"], "idle");
    let after_end: Vec<loom_protocol::SessionEventParams> = client
        .inbox
        .drain(..)
        .map(|raw| serde_json::from_value(raw["params"].clone()).unwrap())
        .collect();
    assert!(
        after_end
            .iter()
            .all(|params| matches!(params.event, SessionEvent::StateChanged { .. })),
        "unexpected post-AgentEnd events: {after_end:?}"
    );
    assert_eq!(snapshot["seq"], (events.len() + after_end.len()) as u64);
    assert_eq!(snapshot["info"]["model"], "test-model");
    assert!(snapshot.get("active_turn").is_none_or(Value::is_null));
    assert_eq!(snapshot["pending_interactions"], json!([]));
    let messages = snapshot["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(messages[1]["message"]["role"], "assistant");
    assert_eq!(messages[1]["message"]["content"][0]["text"], "hello");
    let epoch = snapshot["log_epoch"].as_u64().expect("epoch");

    // In-connection subscribe replays the journal after the response.
    let subscribed = client
        .call(
            "session/subscribe",
            json!({"session_id": session_id, "after_seq": 0, "log_epoch": epoch}),
        )
        .await;
    assert_eq!(subscribed["replayed"], true);
    assert!(
        client.inbox.is_empty(),
        "response must precede replay events"
    );
    let replayed = client
        .events_until(|params| matches!(params.event, SessionEvent::AgentEnd { .. }))
        .await;
    assert_eq!(replayed, events);
    drop(client);

    // A fresh server instance on the same workspace loads the persisted
    // transcript through the session/resume path.
    let second_provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut second, _handle2) = spawn_server(&ws, test_config(), Some(second_provider));
    second.initialize().await;
    let loaded_again = second
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot2 = &loaded_again["snapshot"];
    assert_eq!(snapshot2["seq"], 0);
    assert_eq!(snapshot2["status"], "idle");
    assert_eq!(snapshot2["messages"], snapshot["messages"]);
    assert_ne!(snapshot2["log_epoch"].as_u64().unwrap(), epoch);
}

#[tokio::test]
async fn prompt_runs_builtin_tools_write_and_read() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_response(
            "call-write",
            "write",
            json!({"path": "notes/out.txt", "content": "hello tool\n"}),
        ),
        tool_call_response("call-read", "read", json!({"path": "notes/out.txt"})),
        text_response("done"),
    ]));
    let (mut client, _handle) = spawn_server(&ws, test_config(), Some(provider.clone()));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "use tools", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;

    let tool_starts: Vec<(String, String)> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ToolStart {
                tool_call_id,
                tool_name,
                ..
            } => Some((tool_call_id.clone(), tool_name.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_starts,
        vec![
            ("call-write".to_string(), "write".to_string()),
            ("call-read".to_string(), "read".to_string()),
        ]
    );
    let tool_ends: Vec<(String, bool, String)> = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_call_id,
                is_error,
                result,
                duration_ms,
                error,
                truncated,
                ..
            } => {
                assert!(duration_ms.is_some());
                assert!(error.is_none());
                assert!(truncated.is_none());
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((tool_call_id.clone(), *is_error, text))
            }
            _ => None,
        })
        .collect();
    assert_eq!(tool_ends.len(), 2);
    assert_eq!(tool_ends[0].0, "call-write");
    assert!(!tool_ends[0].1);
    assert_eq!(tool_ends[1].0, "call-read");
    assert!(!tool_ends[1].1);
    assert!(
        tool_ends[1].2.contains("hello tool"),
        "read result: {}",
        tool_ends[1].2
    );

    assert_eq!(
        std::fs::read_to_string(ws.join("notes/out.txt")).unwrap(),
        "hello tool\n"
    );
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );

    // Three model calls: write call, read call, final answer.
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].messages.iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, ContentBlock::ToolResult { tool_name: Some(name), .. } if name == "write")
        })
    }));

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = loaded["snapshot"]["messages"].as_array().unwrap();
    assert!(messages.len() >= 4, "messages: {messages:?}");
    let last = messages.last().unwrap();
    assert_eq!(last["message"]["role"], "assistant");
    assert_eq!(last["message"]["content"][0]["text"], "done");
}

#[tokio::test]
async fn binary_app_server_speaks_initialize_and_exits_cleanly_on_eof() {
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;

    let (_dir, ws) = workspace();
    let mut child = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args([
            "--app-server",
            "--workspace",
            ws.to_str().expect("workspace path"),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn loom binary");
    let mut stdin = child.stdin.take().expect("stdin");
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "client_info": {"name": "smoke", "version": "0.1.0"},
            "protocol_version": 1
        }
    });
    use tokio::io::AsyncWriteExt as _;
    stdin
        .write_all(format!("{}\n", serde_json::to_string(&request).unwrap()).as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = Vec::new();
    stdout.read_to_end(&mut output).await.unwrap();
    let mut stderr = child.stderr.take().expect("stderr");
    let mut err_output = String::new();
    stderr.read_to_string(&mut err_output).await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success(), "stderr: {err_output}");
    let text = String::from_utf8(output).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "stdout must carry only protocol frames: {text}"
    );
    let response: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocol_version"], 1);
    assert_eq!(response["result"]["server_info"]["name"], "loom-app-server");
}

// Media flow below is exercised with the same client; kept here so the
// streaming-to-artifact path is covered in one place.
#[tokio::test]
async fn attachment_prompt_resolves_artifact_for_vision_model_and_reads_back() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![text_response("seen")]));
    let (mut client, _handle) = spawn_server(
        &ws,
        {
            let mut config = app_server_support::vision_config();
            config.model = Some("claude-sonnet-4-5".to_string());
            config
        },
        Some(provider.clone()),
    );
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let bytes: &[u8] = b"\x89PNG\r\n\x1a\ntiny image bytes";
    let committed = upload(
        &mut client,
        &session_id,
        "img-1",
        "pic.png",
        "image/png",
        bytes,
    )
    .await;
    let ref_id = committed["ref"]["ref"]["id"].as_str().unwrap().to_string();
    assert_eq!(ref_id, app_server_support::sha256_hex(bytes));
    let artifact_ref = committed["ref"]["ref"].clone();

    let prompt = json!({
        "session_id": session_id,
        "content": [
            {"type": "text", "text": "describe"},
            attachment_prompt_content(&committed)
        ],
        "streaming_behavior": "follow_up"
    });
    client.call("session/prompt", prompt).await;
    let events = client.until_agent_end().await;

    // Persisted transcript keeps the artifact reference.
    let user_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == loom_core::Role::User => {
                Some(message.content.clone())
            }
            _ => None,
        })
        .expect("user message_end");
    match &user_end[1] {
        ContentBlock::Media {
            kind,
            media_type,
            source: loom_core::MediaSource::Artifact(artifact),
            name,
        } => {
            assert_eq!(*kind, loom_core::MediaKind::Image);
            assert_eq!(media_type, "image/png");
            assert_eq!(artifact.id, ref_id);
            assert_eq!(name.as_deref(), Some("pic.png"));
        }
        other => panic!("expected artifact media block, got {other:?}"),
    }

    // MediaMiddleware resolved the artifact to base64 in the provider request.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let resolved_media = requests[0]
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::Media {
                source: loom_core::MediaSource::Base64 { data },
                ..
            } => Some(data.clone()),
            _ => None,
        })
        .expect("resolved base64 media");
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(resolved_media)
        .unwrap();
    assert_eq!(decoded, bytes);

    // artifact/read returns the uploaded bytes.
    let read = client
        .call(
            "artifact/read",
            json!({"ref": artifact_ref, "offset": 0, "limit": 1024}),
        )
        .await;
    let returned = base64::engine::general_purpose::STANDARD
        .decode(read["data_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(returned, bytes);
    assert_eq!(read["total_bytes"], bytes.len());
}

#[tokio::test]
async fn model_selection_validates_catalog_and_unknown_sessions_are_not_found() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut client, _handle) = spawn_server(&ws, test_config(), Some(provider));
    client.initialize().await;

    let unknown_model = client
        .call_err("session/create", json!({"model": "not-in-catalog"}))
        .await;
    assert_eq!(unknown_model["code"], -32602);
    assert_eq!(unknown_model["data"]["kind"], "invalid_request");

    // Builtin catalog models are selectable through session/create.
    let created = client
        .call("session/create", json!({"model": "claude-haiku-4-5"}))
        .await;
    let session_id = created["session_id"].as_str().unwrap().to_string();
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["model"], "claude-haiku-4-5");

    let missing = client
        .call_err("session/load", json!({"session_id": "missing-session"}))
        .await;
    assert_eq!(missing["code"], -32002);
    assert_eq!(missing["data"]["kind"], "not_found");
}
