# Agent Note: Model and Provider Layer

Status: implemented

## Problem

The model and provider layer of `loom-harness` previously mixed three independent concerns: wire protocol, configured provider endpoint/account, and model capability metadata. Flat catalog ids caused OpenAI Chat and Responses entries to collide, `OpenAiRequestFlavor` forced enum edits for gateway quirks, extension `ProviderContribution.catalog_models` entries were dropped, auth lacked OAuth runtime construction and a middleware-owned 401 refresh boundary, token estimates drifted, media gating sat in `loom-coding-agent`, `structured_output` was asymmetric, `ModelRequest` lacked attempt context, and `model/list` exposed no capability or pricing data.

Cross-cutting conflict resolutions (`C1`, `C3`, `C4`, `C5`, `C12`) live in [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md); the wire-protocol factory refactoring is recorded in [loom-providers factory refactoring](2026-12-24-loom-providers-factory-refactoring.md); cache stability and S0–S3 projection rules are recorded in [Context Management and Cache Stability](2026-12-29-context-management-and-cache-stability.md).

## Decision

Separate **wire protocol**, **provider instance**, and **model capability** across owning layers with zero `loom-coding-agent` dependency and zero deferred items in this layer:

### Core contract and wire adapters (`loom-core`, `loom-providers`)

- `ModelRequest` embeds `ModelAttemptContext` (attempt identity, `CancellationToken`, `Deadline`, `TraceContext`). Providers stay strictly single-attempt and emit block-indexed `ModelEvent`s plus a single terminal `Message` or `Error`.
- Canonical `Usage` separates exclusive input tokens, cache read/write counters, and output tokens. Error classification maps 529 to `Upstream`, 408/409 retryable, quota 429 to non-retryable `QuotaExhausted`, and context-length failures to `ContextOverflow`.
- `WireApi` (`anthropic-messages`, `openai-chat`, `openai-responses`, `Custom(String)`) keys stateless `WireAdapter` builders inside `ProviderFactory`; `OpenAiChatCompat` switches replace the legacy flavor enum.
- `TransportConfig` carries `connect_timeout`, `request_timeout`, and `stream_idle_timeout` on `ProviderSpec` so adapters construct configured HTTP clients without leaking `reqwest` into `loom-runtime`.
- `transport.rs` is strictly single-attempt: HTTP 401 returns non-retryable `ErrorKind::Auth` with `details.http_status = 401` and never mutates `retryable = true` or calls refresh inside transport.
- `CredentialRefreshMiddleware` (`name = "credential_refresh"`) intercepts a leading 401 `ErrorKind::Auth` on `attempt <= 1` before any content is emitted, calls `AuthProvider::on_unauthorized().await` at most once, and retries once via `next`. Persistent 401s fail closed without looping, and disabling `credential_refresh` via `disabled_middlewares` keeps 401 strictly single-attempt.
- Shared chars-per-token and media-token constants live exclusively in `loom-compaction` and are re-exported by `loom-providers::tokens`. Media capability and protocol limit validation run in `loom-providers` at the request boundary, failing closed with `UnsupportedMedia` before network I/O.

### Composite catalog, provenance, aliases, and resolution (`loom-providers`, `loom-runtime`, `loom-embed`, `loom-protocol`)

- Catalog entries are keyed by composite `(WireApi, Option<ProviderId>, model_id)`. Built-in `openai-chat` and `openai-responses` entries coexist cleanly.
- `ModelRef { provider, model }` provides provider-qualified lookup (`ModelRef::parse`, `ModelCatalog::resolve_ref`).
- `CatalogSource` (`Builtin`, `Config`, `Extension`, `Remote`, `Custom(String)`) records provenance on every `ModelInfo`.
- `ModelInfo` carries `aliases: Vec<String>` and `source: CatalogSource`; catalog lookup checks canonical ids before aliases.
- `ModelCapabilities` carries `PromptCachingMode` (`None`, `Implicit`, `ExplicitBreakpoints`) kept coherent with `prompt_caching`, `reasoning_levels: Vec<String>` (populated on built-in reasoning models and emitted directly by `model/list` with no hardcoded list), and `StructuredOutputSupport`.
- `ModelResolver` (`ModelResolveRequest` -> `ResolvedModel`) is an object-safe runtime seam defaulting to `CatalogModelResolver`, injectable via `SessionOptions::with_model_resolver` and `EmbeddingBuilder::with_model_resolver`, and used across startup, `switch_model`, `apply_runtime_config`, and app-server model switching.
- Extension `ProviderContribution.catalog_models` merge into the effective catalog with precedence `base/builtin < remote < extension < config`.

