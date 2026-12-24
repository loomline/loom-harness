# Model and Provider Layer in `loom-harness`

English | [中文](zh/model-provider.md)

> Companion design record: [2026-12-23-model-provider-layer.md](../.agents/notes/proposed/architecture/2026-12-23-model-provider-layer.md)
>
> Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md)
>
> Status: proposed architecture. This document specifies target contracts for the model and provider layer, not APIs that already exist. It builds on [Context Engineering](context-engineering.md), [Execution Context](execution-context.md), [Middleware](middleware.md), [Hooks](hooks.md), [Tools, Skills, and MCP](tools-skills-mcp.md), and [Subagent](subagent.md), and preserves the decisions recorded in the history notes.

The model and provider layer is the seam between the harness loop and every model vendor. Its job is to turn a provider-neutral `ModelRequest` into the exact wire payload a provider expects, turn the provider's stream back into block-indexed `ModelEvent`s and one terminal `Message`, and describe what each model can do. The harness loop, compaction, structured output, subagents, and hosts all depend on this seam without knowing which vendor is on the other side.

---

## 1. Why the Layer Needs Its Own Design

A naive design ties three independent things together: **wire protocol**, **provider account/endpoint**, and **model capability**. Changing one then forces changes in the other two.

Consider the concrete failure this caused in the current tree:

- `gpt-5` from OpenAI Chat Completions and `gpt-5` from OpenAI Responses share one model id. `ModelCatalog::builtin()` keys entries by id and deduplicates by id, so the two protocol variants overwrite each other; choosing `openai-responses` needs a provider/virtual-model workaround instead of a key.
- `OpenAiRequestFlavor` is a single enum (`Auto`/`OpenAi`/`OpenAiCompatible`/`DeepSeek`) inferred from the base URL. A compatible gateway that needs `max_completion_tokens` but not the `developer` role, or reasoning content under a different field name, falls between enum values and requires a new variant in code.
- Adding an Anthropic-compatible gateway means a provider instance that keeps the Anthropic wire shape but changes base URL, headers, and auth. The protocol is reusable; the vendor name is not the right abstraction.
- `ProviderContribution.catalog_models` is accepted by the extension ABI, but the runtime selects only `contribution.provider`. An extension that registers a provider and its models still fails selection unless the host separately writes config entries.
- `loom-providers` and `loom-compaction` each carry their own chars-per-token and media-token constants. They drift independently, so budget estimates and provider usage disagree.
- Media capability gating lives in the coding agent's `MediaMiddleware`, not at the provider boundary. A secondary host that skips the coding-agent stack can send media a model does not accept and receive a vendor error instead of a structured `UnsupportedMedia` failure.

The target separates the three axes:

```
WireApi            anthropic-messages | openai-chat | openai-responses | extension-defined
ProviderId         a configured endpoint: base_url, auth, headers, compat, models
ModelCatalog entry capabilities, pricing, reasoning levels, caching, structured output
```

An **adapter** is keyed by wire protocol. A **provider** is configuration bound to an adapter. A **model entry** is capability metadata bound to a provider/model pair. None of the three owns the other two.

---

## 2. Current State (as Shipped)

This section records what already exists so the proposal can be read as a delta.

**Core contract** ([`crates/loom-core/src/provider.rs`](../crates/loom-core/src/provider.rs)):

- `ModelProvider` exposes `name()` and `stream(ModelRequest) -> ModelStream`; there is no `ModelResponse` type — the terminal unit is `ModelEvent::Message(Message)`.
- `ModelRequest` carries `model`, `system`, `messages` (S1+S2), `ephemeral_tail` (S3), `prompt_cache_key`, `tools`, `params`, `cancel`, and compaction attempt counters. `ModelParams` carries `max_tokens`, `temperature`, `thinking`, `response_schema`, `top_p`, `stop`, `tool_choice`, and `extra` (merged last, overriding standard fields).
- `ContentBlock` covers text, thinking with opaque signature, tool call, tool result, media (`Base64`/`Url`/`Artifact`), hint, and custom. `Message` records `provider`/`model` provenance so adapters can drop foreign `Thinking` on handoff.
- `Usage` has `input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`, and `budget_units`; `prompt_tokens()` adds cache tokens back to input.
- `ModelEvent` is block-indexed (`TextDelta`, `ThinkingDelta`, `SignatureDelta`, `ToolCallStart`, `ToolCallArgsDelta`, `BlockEnd`) and ends in one `Message` or `Error`.
- `LoomError` classifies into `ErrorKind`; retryable kinds are `RateLimit`, `Upstream`, `Network`, and `Timeout`. `RetryMiddleware` is the sole retry owner; a provider makes one attempt.

