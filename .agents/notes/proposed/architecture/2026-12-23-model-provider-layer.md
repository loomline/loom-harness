# Agent Note: Model and Provider Layer

Status: proposed

## Problem

The model and provider layer of `loom-harness` currently mixes three independent concerns in one place: the wire protocol, the configured provider endpoint/account, and model capability metadata. The shipped implementation works for Anthropic and two OpenAI wire shapes, but the seams do not hold for compatible gateways, extension-provided providers, secondary hosts, or future wire protocols.

Concrete symptoms found in the tree:

- **Catalog identity is flat.** `ModelCatalog::builtin()` in [catalog/mod.rs](../../../../crates/loom-providers/src/catalog/mod.rs) keys models by id and deduplicates by id. The Chat and Responses built-in GPT entries share ids, so one overwrites the other; choosing `openai-responses` requires a provider or virtual-model workaround.
- **Protocol variants are an enum.** `OpenAiRequestFlavor` in [openai/chat/compat.rs](../../../../crates/loom-providers/src/openai/chat/compat.rs) (`Auto`/`OpenAi`/`OpenAiCompatible`/`DeepSeek`) is inferred from the base URL. Gateways that need `max_completion_tokens` without the `developer` role, or reasoning under another field name, fall between enum values and require code changes.
- **Extension catalog descriptions are dropped.** [loom-ext ABI](../../../../crates/loom-ext/src/abi/contribution.rs) carries `ProviderContribution { name, provider, catalog_models }`, but runtime selection in [provider.rs](../../../../crates/loom-runtime/src/provider.rs) uses only `contribution.provider`; registered models are absent from the effective catalog unless configured separately.
- **Auth is header-only.** [auth.rs](../../../../crates/loom-providers/src/auth.rs) and [hooks.rs](../../../../crates/loom-providers/src/hooks.rs) support API-key/OAuth headers and a static header hook, but not request signing (SigV4, ADC). OAuth support is library-only and never selected by runtime provider construction; there is no 401 refresh path outside a token's own expiry check.
- **Token estimates drift.** `loom-providers` [tokens.rs](../../../../crates/loom-providers/src/tokens.rs) and [loom-compaction](../../../../crates/loom-compaction/src/lib.rs) each own chars-per-token and media constants.
- **Media gating is in the wrong layer.** Capability checks live in the coding agent ([media.rs](../../../../crates/loom-coding-agent/src/media.rs)), not at the provider request boundary, and do not read effective `ModelInfo` capabilities. A secondary host can send unsupported media and get a vendor error instead of `UnsupportedMedia`.
- **Structured output is asymmetric.** `response_schema` is silently ignored on Anthropic; the catalog has no `structured_output` strategy.
- **Attempts lack execution context.** `ModelRequest` carries a bare `cancel` field rather than the attempt identity, deadline, and trace required by [Execution Context](../../implemented/architecture/2026-12-23-execution-context.md).
- **Observability is off-wire.** `ContextReport` and attempt reports stay in tracing; [model/list](../../../../crates/loom-protocol/src/results.rs) exposes four fields and no capability/pricing data.
- **No routing seam.** Selection runs once before a call; an optional host-owned fallback/router middleware is **Deferred / Future Track** per [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md).

These gaps conflict with the project positioning: the layer is a microkernel contract plus optional capability crate; a secondary host must be able to enable, replace, configure, or disable providers, catalogs, auth, and routing without `loom-coding-agent`.

## Proposal

Separate **wire protocol**, **provider instance**, and **model capability** into three axes and assign each to its owning layer. The full architecture is in [docs/model-provider.md](../../../../docs/model-provider.md); cross-cutting conflict resolutions (`C1`, `C3`, `C4`, `C5`, `C12`) live in [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md). This note records the decisions and trade-offs.

### Layer placement