### Provider TOML config, OAuth, token counting, catalog refresh, and structured output

- `ProviderSettings` accepts `auth: Option<ProviderAuthConfig>` (`kind = "api_key" | "oauth"`, storing only key references such as `api_key_env` and `client_secret_env`, never raw secrets), `headers: BTreeMap<String, String>`, and `timeouts: Option<ProviderTimeoutConfig>` (`connect_ms`, `request_ms`, `stream_idle_ms`). Project trust (`trust_project`) gates `[providers.*]` merging.
- OAuth runtime construction uses the injectable `CredentialStore` (`SessionOptions::with_provider_oauth_store`, `EmbeddingBuilder::with_provider_oauth_store`) and fails closed with `ErrorKind::Auth` when OAuth is configured without a store.
- `CredentialRefreshMiddleware` is wired in the C1 `Retry` slot immediately inside `RetryMiddleware` whenever an `AuthProvider` is attached and not disabled.
- `loom-runtime::TokenCounter` (async) ships `HeuristicTokenCounter` (default, using `loom-compaction` constants) and `AnthropicTokenCounter` (wrapping `AnthropicMessagesProvider::count_tokens`), injectable via `with_token_counter` and exposed via `RuntimeSession::count_tokens` / `EmbeddedSession::count_tokens`.
- `RuntimeSession::refresh_model_catalog(&mut self, url: &str)` and `EmbeddedSession::refresh_model_catalog(&mut self, url: &str)` explicitly invoke `ModelCatalog::refresh_from_url_default`, tag incoming entries with `CatalogSource::Remote`, preserve extension and config overlays, refresh `resolved.info`, and leave live state untouched on errors. Zero automatic background network calls occur.
- `loom-structured` routes explicitly via `StructuredOptions` / `StructuredOutputSupport`: `Native` sets `params.response_schema` only, `Tool` attaches `final_answer` only, and `None` uses prompt-guided JSON text fallback only.
- `model/list` exposes first-class `api`, `capabilities` (including `reasoning_levels` from `ModelCapabilities`), and optional `pricing` under `PROTOCOL_VERSION = 1`.

## Alternatives considered

- **Keep vendor-keyed adapters and `OpenAiRequestFlavor`**: couples protocol and endpoint and forces code edits per gateway quirk. Rejected in favor of `WireApi` + `ProviderFactory` + `OpenAiChatCompat`.
- **Keep 401 credential refresh inside `transport.rs`**: blurs retry ownership and mutates `retryable = true` silently on non-retryable auth errors. Rejected in favor of composable `CredentialRefreshMiddleware`.
- **Add `reqwest` directly to `loom-runtime`**: widens runtime dependencies. Rejected by placing `TransportConfig::build_client` and `ModelCatalog::refresh_from_url_default` inside `loom-providers`.
- **Put catalog, auth, and resolution into `loom-core`**: violates microkernel purity. Kept in `loom-providers` and `loom-runtime`.

## Consequences

- Secondary hosts can enable, replace, configure, or disable wire adapters, catalogs, aliases, `ModelResolver`, OAuth stores, `CredentialRefreshMiddleware`, `TokenCounter`, remote catalog refresh, and structured-output strategy without `loom-coding-agent`.
- `transport.rs` and every HTTP adapter remain strictly single-attempt.
- Optional cross-provider routing/fallback middleware remains an external/future-track concern tracked in [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md).
- Companion architecture docs: [docs/model-provider.md](../../../../docs/model-provider.md) and [docs/zh/model-provider.md](../../../../docs/zh/model-provider.md).
