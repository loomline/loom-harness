mod adapter;
mod count_tokens;
mod models;
mod provider;
mod request;
mod stream;

pub use adapter::AnthropicMessagesAdapter;
pub use provider::AnthropicMessagesProvider;
pub use request::{
    build_anthropic_messages_request, build_anthropic_messages_request_with_cache,
    build_anthropic_messages_request_with_capabilities,
};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub(crate) const DEFAULT_PROVIDER_NAME: &str = "anthropic";
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Marker text used to carry Anthropic `redacted_thinking` opaque payloads in
/// `ContentBlock::Thinking`; the opaque data travels in the signature field.
pub(crate) const REDACTED_THINKING_TEXT: &str = "[Reasoning redacted]";
