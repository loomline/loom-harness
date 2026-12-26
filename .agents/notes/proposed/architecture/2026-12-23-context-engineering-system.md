# Agent Note: Context Engineering System

Status: proposed

## Problem

Context handling in `loom-harness` currently behaves as a collection of local patches rather than one coherent lifecycle spanning input capture, persistence, externalized storage, retrieval, request projection, KV-cache reuse, recoverable compression, attention management, subagent handoff, and observability.

Codebase inspection surfaced concrete, interacting defects across seven layers:

1. **Broken input and compaction projection invariants**
   - `RuntimeSession::run_turn_inner` persists raw user input in [turn.rs](../../../../crates/loom-runtime/src/session/turn.rs) before `Agent` runs `Hook::transform_input` in [agent.rs](../../../../crates/loom-core/src/agent/mod.rs), then drops the echoed transformed message; steered user inputs on `turn > 1` bypass `transform_input` completely.
   - `Hook::transform_context` mutates the live working transcript in place ([hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs), [agent.rs](../../../../crates/loom-core/src/agent/mod.rs)) instead of operating on a request-only scratch copy.
   - `CompactionMiddleware` ([loom-compaction/src/lib.rs](../../../../crates/loom-compaction/src/lib.rs)) replaces `request.messages` with raw `session.project()` and short-circuits `next(request)` deep inside the middleware stack (`Media -> Retry -> Compaction -> ...` in [middleware.rs](../../../../crates/loom-runtime/src/middleware.rs)), bypassing `MediaMiddleware`, `transform_context`, `request_context`, `convert_to_llm`, `normalize_request_messages`, `before_provider_request`, `microcompact_messages`, and `limit_context_media`. `loom-coding-agent` manually patches `resolve_messages` in [coding-agent/src/compaction.rs](../../../../crates/loom-coding-agent/src/compaction.rs), while generic [runtime/src/session/compaction.rs](../../../../crates/loom-runtime/src/session/compaction.rs) leaves `MediaSource::Artifact` unresolved (which providers reject).
   - `normalize_request_messages` ([normalize.rs](../../../../crates/loom-core/src/normalize.rs)) runs before `before_provider_request` and middleware rather than at the innermost provider boundary. It also stops scanning on an intervening plain `Role::User` message (or after peeling a single `ToolResult` from a mixed `Role::User` message), fabricating synthetic interrupted errors and silently dropping the real `ToolResult` (including real errors) later in the transcript.
   - `normalize_request_messages` preserves top-level non-`ToolResult` blocks inside `Role::Tool`, which OpenAI Chat ([openai/chat/request.rs](../../../../crates/loom-providers/src/openai/chat/request.rs)) and OpenAI Responses ([openai/responses/request.rs](../../../../crates/loom-providers/src/openai/responses/request.rs)) silently ignore and Anthropic ([anthropic/request.rs](../../../../crates/loom-providers/src/anthropic/request.rs)) silently drops when they are top-level `Media`.

2. **Systemic KV-cache invalidation**
   - `PlanPromptHook` inserts mutable plan text in the middle of the system prompt before `tools`, `skills`, and `guidelines` ([coding-agent/src/prompt.rs](../../../../crates/loom-coding-agent/src/prompt.rs)), invalidating the system cache on every plan edit.
   - `coding-agent` duplicates full tool descriptions in the system prompt ([coding-agent/src/prompt.rs](../../../../crates/loom-coding-agent/src/prompt.rs)) even though `request.tools` carries them and `tool_loadout`/`tool_search` makes that static list stale.
   - `AnthropicProvider::add_last_message_cache_breakpoint` ([anthropic/request.rs](../../../../crates/loom-providers/src/anthropic/request.rs)) places the message cache breakpoint on the trailing `request_context` message — hitting `loom-goal`'s `goal_reminder` ([extensions/loom-goal/main.lua](../../../../extensions/loom-goal/main.lua)), whose token and iteration counts change on every model call.
   - OpenAI Chat and Responses adapters do not wire `prompt_cache_key` ([runtime/src/provider.rs](../../../../crates/loom-runtime/src/provider.rs)).
   - `microcompact_messages` ([microcompact.rs](../../../../crates/loom-session/src/microcompact.rs)) uses a hardcoded `keep_turns = 2` sliding window per user turn, mutating older tool results mid-history on every turn. Worse, `SubagentNotification` entries project as ordinary non-summary `Role::User` messages ([session.rs](../../../../crates/loom-session/src/session.rs)), so a burst of notifications evicts real user turns from the protection window.
   - `Toolkit::snapshot_catalog` ([toolkit.rs](../../../../crates/loom-core/src/toolkit.rs)) reinserts newly activated deferred tools at their original registration slot rather than appending them, shifting subsequent tool schemas. `ToolSearchTool` builds `Available groups:` from a `HashSet` ([tool_search.rs](../../../../crates/loom-runtime/src/tools/tool_search.rs)), producing non-deterministic S0 text across runs.

3. **Unrecoverable compression and blind token pressure**
   - `OutputBudgetMiddleware` ([loom-artifacts/src/lib.rs](../../../../crates/loom-artifacts/src/lib.rs)) defaults to disabled (`None`), truncates head-only, and its trailing artifact receipt is sliced off downstream by both `microcompact_messages` (2,000-char head cut) and `ProviderSummarizer::render_block` ([summarizer.rs](../../../../crates/loom-runtime/src/summarizer.rs), 2,000-char head cut that also drops non-`Text` blocks and media handles).
   - No model-callable tool exists to read externalized `BlobStore` artifacts or pre-compaction `SessionStore` entries (only the app-server RPC `artifact_read`).
   - `microcompact_messages` truncates error results identically to normal results, destroying trailing stack traces and root causes.
   - `CompactionHandler` ignores `CompactionTrigger::Threshold { estimated_tokens }` ([runtime/src/session/compaction.rs](../../../../crates/loom-runtime/src/session/compaction.rs)), trusting stale `usage.prompt_tokens()` when present (blind to newly added large tool outputs, schemas, or `request_context`) and falling back to a messages-only heuristic that excludes system prompt and tool schemas.

4. **Unbounded injection and missing governance**
   - `request_context` has no budget, priority, deduplication, or provenance envelope formatting ([agent.rs](../../../../crates/loom-core/src/agent/mod.rs), [message.rs](../../../../crates/loom-core/src/message.rs)).
   - `loom-subagent` imposes no size cap on `ChildNotification` (`final_text` + `diff_summary`), `RespondToCoordinatorTool`, or `SubagentNotifications::deliver` ([notifications.rs](../../../../crates/loom-subagent/src/notifications.rs), [subagent/src/host.rs](../../../../crates/loom-subagent/src/host.rs)), and background notifications bypass `OutputBudgetMiddleware`. Additionally, child subagents auto-activate all `ToolExposure::Deferred` tools ([subagent/src/host.rs](../../../../crates/loom-subagent/src/host.rs)).
   - `AGENTS.md` truncation ([runtime/src/context_files.rs](../../../../crates/loom-runtime/src/context_files.rs)) concatenates outermost-to-workspace and slices from the tail, discarding workspace-nearest instructions first. `SkillTool::execute` ([loom-resources/src/tool.rs](../../../../crates/loom-resources/src/tool.rs)) has no per-session deduplication.