- `loom-core` keeps the vocabulary: `ModelProvider`, `ModelRequest` (embedding `ModelAttemptContext`), `ModelEvent`, `Message`/`Usage`/`StopReason`, `ModelParams`/`ThinkingConfig`/`ToolChoice`, `LoomError`, `RetryMiddleware`. No vendor names, HTTP/SSE, catalog, auth, or pricing.
- `loom-providers` owns wire adapters keyed by protocol, compat switches, request/stream translation, auth providers/stores, catalog types/overlay/pricing, media limits, error classification, and token counters.
- `loom-compaction` becomes the single owner of shared token/media estimator constants; `loom-providers` consumes them.
- `loom-runtime` owns provider construction, catalog layering/refresh, extension catalog merge, `ModelResolver` (aliases/roles), selection chain, `prompt_cache_key`, `ProviderSummarizer`, optional `MediaMiddleware` (`MediaSource::Artifact -> Base64` dereferencing only, `C5`), and host injection seams. Optional cross-provider routing/fallback middleware is **Deferred / Future Track**.
- `loom-ext` ABI keeps `ProviderContribution`; `loom-protocol` amends `PROTOCOL_VERSION = 1` cleanly in place with first-class `model/list` `api`, `capabilities`, and optional `pricing` fields (`C12`); `loom-embed` injects provider/catalog/auth/resolver/config; `loom-coding-agent` keeps defaults, env keys, browser OAuth, and role mapping.

### Core contract changes

1. `ModelRequest` embeds `ModelAttemptContext` (attempt id, `CancellationToken`, remaining deadline, trace/span); `cancel` migrates into it. Providers stay single-attempt and mandatory terminal events stay one `Message` or one `Error`.
2. `Usage` is defined as a canonical form: exclusive `input_tokens` plus separate cache read/write counters, `output_tokens` including reasoning, optional `budget_units`; adapters normalize provider semantics (Anthropic additive vs OpenAI/Gemini subset) into it.
3. Error classification extends `ErrorKind` mapping: 529 to `Upstream`, 408/409 retryable, quota 429 without `Retry-After` non-retryable, context-length failures to `ContextOverflow`. Structured codes outrank message heuristics.
4. `Thinking` signatures and reasoning items remain opaque and replayable only within the same provider/model; cross-provider handoff drops foreign reasoning (existing decision).

### Protocol-keyed adapters

- `WireApi` (`anthropic-messages`, `openai-chat`, `openai-responses`, extension-defined) keys adapters; `[providers.<name>]` configures an instance (`api`, `base_url`, auth, headers, `compat`, models). `kind` maps to `api`.
- Replace the flavor enum with compat switches: `supports_developer_role`, `max_tokens_field`, `reasoning_effort`, `reasoning_field`, `usage_in_streaming`, `finish_reason`, `tool_result_name`, `assistant_after_tool_result`, `cache_control_format`, `thinking_format`. New long-tail behavior adds a defaulted switch.
- Adapters only translate: validate media against effective capabilities, deterministically encode, place cache breakpoints only within S0–S2 (never `ephemeral_tail`), decode to dense block-indexed events, normalize usage/stop reasons, classify errors once.
- New protocols (Gemini, Bedrock Converse) are adapter modules or extension-provided providers; no core changes.

### Catalog and resolution

- Key entries by `(api, provider-or-default, model id)`; built-ins register under their protocol namespace; `ModelRef { provider, model }`.
- `ModelInfo` adds `structured_output: native | tool | none`, reasoning levels, caching mode, pricing with `None` for unknown, aliases, and source provenance.
- Layering: built-in < extension `catalog_models` < config providers/models < trusted project < host/session env; validate then apply atomically; remote refresh is explicit opt-in with stale-snapshot fallback; unknown models fail closed unless configured.
- `ModelResolver` is an injectable runtime service resolving aliases/roles to `{ provider, model, params }` and validating before session creation; subagent model strings stay opaque in the harness.

### Caching, auth, reliability, cost

- Cache key comes from stable `session_id`, not `ContextEpoch`. Anthropic uses up to three breakpoints within S1+S2; OpenAI sends `prompt_cache_key` whenever the capability is enabled and a key exists; the config flag controls breakpoints/retention only.
- `AuthProvider::apply_auth(request_parts)` supports headers and request signing; credential stores are injectable; interactive OAuth belongs to the host. A 401 refresh-once runs at the credential policy boundary, never inside the provider, preserving the sole retry owner.
- `RetryMiddleware` remains the only retry owner with no mid-stream resume. Stream idle timeout maps to `Timeout`. Optional cross-provider routing/fallback middleware outside `RetryMiddleware` is explicitly **Deferred / Future Track** per [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md).
- Pricing lives in the catalog; `cost_usd` stays optional and unknown prices are `None`. Provider `count_tokens` is used when available ahead of heuristic estimates.

