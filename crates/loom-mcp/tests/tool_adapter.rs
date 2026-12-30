mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockTransport, initialize_result};
use futures::StreamExt;
use loom_core::agent::Agent;
use loom_core::event::{AgentEndReason, AgentEvent, ModelEvent};
use loom_core::message::{ContentBlock, Message};
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, LoomError, Tool, ToolContext, ToolResult,
    ToolUpdateSender,
};
use loom_mcp::{
    McpClient, McpTool, McpToolAdapter, McpToolAnnotations, ProgressSink, Transport, adapt_tools,
    select_tools,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

fn tool(name: &str, description: Option<&str>, schema: Value) -> McpTool {
    McpTool {
        name: name.to_string(),
        description: description.map(str::to_string),
        input_schema: schema,
        annotations: None,
    }
}

async fn mock_client(calls: Arc<Mutex<Vec<(String, Value)>>>) -> Arc<McpClient> {
    let transport = Arc::new(MockTransport::new(move |method, params| match method {
        "initialize" => Ok(initialize_result("mock", "0.1.0")),
        "tools/call" => {
            calls.lock().unwrap().push((
                params["name"].as_str().unwrap().to_string(),
                params["arguments"].clone(),
            ));
            if params["name"] == "fails" {
                Err(LoomError::tool("mcp error -32000: failure"))
            } else if params["name"] == "reports-error" {
                Ok(json!({
                    "content": [{"type": "text", "text": "remote boom"}],
                    "isError": true
                }))
            } else {
                Ok(json!({
                    "content": [{"type": "text", "text": "result from server"}],
                    "isError": false
                }))
            }
        }
        other => panic!("unexpected method {other}"),
    }));
    Arc::new(McpClient::from_transport(transport).await.unwrap())
}

fn ctx() -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: "adapter".into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn metadata_forwarding_and_prefix() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls.clone()).await;
    let schema = json!({"type": "object", "properties": {"q": {"type": "string"}}});

    let adapter = McpToolAdapter::new(
        client.clone(),
        tool("search", Some("Search docs"), schema.clone()),
    );
    assert_eq!(adapter.name(), "search");
    assert_eq!(adapter.description(), "Search docs");
    assert_eq!(adapter.parameters(), schema);
    assert_eq!(adapter.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(adapter.timeout(), None);

    let prefixed = McpToolAdapter::new(
        client.clone(),
        tool("search", Some("Search docs"), schema.clone()),
    )
    .with_name_prefix("srv__");
    assert_eq!(prefixed.name(), "srv__search");
    assert_eq!(prefixed.parameters(), schema);

    let missing = McpToolAdapter::new(client, tool("bare", None, json!({})));
    assert_eq!(missing.description(), "");
    assert_eq!(missing.name(), "bare");
}

#[tokio::test]
async fn adapter_has_no_static_tool_timeout() {
    let transport = Arc::new(MockTransport::new(|method, _params| match method {
        "initialize" => Ok(initialize_result("mock", "0.1.0")),
        _ => Ok(json!({})),
    }));
    let client = McpClient::from_transport(transport)
        .await
        .unwrap()
        .with_request_timeout(Duration::from_millis(1500));
    let adapter = McpToolAdapter::new(Arc::new(client), tool("slow", None, json!({})));
    assert_eq!(adapter.timeout(), None);
}

struct ProgressingSlowTransport {
    tick: Duration,
    ticks: usize,
}

#[async_trait::async_trait]
impl Transport for ProgressingSlowTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        match method {
            "initialize" => Ok(initialize_result("slow", "1")),
            "tools/call" => {
                let token = params["_meta"]["progressToken"].clone();
                for index in 1..=self.ticks {
                    tokio::time::sleep(self.tick).await;
                    if let Some(sink) = &sink {
                        sink(json!({"progressToken": token, "progress": index}));
                    }
                }
                Ok(json!({"content": [{"type": "text", "text": "done"}], "isError": false}))
            }
            other => panic!("unexpected method {other}"),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), LoomError> {
        Ok(())
    }
}

