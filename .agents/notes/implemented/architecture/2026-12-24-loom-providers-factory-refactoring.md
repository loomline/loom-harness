# Agent Note: loom-providers factory refactoring

Status: implemented

## Problem

Built-in model providers in `loom-providers` were constructed through concrete
vendor structs (`AnthropicProvider`, `OpenAiProvider`, `OpenAiResponsesProvider`)
and a monolithic `defaults.rs` / runtime `match` over provider kind strings.
Adding or replacing a wire protocol required editing multiple crates, and the
adapters duplicated HTTP/SSE transport setup, auth/header handling, and
provider identity strings across five separate call sites.

Three latent bugs surfaced during the audit:

1. `[providers.openai]` with an omitted `base_url` had its `OpenAiChatCompat`
   switches eagerly inferred against `""` during config validation, instead of
   letting `OpenAiChatProvider` infer lazily from its default base URL.
2. The unconfigured builtin branch of `loom-runtime::provider::build_provider`
   ignored `base_url_env_key`.
3. Four `max_tokens` defaulting sites checked `kind == "anthropic"` instead of
   the effective `WireApi::AnthropicMessages`, missing custom providers whose
   `api` or `kind` resolved to Anthropic Messages (`loom-runtime/src/catalog.rs`
   x2, `loom-runtime/src/session/selection.rs`, and
   `loom-coding-agent/src/config/subagent.rs`).

## Decision

Introduce a wire-protocol factory seam while keeping `loom-core` untouched.
Companion target architecture remains in
[2026-12-23-model-provider-layer.md](2026-12-23-model-provider-layer.md).

### Placement gate

- `loom-core`: zero changes. `ModelProvider`, `ModelRequest`, `ModelEvent`, and
  `LoomError` remain pure contracts.
- `loom-providers`: owns `spec.rs`, `factory.rs`, `transport.rs`,
  `provider_core.rs`, modular `catalog/`, `anthropic/`, `openai/chat/`, and
  `openai/responses/`.
- `loom-runtime`: owns `ProviderBuildRequest`,
  `validate_providers_with_factory`, `SessionOptions::with_provider_factory`,
  and `is_anthropic_messages_provider`.
- `loom-embed`: exposes `EmbeddingBuilder::with_provider_factory` and
  re-exports `ProviderFactory`, `WireAdapter`, `ProviderConfig`,
  `ProviderSpec`, `ProviderAuthSpec`, `ProviderBuildRequest`, and
  `validate_providers_with_factory`.
- `loom-coding-agent`: unifies provider construction behind
  `config::build_provider(config, resolved, request)`, validates config through
  `Config::load_paths_with_factory`, and threads `services.provider_factory()`
  into subagent derivation.
- `loom-secondary-host`: exercises custom `WireAdapter` registration,
  replacement, and removal without depending on `loom-coding-agent`.

### Key contracts

- **`ProviderConfig` with open `options` bag**: carries `provider`, canonical
  `api: WireApi`, optional `base_url`, and `options: BTreeMap<String, Value>`
  (`prompt_cache`, `compat`) so protocol-specific knobs never leak as top-level
  vendor fields.
- **`ProviderSpec` with `Option<ProviderAuthSpec>`**: separates auth strategy
  (`Standard(ProviderAuth)` or `Custom(Arc<dyn AuthProvider>)`) from config and
  supports adapters that require no auth.
- **`ProviderFactory` and stateless `WireAdapter`**: `ProviderFactory` stores
  adapters in a `BTreeMap<WireApi, Arc<dyn WireAdapter>>` under canonicalized
  `WireApi` keys (`anthropic-messages`, `openai-chat`, `openai-responses`, plus
  custom APIs). Built-in adapters are stateless, so `ProviderFactory::builtin()`
  performs no network or TLS setup. `ModelCatalog::builtin()` delegates to
  `ProviderFactory::builtin().builtin_catalog()`.
