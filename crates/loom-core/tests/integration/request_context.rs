use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ContextItem,
    ContextTransform, ContextTrust, ErrorKind, ErrorPhase, Hook, LoomError, Message,
    MessageProvenance, ModelEvent, ModelParams, PromptSection, RequestContext, Role, SystemPrompt,
    Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn request_texts(request: &loom_core::ModelRequest) -> Vec<String> {
    request.messages.iter().map(message_text).collect()
}

fn ephemeral_texts(request: &loom_core::ModelRequest) -> Vec<String> {
    request.ephemeral_tail.iter().map(message_text).collect()
}

fn run_all(agent: &Agent) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(vec![], "hello", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

struct ProbeTool;

#[async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "probe tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("probe done")
    }
}

struct TransformHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for TransformHook {
    async fn transform_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("transform_context".into());
        context.messages.push(Message::user("ctx-injected"));
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct SeenRequestContext {
    messages: Vec<Message>,
    prompt: String,
    tools: Vec<String>,
    max_tokens: Option<u32>,
}

struct ContextHook {
    name: &'static str,
    text: &'static str,
    source: &'static str,
    trust: ContextTrust,
    kind: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Vec<SeenRequestContext>>>,
}

impl ContextHook {
    fn new(
        name: &'static str,
        text: &'static str,
        source: &'static str,
        trust: ContextTrust,
        kind: &'static str,
        log: Arc<Mutex<Vec<String>>>,
        seen: Arc<Mutex<Vec<SeenRequestContext>>>,
    ) -> Self {
        Self {
            name,
            text,
            source,
            trust,
            kind,
            log,
            seen,
        }
    }
}

#[async_trait]
impl Hook for ContextHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("request_context:{}", self.name));
        self.seen.lock().unwrap().push(SeenRequestContext {
            messages: context.messages.to_vec(),
            prompt: context.system_prompt.render(),
            tools: context.tools.iter().map(|tool| tool.name.clone()).collect(),
            max_tokens: context.params.max_tokens,
        });
        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text(self.text)],
                MessageProvenance {
                    source: self.source.to_string(),
                    trust: self.trust,
                    kind: self.kind.to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_GOAL)
            .with_dedupe_key(format!("ctx:{}", self.name))
            .with_estimated_tokens(12),
        ])
    }
}

struct ConvertHook {
    log: Arc<Mutex<Vec<String>>>,
    observed: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl Hook for ConvertHook {
    async fn convert_to_llm(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("convert_to_llm".into());
        self.observed
            .lock()
            .unwrap()
            .push(messages.iter().map(message_text).collect());
        messages.push(Message::user("llm-only"));
        Ok(())
    }
}

#[test]
fn request_context_items_are_request_only_and_ordered() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let first_seen = Arc::new(Mutex::new(Vec::new()));
    let second_seen = Arc::new(Mutex::new(Vec::new()));
    let convert_seen = Arc::new(Mutex::new(Vec::new()));
    let mut system_prompt = SystemPrompt::new();
    system_prompt.push(PromptSection::new("base", "Base", "base body"));
    let params = ModelParams {
        max_tokens: Some(99),
        ..Default::default()
    };
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .system_prompt(system_prompt)
        .params(params)
        .tool(Arc::new(ProbeTool))
        .hook(Arc::new(TransformHook { log: log.clone() }))
        .hook(Arc::new(ContextHook::new(
            "first",
            "extension-first",
            "extension:first",
            ContextTrust::Untrusted,
            "objective",
            log.clone(),
            first_seen.clone(),
        )))
        .hook(Arc::new(ContextHook::new(
            "second",
            "extension-second",
            "extension:second",
            ContextTrust::Trusted,
            "reminder",
            log.clone(),
            second_seen.clone(),
        )))
        .hook(Arc::new(ConvertHook {
            log: log.clone(),
            observed: convert_seen.clone(),
        }))
        .build();