**Adapters and factory** ([`crates/loom-providers/src/lib.rs`](../crates/loom-providers/src/lib.rs)):

- Modular layout: `spec.rs`, `factory.rs`, `transport.rs`, `provider_core.rs`, `catalog/{mod,overlay}.rs`, `anthropic/{adapter,count_tokens,mod,models,provider,request,stream}.rs`, `openai/{mod,models}.rs`, `openai/chat/{adapter,compat,mod,provider,request,stream}.rs`, and `openai/responses/{adapter,mod,provider,request,stream/{mod,events}}.rs`.
- `ProviderFactory` maps canonical `WireApi` keys (`anthropic-messages`, `openai-chat`, `openai-responses`, or host-registered custom APIs) to stateless `WireAdapter` builders. `ModelCatalog::builtin()` delegates to `ProviderFactory::builtin().builtin_catalog()`.
- `ProviderConfig` carries `provider`, `api`, optional `base_url`, and an open `options` map for wire-specific settings (`prompt_cache`, `compat`). `ProviderSpec` bundles `ProviderConfig` with `Option<ProviderAuthSpec>` (`Standard` or `Custom`), headers, HTTP client, capabilities/catalog, stream idle timeout, and header hooks.
- Shared `ProviderCore` unifies `provider_name` identity across all 5 sites (`name()`, emitted `Message.provider`, `outbound_blocks` foreign-thinking filtering, `ProviderRequestContext.provider` header hooks, and `effective_capabilities` catalog lookup) while keeping fixed wire `error_label` prefixes for HTTP/stream errors. Shared `transport.rs` centralizes SSE streaming, request auth/header application, error classification, and idle timeouts.
- Three built-in providers: `AnthropicMessagesProvider`, `OpenAiChatProvider` (configured via composable `OpenAiChatCompat` switches, with `request_flavor` presets as shorthand), and `OpenAiResponsesProvider`. Shared modules cover request building, SSE decoding, params mapping, error classification, retry-after parsing, auth/API-key stores, header hooks, media limits, token counters, catalog/overlay/selection, and pricing estimation.
- Anthropic inserts up to three ephemeral `cache_control` breakpoints (last tool, system, last allowed S0–S2 block), clamps thinking budgets, omits temperature with thinking, and keeps dense block indices when skipping unsupported blocks.
- OpenAI Chat derives `reasoning_effort`, supports three reasoning delta field names for replay, promotes tool-result media into a following user message, and normalizes inclusive OpenAI prompt tokens to exclusive input plus cache counters.
- OpenAI Responses sends `store: false`, maps system to `instructions`, replays reasoning items via encrypted content, passes `prompt_cache_key` through, and treats `.done`/completed state as authoritative.
- Catalog: `ModelCatalog` has declared and effective capabilities per model; `ModelCatalogOverlay` supports removals, virtual models, and overrides; `refresh_from_url` does conditional refresh; `ModelSelectionHook` validates replacements; `ModelPricing` estimates cost.

**Runtime and hosts**:

- [`loom-runtime/src/provider.rs`](../crates/loom-runtime/src/provider.rs) builds providers via `ProviderFactory` and `ProviderBuildRequest` (with `KeySource` separating `ApiKeyStore` and closure lookup for strict env isolation): extension contribution with the same name, then `provider_policy`, then config `build_provider`. `SessionOptions::with_provider_factory` injects a custom factory; `prompt_cache` resolves provider > global > catalog. Unconfigured builtin providers honor `base_url_env_key`, and compat stays unset when omitted so `OpenAiChatProvider` infers lazily from its default base URL.
- [`loom-runtime/src/catalog.rs`](../crates/loom-runtime/src/catalog.rs) validates providers via `validate_providers_with_factory`, builds the effective catalog from an injected base plus `[providers.<name>.models]` and `[models.<id>]`, resolves model/provider precedence, defaults `max_tokens` by checking effective `WireApi::AnthropicMessages`, and clamps thinking.
- [`loom-runtime/src/session/selection.rs`](../crates/loom-runtime/src/session/selection.rs) runs `model_select` then `thinking_select`, validates against the catalog, defaults `max_tokens` via `WireApi::AnthropicMessages`, and rebuilds the provider on `switch_model`.
- `loom-embed` exposes `EmbeddingBuilder::with_provider_factory` and re-exports `ProviderFactory`, `WireAdapter`, `ProviderConfig`, `ProviderSpec`, `ProviderAuthSpec`, `ProviderBuildRequest`, and `validate_providers_with_factory`.
- `loom-coding-agent` unifies provider construction behind `config::build_provider(config, resolved, request)`, validates config via `Config::load_paths_with_factory`, and threads `services.provider_factory()` through subagent derivation.
- `loom-protocol` exposes `model/list` with four fields (`id`, `provider`, `context_window`, `max_output_tokens`), `session/set_model`, and `session/set_thinking`.
- Extensions register providers through `provider:register` and `ProviderContribution`; Lua exposes `loom.register_provider`, `loom.model.complete`, and header/request hooks.

**Known gaps**:

1. Catalog keys are model ids only; protocol variants collide.
2. Extension `catalog_models` are not merged into the effective catalog.
3. `refresh_from_url` and `AnthropicMessagesProvider::count_tokens` are library-only, not wired into the runtime.
4. OAuth/credential stores exist as library capability; provider construction never selects OAuth, and there is no 401 refresh path outside the token's own expiry check.
5. `OpenAiChatCompat` ships as composable switches on `OpenAiChatProvider`, while legacy `request_flavor` presets remain supported in config for shorthand.
6. Token/media estimator constants are duplicated between `loom-providers` and `loom-compaction`.
7. Media gating is applied by `loom-coding-agent`, not by the provider request boundary, and not from effective model capabilities.
8. `response_schema` is silently ignored on Anthropic instead of selecting the structured-output strategy from capability.
9. `ModelRequest` carries `cancel` directly instead of an attempt context with deadline/trace.
10. The model/provider layer has no optional routing or fallback seam; selection is evaluated once before a call.
11. Context and middleware reports (cache hits, attempt reports) are tracing-only; the protocol exposes little beyond usage totals.
12. `[providers]` TOML config does not yet expose auth/headers/timeout fields, and request-signing providers (SigV4, ADC) require programmatic `ProviderAuthSpec::Custom` wiring.

---

## 3. Ownership by Layer

| Layer | Owns | Must not contain |
|---|---|---|
| `loom-core` | `ModelProvider`, `ModelRequest` with `ModelAttemptContext`, `ModelEvent`, message/usage/stop reason, `ModelParams`/`ThinkingConfig`/`ToolChoice`, `LoomError`, `RetryMiddleware` | vendor names, HTTP/SSE, catalog/auth/pricing, model defaults, config paths |
| `loom-providers` | Wire adapters, compat switches, request/stream translation, auth providers and stores, catalog types/overlay/pricing, token counters, media limits, error classification | session/host policy, routing decisions, prompt provenance formatting |
| `loom-compaction` | Single owner of token/media estimators used by both compaction and providers | provider wire knowledge |
| `loom-runtime` | Provider construction, catalog layering/refresh, extension catalog merge, model resolution and roles, selection chain, cache key, summarizer, optional `MediaMiddleware` (`Artifact -> Base64` dereferencing only), host seams (optional router seam is Deferred / Future Track) | vendor/browser login flows, coding defaults |
| `loom-ext` ABI | `ProviderContribution`, `provider:register`, `model:call` job contract | concrete providers |
| `loom-protocol`, `loom-app-server`, `loom-app-client`, `loom-tui` | `model/list` first-class capability/pricing fields (amended in place under `PROTOCOL_VERSION = 1`), session model/thinking state, usage/context events | vendor names or model-specific UI |
| `loom-embed` | Injectable provider, catalog, auth store, model resolver, config | contract definitions |
| `loom-coding-agent` | Default provider/model config, env keys, browser OAuth host, role mapping, bundled catalog | anything another host would need in a harness crate |

