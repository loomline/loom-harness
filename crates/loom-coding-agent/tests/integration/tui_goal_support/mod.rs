#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wiremock::{Request, Respond, ResponseTemplate};

/// Dynamic OpenAI-compatible responder that separates tool-bearing agent turns
/// from tool-less auxiliary requests (the goal verifier) into scripted queues.
#[derive(Clone)]
pub struct GoalResponder {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
}

struct State {
    agent_replies: VecDeque<ScriptedReply>,
    verifier_replies: VecDeque<ScriptedReply>,
    agent_requests: Vec<Value>,
    verifier_requests: Vec<Value>,
}

struct ScriptedReply {
    sse: String,
    delay: Duration,
}

impl GoalResponder {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    agent_replies: VecDeque::new(),
                    verifier_replies: VecDeque::new(),
                    agent_requests: Vec::new(),
                    verifier_requests: Vec::new(),
                }),
            }),
        }
    }

    pub fn push_agent_text(&self, text: &str, usage: (u64, u64)) {
        self.push_agent_text_delayed(text, usage, Duration::ZERO);
    }

    pub fn push_agent_text_delayed(&self, text: &str, usage: (u64, u64), delay: Duration) {
        self.inner
            .state
            .lock()
            .unwrap()
            .agent_replies
            .push_back(ScriptedReply {
                sse: sse_text(text, usage),
                delay,
            });
    }

    pub fn push_agent_tool_call(&self, id: &str, name: &str, arguments: &Value, usage: (u64, u64)) {
        self.push_agent_tool_call_delayed(id, name, arguments, usage, Duration::ZERO);
    }

    pub fn push_agent_tool_call_delayed(
        &self,
        id: &str,
        name: &str,
        arguments: &Value,
        usage: (u64, u64),
        delay: Duration,
    ) {
        self.inner
            .state
            .lock()
            .unwrap()
            .agent_replies
            .push_back(ScriptedReply {
                sse: sse_tool_call(id, name, arguments, usage),
                delay,
            });
    }

    pub fn push_verifier_text(&self, text: &str, usage: (u64, u64)) {
        self.inner
            .state
            .lock()
            .unwrap()
            .verifier_replies
            .push_back(ScriptedReply {
                sse: sse_text(text, usage),
                delay: Duration::ZERO,
            });
    }

    pub fn agent_requests(&self) -> Vec<Value> {
        self.inner.state.lock().unwrap().agent_requests.clone()
    }

    pub fn verifier_requests(&self) -> Vec<Value> {
        self.inner.state.lock().unwrap().verifier_requests.clone()
    }

    pub fn agent_count(&self) -> usize {
        self.inner.state.lock().unwrap().agent_requests.len()
    }

    pub fn verifier_count(&self) -> usize {
        self.inner.state.lock().unwrap().verifier_requests.len()
    }
}

impl Default for GoalResponder {
    fn default() -> Self {
        Self::new()
    }
}

impl Respond for GoalResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(error) => {
                return error_response(format!("invalid request body: {error}"));
            }
        };
        if !body.is_object() {
            return error_response("request body must be a JSON object".to_string());
        }
        let verifier = !request_has_tools(&body);
        let reply = {
            let mut state = self.inner.state.lock().unwrap();
            if verifier {
                state.verifier_requests.push(body);
                state.verifier_replies.pop_front()
            } else {
                state.agent_requests.push(body);
                state.agent_replies.pop_front()
            }
        };
        let Some(reply) = reply else {
            let kind = if verifier { "verifier" } else { "agent" };
            return error_response(format!("no scripted {kind} response"));
        };
        let template =
            ResponseTemplate::new(200).set_body_raw(reply.sse.into_bytes(), "text/event-stream");
        if reply.delay.is_zero() {
            template
        } else {
            template.set_delay(reply.delay)
        }
    }
}

fn error_response(message: String) -> ResponseTemplate {
    let body = serde_json::to_vec(&json!({
        "error": {"message": message, "type": "invalid_request_error"}
    }))
    .expect("serialize error response");
    ResponseTemplate::new(500).set_body_raw(body, "application/json")
}

/// True when the request carries agent tools; verifier jobs are tool-less.
pub fn request_has_tools(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty())
}

/// Flatten all message text from an OpenAI chat request body.
pub fn request_text(body: &Value) -> String {
    let mut out = String::new();
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            match message.get("content") {
                Some(Value::String(text)) => out.push_str(text),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                }
                _ => {}
            }
            out.push('\n');
        }
    }
    out
}

/// Poll until a responder condition holds, draining the PTY while waiting.
pub fn wait_for_responder(
    pty: &mut crate::tui_support::PtyChild,
    description: &str,
    mut check: impl FnMut(&GoalResponder) -> bool,
    responder: &GoalResponder,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if check(responder) {
            return;
        }
        pty.drain(Duration::from_millis(25));
    }
    panic!("timed out waiting for {description}");
}

fn data_chunk(value: Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(&value).expect("serialize SSE chunk")
    )
}

fn usage_chunk(usage: (u64, u64)) -> String {
    data_chunk(json!({
        "id": "chatcmpl-1",
        "choices": [],
        "usage": {
            "prompt_tokens": usage.0,
            "completion_tokens": usage.1
        }
    }))
}

fn sse_text(text: &str, usage: (u64, u64)) -> String {
    let mut body = String::new();
    body.push_str(&data_chunk(json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": null
        }]
    })));
    body.push_str(&data_chunk(json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }]
    })));
    body.push_str(&usage_chunk(usage));
    body.push_str("data: [DONE]\n\n");
    body
}

fn sse_tool_call(id: &str, name: &str, arguments: &Value, usage: (u64, u64)) -> String {
    let arguments = serde_json::to_string(arguments).expect("serialize tool arguments");
    let mut body = String::new();
    body.push_str(&data_chunk(json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments
                    }
                }]
            },
            "finish_reason": null
        }]
    })));
    body.push_str(&data_chunk(json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }]
    })));
    body.push_str(&usage_chunk(usage));
    body.push_str("data: [DONE]\n\n");
    body
}