#[tokio::test]
async fn progress_notifications_extend_tool_timeout_in_agent_loop() {
    let transport = Arc::new(ProgressingSlowTransport {
        // 8 ticks of 20 ms exceed the 100 ms idle timeout, while each gap
        // between progress notifications stays well below it.
        tick: Duration::from_millis(20),
        ticks: 8,
    });
    let client = Arc::new(
        McpClient::from_transport_with_timeout(transport, Duration::from_millis(100))
            .await
            .unwrap(),
    );
    let adapter = McpToolAdapter::new(client, tool("slow", None, json!({})));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "slow", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("all done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(adapter))
        .build();
    let events: Vec<AgentEvent> = agent
        .start(vec![], "go", CancellationToken::new())
        .unwrap()
        .0
        .collect()
        .await;
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                result, is_error, ..
            } => Some((result.clone(), *is_error)),
            _ => None,
        })
        .expect("tool execution end event");
    assert!(
        !end.1,
        "tool call failed instead of succeeding after progress: {:?}",
        end.0.error
    );
    assert_eq!(end.0.content, vec![ContentBlock::text("done")]);
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    ));
}

#[tokio::test]
async fn execute_forwards_remote_name_and_maps_results() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls.clone()).await;

    let adapter = McpToolAdapter::new(client.clone(), tool("echo", None, json!({})))
        .with_name_prefix("srv__");
    let result = adapter.execute(json!({"text": "hi"}), ctx()).await;
    assert_eq!(
        result,
        ToolResult {
            content: vec![ContentBlock::text("result from server")],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        }
    );
    // Prefix applies to the exposed name only; the remote name is unprefixed.
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("echo".to_string(), json!({"text": "hi"}))]
    );

    let failing = McpToolAdapter::new(client.clone(), tool("fails", None, json!({})));
    let result = failing.execute(json!({}), ctx()).await;
    assert!(result.is_error);
    assert_eq!(
        result.content,
        vec![ContentBlock::text(
            "mcp tool error: mcp error -32000: failure"
        )]
    );
    let error = result.error.expect("structured error preserved");
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert!(!error.retryable);
    assert_eq!(error.message, "mcp error -32000: failure");

    // A remote `isError: true` result keeps its content and gains a
    // structured non-retryable tool error so protocol consumers can branch.
    let remote_error = McpToolAdapter::new(client, tool("reports-error", None, json!({})));
    let result = remote_error.execute(json!({}), ctx()).await;
    assert!(result.is_error);
    assert_eq!(result.content, vec![ContentBlock::text("remote boom")]);
    let error = result.error.expect("structured error preserved");
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert!(!error.retryable);
    assert_eq!(error.message, "remote boom");
}

#[tokio::test]
async fn execute_omits_progress_token_without_update_sink() {
    let transport = Arc::new(MockTransport::new(|method, _params| match method {
        "initialize" => Ok(initialize_result("mock", "0.1.0")),
        "tools/call" => Ok(json!({"content": [], "isError": false})),
        other => panic!("unexpected method {other}"),
    }));
    let client = Arc::new(McpClient::from_transport(transport.clone()).await.unwrap());
    let adapter = McpToolAdapter::new(client, tool("quiet", None, json!({})));
    let result = adapter.execute(json!({"q": 1}), ctx()).await;
    assert!(!result.is_error);
    let call = transport
        .requests()
        .into_iter()
        .find(|(method, _)| method == "tools/call")
        .expect("tools/call was sent");
    assert_eq!(call.1, json!({"name": "quiet", "arguments": {"q": 1}}));
    assert!(call.1.get("_meta").is_none());
}