### Extension, protocol, embedding

- Precedence: host-injected provider > current-generation extension provider (same name replaces deterministically) > configured/built-in; reload is atomic and rolls back agent construction on failure; raw config passes through intact.
- `model/list` amends `PROTOCOL_VERSION = 1` cleanly in place with first-class `api`, `capabilities`, and optional `pricing` fields (`C12`). Embedding accepts injectable provider/catalog/auth/resolver.
- Secondary-host proof: fake provider swap, catalog override, extension provider with `catalog_models`, custom signing auth, and disabled extension host are tested in owning crates, `loom-embed`, or `loom-secondary-host` without `loom-coding-agent`.

### Resolved questions from companion docs

- `ModelRequest` carries `ModelAttemptContext`; per **`C3`**, outbound headers belong exclusively to `model.headers`, and any `model_call` middleware rewrite of `model`, `tools`, or `messages` after `model.request` re-runs catalog validation and final gate digest verification.
- `model.request` `Ask` suspends through the unified confirmation suspension (`SuspensionRequest::ConfirmationRequired`) and fails closed without a broker or on denial (`C2`).
- Per **`C5`**, optional `MediaMiddleware` moves to `loom-runtime` and performs `MediaSource::Artifact -> Base64` dereferencing only; capability and protocol limit validation lives in `loom-providers` at the request boundary.
- Subagent `model` is opaque; runtime `ModelResolver` resolves it.
- Per **`C4`**, persisted completion notifications (`SubagentNotification` / `TaskNotification`) live strictly in **`S2`** (append-only synthetic user messages under the unified 6,000-char return budget + `BlobStore` spill + untrusted provenance + excluded from microcompact batch eviction). Only ephemeral per-call items (live running-task status summaries, external retrieval snippets) count against the 600-token **`S3`** external sub-budget.
- Per **`C1`**, `model_call` slot order is **`Media -> Retry -> Compaction -> Budget -> Extension`** (with `CompactionMiddleware` emitting `ModelEvent::ContextReplaced` to re-enter `RequestProjector`); `OutputBudgetMiddleware` belongs strictly to **`tool_call`** (`OutputBudget -> Retry? -> Extension`); the `compaction` around-point wraps summarization calls only.

## Alternatives considered

**Per-vendor adapters keyed by provider name.** Each vendor gets one adapter and provider name selects it. This couples protocol and account: an Anthropic-compatible gateway cannot reuse the Anthropic adapter without a vendor-name alias, OpenAI Chat vs Responses for the same model id collide, and every new vendor requires a new adapter even when the wire is identical. Rejected because protocol and endpoint are independent; a provider is configuration bound to a `WireApi`.

**Put catalog, auth, and routing into `loom-core`.** Making `ModelInfo`, credential stores, pricing, and fallback core contracts would let the loop see richer behavior. Rejected: `loom-core` must stay pure, minimal, and vendor-agnostic; these are capability/config/host concerns and would force every host to carry them. They stay in `loom-providers`/`loom-runtime`/extension seams.

**Keep `OpenAiRequestFlavor` and extend it.** Adding enum variants for each gateway quirk would grow a code-level matrix and demand recompilation for long-tail servers. Rejected in favor of defaulted compat switches covering the same differences; diagnostics report inferred switches so misdetection is visible.

**Key the catalog by model id only.** Simpler lookups, but protocol variants of the same id overwrite each other and capability matching cannot distinguish endpoints. Rejected: composite `(api, provider, model)` identity is required, at the cost of carrying a `ModelRef` through selection and resolution.

**Provider-internal retry and mid-stream resume.** Re-visited from the history notes. Rejected again: two retry owners multiply budgets and retry policies, and resume after emitted content duplicates output. A 401 refresh-once is treated as credential policy at the middleware boundary, not provider retry.

**Default-on cross-provider fallback or routing in core.** Would improve availability but changes semantics (attempt reporting, cross-provider reasoning loss, budget accounting) for every host. Rejected as a core feature; offered as an opt-in host/extension middleware outside `RetryMiddleware`.

**Unified request type with provider/headers fields.** Middleware could rewrite provider and headers directly on `ModelRequest`. Rejected because provider identity is resolved at the attempt boundary and headers have a dedicated fail-closed hook; keeping `ModelRequest` parameter-focused avoids stale provider references.