The placement test for every change: can a secondary host outside this repository enable, replace, configure, or disable it through public traits, descriptors, or injected services without touching `loom-coding-agent`? If not, the change is in the wrong layer.

---

## 4. Core Contracts

The contract layer changes minimally. The existing types remain the vocabulary; the proposal adds one execution field and tightens semantics that are currently implicit.

### 4.1 Provider and stream

```rust
pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;
    fn stream(&self, request: ModelRequest) -> ModelStream;
}
```

- One attempt only. A provider performs no internal retry, no fallback, and no cross-request state.
- The stream emits block-indexed deltas aligned with the final `Message.content`, then exactly one terminal `ModelEvent::Message` or `ModelEvent::Error`. Protocol corruption, truncated JSON, or EOF before a terminal event becomes a structured error.
- Dropping the stream cancels the upstream request where the transport allows it. Synthetic streams must observe cancellation too.
- `ModelEvent::Message` is the transcript unit; deltas never mutate history.

### 4.2 Request and attempt context

`ModelRequest` remains the sole value passed through model middleware to `ModelProvider::stream`. It gains an embedded `ModelAttemptContext`:

- attempt identity (`model_call_id`, `attempt` index),
- `CancellationToken`,
- remaining deadline (propagated across process boundaries as remaining duration),
- trace/span identifiers.

The existing `cancel` field migrates into this context. Retries keep the payload and `model_call_id` and increment `attempt`. Attempt-local cancellation does not mark the whole invocation cancelled; an operation timeout surfaces as `ErrorKind::Timeout`, not as cancellation.

### 4.3 Usage canonical form

`Usage` is a normalized contract, not a vendor shape:

- `input_tokens` is exclusive of cache tokens; `cache_read_input_tokens` and `cache_creation_input_tokens` are separate; `output_tokens` includes reasoning/thinking tokens where the provider reports them that way.
- `prompt_tokens()` = input + cache read + cache creation. Adapters normalize provider semantics into this form: Anthropic is additive natively, OpenAI/Gemini report cache as a subset of prompt tokens and the adapter subtracts it.
- `budget_units`, when reported by a provider, takes precedence over weighted token accounting downstream.
- Abandoned attempts still report usage and still charge budgets even though they never enter the transcript.

### 4.4 Errors

`LoomError` keeps its taxonomy and structured fields (`kind`, `retryable`, `retry_after_ms`, `provider_code`, `phase`, `details`). HTTP status is carried in `details.http_status`, never as a top-level field. Classification is extended, not replaced:

- `529 overloaded` maps to `Upstream` (retryable).
- `408` and `409` map to retryable transport/upstream classes.
- HTTP 429 with a billing/quota code and no `Retry-After` is non-retryable; rate-limit 429 with a retry hint is retryable.
- Context-length failures map to `ContextOverflow` and route to compaction rather than generic retry.
- Structured provider error codes take precedence over message-string heuristics.

---

## 5. Wire Adapters and Provider Instances

### 5.1 Wire protocol is the adapter key

`WireApi` identifies the wire contract, not the vendor:

- `anthropic-messages`
- `openai-chat`
- `openai-responses`
- extension-defined identifiers, registered through a provider contribution or host injection

Configuration `kind` maps to a `WireApi`. A provider instance is:

```toml
[providers.my-gateway]
api = "openai-chat"            # wire protocol
base_url = "https://gateway.example/v1"
api_key_env = "MY_GATEWAY_KEY"
prompt_cache = true
compat = { max_tokens_field = "max_tokens", supports_developer_role = false }
```

A provider's identity is its `ProviderId` (the config name). Two providers may share one `WireApi`; one provider may expose many models.

### 5.2 Compat switches instead of flavor forks

Compatible gateways differ in a small, enumerable set of places. These are configuration switches on the provider, with deterministic defaults inferred from the base URL:

| Compat key | Controls |
|---|---|
| `supports_developer_role` | send system as `developer` or `system` |
| `max_tokens_field` | `max_completion_tokens` vs `max_tokens` |
| `reasoning_effort` | accept/emit reasoning effort |
| `reasoning_field` | which delta field carries reasoning (`reasoning_content`, `reasoning`, `reasoning_text`) |
| `usage_in_streaming` | request and parse stream usage (`stream_options.include_usage`) |
| `finish_reason` | whether `finish_reason` is required on the stream |
| `tool_result_name` | tool messages require a tool name |
| `assistant_after_tool_result` | insert a synthetic assistant message when required |
| `cache_control_format` | Anthropic-style `cache_control` on a compatible gateway |
| `thinking_format` | `enable_thinking` or other reasoning toggle |

New behavior for the long tail of compatible servers adds a switch with a default; it never forks an adapter or adds a vendor enum value.

### 5.3 Adapter responsibilities

Each adapter is strictly a wire translator:

1. **Validate**: check media against effective model capabilities (`ModelInfo`) and protocol limits before any network call, failing closed with `UnsupportedMedia`. Providers accept only `Base64` and `Url` sources; optional `MediaMiddleware` in `loom-runtime` handles `MediaSource::Artifact -> Base64` dereferencing only. No URL fetching, image resizing, or placeholder substitution.
2. **Encode**: map `ModelRequest` (system, messages, ephemeral tail, tools, params, thinking, schema) into deterministic wire JSON. Serialization order is deterministic (sorted maps) so identical requests produce identical bytes.
3. **Cache placement**: insert explicit breakpoints only inside S0–S2, never on the merged S3 tail; pass `prompt_cache_key` and retention through where the protocol supports them.
4. **Decode**: parse SSE (or the protocol's equivalent) into block-indexed events with dense indices; keep opaque reasoning signatures/items verbatim; treat the provider's terminal event as authoritative.
5. **Normalize**: usage, stop reasons, and tool-call argument errors.
6. **Classify**: HTTP, transport, and stream errors into `LoomError`; one attempt, honoring retry hints only as data.

Anthropic, OpenAI Chat, OpenAI Responses keep their current per-protocol behavior (thinking clamp, redacted thinking, reasoning replay, media promotion, inclusive usage normalization, `store: false`). New protocols such as Gemini `generateContent` or Bedrock Converse are adapter modules in `loom-providers` or third-party providers registered through the extension seam; neither requires core changes.

---

## 6. Model Catalog and Selection

### 6.1 Composite identity

Catalog entries are keyed by `(api, provider-or-default, model id)`, not by model id alone. Built-in entries register under their protocol namespace. `ModelRef { provider, model }` identifies a configured model, and the catalog resolves it to one `ModelInfo`.

`ModelInfo` carries:

- `context_window`, `max_output_tokens`;
- input/output modalities;
- `tool_call`;
- `reasoning` and the supported effort levels;
- `prompt_caching` mode;
- `structured_output: native | tool | none`;
- `pricing`: input, output, cache read, cache write per million tokens (unknown values are `None`, not zero), plus a source/version marker;
- aliases and source provenance.

`declared` and `effective` capabilities remain distinct; request validation uses the effective set.

### 6.2 Layering and refresh

Precedence, lowest to highest:

1. built-in catalog snapshot;
2. extension `catalog_models` from the current generation;
3. configuration `[providers.<name>.models]` and `[models.<id>]` (virtual models may inherit a base model);
4. trusted project configuration (`trust_project`);
5. host/session environment overrides.

Overrides are validated as a whole and applied atomically; a failed overlay leaves the previous catalog untouched. Remote catalog refresh (`refresh_from_url`, ETag/304) and optional gateway `/models` discovery are explicit host opt-ins. A failed or malformed refresh keeps the previous snapshot and emits a diagnostic; it never invents capabilities. Unknown models fail closed unless explicitly configured.

`ProviderContribution.catalog_models` merge into the effective catalog when the extension generation loads; reload replaces them atomically and rolls back agent construction on failure.

### 6.3 Resolution and selection

Model resolution is a host service, not a harness parser:

- The harness passes model strings opaquely. A runtime `ModelResolver` (injectable) resolves an alias or role (`default`, `fast`, `cheap`, `summarizer`, `compaction`, `subagent`) into `{ provider, model, params }`, validates it against the catalog, and fails before any session is created.
- Precedence for resolution: session/CLI choice > environment > project config (trusted) > user config > harness default.
- `model_select` and `thinking_select` hooks run per selection and must resolve to a catalog entry; a rejecting or unknown replacement fails the turn.
- `switch_model` rebuilds the provider and agent when the target provider differs, and persists the model change.
- Subagent definitions carry an opaque model string; the host resolves it before spawning a child. The harness never splits `provider/model` syntax.

---

## 7. Request Assembly and Prefix Caching

Request assembly follows [Context Engineering](context-engineering.md):

- S0 (stable instructions, skill index, tool schemas), S1 (compaction baseline), S2 (appended transcript) map to `ModelRequest.messages`; S3 (per-call working tail) maps to `ephemeral_tail`. Within a `ContextEpoch`, previously sent S0–S2 bytes are byte-identical.
- The pipeline is `RequestProjector` → `transform_context` (scratch copy only) → `request_context` + `S3BudgetGate` → `convert_to_llm` → `before_provider_request` (fail-closed) → middleware onion ⇒ innermost normalization → `provider.stream`.
- The cache policy is built by the runtime from config and the stable `session_id` (not the epoch) and translated by the adapter:
  - Anthropic: up to three `cache_control` breakpoints — last tool, system, last allowed S1+S2 block — never landing on the merged S3 tail; optional TTL.
  - OpenAI Chat/Responses: send `prompt_cache_key` whenever the model's `prompt_caching` capability is enabled and a session key exists; Responses also passes retention. The `prompt_cache` configuration flag gates explicit breakpoint insertion and retention, not the key.
  - Compatible gateways: `cache_control_format` selects explicit caching when the gateway expects Anthropic-style markers.
- Deterministic serialization (sorted maps/sets) makes the wire bytes reproducible.
- Each model call emits a metadata-only `ContextReport` (segments, digests, long-common-prefix bytes, provider input/cache-read/cache-write tokens, cache hit ratio). Optional protocol fields can surface a summary; `PROTOCOL_VERSION` remains 1.

---

## 8. Authentication and Credentials

Provider auth is a request-signing seam, not just a header map:

```rust
pub trait AuthProvider: Send + Sync {
    /// Apply credential material or sign the outbound request parts.
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError>;
}
```

- Implementations cover API-key headers, bearer tokens, OAuth bearer, and request signing (SigV4, ADC, gateway-composed auth). The auth hook receives request parts so signing can cover the body.
- Credential stores are injectable (environment, file, OS keyring, chained). The host owns interactive flows such as browser OAuth; `loom-providers` owns OAuth clients, token refresh, skew handling, and refresh serialization.
- **401 refresh-once does not move retry into the provider.** The credential policy layer at the attempt/middleware boundary may refresh once and signal a retry; the provider still performs a single attempt and `RetryMiddleware` remains the only retry owner.
- Secrets never enter session state, JSONL, events, traces, or model payloads. Config references credentials through injected stores or environment variable names.

---

## 9. Reliability: Retry, Timeout, Cancellation, Routing

- `RetryMiddleware` remains the sole retry owner. It retries only when the first non-metadata event is a retryable error and no content has been emitted, respects `retry_after_ms` with an upper bound, and turns cancellation during backoff into `RetryEnd(cancelled)` plus a cancelled error.
- No mid-stream resume: once any content is emitted, a failure is terminal for that attempt. This preserves the decision in the error-taxonomy note and avoids duplicated output.
- Transports add a stream idle timeout; an idle stream ends with `ErrorKind::Timeout`. A dropped stream cancels upstream work.
- Error classification follows Section 4.4; retries are bounded by both attempt count and remaining deadline.
- **Optional routing/fallback middleware *(Deferred / Future Track)*** — cross-provider/model candidate fallback outside `RetryMiddleware` is explicitly deferred outside Phases 0–6 (see [System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)). When added later, it remains disabled by default, switches candidates only before any content is emitted, retries each candidate through the same `RetryMiddleware`, drops foreign-provider reasoning, and records abandoned attempts without changing the single-retry-owner invariant.

---

## 10. Usage, Cost, and Budget

- The canonical `Usage` drives `RolloutBudget` (`budget_units` first, then weighted tokens), `ContextBudget`, and `SessionUsageSummary`.
- Pricing lives in the catalog per model. `cost_usd` stays optional; unknown prices are `None` rather than zero. Cost is an estimate, not a billing receipt.
- Provider-side token counting (for example Anthropic `count_tokens`) is an optional capability the runtime may use ahead of heuristic estimates.
- Token and media estimator constants move to a single owner (`loom-compaction`); `loom-providers` consumes them, eliminating drift between request budgets and provider usage.
- Output caps default from `ModelInfo.max_output_tokens`. Per-session and per-rollout budgets are host policy; adapters do not block on budgets.

---

## 11. Extension, Protocol, and Embedding Seams

- **Extensions**: `provider:register` and `ProviderContribution { name, provider, catalog_models }`. Precedence is host-injected provider > current-generation extension provider (same-name replaces deterministically) > configured/built-in provider. Reload swaps atomically and rolls back agent construction on failure; raw per-extension config reaches the provider intact.
- **Protocol**: under the 0.1.0 unreleased policy, `PROTOCOL_VERSION = 1` is amended cleanly in place so `model/list` exposes first-class `api`, `capabilities` (modalities, reasoning levels, prompt caching, structured output), and optional `pricing`; `session/set_model` and `session/set_thinking` validate against the catalog; usage and optional context summaries travel on existing events.
- **Embedding**: `EmbeddingBuilder` accepts `with_provider`, `with_model_catalog`, `with_auth_store`, `with_model_resolver`, and `with_config`. Construction fails closed when no model/provider can be resolved.
- **Secondary-host proof** (no `loom-coding-agent` dependency): a fake provider swap, injected catalog override, extension provider registration with `catalog_models` merged, custom request-signing auth, and disabled extension host each have tests in the owning crate, `loom-embed`, or `loom-secondary-host`. Optional routing/fallback middleware tests belong to the **Deferred / Future Track** ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)).
- **Boundary**: vendor names, default model names, environment variable names, `.loom` defaults, and browser login remain in `loom-coding-agent`. Harness crates never acquire them.

