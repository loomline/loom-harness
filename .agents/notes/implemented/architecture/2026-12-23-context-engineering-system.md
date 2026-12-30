# Agent Note: Context Engineering System

Status: implemented

## Problem

Context handling in `loom-harness` previously behaved as a collection of local patches rather than one coherent lifecycle spanning input capture, persistence, externalized storage, retrieval, request projection, KV-cache reuse, recoverable compression, attention management, subagent handoff, and observability.

Codebase inspection surfaced concrete, interacting defects across seven layers:

1. **Broken input and compaction projection invariants**
   - `RuntimeSession::run_turn_inner` persisted raw user input in [turn.rs](../../../../crates/loom-runtime/src/session/turn.rs) before `Agent` ran `Hook::transform_input` in [agent.rs](../../../../crates/loom-core/src/agent/mod.rs), then dropped the echoed transformed message; steered user inputs on `turn > 1` bypassed `transform_input` completely.
   - `Hook::transform_context` mutated the live working transcript in place ([hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs), [agent.rs](../../../../crates/loom-core/src/agent/mod.rs)) instead of operating on a request-only scratch copy.
   - `CompactionMiddleware` ([loom-compaction/src/lib.rs](../../../../crates/loom-compaction/src/lib.rs)) replaced `request.messages` with raw `session.project()` and short-circuited `next(request)` deep inside the middleware stack, bypassing `MediaMiddleware`, `transform_context`, `request_context`, `convert_to_llm`, `normalize_request_messages`, `before_provider_request`, `microcompact_messages`, and `limit_context_media`.
   - `normalize_request_messages` ([normalize.rs](../../../../crates/loom-core/src/normalize.rs)) ran before `before_provider_request` and middleware rather than at the innermost provider boundary, stopped scanning on intervening plain `Role::User` messages (or after peeling a single `ToolResult`), and preserved top-level non-`ToolResult` blocks inside `Role::Tool`.

2. **Systemic KV-cache invalidation**
   - `PlanPromptHook` inserted mutable plan text in the middle of the system prompt before `tools`, `skills`, and `guidelines` ([coding-agent/src/prompt.rs](../../../../crates/loom-coding-agent/src/prompt.rs)), invalidating the system cache on every plan edit.
   - `coding-agent` duplicated full tool descriptions in the system prompt even though `request.tools` carries them.
   - `AnthropicProvider::add_last_message_cache_breakpoint` ([anthropic/request.rs](../../../../crates/loom-providers/src/anthropic/request.rs)) placed the message cache breakpoint on the trailing `request_context` message, hitting `loom-goal`'s mutable `goal_reminder`.
   - OpenAI Chat and Responses adapters did not wire `prompt_cache_key`.
   - `microcompact_messages` ([microcompact.rs](../../../../crates/loom-session/src/microcompact.rs)) used a hardcoded `keep_turns = 2` sliding window per user turn, and `SubagentNotification` entries projected as ordinary non-summary `Role::User` messages.
   - `Toolkit::snapshot_catalog` ([toolkit.rs](../../../../crates/loom-core/src/toolkit.rs)) reinserted newly activated deferred tools at their original registration slot rather than appending them, and `ToolSearchTool` built `Available groups:` from a `HashSet`.

3. **Unrecoverable compression and blind token pressure**
   - `OutputBudgetMiddleware` ([loom-artifacts/src/lib.rs](../../../../crates/loom-artifacts/src/lib.rs)) defaulted to disabled (`None`), truncated head-only, and its trailing artifact receipt could be sliced off downstream by `microcompact_messages` and `ProviderSummarizer::render_block`.
   - No model-callable tool existed to read externalized `BlobStore` artifacts or pre-compaction `SessionStore` entries.
   - `microcompact_messages` truncated error results identically to normal results, and `CompactionHandler` ignored `CompactionTrigger::Threshold { estimated_tokens }`.

4. **Unbounded injection and missing governance**
   - `request_context` had no budget, priority, deduplication, or provenance envelope formatting.
   - `loom-subagent` imposed no size cap on `ChildNotification` or wake/failure returns, and child subagents auto-activated all `ToolExposure::Deferred` tools.
   - `AGENTS.md` truncation ([runtime/src/context_files.rs](../../../../crates/loom-runtime/src/context_files.rs)) discarded workspace-nearest instructions first, and `SkillTool::execute` ([loom-resources/src/tool.rs](../../../../crates/loom-resources/src/tool.rs)) had no per-session deduplication.

