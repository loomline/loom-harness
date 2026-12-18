//! Load-time registration descriptors produced by Lua registration calls.
//!
//! Scripts run inside the generation actor and record these owned descriptors
//! instead of touching Rust registries directly. The host consumes the
//! descriptors after script execution and registers adapters through
//! `loom_ext::ExtensionApi`.

use std::time::Duration;

use loom_core::{ExecutionMode, ToolScope};
use loom_ext::EventKind;
use loom_subagent::SubagentDefinition;
use serde_json::Value as JsonValue;

/// Callback points intercepted by [`loom_core::Hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookEvent {
    TransformInput,
    TransformContext,
    ConvertToLlm,
    BeforeModelCall,
    AfterModelCall,
    BeforeToolCall,
    AfterToolCall,
    OnSystemPrompt,
    RequestContext,
    /// Notification/lifecycle event delivered through `loom_ext` handlers.
    Notification(EventKind),
}

impl HookEvent {
    /// Parses both legacy and canonical event names.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        let event = match name {
            "transform_input" => Self::TransformInput,
            "context" | "transform_context" => Self::TransformContext,
            "convert_to_llm" => Self::ConvertToLlm,
            "before_provider_request" | "before_model_call" => Self::BeforeModelCall,
            "after_provider_response" | "after_model_call" => Self::AfterModelCall,
            "before_tool_call" => Self::BeforeToolCall,
            "after_tool_call" => Self::AfterToolCall,
            "on_system_prompt" => Self::OnSystemPrompt,
            "request_context" => Self::RequestContext,
            "system_prompt_assembled" => Self::Notification(EventKind::SystemPrompt),
            other => Self::Notification(EventKind::parse(other)?),
        };
        Some(event)
    }

    pub(crate) fn is_notification(self) -> bool {
        matches!(self, Self::Notification(_))
    }
}

/// Middleware points with Lua callback support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MiddlewarePoint {
    ModelCall,
    ToolCall,
    Compaction,
    SystemPrompt,
}

impl MiddlewarePoint {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ModelCall => "model_call",
            Self::ToolCall => "tool_call",
            Self::Compaction => "compaction",
            Self::SystemPrompt => "system_prompt",
        }
    }
}

/// Structured tool registration retained for scoped adapter views.
#[derive(Debug, Clone)]
pub(crate) struct ToolRegistration {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: JsonValue,
    pub(crate) callback_key: String,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) timeout: Option<Duration>,
    pub(crate) read_only: bool,
    pub(crate) scope: ToolScope,
}

/// Structured middleware registration retained for scoped adapter views.
#[derive(Debug, Clone)]
pub(crate) struct MiddlewareRegistration {
    pub(crate) name: Option<String>,
    pub(crate) callbacks: Vec<(MiddlewarePoint, String)>,
}

/// One registration collected from a script while its generation is active.
#[derive(Debug, Clone)]
pub(crate) enum RegistrationDescriptor {
    Tool(ToolRegistration),
    Hook {
        event: HookEvent,
        event_name: String,
        callback_key: String,
    },
    Event {
        kind: EventKind,
        event_name: String,
        callback_key: String,
    },
    Settled {
        callback_key: String,
    },
    Middleware(MiddlewareRegistration),
    Command {
        name: String,
        description: String,
        callback_key: String,
    },
    Provider {
        name: String,
        callback_key: String,
    },
    Skill {
        name: String,
        description: String,
        instructions: String,
    },
    Template {
        name: String,
        description: String,
        template: String,
    },
    Subagent {
        definition: SubagentDefinition,
    },
}

/// Shared state mutated by registration closures during one script execution.
pub(crate) struct SetupState {
    pub(crate) active_context: Option<loom_ext::ExtensionContext>,
    pub(crate) accepting: bool,
    pub(crate) next_seq: u64,
    pub(crate) registrations: Vec<RegistrationDescriptor>,
}

impl SetupState {
    pub(crate) fn new() -> Self {
        Self {
            active_context: None,
            accepting: false,
            next_seq: 0,
            registrations: Vec::new(),
        }
    }

    pub(crate) fn next_key(&mut self, prefix: &str, name: &str) -> String {
        self.next_seq += 1;
        format!("{prefix}:{name}:{}", self.next_seq)
    }

    pub(crate) fn take_registrations(&mut self) -> Vec<RegistrationDescriptor> {
        std::mem::take(&mut self.registrations)
    }
}