This proposal builds on and refines [2026-12-16-compaction-and-tool-context.md](../../implemented/architecture/2026-12-16-compaction-and-tool-context.md), [2026-12-18-subagent-definitions-lifecycle.md](../../implemented/architecture/2026-12-18-subagent-definitions-lifecycle.md), and [2026-12-21-microkernel-extension-architecture-redesign.md](../../implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md). Execution-time identity, state, services, and derivation are specified separately in [Execution Context](2026-12-23-execution-context.md); cross-cutting conflict resolutions (`C1`, `C4`, `C5`, `C9`, `C10`) and unified phase ordering live in [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md). This note remains scoped to model-request projection, caching, compression, and model-visible handoffs.

> Implementation status vs `main`: Phases 1–5 are landed on `main` (including `CompactionMiddleware` emitting `ModelEvent::ContextReplaced` to re-enter `RequestProjector`, `MediaMiddleware` relocated to `loom-runtime` (`C5`), `ScopedHandleReader` (`blob:` + `entry:`, `C10`) alongside `ScopedBlobStore`, Tier 4 Security Erasure (`erase_for_security`), unified `ContextBudget` pressure/anchor validation, `ObservabilityRecord::ContextSummary` / `DiagnosticSnapshot::context_report` & `loom-evals` `Expect` report assertions, and 10 offline evals). Remaining target items — `S3ContextSource` external plugin wiring and optional app-server diagnostic RPC export for `ContextReport` — align with [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md).

## Proposal

Establish a domain-agnostic, composable context engineering system across the harness crates built around **four logical context segments (`S0`–`S3`)**, **one unified projection loop**, **epoch-immutable projection (`ContextEpoch` + lightweight `ProjectionLedger`)**, **unified recoverable handles (`ContextHandle`)**, **unified token budgeting (`ContextBudget`)**, **bounded subagent handoffs**, and **wire-level offline cache verification**.

### Design Goals

1. **No silent fact loss**: canonical session entries, tool outputs, media, and subagent outputs remain recoverable unless explicitly erased for security.
2. **Append-only prefix stability**: within a `ContextEpoch`, previously sent `S0`–`S2` bytes never mutate in place.
3. **Budgeted, trust-aware projection**: the model sees a budgeted, permission- and trust-filtered view, never an unbounded raw dump.
4. **Recoverable compression**: output budgets, microcompaction, and durable compaction always leave verifiable recovery handles.
5. **Sustained goal and error visibility**: active objectives, next steps, blockers, and trailing error root causes stay visible without bloating `S0`.
6. **Stable yet extensible tool surface**: activated tools stay byte-stable in append order within an epoch; security revocation immediately overrides cache retention.
7. **Microkernel composability**: every policy, storage backend, read tool, formatter, and detector is optional, replaceable, or disableable by secondary hosts without `loom-coding-agent`.
8. **Deterministic measurability**: every request emits a `ContextReport`, and offline CI verifies wire-encoded cache hit rates and invariants.

### Scope Boundaries

- **In scope**: core loop re-projection and normalization fixes, `S0`–`S3` request contract, `ContextEpoch` and lightweight `ProjectionLedger`, Anthropic/OpenAI caching alignment, `ContextBudget`, unified `ContextHandle` + `context_read` + deferred `context_search`, batch/epoch `microcompact`, summarizer receipt/error preservation, S3 Budget Gate and external S3 context source seam, projector-layer provenance envelopes, optional anti-loop policy, bounded subagent `ChildContextManifest` and allowlisted handle reading, wire-level cache simulator, and `loom-evals` request assertions.
- **Explicitly deferred**:
  - Dedicated `SemanticMemoryStore` crate (`put/supersede/query/delete/expire` + auto-extraction workflows). No in-repo host consumes cross-session semantic memory yet; instead we ship the generic S3 external context source seam + Budget Gate + provenance envelope so any external host or future memory crate plugs in cleanly.
  - Provider-native `allowed_tools` (`ToolChoice::AllowedTools`). Anthropic Messages API does not support an `allowed_tools` subset list, and OpenAI-compatible gateways vary widely. Stable tool schemas + preflight `tool_unavailable_in_state` + concise S3 mode state handles temporary unavailability uniformly across all providers.

---

## Core Architecture

### Four Logical Context Segments (`S0`–`S3`)

Physical wire order remains provider-owned (e.g., Anthropic serializes `tools`, `system`, `messages`; OpenAI Responses uses `instructions`, `tools`, `input`). Logically, every model request is partitioned into four segments:

- **`S0` — Stable Prefix**: role/guidelines, authoritative instruction files (`AGENTS.md`, trust-gated `SYSTEM.md`/`APPEND_SYSTEM.md`), static workspace/environment summary, skills metadata index, and the current epoch's exposed tool schemas. Must never contain mutable plan text, changing git status, per-turn token/iteration counters, retrieval results, or a duplicate copy of full tool descriptions.
- **`S1` — Epoch Base**: fixed once after durable compaction — structured summary (goal, progress, decisions, failed approaches with error evidence, modified/read resources, recovery handle directory) plus kept recent suffix. Immutable within the epoch.
- **`S2` — Append-Only Transcript**: newly appended canonical facts within the epoch (user messages, assistant messages, paired tool calls/results, persisted extension content, bounded subagent notifications, artifact receipts). Previously sent `S2` entries never change representation inside the same epoch.
- **`S3` — Ephemeral Working Tail**: regenerated per model call under a unified budget (`S3 Budget Gate`), carrying goal summary, 1–3 next steps, blockers, compact plan progress + plan handle, remaining budget, active constraints/mode hints, anti-loop nudges, and extension/external retrieval items. `S3` never anchors a history cache breakpoint.

### `loom-core` Loop, Fact Consistency, and Re-Projection Seam

`loom-core` remains zero-I/O and domain-agnostic. Only minimal loop and request-contract changes land in `loom-core`:

1. **`transform_input` before persistence (all user inputs)**
   - Both initial `TurnMode::Prompt` input and steered user inputs (`turn > 1`) pass through `Hook::transform_input` *before* session persistence.
   - `RuntimeSession` persists the post-transform canonical user message (deduplicated with `Agent`'s initial message emission) so live memory and JSONL session storage match byte-for-byte.
2. **Scratch-only `transform_context`**
   - `Hook::transform_context` operates on the per-request scratch copy (`request_messages`), never mutating `Agent`'s canonical working `messages`.
3. **Explicit `ModelRequest` S2/S3 separation**
   - Add `pub ephemeral_tail: Vec<Message>` to `ModelRequest` (`S1+S2` stays in `request.messages`; `S3` lives in `request.ephemeral_tail`).
   - Extend `ContextItem` metadata with optional `priority: u8`, `dedupe_key: Option<String>`, and `estimated_tokens: Option<usize>` (alongside existing `MessageProvenance { source, trust, kind }`) so the runtime S3 Budget Gate can govern all hook/extension items uniformly.
4. **Explicit `Agent` re-projection loop (closed via `ModelEvent::ContextReplaced`, `C1`, `C5`)**
   - Introduce a minimal zero-I/O `RequestProjector` trait (defaulting to an identity projector when unset) invoked by `Agent` at the start of every model attempt inside a turn.
   - `CompactionMiddleware` stays in the `model_call` slot order **`Media -> Retry -> Compaction -> Budget -> Extension`** (with `OutputBudgetMiddleware` strictly on **`tool_call`**: `OutputBudget -> Retry? -> Extension`, and the `compaction` around-point wrapping summarization calls only). On compaction (proactive threshold or overflow recovery before any content is emitted), `CompactionMiddleware` emits `ModelEvent::ContextReplaced` (already landed on `main`, removing the raw `next(request)` bypass), `Agent` updates canonical `messages`, advances the attempt counter (capped by `max_overflow_retries`), and **loops back to the projector entry** so `RequestProjector`, `transform_context` (scratch), `request_context` + S3 Budget Gate, `convert_to_llm`, `before_provider_request`, and the full middleware stack all run uniformly on the compacted request.
   - Per **`C5`**, optional `MediaMiddleware` moves to **`loom-runtime`** and performs **`MediaSource::Artifact -> Base64` dereferencing only**; media capability and protocol limit validation lives in **`loom-providers`** at the request boundary (failing closed with `UnsupportedMedia` before network I/O).
5. **Innermost guaranteed `normalize_request_messages` and `Role::Tool` hygiene**
   - Enforce idempotent `normalize_request_messages(&mut request.messages)` at the innermost boundary right before `provider.stream()`, guaranteeing no hook, middleware, or compaction retry can bypass tool pairing.
   - Fix [normalize.rs](../../../../crates/loom-core/src/normalize.rs):
     - Pair `ToolResult`s by `tool_call_id` across intervening plain `Role::User` messages without fabricating synthetic interruptions or silently dropping real results/errors (reordering deferred intervening `Role::User` messages cleanly after the paired tool batch while preserving real tool results and errors 100%).
     - Remove the premature `break` when peeling a `ToolResult` from a mixed `Role::User(Text + ToolResult)` message so remaining tool calls in the same assistant batch keep their real results.
     - Tag synthetic interrupted results explicitly (e.g., `synthetic: true` / provenance marker) so downstream error handling and evals distinguish real errors from synthetic interruptions.
     - Never leave top-level non-`ToolResult` blocks (`Text`, `Hint`, `Media`) on `Role::Tool`; relocate orphaned non-`ToolResult` blocks to a following `Role::User` message (preserving provenance) so OpenAI Chat, OpenAI Responses, and Anthropic never silently drop them.

### `ContextEpoch` and Lightweight `ProjectionLedger` (`loom-runtime`)

Rather than persisting a heavy per-entry projection table to JSONL, `RuntimeSession` maintains a lightweight in-memory `ProjectionLedger` per active session:

```rust
pub struct ProjectionLedger {
    pub epoch_id: u64,
    pub epoch_reason: EpochSwitchReason,
    pub s0_digest: String,
    pub s1_compaction_entry_id: Option<EntryId>,
    pub last_leaf_id: Option<EntryId>,
    pub frozen_overrides: HashMap<String, CompactedView>, // keyed by tool_call_id or entry_id
    pub projected_prefix_ids: Vec<EntryId>,
}
```

- **Epoch switch rules**:
  - **Starts a new `context_epoch`**: durable compaction, request-only microcompact that modifies previously sent history, S0 system prompt mutation, tool removal/replacement/reorder (including `Hook::tool_loadout` shrinking or reordering), branch/leaf switch (`last_leaf_id` divergence), security erasure, or explicit host reset.
  - **Does NOT start a new `context_epoch`**: appending new `S2` entries, changing `S3` (`ephemeral_tail`), or tail-appending newly activated deferred tools via `tool_search` (recorded in `ContextReport` as an expected tool-prefix extension, not an unexpected divergence).
- **Intra-epoch immutability**:
  - Any entry already projected in the current epoch keeps its exact projection form (either verbatim or its entry in `frozen_overrides`).
  - Newly appended entries determine their initial form once (verbatim or creation-time `OutputBudget` truncation + handle).
  - Resuming a session in a new process initializes a fresh epoch from the latest compaction entry and canonical JSONL path (matching live behavior).
  - Deterministic clock/config injection makes projection 100% deterministic in tests.

---

## Prompt Caching, S0 Stabilization, and Tool Exposure

### Provider Wire Caching (`loom-providers`)

1. **Anthropic (`crates/loom-providers/src/anthropic.rs`)**
   - Keep 3 ephemeral `cache_control` breakpoints: last `tools` entry, `system`, and **last allowed block of `S1+S2` (`request.messages`)**.
   - When `request.messages` ends with `Role::User` or `Role::Tool` (mapped to `"role": "user"`) and `request.ephemeral_tail` (`S3`) is also `"role": "user"`, Anthropic merges them into a single `"user"` message content array. The encoder MUST attach `cache_control` to the **final S2 content block before appending S3 blocks**, never to the merged message's trailing S3 block.
   - Update stale doc comment in [anthropic/request.rs](../../../../crates/loom-providers/src/anthropic/request.rs) to reflect 3 breakpoints and S2-only anchoring.
2. **OpenAI Chat & Responses (`openai_request.rs`, `openai_responses.rs`, `runtime/src/provider.rs`)**
   - Add an optional `prompt_cache_key: Option<String>` on `ModelRequest` (or provider-wired config) populated deterministically from the stable `session_id` (not `context_epoch`), preserving S0 cache routing across microcompact/compaction epochs.
   - Encode `request.messages` followed by `request.ephemeral_tail` seamlessly.
   - Keep `serde_json` without `preserve_order` (alphabetical `BTreeMap` keys) for deterministic JSON serialization.

### Tool Space Stability (`loom-core`, `loom-runtime`, `loom-coding-agent`)

1. **Append-only sticky activation (`crates/loom-core/src/toolkit.rs`)**
   - Track an explicit activation order list on `Toolkit` for the active epoch: initial active tools in deterministic order, followed by newly activated `Deferred` tools appended at the tail in activation order. Never reinsert an activated tool into an earlier registration slot.
   - Default to sticky activation within an epoch (no automatic per-turn deactivation churn).
   - Security revocation, tool uninstall, extension generation invalidation, or `Hook::tool_loadout` removal immediately removes the tool and bumps `context_epoch` (`SecurityRevocation` / `ToolSchemaChanged`). Security always takes precedence over cache reuse.
2. **Deterministic `tool_search` (`crates/loom-runtime/src/tools/tool_search.rs`)**
   - Replace `HashSet` with `BTreeSet` when rendering `Available groups:` so `tool_search`'s description is byte-deterministic across runs while preserving the 2,048-byte cap and integer deferred count.
   - Extract a pluggable `ToolSearchIndex` trait (defaulting to the existing deterministic BM25 in [toolkit_search.rs](../../../../crates/loom-core/src/toolkit_search.rs)) so secondary hosts can swap in custom/vector search if desired.
3. **S0 hygiene in `loom-coding-agent`**
   - Move `PlanPromptHook` ([coding-agent/src/prompt.rs](../../../../crates/loom-coding-agent/src/prompt.rs)) from `on_system_prompt` (`S0`) to `request_context` (`S3`), emitting a compact status/next-step summary plus the plan handle instead of dumping full mutable plan contents into `S0`.
   - Remove the duplicate full tool description list (`- {name}: {description}`) from `build_system_prompt_sections_inner` in [coding-agent/src/prompt.rs](../../../../crates/loom-coding-agent/src/prompt.rs); keep only short, stable tool-usage guidelines in `S0`.
   - Keep plan-mode tool blocking via stable tool schemas + preflight structured `tool_unavailable_in_state` denial + a 1-line S3 mode hint.
4. **`AGENTS.md` workspace-nearest truncation (`crates/loom-runtime/src/context_files.rs`)**
   - Keep `AGENTS.md` `require_trust: false` unchanged (`SYSTEM.md` and `APPEND_SYSTEM.md` remain `require_trust: true`).
   - When merged `AGENTS.md` exceeds `DEFAULT_CONTEXT_MAX_BYTES` (32 KiB), prioritize retaining user global config and workspace-nearest files, trimming outermost ancestor files first while ensuring the final byte length (including truncation marker) stays within budget.

---

## Unified Token Pressure Model (`ContextBudget`)

Consolidate token accounting in `loom-compaction` and `loom-runtime`:

```rust
pub struct ContextBudget {
    pub context_window: usize,
    pub max_output_tokens: Option<usize>,
    pub reserve_ratio: f64,           // fallback when max_output_tokens is None
    pub safety_margin_tokens: usize,
    pub microcompact_ratio: f64,      // soft_limit = input_limit * microcompact_ratio
    pub s3_max_tokens: usize,         // default 2_000
}
```

- `output_reserve = max_output_tokens.map(|m| m + safety_margin_tokens).unwrap_or_else(|| ceil(context_window * reserve_ratio))`
- `input_limit = context_window.saturating_sub(output_reserve)`
- `soft_limit = floor(input_limit * microcompact_ratio)`
- **Effective token pressure** for the current full request (`S0` system + tool schemas + `S1` + `S2` + `S3`):
  `max(local_estimate(full_request), epoch_anchor_usage_prompt_tokens + local_estimate(delta_since_anchor))`
  where `epoch_anchor_usage` is strictly scoped to the current `context_epoch` (reset on any durable compaction or microcompact epoch switch). This fixes `CompactionHandler` ignoring `estimated_tokens`.
- **Escalation order under pressure**:
  1. Trim lower-priority `S3` items under `S3 Budget Gate`.
  2. Externalize newly produced oversized tool outputs via `OutputBudgetMiddleware`.
  3. Trigger batch `microcompact` on eligible older tool batches (only if savings `>= min_savings_tokens`, default 256), opening a new projection `context_epoch`.
  4. Trigger durable compaction, opening a new durable `context_epoch`.
  5. If protected `S0` + mandatory tool pairing alone exceeds `input_limit`, return an explicit configuration/budget error rather than silently stripping system instructions or breaking tool-call pairing.

---

## Recoverable Memory, Unified Handles, and Four-Tier Compression

### Unified `ContextHandle` and Read Tools (`loom-artifacts`, `loom-session`, `loom-runtime`)

- Define a storage-agnostic `ContextHandle` representing two verifiable sources:
  - `Artifact` (`blob:<sha256>`): content-addressed blob in `BlobStore` with `bytes`, `chars`, `lines`, `media_type`, `source`, `trust`, and optional origin `entry_id` / `tool_call_id`.
  - `SessionEntry` (`entry:<entry_id>`): canonical entry in `SessionStore` JSONL with `role`, `bytes`, `source`, `trust`.
- URLs record provenance only and never substitute for a content-addressed snapshot; every handle validates its digest or entry existence on read and remains intact after truncation.
- **Model-callable read surface** (optional, host-configurable, zero local-filesystem dependency):
  - **`context_read(handle, offset, limit)`**: single unified read tool supporting both `blob:<sha256>` and `entry:<entry_id>`, returning `{ content, next_offset, total_bytes, handle, has_more }`, default page cap **16 KiB**.
  - **`context_search(query, filter, range, limit)`**: registered as `ToolExposure::Deferred` (activated via `tool_search` when enabled by the host) for searching pre-compaction session history; returns matching `entry:<entry_id>` snippets with role and provenance under a strict **1,500 estimated-token** output cap.

### Four-Tier Compression Policy

1. **Tier 1 — Output Budget (`loom-artifacts`)**
   - `RuntimeConfig.output_budget_chars` remains `Option<usize>` (default `None`) in `loom-runtime` so secondary hosts opt in explicitly.
   - `loom-coding-agent` sets a default enabled threshold (**24–32 KiB**, configurable).
   - Truncation preserves **head + tail** for normal outputs and prioritizes **trailing root cause** for `is_error == true` outputs, always preserving the full `ContextHandle` receipt (`blob:<sha256>`, size, line count).
2. **Tier 2 — Batch/Epoch Microcompaction (`loom-session` + `loom-runtime`)**
   - Replace per-user-turn sliding (`keep_turns = 2`) with **tool-batch grouping** (default keep recent **5 tool batches**, `min_savings_tokens = 256`). `SubagentNotification` entries never count as turn or batch eviction boundaries.
   - Triggered only under `soft_limit` token pressure or after idle cache TTL expiry (configurable, e.g., 5 min via injectable clock), never mutating history on every turn. When triggered on previously sent history, bumps `context_epoch` and freezes the compacted views in `ProjectionLedger.frozen_overrides`.
   - Domain-agnostic compactability metadata on `ToolSpec` (`loom-core`): `ResultCompactability::{Default, Compactable, Protected}`.
     - Errors (`is_error == true`) and `ContentBlock::Media` are protected by default.
     - `Default` resolves to compactable for `read_only_hint == true` tools and protected otherwise (host-overridable).
     - `loom-coding-agent` explicitly marks noisy non-read-only tools (such as `bash`) as `Compactable` on its own tool specs — zero hardcoded tool names in harness crates.
   - Microcompacted tool results retain `tool_call_id` pairing, head+tail preview or compact placeholder, and the intact `ContextHandle` (`blob:<sha256>` if already externalized, otherwise `entry:<entry_id>`). Never drops existing artifact receipts.
3. **Tier 3 — Durable Compaction & Summarizer (`loom-session`, `loom-compaction`, `loom-runtime`)**
   - Fix `ProviderSummarizer::render_block` ([summarizer.rs](../../../../crates/loom-runtime/src/summarizer.rs)): preserve trailing error root causes, artifact receipts, `entry:` IDs, and media artifact refs instead of slicing head-only at 2,000 chars and dropping non-`Text` blocks.
   - Extend `SUMMARIZER_SYSTEM_PROMPT` and `TURN_PREFIX_SYSTEM_PROMPT` with dedicated sections:
     - `## Failed Approaches & Error Evidence` (what was tried, how it failed, key error snippet, handle).
     - `## Recovery Handles` (key `blob:` and `entry:` handles for large outputs and omitted media).
   - Keep `first_kept_entry_id` inclusive semantics; all compacted entries remain queryable via `context_read(entry:...)` and `context_search`.
4. **Tier 4 — Security Erasure (sole unrecoverable exception)**
   - Explicitly records an erasure reason, purges targeted blobs/entries as required by host policy, and forces a new `context_epoch`.

---

## S3 Working Tail Governance, Provenance, and Anti-Loop

### S3 Budget Gate (`loom-runtime`)

- Every `S3` item (from `Hook::request_context`, `loom-goal`, plan summary, anti-loop detector, or external host context sources) passes through `S3BudgetGate` before being placed in `ModelRequest.ephemeral_tail`.
- Default total `S3` budget: **2,000 estimated tokens** (host-configurable; sub-budget of 600 tokens reserved for optional external retrieval sources).
- Deterministic trimming order when over budget:
  1. Deduplicate by `dedupe_key`.
  2. Drop lowest-priority extension reminders.
  3. Truncate retrieval / external reference items.
  4. Compress plan progress to 1-line summary + plan handle.
  5. Preserve highest-priority goal objective, current next step, active blockers, error evidence, and recovery handles.
- Generic `S3ContextSource` seam (via `Hook::request_context` / runtime registration) allows future external memory or retrieval systems to feed `S3` without touching `loom-core`.

### Provenance Envelopes and Resource Deduplication

- **Provenance formatting**: implemented in `loom-runtime`'s projector via a pluggable `ProvenanceFormatter` trait (never in `loom-providers`), so all three providers render identical wire provenance.
  - Default envelope for `S3` injected items and explicitly untrusted external/retrieved content:
    ```text
    [context-item source="<source>" trust="<trust>" kind="<kind>"]
    <escaped content>
    [/context-item]
    ```
  - Escape any literal `[/context-item]` inside the body to neutralize delimiter spoofing. This envelope is advisory attribution, never a security boundary (authorization remains in `loom-policy`).
  - Ordinary workspace tool results (`read_file`, `bash`, etc.) are **not** wrapped by default to avoid token overhead and eval churn; hosts may override `ProvenanceFormatter` if stricter wrapping is needed.
- **`SkillTool` deduplication (`loom-resources`)**: track loaded `(skill_name, content_sha256)` per session; repeated loads with identical digest return a compact reference to the earlier load instead of re-injecting the full skill body.

### Optional Anti-Loop Strategy (`loom-runtime`)

- Optional, host-disableable S3 contributor tracking recent tool invocations by `(tool_name, canonical_args_hash, output_digest, is_error)`.
- Tiered thresholds (configurable):
  - `is_error == true`: trigger at `>= 2` identical repetitions.
  - `is_error == false`: trigger at `>= 4` identical repetitions (avoids false positives on legitimate polling/pagination).
- Emits an advisory `S3` nudge citing the exact repetition count and asking the model to inspect assumptions or change strategy. Never blocks tool execution and never rewrites historical messages.

---

## Subagent Context Protocol (`loom-subagent`)

- **Isolation preserved**: keep `ChildSessionMode::Fresh` only (do not reintroduce `Fork`).
- **Parent-to-child `ChildContextManifest`**:
  - Fields: `task_brief`, `context_refs: Vec<ContextHandle>`, `constraints`, `completion_criteria`, `return_contract`, `context_budget`, `return_budget`.
  - Parent transcript, parent dynamic plan/goal S3 items, and unauthorized parent handles never leak into the child.
  - **Strict handle allowlist (`C10`).** Both `ScopedBlobStore` (`blob:` allowlist) and `ScopedHandleReader` (`blob:` + `entry:` allowlist) are landed so `context_read` and artifact facades permit reads *only* for handles explicitly granted in `ChildContextManifest.context_refs` plus handles created by the child session itself.
  - **Deferred tool discipline.** Stop auto-activating all `ToolExposure::Deferred` tools in [subagent/src/host.rs](../../../../crates/loom-subagent/src/host.rs). Activate only tools explicitly listed in the subagent's `tools` allowlist or marked `default_active`; leave remaining deferred tools behind `tool_search` when present. Hardcoded coding tool exclusions (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) are also removed in favor of `ToolScope::Main` + host-injected exclusions (see [Subagent System](2026-12-23-subagent-system.md)).
- **Child-to-parent bounded return contract**:
  - Structured return envelope: `summary`, `key_findings`, `changes_or_outputs`, `evidence_refs`, `open_issues`, `next_recommendation`, `child_session_id`.
  - **Unified return budget** (default **6,000 chars**, host-configurable) enforced uniformly across foreground `delegate` results, background `ChildNotification`, `RespondToCoordinatorTool`, and failure notifications.
  - Oversized reports/diffs/logs spill in full to `BlobStore`, leaving a bounded summary + `blob:<sha256>` handle in parent context.
  - Failure notifications always retain trailing error root cause + `child_session_id` + artifact handle if spilled.

---

## Observability, Wire-Level Cache Simulation, and Evals

### Per-Request `ContextReport` (`loom-runtime`)

Emit a structured `ContextReport` per model call (available via tracing / runtime observer / app-server diagnostics; stores hashes, counts, and sources only — never duplicates sensitive message bodies):

- `context_epoch`, `epoch_switch_reason`
- Estimated tokens by segment (`s0`, `s1`, `s2`, `s3`, `total`, `input_limit`, `soft_limit`)
- `system_digest`, `tool_schema_digest`, `stable_prefix_hash`
- `lcp_bytes` (longest common wire/canonical prefix vs. previous request) and `first_unexpected_divergence`
- `s3_sources` and trimmed/dropped item counts
- Externalized artifacts count and chars saved; microcompacted/compacted entry counts
- Provider `input_tokens`, `cache_read_tokens`, `cache_write_tokens`, computed `cache_hit_ratio`, and cold-start/TTL flag

### Offline Wire-Level Cache Simulator (`loom-testing`)

Build a deterministic prefix-cache simulator operating on **actual provider-encoded wire JSON** (from `AnthropicProvider`, `OpenAiProvider`, and `OpenAiResponsesProvider`), not only abstract `ModelRequest` structs:

- Verifies Anthropic's 3 `cache_control` breakpoint positions (including merged trailing `user` blocks ensuring `S3` sits *after* the S2 breakpoint).
- Verifies OpenAI `prompt_cache_key` stability across microcompact/compaction epochs and wire prefix sharing.
- Simulates `S0` stability, `S3` mutations, sticky deferred tool activation, plan changes, microcompact epochs, and durable compaction epochs across multi-step runs.

### Request-Level Eval Assertions (`loom-evals`)

Extend `loom-evals` `Expect` to assert over recorded requests and `ContextReport`s:

- Max input tokens, zero non-epoch prefix divergences, sustained goal presence in `S3`, error root-cause retention, provenance envelope presence on wire across all 3 providers, artifact handle recovery + digest verification, subagent return budget compliance, `S3` budget compliance, anti-loop trigger firing, and untrusted context non-escalation.

Ship 10 offline benchmark scenarios covering: (1) 50-step goal retention, (2) large-output artifact recovery 10 steps later, (3) trailing error root-cause preservation and fix, (4) identical action repetition nudge, (5) sticky tool activation + immediate security revocation, (6) 50K subagent report and 200K diff spilling cleanly, (7) post-compaction history search/read, (8) untrusted S3 context injection / poisoning isolation, (9) runaway extension oversized `request_context` capped by S3 Budget Gate, and (10) secondary host disabling/replacing every optional policy without `loom-coding-agent`.

---

## Crate Ownership and Secondary-Host Composability

| Layer / Crate | Owned Responsibility | Secondary-Host Enable / Replace / Disable |
| :--- | :--- | :--- |
| `loom-core` | `ModelRequest.ephemeral_tail`, `RequestProjector` trait + `Agent` re-projection loop, innermost `normalize_request_messages`, `ToolSpec` `ResultCompactability`, `Toolkit` sticky append-only activation, extended `ContextItem` metadata; zero I/O | Default identity projector; `ephemeral_tail` optional; zero coding-agent assumptions |
| `loom-artifacts` | `ContextHandle::Artifact`, head+tail / error-tail truncation, `OutputBudgetMiddleware`, storage-agnostic `BlobStore` page reader | Replace `BlobStore` (memory/file/remote); omit middleware or set `output_budget_chars = None` |
| `loom-session` | Canonical entries, `ContextHandle::SessionEntry`, batch-based `microcompact`, history search/read helpers, inclusive compaction | Pure library functions; hosts choose whether to call microcompact or compaction |
| `loom-compaction` | `ContextBudget`, epoch-aware token estimation, `CompactionHandler` / trigger contracts | Replace `TokenEstimator` or `CompactionHandler`; disable compaction middleware entirely |
| `loom-runtime` | `ContextEpoch`, lightweight `ProjectionLedger`, unified projector, `S3BudgetGate`, `ProvenanceFormatter`, optional anti-loop S3 contributor, `context_read` / deferred `context_search` tools, `ContextReport`, `ToolSearchIndex` trait, `AGENTS.md` workspace-nearest truncation, `ProviderSummarizer` fixes | Every capability toggled or injected via runtime builder/config (`Option<...>`); zero `.loom` or coding tool names |
| `loom-providers` | Anthropic S2-block `cache_control` anchoring, OpenAI `prompt_cache_key`, `ephemeral_tail` encoding, `Role::Tool` cleanliness | Per-provider `prompt_cache` / `prompt_cache_key` flags |
| `loom-subagent` | `ChildContextManifest`, structured return envelope, unified notification/result budget + artifact spill, `ScopedBlobStore` + `ScopedHandleReader` (`blob:` + `entry:`, `C10`), deferred tool non-auto-activation | Configurable `return_budget` / `BlobStore`; `loom-subagent` crate itself is optional |
| `loom-resources` | `SkillTool` per-session digest deduplication, existing trust-gated discovery and 16 KiB metadata budget | Optional capability crate; deduplicator configurable |
| `loom-coding-agent` | `PlanPromptHook` moved to S3, duplicate tool descriptions removed from S0, default `output_budget_chars` (24–32 KiB), `ResultCompactability::Compactable` on `bash` et al. | Reference host only; never depended on by harness crates |
| `loom-testing` / `loom-evals` / `loom-secondary-host` | Wire-level cache simulator, request-level eval assertions, 10 benchmark scenarios, no-`coding-agent` disable/replace proof | Proves every harness seam works standalone |

---

## Phased Implementation Plan

Every change follows tests-first discipline (failing regression test before fix) and runs matching checks via `python tools/check_changes.py` (respecting the 1,000-line Rust file-size ratchet — split modules in `agent.rs` / `turn.rs` as needed rather than growing baselines).

### Phase 1 — Projection, Fact Consistency, and S0 Hygiene

- **Crates / Files**:
  - `loom-core`: [agent.rs](../../../../crates/loom-core/src/agent/mod.rs) (split projection/retry helpers into a dedicated module to stay under 1,000 lines), [hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs), [normalize.rs](../../../../crates/loom-core/src/normalize.rs), [provider.rs](../../../../crates/loom-core/src/provider.rs).
  - `loom-compaction`: [loom-compaction/src/lib.rs](../../../../crates/loom-compaction/src/lib.rs).
  - `loom-runtime`: [turn.rs](../../../../crates/loom-runtime/src/session/turn.rs), [runtime/src/session/compaction.rs](../../../../crates/loom-runtime/src/session/compaction.rs), new `context/` module (`epoch.rs`, `ledger.rs`, `projector.rs`, `report.rs`), [tool_search.rs](../../../../crates/loom-runtime/src/tools/tool_search.rs) (`HashSet` -> `BTreeSet`).
  - `loom-coding-agent`: [coding-agent/src/prompt.rs](../../../../crates/loom-coding-agent/src/prompt.rs) (move `PlanPromptHook` to `request_context`, drop duplicate full tool descriptions), [coding-agent/src/compaction.rs](../../../../crates/loom-coding-agent/src/compaction.rs).
- **Deliverables**:
  - `transform_input` executes before persistence for initial and steered user inputs.
  - `transform_context` operates on scratch copy only.
  - `Agent` re-projection loop on `ContextReplaced` / overflow retry; innermost `normalize_request_messages` before `provider.stream()`.
  - `normalize.rs` preserves real tool results/errors across intervening `Role::User` and mixed `User(Text + ToolResult)` messages, marks synthetic results, and relocates non-`ToolResult` blocks off `Role::Tool`.
  - `ContextEpoch`, lightweight `ProjectionLedger`, and baseline `ContextReport`.
  - S0 hygiene: `PlanPromptHook` moved to S3, duplicate tool descriptions removed from S0, deterministic `tool_search` groups.

### Phase 2 — Caching, Unified Budget, Action Space, and Subagent Bounds

- **Crates / Files**:
  - `loom-core`: [provider.rs](../../../../crates/loom-core/src/provider.rs) (`ModelRequest.ephemeral_tail`, `prompt_cache_key`), [toolkit.rs](../../../../crates/loom-core/src/toolkit.rs) (sticky append-only activation).
  - `loom-providers`: [anthropic/request.rs](../../../../crates/loom-providers/src/anthropic/request.rs) (S2-block `cache_control` anchoring across merged user messages), [openai/chat/request.rs](../../../../crates/loom-providers/src/openai/chat/request.rs), [openai/responses/request.rs](../../../../crates/loom-providers/src/openai/responses/request.rs).
  - `loom-compaction` & `loom-runtime`: `ContextBudget`, epoch-scoped usage anchor + full-request local estimator, `S3BudgetGate`, [runtime/src/provider.rs](../../../../crates/loom-runtime/src/provider.rs) (wire `prompt_cache_key`).
  - `loom-subagent`: [notifications.rs](../../../../crates/loom-subagent/src/notifications.rs), [subagent/src/host.rs](../../../../crates/loom-subagent/src/host.rs), [runtime/background.rs](../../../../crates/loom-subagent/src/runtime/background.rs) (unified 6,000-char cap + artifact spill across foreground/background/wake/failure).
  - `loom-session`: ensure `SubagentNotification` does not advance microcompact turn windows.
  - `loom-testing`: wire-level offline cache simulator covering Anthropic, OpenAI Chat, and OpenAI Responses.

### Phase 3 — Recoverable Memory and Four-Tier Compression

- **Crates / Files**:
  - `loom-artifacts`: `ContextHandle::Artifact`, head+tail and error-tail truncation with guaranteed receipt retention, paginated blob reader.
  - `loom-session`: `ContextHandle::SessionEntry`, batch-based `microcompact` (`keep_batches = 5`, `min_savings = 256`, error/media protection, receipt preservation), history entry search/read helpers.
  - `loom-core`: `ToolSpec` `ResultCompactability` metadata.
  - `loom-runtime`: unified `context_read` tool (`blob:` + `entry:`, 16 KiB page), `Deferred` `context_search` tool (1,500-token cap), `ToolSearchIndex` trait, `ProviderSummarizer::render_block` and summary template upgrades (`Failed Approaches & Error Evidence`, `Recovery Handles`), `AGENTS.md` workspace-nearest truncation in [runtime/src/context_files.rs](../../../../crates/loom-runtime/src/context_files.rs).
  - `loom-coding-agent`: default `output_budget_chars` (24–32 KiB) and explicit `ResultCompactability::Compactable` annotations on high-noise tools (`bash`, etc.).

### Phase 4 — Attention, Provenance, and Behavioral Policies

- **Crates / Files**:
  - `loom-runtime`: `ProvenanceFormatter` in projector (wrapping S3 and explicitly untrusted retrieved items with escaped closing tags), optional error-aware anti-loop S3 contributor (`is_error: >= 2`, non-error: `>= 4`), goal/next-step/blocker S3 priority rules.
  - `loom-resources`: [loom-resources/src/tool.rs](../../../../crates/loom-resources/src/tool.rs) per-session `(skill_name, sha256)` deduplication.
  - `extensions/loom-goal`: align `request_context` items with S3 priority and `dedupe_key` metadata.

### Phase 5 — Subagent Manifest, Handle Isolation, and Verification Suite

- **Crates / Files**:
  - `loom-subagent`: `ChildContextManifest`, structured child return envelope, `ScopedHandleReader` allowlist (`context_refs` + child-created handles), stop auto-activating all `ToolExposure::Deferred` tools in [subagent/src/host.rs](../../../../crates/loom-subagent/src/host.rs).
  - `loom-evals`: request-level `Expect` assertions and 10 offline benchmark scenarios.
  - `loom-secondary-host` & `loom-embed`: integration tests proving enable, replace, and complete disable of projector policies, `context_read`, `context_search`, `OutputBudgetMiddleware`, `microcompact`, `ProvenanceFormatter`, and anti-loop without `loom-coding-agent`.

---

## Alternatives considered

### Why not keep `CompactionMiddleware` retrying internally and reorder `MediaMiddleware`?
Reordering `MediaMiddleware` inside `CompactionMiddleware` would still leave `transform_context`, `request_context` (S3), `convert_to_llm`, `before_provider_request`, `microcompact`, `limit_context_media`, and `normalize_request_messages` bypassed on compaction retries — or force duplicating the entire assembly pipeline inside `CompactionHandler`. Putting the re-projection retry loop in `loom-core::Agent` with an innermost `normalize` guard guarantees one code path for normal calls, proactive compaction, and overflow retries.

### Why not keep `S3` inside `ModelRequest.messages` via a metadata flag instead of `ephemeral_tail`?
A single `Vec<Message>` forces `normalize_request_messages` to avoid tangling S3 user reminders with S2 tool-call batches and forces every provider adapter to scan backward through mixed messages to locate the S2/S3 boundary — which is especially error-prone in Anthropic's consecutive-user-message merger. An explicit `ephemeral_tail` field makes the S2/S3 boundary structural, simplifies token accounting per segment, and prevents accidental cache-breakpoint placement on S3.

### Why not implement provider-native `allowed_tools` in Phase 2?
Anthropic Messages API does not support an `allowed_tools` subset list, and OpenAI-compatible endpoints vary widely in support and cache behavior when `tool_choice` changes. Keeping schemas stable while returning a structured `tool_unavailable_in_state` preflight error plus a 1-line S3 mode hint already works identically across all three providers with zero API fragility.

### Why not build a `SemanticMemoryStore` crate in this effort?
No in-repo host currently consumes cross-session semantic memory, and future external hosts (personal assistants, voice agents, domain tools) have incompatible storage/query models. Building a full `put/supersede/query/delete/expire` + auto-extraction crate now risks shipping an unused abstraction. Shipping the `S3ContextSource` seam + S3 Budget Gate + provenance envelope lets any external memory system integrate cleanly when needed.

### Why not ship three separate always-on recovery tools (`context_read`, `session_history_search`, `session_entries_read`)?
Always exposing three meta-tools bloats S0 for small-toolset hosts and splits handle dereferencing by backend. Unifying `blob:` and `entry:` behind one `context_read` tool and keeping `context_search` `Deferred` minimizes S0 overhead while keeping both artifact and pre-compaction history recovery first-class.

### Why not gate project `AGENTS.md` behind `trust_project` during this change?
`loom-coding-agent` currently loads `AGENTS.md` with `require_trust: false` while gating `SYSTEM.md` and `APPEND_SYSTEM.md` behind `trust_project`. Changing `AGENTS.md` trust semantics is a user-visible security policy change unrelated to fixing the truncation order bug (where outermost ancestors currently evict workspace-nearest rules). Keep the trust policy unchanged here and fix only the truncation priority.

### Why not wrap every tool result in `[context-item ...]` envelopes or format envelopes inside `loom-providers`?
Wrapping every ordinary tool output (`read_file`, `bash`, etc.) adds unnecessary token noise and churns existing prompt expectations, while formatting inside `loom-providers` would duplicate prose rules across three wire adapters. Formatting S3 and explicitly untrusted external items in `loom-runtime`'s pluggable `ProvenanceFormatter` keeps `loom-providers` strictly wire-only and ensures identical provenance rendering across all providers.

### Why not persist a full per-entry `ProjectionLedger` into the JSONL session log?
Provider KV-caches expire after minutes of idle time, and `microcompact` is intentionally request-only (never mutating canonical history). Persisting per-entry projection ledgers would bloat the JSONL schema with ephemeral runtime state. An in-memory `ProjectionLedger` storing only `(epoch_id, s0_digest, s1_anchor, last_leaf_id, frozen_overrides)` guarantees intra-epoch immutability for live sessions while starting a clean epoch on resume.

---

## Acceptance criteria

### Phase 1
- Non-epoch turns exhibit **0** unexpected byte divergences across `S0`–`S2`.
- Real `ToolResult` (and real error) retention across intervening `Role::User` and mixed user/tool messages is **100%**.
- `transform_input` output matches persisted JSONL entries for both initial prompts and steered inputs.
- Live and resumed sessions produce identical projections from the same canonical log + config.
- Every provider invocation — including proactive compaction and overflow retry — passes through the unified projector, `MediaMiddleware`, and innermost `normalize_request_messages`.
- No top-level non-`ToolResult` blocks reach provider `Role::Tool` encoders.
- Plan edits do not alter `S0`; `S0` contains no duplicate full tool descriptions; `tool_search` group order is deterministic.

### Phase 2
- Offline wire-level cache simulator achieves **>= 90%** warm prefix cache hit ratio across a controlled 40-step scenario on Anthropic and OpenAI wire formats.
- Zero Anthropic `cache_control` breakpoints land on `S3` (`ephemeral_tail`), including when `S2` ends with a `user` or `tool` message.
- OpenAI `prompt_cache_key` remains stable across microcompact/compaction epochs within the same session.
- Oversized newly added schemas, tool outputs, or `S3` items trigger `ContextBudget` pressure handling *before* sending the request.
- Security revocation / `Hook::tool_loadout` removal takes effect immediately and increments `context_epoch`.
- Subagent foreground, background, `respond_to_coordinator`, and failure notifications respect the configured return budget (default 6,000 chars) and never evict parent `microcompact` batches.

### Phase 3
- `ContextHandle` recovery and digest verification pass **100%** for both `blob:` and `entry:` handles via `context_read`.
- Handle receipts survive `OutputBudgetMiddleware`, `microcompact`, and `ProviderSummarizer::render_block` at **100%**.
- Pre-compaction entries are searchable via deferred `context_search` and readable via `context_read`.
- `microcompact` never mutates JSONL storage, never alters previously sent entries within the same epoch, and preserves error tails and media by default.
- `AGENTS.md` over 32 KiB retains workspace-nearest files and stays strictly within byte budget.

### Phase 4
- Long multi-step runs retain goal objective, next step, and blockers in `S3` within the 2,000-token S3 budget even under runaway extension output.
- Trailing root-cause error lines are retained at **100%**; synthetic interruptions carry explicit synthetic markers.
- Repeated identical tool calls trigger advisory `S3` nudges at configured error/non-error thresholds with **0** historical message rewrites.
- All three provider wire formats carry rendered `source`/`trust`/`kind` envelopes for S3 and untrusted external items with escaped closing delimiters.
- Repeated identical `SkillTool` loads deduplicate within a session.

### Phase 5
- Child subagents receive no unrequested parent transcript or dynamic S3 sections and cannot read parent handles outside `ChildContextManifest.context_refs` (`ScopedHandleReader` rejects unauthorized handles).
- Child subagents do not auto-activate unselected `ToolExposure::Deferred` tools.
- All 10 offline `loom-evals` benchmark scenarios pass deterministically.
- `loom-secondary-host` and `loom-embed` tests prove enabling, replacing, and completely disabling every optional context capability without `loom-coding-agent`.
- Full CI gates pass: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`, `python tools/check_file_size.py`, `python tools/check_boundaries.py`, and `python tools/verify_agent_notes.py`.

---

## Risks

- **Breaking `Hook::transform_context` contract**: switching `transform_context` to a request-only scratch copy changes behavior for any Lua/RPC extension that relied on mutating the persistent in-memory working transcript across turns. Mitigation: update all built-in/test extensions and document the scratch-only contract in `docs/architecture.md` and `docs/lua-api.md`.
- **Tool activation cache cost on Anthropic**: because Anthropic serializes `tools` before `system` and `messages`, appending a newly activated deferred tool at the tail of `tools` still invalidates downstream `system` and `messages` cache entries on that turn (while keeping prior tool definitions intact). Mitigation: sticky activation ensures this happens at most once per newly activated tool rather than oscillating every turn, and `ContextReport` distinguishes expected tool activation from unexpected divergence.
- **File-size ratchet pressure**: [agent.rs](../../../../crates/loom-core/src/agent/mod.rs) and [turn.rs](../../../../crates/loom-runtime/src/session/turn.rs) are close to or above the 1,000-line Rust limit. Mitigation: extract new projection, retry, and S3 budget logic into dedicated submodules rather than growing existing files.
- **Anti-loop false positives**: polling tools or iterative inspection workflows can produce identical outputs across consecutive calls. Mitigation: separate error (`>= 2`) and non-error (`>= 4`) thresholds, advisory-only `S3` nudge (never hard-blocking), and host disable/override switch.
- **Child subagent extra turn for deferred tools**: stopping automatic activation of all `Deferred` tools in child subagents may add one `tool_search` turn if a subagent definition relies on an unlisted deferred tool. Mitigation: any tool explicitly listed in `[subagents.<name>].tools` or marked `default_active` activates immediately at child startup.
- **Deferred semantic memory gap**: deferring `SemanticMemoryStore` means cross-session memory stays host-owned for now. Mitigation: the `S3ContextSource` + `S3BudgetGate` + `ProvenanceFormatter` contracts ensure a future memory crate or external host store drops in with zero `loom-core` or `loom-providers` changes.
