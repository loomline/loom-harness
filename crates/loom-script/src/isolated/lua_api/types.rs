//! Type definitions for registrations inside each isolated per-extension Lua VM.

use std::time::Duration;

use loom_core::{ExecutionMode, HookRegistration, MiddlewarePoint, ToolAnnotations, ToolScope};
use loom_ext::abi::{ResourceKind, RichCommandSpec};
use serde_json::Value as JsonValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedHookKind {
    TransformInput,
    ClaimInput,
    TransformContext,
    ConvertToLlm,
    BeforeProviderRequest,
    AfterProviderResponse,
    BeforeToolCall,
    AfterToolCall,
    OnTurnEnd,
    BeforeSettle,
    CompactBefore,
    CompactSummary,
    OnSystemPrompt,
    RequestContext,
    ToolLoadout,
    ModelSelect,
    ThinkingSelect,
    ProviderHeaders,
    OnEvent,
}

impl IsolatedHookKind {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "transform_input" => Some(Self::TransformInput),
            "claim_input" => Some(Self::ClaimInput),
            "transform_context" | "context" => Some(Self::TransformContext),
            "convert_to_llm" => Some(Self::ConvertToLlm),
            "before_provider_request" | "before_model_call" => Some(Self::BeforeProviderRequest),
            "after_provider_response" | "after_model_call" => Some(Self::AfterProviderResponse),
            "before_tool_call" => Some(Self::BeforeToolCall),
            "after_tool_call" => Some(Self::AfterToolCall),
            "on_turn_end" => Some(Self::OnTurnEnd),
            "before_settle" => Some(Self::BeforeSettle),
            "compact_before" => Some(Self::CompactBefore),
            "compact_summary" => Some(Self::CompactSummary),
            "on_system_prompt" => Some(Self::OnSystemPrompt),
            "request_context" => Some(Self::RequestContext),
            "tool_loadout" => Some(Self::ToolLoadout),
            "model_select" => Some(Self::ModelSelect),
            "thinking_select" => Some(Self::ThinkingSelect),
            "provider_headers" => Some(Self::ProviderHeaders),
            "on_event" => Some(Self::OnEvent),
            _ => None,
        }
    }

    /// Returns the canonical hook name shared with `loom_ext::abi::wire`.
    pub(crate) fn canonical_name(self) -> &'static str {
        match self {
            Self::TransformInput => "transform_input",
            Self::ClaimInput => "claim_input",
            Self::TransformContext => "transform_context",
            Self::ConvertToLlm => "convert_to_llm",
            Self::BeforeProviderRequest => "before_provider_request",
            Self::AfterProviderResponse => "after_provider_response",
            Self::BeforeToolCall => "before_tool_call",
            Self::AfterToolCall => "after_tool_call",
            Self::OnTurnEnd => "on_turn_end",
            Self::BeforeSettle => "before_settle",
            Self::CompactBefore => "compact_before",
            Self::CompactSummary => "compact_summary",
            Self::OnSystemPrompt => "on_system_prompt",
            Self::RequestContext => "request_context",
            Self::ToolLoadout => "tool_loadout",
            Self::ModelSelect => "model_select",
            Self::ThinkingSelect => "thinking_select",
            Self::ProviderHeaders => "provider_headers",
            Self::OnEvent => "on_event",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedSessionMutationKind {
    Switch,
    Fork,
    Tree,
}

impl IsolatedSessionMutationKind {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "session_before_switch" => Some(Self::Switch),
            "session_before_fork" => Some(Self::Fork),
            "session_before_tree" => Some(Self::Tree),
            _ => None,
        }
    }

    pub(crate) fn matches(self, mutation: &loom_ext::abi::SessionMutation) -> bool {
        matches!(
            (self, mutation),
            (Self::Switch, loom_ext::abi::SessionMutation::Switch { .. })
                | (Self::Fork, loom_ext::abi::SessionMutation::Fork { .. })
                | (Self::Tree, loom_ext::abi::SessionMutation::Tree { .. })
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedLifecycleKind {
    SessionStart,
    SessionShutdown,
    SessionForked,
    SessionTreeNavigated,
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    ModelCallStart,
    ModelCallEnd,
    ToolCallStart,
    ToolCallEnd,
    SystemPromptAssembled,
    AgentSettled,
    ExtensionInputResult,
    ModelComplete,
    SubagentSpawned,
    SubagentProgress,
    SubagentEnded,
    BoardPosted,
    TimerFired,
    TaskSpawned,
    TaskProgress,
    TaskEnded,
    Custom,
}

impl IsolatedLifecycleKind {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "session_start" => Some(Self::SessionStart),
            "session_shutdown" => Some(Self::SessionShutdown),
            "session_forked" => Some(Self::SessionForked),
            "session_tree_navigated" => Some(Self::SessionTreeNavigated),
            "agent_start" => Some(Self::AgentStart),
            "agent_end" => Some(Self::AgentEnd),
            "turn_start" => Some(Self::TurnStart),
            "turn_end" => Some(Self::TurnEnd),
            "model_call_start" => Some(Self::ModelCallStart),
            "model_call_end" => Some(Self::ModelCallEnd),
            "tool_call_start" => Some(Self::ToolCallStart),
            "tool_call_end" => Some(Self::ToolCallEnd),
            "system_prompt_assembled" | "system_prompt" => Some(Self::SystemPromptAssembled),
            "agent_settled" => Some(Self::AgentSettled),
            "extension_input_result" => Some(Self::ExtensionInputResult),
            "model_complete" => Some(Self::ModelComplete),
            "subagent_spawned" => Some(Self::SubagentSpawned),
            "subagent_progress" => Some(Self::SubagentProgress),
            "subagent_ended" => Some(Self::SubagentEnded),
            "board_posted" => Some(Self::BoardPosted),
            "timer_fired" => Some(Self::TimerFired),
            "task_spawned" => Some(Self::TaskSpawned),
            "task_progress" => Some(Self::TaskProgress),
            "task_ended" => Some(Self::TaskEnded),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolatedMiddlewarePoint {
    ModelCall,
    ToolCall,
}

impl IsolatedMiddlewarePoint {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ModelCall => "model_call",
            Self::ToolCall => "tool_call",
        }
    }

    pub(crate) fn to_core(self) -> MiddlewarePoint {
        match self {
            Self::ModelCall => MiddlewarePoint::ModelCall,
            Self::ToolCall => MiddlewarePoint::ToolCall,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IsolatedToolSpec {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: JsonValue,
    pub(crate) callback_key: String,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) timeout: Option<Duration>,
    pub(crate) read_only: bool,
    pub(crate) scope: ToolScope,
    pub(crate) exposure: loom_core::ToolExposure,
    pub(crate) namespace: Option<String>,
    pub(crate) default_active: bool,
    pub(crate) annotations: ToolAnnotations,
}

#[derive(Debug, Clone)]
pub(crate) enum IsolatedRegistration {
    Tool(IsolatedToolSpec),
    Hook {
        kind: IsolatedHookKind,
        event_name: String,
        callback_key: String,
        registration: HookRegistration,
    },
    SessionMutation {
        kind: IsolatedSessionMutationKind,
        event_name: String,
        callback_key: String,
    },
    ResourceDiscovery {
        event_name: String,
        callback_key: String,
    },
    Lifecycle {
        kind: IsolatedLifecycleKind,
        event_name: String,
        callback_key: String,
    },
    Bus {
        topic: String,
        callback_key: String,
    },
    Middleware {
        id: String,
        callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
    },
    Command {
        spec: RichCommandSpec,
        callback_key: String,
        complete_callback_key: Option<String>,
    },
    Provider {
        name: String,
        callback_key: String,
        catalog_models: Vec<JsonValue>,
    },
    Resource {
        kind: ResourceKind,
        name: String,
        content: String,
        metadata: JsonValue,
    },
    Subagent(JsonValue),
    ToolGroup(loom_ext::abi::ToolGroupContribution),
    PromptSection(loom_ext::abi::PromptSectionContribution),
    McpServer(loom_ext::abi::McpServerContribution),
    RpcMethod {
        method: String,
        required_capability: Option<String>,
        callback_key: String,
    },
    CustomSlot {
        slot: String,
        value: JsonValue,
    },
    CustomPoint {
        point: String,
        callback_key: String,
        registration: HookRegistration,
    },
}