    let events = run_all(&agent);

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "transform_context",
            "request_context:first",
            "request_context:second",
            "convert_to_llm",
        ]
    );

    let first_seen = first_seen.lock().unwrap().clone();
    let second_seen = second_seen.lock().unwrap().clone();
    assert_eq!(first_seen.len(), 1);
    assert_eq!(second_seen.len(), 1);
    for seen in [&first_seen[0], &second_seen[0]] {
        let texts: Vec<String> = seen.messages.iter().map(message_text).collect();
        assert_eq!(texts, vec!["hello", "ctx-injected"]);
        assert!(
            seen.messages
                .iter()
                .all(|message| message.provenance.is_none())
        );
        assert!(seen.prompt.contains("# Base\nbase body"));
        assert_eq!(seen.tools, vec!["probe"]);
        assert_eq!(seen.max_tokens, Some(99));
    }

    // convert_to_llm operates on S1+S2 (`request.messages`) only, keeping S3
    // `ephemeral_tail` structurally separate so reminders cannot disturb S2
    // tool-call pairing.
    let convert_seen = convert_seen.lock().unwrap().clone();
    assert_eq!(convert_seen, vec![vec!["hello", "ctx-injected"]]);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        request_texts(request),
        vec!["hello", "ctx-injected", "llm-only"]
    );
    assert!(request.messages.iter().all(|m| m.provenance.is_none()));
    assert_eq!(
        ephemeral_texts(request),
        vec!["extension-first", "extension-second"]
    );
    assert_eq!(request.ephemeral_tail[0].role, Role::User);
    assert_eq!(
        request.ephemeral_tail[0].provenance,
        Some(MessageProvenance {
            source: "extension:first".into(),
            trust: ContextTrust::Untrusted,
            kind: "objective".into(),
        })
    );
    assert_eq!(
        request.ephemeral_tail[0].provenance_source(),
        Some("extension:first")
    );
    assert_eq!(request.ephemeral_tail[1].role, Role::User);
    assert_eq!(
        request.ephemeral_tail[1].provenance,
        Some(MessageProvenance {
            source: "extension:second".into(),
            trust: ContextTrust::Trusted,
            kind: "reminder".into(),
        })
    );
    let all_texts: Vec<String> = request.all_messages().map(message_text).collect();
    assert_eq!(
        all_texts,
        vec![
            "hello",
            "ctx-injected",
            "llm-only",
            "extension-first",
            "extension-second",
        ]
    );

    // Synthetic request-only context messages are never emitted as transcript events.
    let emitted: Vec<Message> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert!(
        emitted.iter().all(|message| message.provenance.is_none()),
        "context items must not be emitted as transcript messages: {emitted:?}"
    );
    assert!(
        emitted
            .iter()
            .all(|message| message_text(message) != "extension-first")
    );
}

#[test]
fn request_context_is_regenerated_per_request_and_does_not_mutate_working_transcript() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "probe", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(ProbeTool))
        .hook(Arc::new(ContextHook::new(
            "goal",
            "goal objective",
            "extension:goal",
            ContextTrust::Untrusted,
            "objective",
            log,
            seen.clone(),
        )))
        .build();

    let events = run_all(&agent);

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    // Turn 1 sees only the working transcript (user input), not synthetic items.
    assert_eq!(
        seen[0]
            .messages
            .iter()
            .map(message_text)
            .collect::<Vec<_>>(),
        vec!["hello"]
    );
    assert!(
        seen[0]
            .messages
            .iter()
            .all(|message| message.provenance.is_none())
    );
    // Turn 2 sees the working transcript after the tool round, still without
    // any request-only context item from turn 1.
    assert_eq!(seen[1].messages.len(), 3);
    assert!(
        seen[1]
            .messages
            .iter()
            .all(|message| message.provenance.is_none())
    );
    assert!(
        seen[1]
            .messages
            .iter()
            .all(|message| message_text(message) != "goal objective")
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(request_texts(&requests[0]), vec!["hello"]);
    assert_eq!(ephemeral_texts(&requests[0]), vec!["goal objective"]);
    assert_eq!(request_texts(&requests[1]), vec!["hello", "", ""]);
    assert_eq!(ephemeral_texts(&requests[1]), vec!["goal objective"]);
    let tool_result_text = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .expect("tool result block in second request");
    assert_eq!(tool_result_text, "probe done");
    for request in &requests {
        assert!(
            request.messages.iter().all(|m| m.provenance.is_none()),
            "S1+S2 messages must not contain request_context provenance: {:?}",
            request.messages
        );
        let tagged: Vec<&Message> = request
            .ephemeral_tail
            .iter()
            .filter(|message| message.provenance.is_some())
            .collect();
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].role, Role::User);
        assert_eq!(tagged[0].provenance_source(), Some("extension:goal"));
    }

    assert!(events.iter().all(|event| match event {
        AgentEvent::MessageEnd { message } => message.provenance.is_none(),
        _ => true,
    }));
}

struct FailingContextHook {
    error: LoomError,
}

#[async_trait]
impl Hook for FailingContextHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Err(self.error.clone())
    }
}

#[test]
fn request_context_hook_error_fails_closed() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingContextHook {
            error: LoomError::new(ErrorKind::InvalidRequest, "context failed"),
        }))
        .build();

    let events = run_all(&agent);

    assert!(provider.requests().is_empty());
    assert_eq!(
        events,
        vec![
            AgentEvent::AgentStart,
            AgentEvent::Error {
                error: LoomError::new(ErrorKind::InvalidRequest, "context failed"),
            },
            AgentEvent::AgentEnd {
                reason: AgentEndReason::Error
            },
        ]
    );
}

struct PanickingContextHook;

#[async_trait]
impl Hook for PanickingContextHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        panic!("context boom");
    }
}

#[test]
fn request_context_hook_panic_fails_closed() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(PanickingContextHook))
        .build();

    let events = run_all(&agent);

    assert!(provider.requests().is_empty());
    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("error event");
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.phase, Some(ErrorPhase::Hook));
    assert!(error.message.contains("context boom"), "{error}");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}