This note builds on and refines [2026-12-16-compaction-and-tool-context.md](2026-12-16-compaction-and-tool-context.md), [2026-12-18-subagent-definitions-lifecycle.md](2026-12-18-subagent-definitions-lifecycle.md), and [2026-12-21-microkernel-extension-architecture-redesign.md](2026-12-21-microkernel-extension-architecture-redesign.md). Execution-time identity, state, services, and derivation live in [Execution Context](../../proposed/architecture/2026-12-23-execution-context.md); cross-cutting conflict resolutions (`C1`, `C4`, `C5`, `C9`, `C10`) live in [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md).

> **Partial supersession**: Several runtime defaults, wire-encoding rules, and telemetry fields originally designed here were subsequently updated by [Context management and prompt cache stability remediation](2026-12-29-context-management-and-cache-stability.md): automatic pressure-based microcompaction now defaults to **off** (opt-in hysteresis + cost-benefit gating), `idle_cache_ttl` defaults to **`None`**, `ToolSearchTool.description` is **static** (no mutable counts/groups), OpenAI Chat/Responses project text-only trusted `ephemeral_tail` items as `role: "developer"` (gated on `is_trusted_ephemeral`), `CacheRetention::{None, Short, Long}` adds Anthropic `1h` / OpenAI `24h` retention, media capping uses batch hysteresis (`limit_context_media_with_hysteresis`), `RuntimeRequestHook` runs at `HookRegistration::STAGE_FINAL`, and compaction summarization reuses `tools[]` with `skip_cache_write = true`.

## Decision

`loom-harness` implements a domain-agnostic, composable context engineering system built around **four logical context segments (`S0`–`S3`)**, **one unified projection loop**, **epoch-immutable projection (`ContextEpoch` + lightweight `ProjectionLedger`)**, **unified recoverable handles (`ContextHandle`)**, **unified token budgeting (`ContextBudget`)**, **bounded subagent handoffs**, and **wire-level offline cache verification**.

### Four Logical Context Segments (`S0`–`S3`)

Physical wire order remains provider-owned. Logically, every model request is partitioned into four segments:

- **`S0` — Stable Prefix**: role/guidelines, authoritative instruction files (`AGENTS.md`, trust-gated `SYSTEM.md`/`APPEND_SYSTEM.md`), static workspace/environment summary, skills metadata index, and the current epoch's exposed tool schemas. Never contains mutable plan text, changing git status, per-turn counters, retrieval results, or duplicate full tool descriptions.
- **`S1` — Epoch Base**: fixed once after durable compaction — structured summary (goal, progress, decisions, failed approaches with error evidence, modified/read resources, recovery handle directory) plus kept recent suffix. Immutable within the epoch.
- **`S2` — Append-Only Transcript**: newly appended canonical facts within the epoch (user messages, assistant messages, paired tool calls/results, persisted extension content, bounded subagent notifications, artifact receipts). Previously sent `S2` entries never change representation inside the same epoch.
- **`S3` — Ephemeral Working Tail**: regenerated per model call under `S3BudgetGate`, carrying goal summary, next steps, blockers, compact plan progress + plan handle, remaining budget, active constraints/mode hints, anti-loop nudges, and extension/external retrieval items. `S3` never anchors a history cache breakpoint.

### `loom-core` Loop, Fact Consistency, and Re-Projection Seam