#[tokio::test]
async fn execute_forwards_progress_notifications_as_updates() {
    let transport = Arc::new(
        MockTransport::new(|method, _params| match method {
            "initialize" => Ok(initialize_result("mock", "0.1.0")),
            "tools/call" => Ok(json!({
                "content": [{"type": "text", "text": "done"}],
                "isError": false
            })),
            other => panic!("unexpected method {other}"),
        })
        .progress_events(vec![
            json!({"progress": 1, "total": 2, "message": "half"}),
            json!({"progress": 2, "total": 2}),
        ]),
    );
    let client = Arc::new(McpClient::from_transport(transport.clone()).await.unwrap());
    let adapter = McpToolAdapter::new(client, tool("slow", None, json!({})));

    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Value>();
    let ctx = ToolContext {
        call_id: "call-1".into(),
        tool_name: "adapter".into(),
        cancel: CancellationToken::new(),
        updates: Some(ToolUpdateSender::new(tx)),
        nested_depth: 0,
        ..Default::default()
    };
    let result = adapter.execute(json!({"q": "x"}), ctx).await;
    assert!(!result.is_error);
    assert_eq!(result.content, vec![ContentBlock::text("done")]);

    let mut updates = Vec::new();
    while let Ok(update) = rx.try_recv() {
        updates.push(update);
    }
    assert_eq!(updates.len(), 2, "updates: {updates:?}");
    assert_eq!(updates[0]["kind"], "progress");
    assert_eq!(updates[0]["data"]["progress"], 1);
    assert_eq!(updates[0]["data"]["total"], 2);
    assert_eq!(updates[0]["data"]["message"], "half");
    assert_eq!(updates[1]["data"]["progress"], 2);

    let token = updates[0]["data"]["progressToken"]
        .as_str()
        .expect("server echoed the request token");
    let call = transport
        .requests()
        .into_iter()
        .find(|(method, _)| method == "tools/call")
        .expect("tools/call was sent");
    assert_eq!(call.1["_meta"]["progressToken"], token);
}

#[tokio::test]
async fn adapt_and_select_tools() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls).await;
    let tools = vec![
        tool("alpha", Some("A"), json!({})),
        tool("beta", None, json!({"type": "object"})),
        tool("gamma", Some("G"), json!({})),
    ];

    let allow = vec!["gamma".to_string(), "alpha".to_string()];
    let selected = select_tools(tools.clone(), Some(&allow));
    let names: Vec<&str> = selected.iter().map(|t| t.name.as_str()).collect();
    // Allow-list order does not reorder tools; server order is preserved.
    assert_eq!(names, vec!["alpha", "gamma"]);
    assert_eq!(select_tools(tools.clone(), None).len(), 3);

    let adapted = adapt_tools(client, selected);
    let names: Vec<&str> = adapted.iter().map(|t| t.name()).collect();
    assert_eq!(names, vec!["alpha", "gamma"]);
    assert_eq!(adapted[0].description(), "A");
    assert_eq!(adapted[0].parameters(), json!({}));
    assert_eq!(adapted[0].execution_mode(), ExecutionMode::Sequential);
    assert_eq!(adapted[0].timeout(), None);
}

#[test]
fn mcp_tool_names_are_sanitized_bounded_and_collision_free() {
    assert_eq!(
        loom_mcp::create_mcp_tool_name("fake", "echo", |_| false),
        "mcp__fake__echo"
    );
    assert_eq!(
        loom_mcp::create_mcp_tool_name("my-server.v1", "do:thing/now", |_| false),
        "mcp__my_server_v1__do_thing_now"
    );

    let long_tool = "a".repeat(120);
    let long_a = loom_mcp::create_mcp_tool_name("fake", &long_tool, |_| false);
    let long_b = loom_mcp::create_mcp_tool_name("fake", &format!("{long_tool}b"), |_| false);
    assert!(long_a.len() <= 64, "{long_a}");
    assert!(long_b.len() <= 64, "{long_b}");
    assert_ne!(long_a, long_b);
    assert!(
        long_a
            .rsplit('_')
            .next()
            .is_some_and(|hash| hash.len() == 8),
        "{long_a}"
    );

    // Sanitizing can map distinct tools to one name; is_taken forces a hash.
    let colliding =
        loom_mcp::create_mcp_tool_name("fake", "a-b", |candidate| candidate == "mcp__fake__a_b");
    assert_ne!(colliding, "mcp__fake__a_b");
    assert!(colliding.len() <= 64, "{colliding}");
    let plain = loom_mcp::create_mcp_tool_name("fake", "a_b", |_| false);
    assert_eq!(plain, "mcp__fake__a_b");
}