---

## 12. Decisions on Open Questions

These decisions resolve the model/provider-facing inconsistencies found across the current design docs:

| Question | Decision |
|---|---|
| `ModelRequest` shape vs `ModelAttemptContext` | Attempt context is an embedded field of `ModelRequest`; `cancel` migrates into it. |
| Model middleware rewrite scope | Outbound request headers belong exclusively to `model.headers`. If `model_call` middleware rewrites `model`, `tools`, or `messages` after `model.request`, the runtime must re-run catalog validation and final gate digest verification so middleware cannot bypass `model.request`. |
| `model.request` hook `Ask` | Routes through the approval service as `SuspensionRequest::ConfirmationRequired`; no broker or denial fails closed. |
| Subagent `model` field | Harness keeps it opaque; runtime `ModelResolver` resolves and validates before session creation. |
| Extension provider precedence and catalog | Host injection > extension > config/builtin; extension `catalog_models` merge into the effective catalog; reload rolls back on failure. |
| OpenAI `prompt_cache_key` | Sent whenever the capability is enabled and a session key exists; config controls breakpoints/retention only. |
| Persistent notifications vs S3 budget | Persisted completion notifications (`SubagentNotification` / `TaskNotification`) stay strictly in **`S2`** (append-only synthetic user messages governed by the unified 6,000-char return budget + `BlobStore` spill + `untrusted` provenance + excluded from microcompact batch eviction). |
| S3 total budget vs external sub-budget | Total 2,000 tokens; the 600-token `S3` external sub-budget governs **ephemeral per-call items only** (live running-task status summaries, external retrieval snippets); ordinary `S3` may use unused external capacity. |