1. **`transform_input` before persistence (all user inputs)**: Both initial `TurnMode::Prompt` input and steered user inputs (`turn > 1`) pass through `Hook::transform_input` before session persistence. `RuntimeSession` persists the post-transform canonical user message so live memory and JSONL match byte-for-byte.
2. **Scratch-only `transform_context`**: `Hook::transform_context` operates on the per-request scratch copy (`request_messages`), never mutating `Agent`'s canonical working `messages`.
3. **Explicit `ModelRequest` S2/S3 separation**: `ModelRequest.ephemeral_tail: Vec<Message>` separates `S3` from `S1+S2` (`request.messages`). `ContextItem` carries optional `priority: u8`, `dedupe_key: Option<String>`, and `estimated_tokens: Option<usize>` alongside `MessageProvenance { source, trust, kind }`.
4. **Explicit `Agent` re-projection loop (`ModelEvent::ContextReplaced`, `C1`, `C5`)**: `RequestProjector` runs at the start of every model attempt inside a turn. On compaction, `CompactionMiddleware` emits `ModelEvent::ContextReplaced`, `Agent` updates canonical `messages`, advances the attempt counter, and loops back to the projector entry so the entire pipeline runs uniformly on the compacted request. `MediaMiddleware` lives in `loom-runtime` and performs `MediaSource::Artifact -> Base64` dereferencing only; capability/limit validation lives in `loom-providers`.
5. **Innermost guaranteed `normalize_request_messages` and `Role::Tool` hygiene**: Runs idempotently right before `provider.stream()`. Pairs `ToolResult`s by `tool_call_id` across intervening plain `Role::User` messages and mixed `Role::User(Text + ToolResult)` messages, tags synthetic interrupted results explicitly (`synthetic: true`), and relocates orphaned non-`ToolResult` blocks off `Role::Tool` into a following `Role::User` message.

### `ContextEpoch` and Lightweight `ProjectionLedger` (`loom-runtime`)

`RuntimeSession` maintains an in-memory `ProjectionLedger` per active session tracking `epoch_id`, `epoch_reason`, `s0_digest`, `s1_compaction_entry_id`, `last_leaf_id`, `frozen_overrides`, and `projected_prefix_ids`.

- **Starts a new `context_epoch`**: durable compaction, request-only microcompact modifying previously sent history, S0 system prompt mutation, tool removal/replacement/reorder, branch/leaf switch, security erasure, or explicit host reset.
- **Does NOT start a new `context_epoch`**: appending new `S2` entries, changing `S3` (`ephemeral_tail`), or tail-appending newly activated deferred tools via `tool_search`.
- Resuming a session in a new process initializes a fresh epoch from the latest compaction entry and canonical JSONL path.

### Prompt Caching, S0 Stabilization, and Tool Exposure

1. **Anthropic (`crates/loom-providers/src/anthropic/`)**: 3 ephemeral `cache_control` breakpoints (last `tools` entry, `system`, and last allowed block of `S1+S2`). When `S2` and `S3` merge into a single trailing `"user"` message, `cache_control` attaches to the final `S2` block before appending `S3`. (Extended with `CacheRetention::Long` 1h TTL and `skip_cache_write` in [2026-12-29-context-management-and-cache-stability.md](2026-12-29-context-management-and-cache-stability.md).)
2. **OpenAI Chat & Responses**: Wires deterministic `prompt_cache_key` from stable `session_id` (not `context_epoch`) and keeps alphabetical JSON serialization. (Extended with trusted `role: "developer"` S3 projection and `CacheRetention::Long` `24h` retention in [2026-12-29-context-management-and-cache-stability.md](2026-12-29-context-management-and-cache-stability.md).)
3. **Append-only sticky tool activation (`crates/loom-core/src/toolkit.rs`)**: Newly activated `Deferred` tools append at the tail in activation order rather than shifting earlier slots; security revocation or `Hook::tool_loadout` removal takes effect immediately and bumps `context_epoch`.
4. **Pluggable `ToolSearchIndex` & S0 hygiene**: `ToolSearchIndex` abstracts tool search (default deterministic BM25); `PlanPromptHook` moved to `request_context` (`S3`) and duplicate full tool descriptions were removed from `S0`. (`ToolSearchTool.description` was further made fully static in [2026-12-29-context-management-and-cache-stability.md](2026-12-29-context-management-and-cache-stability.md).)
5. **`AGENTS.md` workspace-nearest truncation (`crates/loom-runtime/src/context_files.rs`)**: Keeps `AGENTS.md` `require_trust: false` while prioritizing user global config and workspace-nearest files when exceeding `DEFAULT_CONTEXT_MAX_BYTES` (32 KiB).

### Unified Token Pressure Model (`ContextBudget`)

