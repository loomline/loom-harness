//! Provider adapters for loom-harness.
//!
//! Libraries only *emit* tracing spans and events; the host installs the
//! subscriber and any exporter.

pub mod anthropic;
pub mod auth;
pub mod catalog;
pub mod discovery;
pub mod factory;
pub mod hooks;
pub mod images;
pub mod openai;
pub mod retry_after;
pub mod routing;
pub mod selection;
pub mod spec;
pub mod sse;
pub mod tokens;

mod errors;
mod params;
mod provider_core;
mod refresh_middleware;
mod shared;
pub(crate) mod transport;

pub use anthropic::{
    ANTHROPIC_EXTENDED_CACHE_TTL_BETA, AnthropicMessagesAdapter, AnthropicMessagesProvider,
    build_anthropic_messages_request, build_anthropic_messages_request_with_cache,
    build_anthropic_messages_request_with_capabilities,
    build_anthropic_messages_request_with_retention,
};
pub use auth::{
    ApiKeyStore, AuthMode, AuthProvider, AuthStyle, ChainedApiKeyStore, CredentialStore,
    EnvApiKeyStore, MemoryApiKeyStore, MemoryCredentialStore, OAuthConfig, OAuthToken,
    ProviderAuth, RequestParts, build_api_key_auth, resolve_api_key,
};
pub use catalog::{
    CatalogCacheState, CatalogDocument, CatalogKey, CatalogMergeStats, CatalogRefreshOutcome,
    CatalogSource, Modality, ModelCapabilities, ModelCatalog, ModelCatalogOverlay, ModelInfo,
    ModelOverride, ModelPricing, ModelRef, PromptCachingMode, ProviderId, StructuredOutputSupport,
    VirtualModelDefinition, WireApi, media_kind_to_modality, validate_model_capabilities,
    validate_request_capabilities,
};
pub use discovery::{
    DEFAULT_MODEL_DISCOVERY_TIMEOUT, DiscoveredModel, ModelDiscoveryConfig, discover_models,
    models_endpoint_url, parse_models_response,
};
pub use errors::{HTTP_STATUS_DETAIL_KEY, attach_http_status, http_status_of};
pub use factory::{ProviderFactory, WireAdapter};
pub use hooks::{
    ProviderHttpResponseObservation, ProviderRequestContext, ProviderResponseObserver,
    RequestHeaderHook, StaticHeaderHook, redact_response_headers,
};
pub use images::{
    ANTHROPIC_MAX_IMAGE_BYTES, ANTHROPIC_MEDIA_LIMITS, MediaLimits, OPENAI_MAX_IMAGE_BYTES,
    OPENAI_MEDIA_LIMITS, validate_request_images, validate_request_media,
};
pub use openai::chat::{
    MaxTokensField, OpenAiChatAdapter, OpenAiChatCompat, OpenAiChatProvider,
    build_openai_chat_request, build_openai_chat_request_with_compat,
    build_openai_chat_request_with_options, build_openai_chat_request_with_retention,
};
pub use openai::responses::{
    OpenAiResponsesAdapter, OpenAiResponsesProvider, build_openai_responses_request,
    build_openai_responses_request_with_capabilities, build_openai_responses_request_with_options,
    build_openai_responses_request_with_options_and_developer,
};
pub use refresh_middleware::{CREDENTIAL_REFRESH_MIDDLEWARE_NAME, CredentialRefreshMiddleware};
pub use retry_after::{
    MAX_HEADER_RETRY_DELAY, RateLimitHeaders, RetryHeaders, parse_go_duration, parse_http_date,
    parse_retry_after, parse_retry_after_ms, parse_rfc3339_timestamp, parse_unix_epoch_delay,
};
pub use routing::{
    RoutingModelProvider, VirtualModelRouteDecision, VirtualModelRouter, VirtualModelStateStore,
    conservative_virtual_model_info,
};
pub use selection::{
    ModelSelection, ModelSelectionDecision, ModelSelectionHook, ModelSelectionHookChain,
    run_model_selection_hooks, validate_model_selection,
};
pub use spec::{
    CacheRetention, DEFAULT_POOL_IDLE_TIMEOUT, DEFAULT_POOL_MAX_IDLE_PER_HOST,
    DEFAULT_TCP_KEEPALIVE, OPTION_CACHE_RETENTION, OPTION_COMPAT, OPTION_PROMPT_CACHE,
    ProviderAuthSpec, ProviderConfig, ProviderSpec, TransportConfig, default_shared_http_client,
};
pub use sse::SseDecoder;
pub use tokens::{
    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, FILE_TOKEN_ESTIMATE, HeuristicTokenCounter,
    IMAGE_TOKEN_ESTIMATE, TokenCounter, TokenEstimate, VIDEO_TOKEN_ESTIMATE,
    estimate_request_tokens, media_token_estimate,
};