The middleware slot order is unified as `Media -> Retry -> Compaction -> Budget -> Extension` on `model_call` (`MediaMiddleware` in optional `loom-runtime` performs `MediaSource::Artifact -> Base64` dereferencing only; `CompactionMiddleware` drives proactive threshold / overflow triggers and emits `ModelEvent::ContextReplaced`), `OutputBudget -> Retry? -> Extension` on `tool_call` (`OutputBudget` never sits on `model_call`), and `Retry -> Extension` on the `compaction` around-point wrapping summarization calls only (see [Middleware](middleware.md)).

---

## 13. Reference: OpenAI Codex Model and Provider Layer

The sibling Codex repository (`../third-party/codex`) takes a different trade-off: one wire protocol, deeply integrated for a coding product.

| Aspect | Codex implementation |
|---|---|
| Crate split | `model-provider-info` (pure config types), `model-provider` (trait, factory, auth, capabilities, Bedrock/Vertex adapters), `codex-client` (HTTP, retry, SSE), `codex-api` (Responses HTTP/WebSocket protocol, errors, rate limits), `models-manager` (catalog, cache, ETag), `login` (OAuth, tokens, stores), `core` client orchestration |
| Protocol | Responses API only; Chat Completions and legacy Ollama Chat removed and rejected |
| Provider abstraction | Provider type + endpoint + auth; Bedrock and Vertex are dedicated adapters; custom providers are config entries with Responses-compatible `base_url` |
| Catalog | `ModelInfo` from bundled `models.json`, config overrides, and server `/models` (ETag, identity-partitioned cache); capabilities, prompt templates, truncation policy, context and compaction limits are all catalog data |
| Auth | `AuthProvider::apply_auth` can sign the whole request (SigV4, ADC); 401 refresh once; OAuth PKCE/device code; credential stores in file/keyring |
| Transport | SSE with idle timeout and reconnect; Responses over WebSocket with incremental continuation and WS-to-HTTP fallback; sticky routing; zstd |
| Reasoning | effort levels, summaries, encrypted reasoning replay, verbosity, service tiers |
| Usage | input/cached/cache-write/output/reasoning/total plus rollout budget units; no local fiat cost calculation |
| Retry | HTTP retry plus stream retry with provider-defined limits; 429 treated via rate-limit path; terminal errors for context/policy/quota/auth/budget |