`ContextBudget` computes `output_reserve`, `input_limit`, and `soft_limit` uniformly across `loom-compaction` and `loom-runtime`, using `max(local_estimate(full_request), epoch_anchor_usage_prompt_tokens + local_estimate(delta_since_anchor))` with `epoch_anchor_usage` strictly scoped to the current `context_epoch`.

### Recoverable Memory, Unified Handles, and Four-Tier Compression

- **Unified `ContextHandle`**: `Artifact` (`blob:<sha256>`) and `SessionEntry` (`entry:<entry_id>`), read via `context_read(handle, offset, limit)` (16 KiB default page) and searched via `ToolExposure::Deferred` `context_search` (1,500 estimated-token cap).
- **Tier 1 — Output Budget (`loom-artifacts`)**: `output_budget_chars` remains `Option<usize>` (default `None`) in `loom-runtime`; `loom-coding-agent` enables it by default. Truncation preserves head+tail (error-tail for `is_error == true`) and keeps the `ContextHandle` receipt intact.
- **Tier 2 — Batch/Epoch Microcompaction (`loom-session` + `loom-runtime`)**: Replaced per-user-turn sliding (`keep_turns = 2`) with tool-batch grouping (`SubagentNotification` excluded from eviction boundaries) and `ToolSpec` `ResultCompactability::{Default, Compactable, Protected}` metadata. Automatic triggering defaults to **off** and `idle_cache_ttl` defaults to **`None`** per [2026-12-29-context-management-and-cache-stability.md](2026-12-29-context-management-and-cache-stability.md).
- **Tier 3 — Durable Compaction & Summarizer**: `ProviderSummarizer::render_block` preserves trailing error root causes, artifact receipts, `entry:` IDs, and media artifact refs; summaries include `Failed Approaches & Error Evidence` and `Recovery Handles`.
- **Tier 4 — Security Erasure (`erase_for_security`)**: Records an explicit erasure reason, purges targeted blobs/entries per host policy, and forces a new `context_epoch`.

### S3 Working Tail Governance, Provenance, and Anti-Loop

- **`S3BudgetGate` (`loom-runtime`)**: Default total budget of 2,000 estimated tokens (600-token sub-budget for external retrieval sources) with deterministic dedupe and priority-based trimming.
- **`ProvenanceFormatter`**: Wraps S3 and untrusted external items in `[context-item source=... trust=... kind=...]` envelopes with closing-delimiter escaping inside `loom-runtime` (never `loom-providers`).
- **`SkillTool` deduplication (`loom-resources`)**: Deduplicates repeated `(skill_name, content_sha256)` loads per session.
- **Optional anti-loop strategy**: Configurable, host-disableable advisory S3 contributor (default error `>= 2`, non-error `>= 4`).

### Subagent Context Protocol (`loom-subagent`)

- Preserves `ChildSessionMode::Fresh` only.
- `ChildContextManifest` carries `task_brief`, `context_refs`, `constraints`, `completion_criteria`, `return_contract`, `context_budget`, and `return_budget`.
- Both `ScopedBlobStore` (`blob:`) and `ScopedHandleReader` (`blob:` + `entry:`, `C10`) enforce the child's non-transitive allowlist.
- Unified 6,000-char return budget with `BlobStore` spill and error-tail preservation.
- Stops auto-activating all `ToolExposure::Deferred` tools in child sessions and eliminates hardcoded coding tool exclusions in favor of `ToolScope::Main` + host-injected exclusions (see [Subagent System](2026-12-23-subagent-system.md)).

### Observability, Wire-Level Cache Simulation, and Evals

- Per-request `ContextReport` records hashes, counts, segment token estimates, `lcp_bytes`, `epoch_switch_reason`, `s3_sources`, and provider usage/cache metrics (never raw message bodies).
- `loom-testing` provides a deterministic offline wire-level prefix-cache simulator covering Anthropic, OpenAI Chat, and OpenAI Responses.
- `loom-evals` provides request-level and `ContextReport`-level `Expect` assertions and 10 offline benchmark scenarios.

## Crate Ownership and Secondary-Host Composability