- **`ProviderCore` and shared `transport.rs`**: built-in adapters embed
  `ProviderCore`, unifying `provider_name` across all 5 identity sites (`name()`,
  emitted `Message.provider`, `outbound_blocks` foreign-thinking filtering,
  `ProviderRequestContext.provider` header hooks, and `effective_capabilities`
  catalog lookup) while keeping fixed wire `error_label` prefixes for HTTP/stream
  errors, and share `transport.rs` for SSE streaming, auth/headers, idle
  timeouts, and error classification. Concrete providers are named
  `AnthropicMessagesProvider`, `OpenAiChatProvider` (with `OpenAiChatCompat`),
  and `OpenAiResponsesProvider`.
- **`ProviderBuildRequest` with `KeySource`**: distinguishes
  `KeySource::Store(&dyn ApiKeyStore)` from `KeySource::EnvFn(...)` so
  in-memory stores stay isolated from the process environment.
- **Validation and embedding seams**: `validate_providers_with_factory`
  validates configured providers against the active factory;
  `SessionOptions::with_provider_factory` and
  `EmbeddingBuilder::with_provider_factory` let secondary hosts inject, replace,
  or remove adapters without patching harness crates.
- **Latent bugs fixed**:
  1. `ProviderSettings::resolve_explicit_compat` leaves `compat` as `None` when
     neither `compat` nor `request_flavor` is set, validating `request_flavor`
     against the adapter default base URL while preserving lazy inference for
     `[providers.openai]` with an omitted `base_url`.
  2. The unconfigured builtin branch of `loom-runtime::provider::build_provider`
     now applies `base_url_env_key`.
  3. All four `max_tokens` defaulting sites check effective
     `WireApi::AnthropicMessages` rather than `kind == "anthropic"`.

## Alternatives considered

- **Enum dispatch over built-in providers**: simpler short-term, but blocks
  secondary hosts from registering new wire protocols or replacing built-ins
  through `ProviderFactory`.
- **Keep vendor-specific top-level fields on `ProviderConfig`**: would couple
  new protocol options to the shared config struct instead of using the open
  `options` map.
- **Eagerly construct `reqwest::Client` inside `WireAdapter`**: would add TLS
  and allocator cost to `ProviderFactory::builtin()` and
  `ModelCatalog::builtin()`. Stateless adapters avoid side effects at catalog
  construction time.
- **Preserve the five legacy `build_provider*` helpers in `loom-coding-agent`**:
  rejected in favor of one `build_provider(config, resolved, request)` seam
  matching `loom-runtime`.

## Consequences

- Secondary hosts can register, replace, or remove wire adapters through
  `ProviderFactory`, `SessionOptions::with_provider_factory`, and
  `EmbeddingBuilder::with_provider_factory` without `loom-coding-agent`.
- Built-in adapter code is split cleanly by protocol (`anthropic/`,
  `openai/chat/`, `openai/responses/`) and decoupled from `catalog/`.
- No coding-agent assumptions or `loom-core` contract changes were introduced.
- Legacy `AnthropicProvider` and `OpenAiProvider` names are replaced with
  `AnthropicMessagesProvider` and `OpenAiChatProvider`; `OpenAiCompat` is
  `OpenAiChatCompat`.

### Follow-up status

All follow-up items from [2026-12-23-model-provider-layer.md](2026-12-23-model-provider-layer.md)
have landed (recorded in that implemented note), except optional
cross-provider routing/fallback middleware tracked in
[System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md):

- `ModelAttemptContext` extensions (attempt id, deadline, trace context) in `loom-core` — landed.
- Runtime `ModelResolver` for aliases and roles — landed.
- Protocol `model/list` first-class capability and pricing fields — landed.
- Extension `ProviderContribution.catalog_models` merge into the effective catalog — landed.
- `[providers]` TOML fields for auth mode, static headers, and timeouts — landed.
- OAuth configuration wiring and 401 refresh policy via `CredentialRefreshMiddleware` — landed.
- Runtime wiring for `AnthropicMessagesProvider::count_tokens` and catalog `refresh_from_url` — landed.
- Optional routing/fallback middleware — deferred to [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md).