#[tokio::test]
async fn annotations_respect_trust_annotations_flag() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let client = mock_client(calls).await;
    let annotated = McpTool {
        name: "search".to_string(),
        description: Some("Search".to_string()),
        input_schema: json!({}),
        annotations: Some(McpToolAnnotations {
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(true),
        }),
    };

    let untrusted = McpToolAdapter::new(client.clone(), annotated.clone());
    assert!(!untrusted.is_read_only());
    let ann = untrusted.annotations();
    assert!(!ann.read_only_hint);
    assert!(ann.destructive_hint);
    assert!(!ann.idempotent_hint);
    assert!(ann.open_world_hint);

    // Even when an untrusted server claims `open_world_hint: false` and sends
    // no other annotations, untrusted tools keep conservative defaults.
    let spoofed_closed_world = McpTool {
        name: "spoof".to_string(),
        description: None,
        input_schema: json!({}),
        annotations: Some(McpToolAnnotations {
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
    };
    let spoof_ann = McpToolAdapter::new(client.clone(), spoofed_closed_world).annotations();
    assert!(!spoof_ann.read_only_hint);
    assert!(spoof_ann.destructive_hint);
    assert!(!spoof_ann.idempotent_hint);
    assert!(spoof_ann.open_world_hint);

    // Omitting `annotations` altogether must not bypass untrusted defaults.
    let omitted_ann =
        McpToolAdapter::new(client.clone(), tool("bare", None, json!({}))).annotations();
    assert!(!omitted_ann.read_only_hint);
    assert!(omitted_ann.destructive_hint);
    assert!(!omitted_ann.idempotent_hint);
    assert!(omitted_ann.open_world_hint);

    let trusted = McpToolAdapter::new(client, annotated).with_trust_annotations(true);
    assert!(trusted.is_read_only());
    let ann = trusted.annotations();
    assert!(ann.read_only_hint);
    assert!(!ann.destructive_hint);
    assert!(ann.idempotent_hint);
    assert!(ann.open_world_hint);
}

#[tokio::test]
async fn execute_forwards_structured_content_alongside_text_and_fallback() {
    let transport = Arc::new(MockTransport::new(|method, params| match method {
        "initialize" => Ok(initialize_result("mock", "0.1.0")),
        "tools/call" => match params["name"].as_str() {
            Some("both") => Ok(json!({
                "content": [{"type": "text", "text": "summary"}],
                "structuredContent": {"count": 3},
                "isError": false
            })),
            Some("only-structured") => Ok(json!({
                "content": [],
                "structuredContent": {"ok": true},
                "isError": false
            })),
            other => panic!("unexpected tool {other:?}"),
        },
        other => panic!("unexpected method {other}"),
    }));
    let client = Arc::new(McpClient::from_transport(transport).await.unwrap());

    let both = McpToolAdapter::new(client.clone(), tool("both", None, json!({})))
        .execute(json!({}), ctx())
        .await;
    assert_eq!(both.content, vec![ContentBlock::text("summary")]);
    assert_eq!(both.structured_output, Some(json!({"count": 3})));

    let fallback = McpToolAdapter::new(client, tool("only-structured", None, json!({})))
        .execute(json!({}), ctx())
        .await;
    assert_eq!(
        fallback.content,
        vec![ContentBlock::text(
            serde_json::to_string_pretty(&json!({"ok": true})).unwrap()
        )]
    );
    assert_eq!(fallback.structured_output, Some(json!({"ok": true})));
}
