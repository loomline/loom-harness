mod adapter;
mod provider;
mod request;
mod stream;

pub use adapter::OpenAiResponsesAdapter;
pub use provider::OpenAiResponsesProvider;
pub use request::{
    build_openai_responses_request, build_openai_responses_request_with_capabilities,
    build_openai_responses_request_with_options,
    build_openai_responses_request_with_options_and_developer,
};

pub(crate) const DEFAULT_PROVIDER_NAME: &str = "openai-responses";