**Keep media gating and structured-output fallback in the coding agent.** Preserves current behavior and avoids touching shared crates. Rejected: it leaks app policy into the reference host and lets secondary hosts bypass `UnsupportedMedia` and strategy selection. Effective model capabilities at the adapter boundary are the owning layer.

**Adopt Codex's single Responses wire and OpenAI-shaped protocol types.** Would simplify one adapter and align with OpenAI's server-driven catalog. Rejected for a multi-protocol microkernel: OpenAI-specific `ResponseItem`/`ResponseEvent`/prompt templates and provider branches (`is_openai`, Bedrock/Vertex sniffing) do not generalize. The catalog, auth-signing, and transport-resilience patterns are adopted individually.

## Acceptance criteria

- Catalog keys distinguish `(api, provider, model)`; built-in `openai-chat` and `openai-responses` entries with the same model id coexist and resolve unambiguously.
- A provider instance configured with `compat` switches can run an OpenAI-compatible gateway using `max_tokens`, `system` role, and a custom reasoning field without code changes; defaults are inferred and reported.
- Extension providers registered with `ProviderContribution.catalog_models` resolve through `ModelResolver` without extra config; reload replaces models atomically and rolls back the agent on failure.
- `ModelRequest` carries `ModelAttemptContext`; cancellation, remaining deadlines, and attempt identity pass through retries; abandoned attempts still report usage.
- Anthropic cache breakpoints never land on `ephemeral_tail`; OpenAI `prompt_cache_key` is stable per session across epochs; the offline wire cache simulator stays >= 90% warm-prefix hit rate.
- Media capability validation rejects unsupported kinds/sizes with `UnsupportedMedia` before network I/O when the coding agent stack is absent; `structured_output` picks `native` or `tool` from capability, never silent ignore.
- `AuthProvider` can apply headers and sign requests; a 401 triggers at most one credential refresh through the policy layer while providers stay single-attempt.
- 529, 408/409, quota 429 vs rate-limit 429, and context overflow classify to the intended `ErrorKind` and retryability in wiremock tests.
- `model/list` exposes first-class `api`, `capabilities`, and optional `pricing` fields under `PROTOCOL_VERSION = 1` amended cleanly in place (`C12`); `docs/protocol/schema.json` matches code with zero drift.
- `loom-secondary-host` and `loom-embed` tests inject, replace, and disable provider, catalog, auth, and resolver without `loom-coding-agent`; unconfigured hosts fail closed.
- `python tools/verify_agent_notes.py`, `python tools/check_boundaries.py`, and `python tools/check_file_size.py` pass; no vendor/model/env/coding defaults appear in harness crates.

## Risks

- **Breaking config surfaces.** Renaming `kind` to `api` and adding `ModelRef` affects every existing `[providers.*]`/`[models.*]` config and runtime test. Mitigation: accept existing `kind` values as `api` mappings and migrate tests together; document the mapping in `docs/architecture.md`.
- **Composite-key migration churn.** Virtual models, overlays, and `model/list` consumers currently assume model-id lookup. Mitigation: keep id-based helper lookups that resolve through the active catalog and return ambiguity errors only when two entries are genuinely visible; update protocol fields additively.
- **Compat auto-inference errors.** Base-URL heuristics can misclassify a gateway. Mitigation: expose inferred switches in diagnostics and allow explicit overrides; add a regression test per supported gateway pattern.
- **Resolver service misplacement.** Pushing model resolution into `loom-runtime` risks a coding-agent-shaped resolver. Mitigation: the trait and role vocabulary are generic; config/env/key mapping stays in the host implementation.
- **Router middleware scope creep.** An optional fallback middleware could grow provider-specific policy. Mitigation: keep it outside `loom-core`, document it as candidate selection only, and require each candidate to pass through the existing retry and catalog validation paths.
- **Media gate relocation.** Moving checks out of the coding agent changes which error surfaces for hosts that previously bypassed it. Mitigation: fail-closed behavior is intended; ship a fixture proving the same unsupported-media request now returns a structured error before HTTP.
- **401 refresh path complexity.** Adding credential refresh at the middleware boundary could blur retry ownership. Mitigation: cap it at one refresh, express it as a credential-policy signal rather than a general retry, and test that `RetryMiddleware` still owns backoff and attempt counts.