| Layer / Crate | Owned Responsibility | Secondary-Host Enable / Replace / Disable |
| :--- | :--- | :--- |
| `loom-core` | `ModelRequest.ephemeral_tail`, `RequestProjector` + re-projection loop, innermost `normalize_request_messages`, `ResultCompactability`, sticky append-only `Toolkit` activation, extended `ContextItem` metadata | Default identity projector; `ephemeral_tail` optional; zero coding-agent assumptions |
| `loom-artifacts` | `ContextHandle::Artifact`, head+tail / error-tail truncation, `OutputBudgetMiddleware`, paginated `BlobStore` reader | Replace `BlobStore`; omit middleware or set `output_budget_chars = None` |
| `loom-session` | Canonical entries, `ContextHandle::SessionEntry`, batch-based `microcompact`, history search/read helpers, inclusive compaction | Pure library functions; hosts choose whether to call microcompact or compaction |
| `loom-compaction` | `ContextBudget`, epoch-aware token estimation, `CompactionHandler` / trigger contracts | Replace `TokenEstimator` or `CompactionHandler`; disable compaction middleware |
| `loom-runtime` | `ContextEpoch`, `ProjectionLedger`, unified projector, `S3BudgetGate`, `ProvenanceFormatter`, optional anti-loop contributor, `context_read` / deferred `context_search`, `ContextReport`, `ToolSearchIndex`, `AGENTS.md` truncation, `ProviderSummarizer` | Every capability toggled or injected via runtime builder/config |
| `loom-providers` | Anthropic S2-block `cache_control` anchoring, OpenAI `prompt_cache_key`, `ephemeral_tail` encoding, `Role::Tool` cleanliness | Per-provider `prompt_cache` / `prompt_cache_key` flags |
| `loom-subagent` | `ChildContextManifest`, return envelope, unified 6,000-char budget + spill, `ScopedBlobStore` + `ScopedHandleReader` | Configurable `return_budget` / `BlobStore`; optional crate |
| `loom-resources` | `SkillTool` per-session digest deduplication, trust-gated discovery | Optional capability crate; deduplicator configurable |
| `loom-coding-agent` | `PlanPromptHook` moved to S3, duplicate tool descriptions removed from S0, default `output_budget_chars`, `ResultCompactability::Compactable` on noisy tools | Reference host only; never depended on by harness crates |
| `loom-testing` / `loom-evals` / `loom-secondary-host` | Wire-level cache simulator, request-level eval assertions, 10 benchmark scenarios, no-`coding-agent` tests | Proves every harness seam works standalone |

## Alternatives considered

### Why not keep `CompactionMiddleware` retrying internally and reorder `MediaMiddleware`?
Reordering `MediaMiddleware` inside `CompactionMiddleware` would still leave `transform_context`, `request_context` (S3), `convert_to_llm`, `before_provider_request`, `microcompact`, `limit_context_media`, and `normalize_request_messages` bypassed on compaction retries — or force duplicating the entire assembly pipeline inside `CompactionHandler`. Putting the re-projection retry loop in `loom-core::Agent` with an innermost `normalize` guard guarantees one code path for normal calls, proactive compaction, and overflow retries.

### Why not keep `S3` inside `ModelRequest.messages` via a metadata flag instead of `ephemeral_tail`?
A single `Vec<Message>` forces `normalize_request_messages` to avoid tangling S3 user reminders with S2 tool-call batches and forces every provider adapter to scan backward through mixed messages to locate the S2/S3 boundary — which is especially error-prone in Anthropic's consecutive-user-message merger. An explicit `ephemeral_tail` field makes the S2/S3 boundary structural, simplifies token accounting per segment, and prevents accidental cache-breakpoint placement on S3.

### Why not implement provider-native `allowed_tools`?
Anthropic Messages API does not support an `allowed_tools` subset list, and OpenAI-compatible endpoints vary widely in support and cache behavior when `tool_choice` changes. Keeping schemas stable while returning a structured `tool_unavailable_in_state` preflight error plus a 1-line S3 mode hint works identically across all three providers with zero API fragility.

### Why not build a `SemanticMemoryStore` crate in this effort?
No in-repo host currently consumes cross-session semantic memory, and future external hosts (personal assistants, voice agents, domain tools) have incompatible storage/query models. Building a full `put/supersede/query/delete/expire` + auto-extraction crate now risks shipping an unused abstraction. External hosts can feed `S3` via `Hook::request_context` under `S3BudgetGate` and `ProvenanceFormatter`.

