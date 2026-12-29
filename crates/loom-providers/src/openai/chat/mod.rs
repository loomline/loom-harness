mod adapter;
mod compat;
mod provider;
mod request;
mod stream;

pub use adapter::OpenAiChatAdapter;
pub use compat::{MaxTokensField, OpenAiChatCompat};
pub use provider::OpenAiChatProvider;
pub use request::{
    build_openai_chat_request, build_openai_chat_request_with_compat,
    build_openai_chat_request_with_options, build_openai_chat_request_with_retention,
};

pub(crate) const DEFAULT_PROVIDER_NAME: &str = "openai";