**Worth adopting**: protocol-keyed adapters with providers as configuration; a capability-driven `ModelInfo` catalog with conditional refresh; request-signing auth; stream idle timeout; structured rate-limit handling; canonical usage including cache and budget units.

**Not adoptable as-is**: single-wire-only support; OpenAI-specific types (`ResponseItem`, `ResponseEvent`, prompt templates) leaked into the shared contract; provider-specific branches (`is_openai`, Bedrock/Vertex checks, URL sniffing); no local pricing; catalog identity/refresh complexity that burdens external hosts.

Codex optimizes for a single Responses wire and one product. `loom-harness` optimizes for a multi-protocol microkernel with replaceable hosts; it borrows the catalog, auth, and transport patterns without copying the OpenAI/Codex protocol model.

---

## 14. Verification

- `loom-core`: contract tests for `ModelAttemptContext` migration, cancellation, deadlines, attempt identity; retry middleware semantics unchanged.
- `loom-providers`: wiremock tests for request mapping, compat switch matrix, streaming defects, error classification (529, 408/409, quota 429, overflow), retry-after, OAuth/API-key auth, request signing, catalog overlay/refresh, media limits, structured-output strategy, and the offline wire cache simulator (warm prefix hit ratio >= 90%).
- `loom-runtime`: resolver/alias/role tests, catalog layering and extension `catalog_models` merge, model/provider switch rebuild, summarizer, S3 budget, optional router disabled/enabled behavior.
- `loom-protocol`, `loom-app-server`, `loom-tui`: `model/list` first-class capability/pricing fields are amended cleanly in place under `PROTOCOL_VERSION = 1` (0.1.0 unreleased policy); selection validation is server-side.
- `loom-embed`, `loom-secondary-host`: inject/replace/disable provider, catalog, auth, and resolver without `loom-coding-agent`; fail closed when unresolved.
- Full gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`, `python tools/check_file_size.py`, `python tools/check_boundaries.py`, `python tools/verify_agent_notes.py`.