### Why not ship three separate always-on recovery tools (`context_read`, `session_history_search`, `session_entries_read`)?
Always exposing three meta-tools bloats S0 for small-toolset hosts and splits handle dereferencing by backend. Unifying `blob:` and `entry:` behind one `context_read` tool and keeping `context_search` `Deferred` minimizes S0 overhead while keeping both artifact and pre-compaction history recovery first-class.

### Why not gate project `AGENTS.md` behind `trust_project` during this change?
`loom-coding-agent` loads `AGENTS.md` with `require_trust: false` while gating `SYSTEM.md` and `APPEND_SYSTEM.md` behind `trust_project`. Changing `AGENTS.md` trust semantics is a separate user-visible security policy change from fixing the truncation order bug.

### Why not wrap every tool result in `[context-item ...]` envelopes or format envelopes inside `loom-providers`?
Wrapping every ordinary tool output adds unnecessary token noise and churns existing prompt expectations, while formatting inside `loom-providers` would duplicate prose rules across three wire adapters. Formatting S3 and explicitly untrusted external items in `loom-runtime`'s pluggable `ProvenanceFormatter` keeps `loom-providers` strictly wire-only and ensures identical provenance rendering across all providers.

### Why not persist a full per-entry `ProjectionLedger` into the JSONL session log?
Provider KV-caches expire after minutes of idle time, and `microcompact` is intentionally request-only (never mutating canonical history). Persisting per-entry projection ledgers would bloat the JSONL schema with ephemeral runtime state. An in-memory `ProjectionLedger` guarantees intra-epoch immutability for live sessions while starting a clean epoch on resume.

## Consequences

- **One projection path and recoverable compression**: Normal calls, proactive compaction, and overflow retries share `RequestProjector` + `MediaMiddleware` + innermost `normalize_request_messages`, while `OutputBudgetMiddleware`, microcompaction, and durable compaction preserve recoverable `blob:` / `entry:` handles (with `erase_for_security` as the sole unrecoverable path).
- **Scratch-only `Hook::transform_context`**: Extensions can no longer mutate the persistent working transcript via `transform_context`; this preserves canonical fact fidelity at the cost of updating any extension relying on persistent mutation.
- **Tool activation cache cost on Anthropic**: Because Anthropic serializes `tools` before `system` and `messages`, tail-appending a newly activated deferred tool still invalidates downstream cache entries once; sticky activation prevents per-turn oscillation, and `ContextReport` distinguishes expected activation from unexpected divergence.
- **Anti-loop false positives**: Mitigated by separate error (`>= 2`) and non-error (`>= 4`) thresholds, advisory-only `S3` nudges, and host disable/override switches.
- **Child subagent deferred tool lookup**: Stopping automatic activation of all `Deferred` tools in child subagents may add one `tool_search` turn if a definition omits a deferred tool from `[subagents.<name>].tools`.

## Deferred

- **Dedicated `S3ContextSource` trait**: Not needed because `Hook::request_context` already provides the generic, priority-tagged, budgeted S3 injection seam for hosts and external memory/retrieval systems.
- **Full `ContextReport` app-server diagnostic RPC**: `ContextReport` is available via `ContextReportObserver`, `RuntimeSession::last_context_report()`, and `ObservabilityRecord::ContextSummary` / `DiagnosticSnapshot::context_report`; exporting the full report over a dedicated app-server RPC remains deferred.
- **Dedicated `SemanticMemoryStore` crate**: Cross-session semantic memory remains host-owned behind `Hook::request_context`.

## Verification

- `loom-evals` includes request-level and `ContextReport`-level `Expect` assertions and 10 offline benchmark scenarios covering goal retention, artifact recovery, error root-cause preservation, anti-loop nudges, sticky tool activation and security revocation, subagent return spilling, post-compaction history search/read, untrusted S3 isolation, S3 Budget Gate capping, and secondary-host disable/replace behavior.
- `loom-secondary-host` (`context_engineering_e2e.rs`, `context_projector.rs`, `context_observability.rs`) and `loom-embed` prove enabling, replacing, and disabling optional context capabilities without `loom-coding-agent`.
