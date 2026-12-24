//! Provider adapters for loom-harness.
//!
//! Libraries only *emit* tracing spans and events; the host installs the
//! subscriber and any exporter.

pub mod anthropic;
mod anthropic_request;
pub mod auth;
pub mod catalog;
pub mod compat;
pub mod factory;
pub mod hooks;
pub mod images;
pub mod openai;
mod openai_request;
pub mod openai_responses;
mod openai_responses_stream;
pub mod retry_after;
pub mod selection;
pub mod spec;
pub mod sse;
pub mod tokens;

mod catalog_overlay;
mod defaults;
mod errors;
mod params;
mod shared;
// Wired to built-in providers in the follow-up transport migration slice.
#[allow(dead_code)]
pub(crate) mod transport;

pub use anthropic::{
    AnthropicProvider, build_anthropic_request, build_anthropic_request_with_cache,
    build_anthropic_request_with_capabilities,
};
pub use auth::{
    ApiKeyStore, AuthMode, AuthProvider, AuthStyle, ChainedApiKeyStore, CredentialStore,
    EnvApiKeyStore, MemoryApiKeyStore, MemoryCredentialStore, OAuthConfig, OAuthToken,
    ProviderAuth, RequestParts, build_api_key_auth, resolve_api_key,
};
pub use catalog::{
    CatalogCacheState, CatalogDocument, CatalogKey, CatalogMergeStats, CatalogRefreshOutcome,
    Modality, ModelCapabilities, ModelCatalog, ModelCatalogOverlay, ModelInfo, ModelOverride,
    ModelPricing, ProviderId, StructuredOutputSupport, VirtualModelDefinition, WireApi,
    media_kind_to_modality, validate_model_capabilities, validate_request_capabilities,
};
pub use compat::{MaxTokensField, OpenAiCompat};
pub use errors::{HTTP_STATUS_DETAIL_KEY, attach_http_status, http_status_of};
pub use factory::{ProviderFactory, WireAdapter};
pub use hooks::{ProviderRequestContext, RequestHeaderHook, StaticHeaderHook};
pub use images::{
    ANTHROPIC_MAX_IMAGE_BYTES, ANTHROPIC_MEDIA_LIMITS, MediaLimits, OPENAI_MAX_IMAGE_BYTES,
    OPENAI_MEDIA_LIMITS, validate_request_images, validate_request_media,
};
pub use openai::{
    OpenAiProvider, build_openai_request, build_openai_request_with_compat,
    build_openai_request_with_options,
};
pub use openai_responses::{
    OpenAiResponsesProvider, build_responses_request, build_responses_request_with_capabilities,
};
pub use retry_after::{parse_http_date, parse_retry_after};
pub use selection::{
    ModelSelection, ModelSelectionDecision, ModelSelectionHook, ModelSelectionHookChain,
    run_model_selection_hooks, validate_model_selection,
};
pub use spec::{
    OPTION_COMPAT, OPTION_PROMPT_CACHE, ProviderAuthSpec, ProviderConfig, ProviderSpec,
};
pub use sse::SseDecoder;
pub use tokens::{
    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, FILE_TOKEN_ESTIMATE, HeuristicTokenCounter,
    IMAGE_TOKEN_ESTIMATE, TokenCounter, TokenEstimate, VIDEO_TOKEN_ESTIMATE,
    estimate_request_tokens, media_token_estimate,
};
