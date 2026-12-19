use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, UserInputBroker, parse_tool_args,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
struct AskUserArgs {
    question: String,
    #[serde(default)]
    options: Vec<String>,
}

/// Ask the connected interactive client a free-form question. The broker slot is
/// shared with the session so installing a broker after the tool list is built
/// takes effect without rebuilding the agent.
pub struct AskUserTool {
    broker: Arc<Mutex<Option<Arc<dyn UserInputBroker>>>>,
}

impl AskUserTool {
    pub fn new(broker: Arc<Mutex<Option<Arc<dyn UserInputBroker>>>>) -> Self {
        Self { broker }
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &str {
        "ask_user"
    }

    fn description(&self) -> &str {
        "Ask the user a question and wait for their answer. Optionally provide a list of choices."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {"type": "string"},
                "options": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["question"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<AskUserArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let broker = self
            .broker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(broker) = broker else {
            return ToolResult::error("no interactive client available to answer questions");
        };
        match broker
            .request_user_input_with_options(&args.question, &args.options)
            .await
        {
            Ok(answer) => ToolResult::text(answer),
            Err(error) => ToolResult::error(format!("user input failed: {error}")),
        }
    }
}
