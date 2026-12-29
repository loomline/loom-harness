//! Composable OpenAI Chat Completions compatibility switches.
//!
//! Replaces the coarse flavor enum with orthogonal per-gateway controls that
//! can be composed in configuration while preserving deterministic base-URL
//! defaults and preset names.

use loom_core::LoomError;
use serde::{Deserialize, Serialize};

/// Token-limit field expected by a Chat Completions endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxCompletionTokens,
    #[default]
    MaxTokens,
}

/// Composable wire-level compatibility switches for `OpenAiChatProvider`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenAiChatCompat {
    /// Emit `developer` role for system instructions when reasoning is enabled;
    /// otherwise use `system`.
    pub supports_developer_role: bool,
    /// Send output limit as `max_completion_tokens` or `max_tokens`.
    pub max_tokens_field: MaxTokensField,
    /// Emit `reasoning_effort` when thinking is enabled.
    pub reasoning_effort: bool,
    /// Override field name used for reasoning replay/extraction (e.g.
    /// `"reasoning_content"`, `"reasoning"`, `"reasoning_text"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    /// Request `stream_options.include_usage = true` for streaming usage.
    pub usage_in_streaming: bool,
    /// Require a `finish_reason` before `[DONE]` terminates the stream.
    pub require_finish_reason: bool,
    /// Include `"name"` on `role: "tool"` messages when known.
    pub tool_result_name: bool,
    /// Insert an empty synthetic assistant message when a `user` message
    /// immediately follows a `tool` message run.
    pub assistant_after_tool_result: bool,
    /// Emit Anthropic-style `cache_control: {"type": "ephemeral"}` breakpoints
    /// on system and last S1+S2 message blocks for gateways that expect them.
    pub cache_control_format: bool,
    /// Emit `prompt_cache_retention: "24h"` when [`crate::CacheRetention::Long`]
    /// is requested. Enabled for native OpenAI endpoints and off by default for
    /// third-party gateways that may reject the parameter.
    pub supports_prompt_cache_retention: bool,
    /// Optional reasoning toggle key/format (e.g. `"enable_thinking"`,
    /// `"thinking"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_format: Option<String>,
}

impl Default for OpenAiChatCompat {
    fn default() -> Self {
        Self::openai_compatible_default()
    }
}

impl OpenAiChatCompat {
    /// Official OpenAI Chat Completions defaults.
    pub fn openai_default() -> Self {
        Self {
            supports_developer_role: true,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            reasoning_effort: true,
            reasoning_field: None,
            usage_in_streaming: true,
            require_finish_reason: true,
            tool_result_name: false,
            assistant_after_tool_result: false,
            cache_control_format: false,
            supports_prompt_cache_retention: true,
            thinking_format: None,
        }
    }

    /// Generic OpenAI-compatible gateway defaults (`system` role, `max_tokens`).
    pub fn openai_compatible_default() -> Self {
        Self {
            supports_developer_role: false,
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_effort: true,
            reasoning_field: None,
            usage_in_streaming: true,
            require_finish_reason: true,
            tool_result_name: false,
            assistant_after_tool_result: false,
            cache_control_format: false,
            supports_prompt_cache_retention: false,
            thinking_format: None,
        }
    }

    /// DeepSeek Chat Completions defaults (`reasoning_content` required on
    /// thinking tool turns).
    pub fn deepseek_default() -> Self {
        Self {
            supports_developer_role: false,
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_effort: true,
            reasoning_field: Some("reasoning_content".to_string()),
            usage_in_streaming: true,
            require_finish_reason: true,
            tool_result_name: false,
            assistant_after_tool_result: false,
            cache_control_format: false,
            supports_prompt_cache_retention: false,
            thinking_format: None,
        }
    }

    /// Infer compatibility defaults from `base_url`.
    pub fn from_base_url(base_url: &str) -> Self {
        let lower = base_url.to_ascii_lowercase();
        if lower.contains("deepseek.com") {
            Self::deepseek_default()
        } else if lower.contains("api.openai.com") {
            Self::openai_default()
        } else {
            Self::openai_compatible_default()
        }
    }

    /// Parse a named preset (`auto`, `openai`, `openai-compatible`,
    /// `deepseek`). `auto` infers from `base_url`.
    pub fn from_preset(name: &str, base_url: &str) -> Result<Self, LoomError> {
        let trimmed = name.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::from_base_url(base_url)),
            "openai" => Ok(Self::openai_default()),
            "openai-compatible" => Ok(Self::openai_compatible_default()),
            "deepseek" => Ok(Self::deepseek_default()),
            _ => Err(LoomError::config(format!(
                "unknown OpenAI request flavor `{trimmed}` (expected auto, openai, openai-compatible, or deepseek)"
            ))),
        }
    }
}
