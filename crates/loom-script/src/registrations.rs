//! Load-time registration descriptors produced by Lua registration calls.
//!
//! Scripts run inside the generation actor and record these owned descriptors
//! instead of touching Rust registries directly. The host consumes the
//! descriptors after script execution and registers adapters through
//! `loom_ext::ExtensionApi`.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use loom_core::{ExecutionMode, ToolAnnotations, ToolExposure, ToolScope};
use loom_ext::EventKind;
use loom_subagent::SubagentDefinition;
use serde_json::Value as JsonValue;

/// Session mutation events that may be vetoed by registered hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMutationHook {
    Switch,
    Fork,
    Tree,
}

impl SessionMutationHook {
    pub(crate) fn matches(self, mutation: &loom_ext::SessionMutation) -> bool {
        matches!(
            (self, mutation),
            (Self::Switch, loom_ext::SessionMutation::Switch { .. })
                | (Self::Fork, loom_ext::SessionMutation::Fork { .. })
                | (Self::Tree, loom_ext::SessionMutation::Tree { .. })
        )
    }
}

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
    ToolLoadout,
    ModelSelect,
    ThinkingSelect,
    ProviderHeaders,
    ResourceDiscovery,
    SessionMutation(SessionMutationHook),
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
            "tool_loadout" => Self::ToolLoadout,
            "model_select" => Self::ModelSelect,
            "thinking_select" => Self::ThinkingSelect,
            "provider_headers" => Self::ProviderHeaders,
            "resource_discovery" => Self::ResourceDiscovery,
            "session_before_switch" => Self::SessionMutation(SessionMutationHook::Switch),
            "session_before_fork" => Self::SessionMutation(SessionMutationHook::Fork),
            "session_before_tree" => Self::SessionMutation(SessionMutationHook::Tree),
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
    pub(crate) exposure: ToolExposure,
    pub(crate) namespace: Option<String>,
    pub(crate) default_active: bool,
    pub(crate) annotations: ToolAnnotations,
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
    SessionMutation {
        hook: SessionMutationHook,
        event_name: String,
        callback_key: String,
    },
    Bus {
        topic: String,
        callback_key: String,
    },
}

/// Shared state mutated by registration closures during one script execution.
pub(crate) struct SetupState {
    pub(crate) active_context: Option<loom_ext::ExtensionContext>,
    pub(crate) accepting: bool,
    pub(crate) next_seq: u64,
    pub(crate) registrations: Vec<RegistrationDescriptor>,
    pub(crate) reentrant: crate::reentrant::ReentrantStack,
    pub(crate) model_catalog: Option<JsonValue>,
    pub(crate) deadline: Rc<Cell<Option<Instant>>>,
    pub(crate) callback_timeout: Duration,
}

impl SetupState {
    pub(crate) fn new(
        reentrant: crate::reentrant::ReentrantStack,
        model_catalog: Option<JsonValue>,
        deadline: Rc<Cell<Option<Instant>>>,
        callback_timeout: Duration,
    ) -> Self {
        Self {
            active_context: None,
            accepting: false,
            next_seq: 0,
            registrations: Vec::new(),
            reentrant,
            model_catalog,
            deadline,
            callback_timeout,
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
