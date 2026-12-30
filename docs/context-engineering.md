# Context Engineering in `loom-harness`

English | [中文](zh/context-engineering.md)

> Companion design record: [2026-12-23-context-engineering-system.md](../.agents/notes/implemented/architecture/2026-12-23-context-engineering-system.md) | Environment error handling: [2026-12-27-environment-error-handling.md](../.agents/notes/implemented/architecture/2026-12-27-environment-error-handling.md) | Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md)
>
> Status: **Implemented (Core & Harness)** (landed: `ephemeral_tail`, `S3BudgetGate`, `ContextBudget` with fail-closed validation and unified epoch-scoped pressure/anchor, `ResultCompactability`, `ContextHandle`, `context_read`/`context_search`, batch `microcompact`, `ProvenanceFormatter` across S2 untrusted + S3, `FailureLoopGuard` (`"runtime:loop_guard"`), `RuntimeErrorEvidenceHook` (`"runtime:error_evidence"`), `CapabilityHealthHook` (`"runtime:capability_health"`), `ToolGate::Unavailable` (incl. `plan_ext` S0-stable state restriction), Tier 4 Security Erasure (`erase_for_security`, incl. `ToolResult.failure`, `InvocationEnded.error`, and in-memory error/loop/thrash caches), `MediaMiddleware` in `loom-runtime`, `ContextReport` & `ContextReportObserver` with error/retry/loop/synthetic/compaction telemetry + `ObservabilityRecord::ContextSummary` / `DiagnosticSnapshot::context_report` + `loom-evals` `Expect` report assertions, `SkillLoadCache` compaction/epoch/erasure invalidation, `ChildContextManifest`, `ScopedBlobStore` + `ScopedHandleReader` (`blob:` + `entry:`), 6,000-char subagent return budget across all 4 return paths, wire-level cache simulator, and offline eval scenarios including [Section 8](#8-environment-error-handling-and-recovery-contracts)). Remaining target items: `S3ContextSource` external plugin wiring and optional app-server diagnostic RPC export for `ContextReport`. Execution-time identity, state, services, control, and delegation are covered separately by [Execution Context](execution-context.md).

Modern language models are remarkably capable inside a clean, well-framed window — and surprisingly brittle inside a cluttered one. Give an agent forty turns of raw shell dumps, buried instructions, shifting tool lists, and stale reminders, and it begins to repeat failed commands, ignore early constraints, lose root-cause error lines, and burn far more tokens and latency than the task warrants.

The discipline that prevents this degradation is **context engineering**: designing the entire lifecycle that selects, structures, caches, compresses, isolates, and measures every token reaching the model on every call. This article describes how `loom-harness` implements context engineering from first principles — covering its memory model, four-segment request layout, unified projection pipeline, epoch-based prefix caching, recoverable compression, subagent isolation, and wire-level verification.

---

## 1. Why Long-Horizon Agents Need Context Engineering

Prompt engineering focuses on crafting a single instruction. Context engineering addresses a harder systems problem: managing a **bounded working memory** across dozens or hundreds of interdependent model calls, tool executions, and delegated subtasks.

Think of the context window as RAM rather than an append-only log file. Every byte placed inside it competes for two scarce physical and economic resources:

1. **Attention budget (Context Rot).**
   Transformer attention spreads across every token in the window. As total length grows and stale observations accumulate, recall of earlier constraints degrades, goal focus drifts, and critical diagnostic lines get buried between verbose tool outputs. Throwing a larger window at the problem delays overflow without solving attention dilution.
2. **Prefix-cache economics (KV-Cache Reuse).**
   Modern inference APIs cache the key-value (KV) states computed for identical leading token prefixes. A warm prefix hit reduces input token cost by roughly **90%** and sharply cuts time-to-first-token (TTFT). The catch is absolute: **the prefix invalidation trap** means prefix matching stops at the very first byte that differs from the prior request. Changing a single line near the front of a prompt forces the provider to recompute every downstream token.

### Mapping Industry Pillars to Engineering Invariants

Effective agent architectures converge on four core operations — **Write**, **Select**, **Compress**, and **Isolate**. `loom-harness` turns those four pillars into eight concrete, enforceable invariants:

| Pillar | `loom-harness` Invariant | Operational Meaning |
| :--- | :--- | :--- |
| **Write** | **No silent fact loss** | Canonical session entries, tool outputs, media, and subagent reports remain persisted and recoverable unless explicitly erased for security. |
| **Write** | **Recoverable compression** | Every output budget cut, microcompact summary, and durable compaction leaves a verifiable recovery handle pointing back to the original content. |
| **Select** | **Budgeted, trust-aware projection** | The model sees a budgeted, permission- and trust-filtered view of memory, never an unbounded raw dump. |
| **Select** | **Sustained goal and error visibility** | Active objectives, next steps, blockers, and trailing error root causes stay visible in high-attention positions without bloating the static prefix. |
| **Compress** | **Append-only prefix stability** | Within a `ContextEpoch`, previously projected bytes in the cached prefix remain byte-identical across turns. |
| **Compress** | **Stable yet extensible tool surface** | Exposed tools stay byte-stable in append order within an epoch; security revocation always overrides cache retention. |
| **Isolate** | **Microkernel composability** | Every policy, storage backend, read tool, formatter, and detector is optional, replaceable, or disableable by secondary hosts without `loom-coding-agent`. |
| **Verify** | **Deterministic measurability** | Every model call emits a metadata-only `ContextReport`, and offline simulators verify cache behavior on actual provider-encoded wire JSON. |

---

## 2. Core Model: Three Memory Classes and Four Context Segments (`S0`–`S3`)

Before organizing individual messages, a harness needs to separate *where facts live* from *what enters the next model call*.

### Three Memory Classes

1. **Working Memory (ephemeral, per-turn)**
   Live runtime state — active objective, plan status, mode flags, anti-loop counters, and budgets — projected into a compact, regenerated view on every call. Working memory is never treated as canonical history.
2. **Episodic Memory (durable, canonical)**
   The append-only `SessionStore` JSONL log paired with the content-addressed `BlobStore` for oversized outputs, media, and subagent artifacts. Together they form the verifiable source of truth for everything that happened in the session.
3. **Optional External / Semantic Memory (pluggable, non-authoritative)**
   Cross-session retrieval, knowledge stores, or user preference indexes attached through the generic `S3ContextSource` seam. External memory is disabled by default, strictly budgeted, provenance-tagged, and never acts as the sole source of truth for canonical session facts.

### Four Logical Context Segments (`S0`–`S3`)

On every model request, `loom-harness` projects those memory classes into four logical segments ordered strictly by **mutation cadence**:

```mermaid
flowchart LR
    S0["S0: Stable Prefix (frozen per epoch)"] --> S1["S1: Epoch Base (summary + kept suffix)"]
    S1 --> S2["S2: Append-Only Transcript (immutable facts)"]
    S2 --> S3["S3: Ephemeral Working Tail (rebuilt per call)"]
```

| Segment | Contents | Strict Exclusions | Mutation Cadence | Cache Role |
| :--- | :--- | :--- | :--- | :--- |
| **`S0` — Stable Prefix** | Role and guidelines, authoritative instruction files (`AGENTS.md`, trust-gated `SYSTEM.md`/`APPEND_SYSTEM.md`), static workspace/environment summary, skills metadata index, and the current epoch's exposed tool schemas. | Mutable plan text, live git status, token or iteration counters, retrieval snippets, duplicate prose copies of tool descriptions already carried in `request.tools`. | Constant inside an epoch (except tail-appended deferred tools). | Long-lived prefix cache anchor. |
| **`S1` — Epoch Base** | Post-compaction structured summary (goal, progress, decisions, failed approaches with error evidence, modified/read resources, recovery handle directory) plus the kept recent suffix. | Unbounded raw logs and transient `S3` reminders. | Created once on durable compaction; immutable for the rest of the epoch. | Cached inside the history prefix. |
| **`S2` — Append-Only Transcript** | Canonical facts appended during the current epoch: user messages, assistant replies, paired tool calls and results, persisted extension content, bounded persisted notifications (`SubagentNotification` / `TaskNotification`, 6,000-char cap + `BlobStore` spill + excluded from microcompact batch eviction), and artifact receipts. | Unbounded raw blobs (spilled to `BlobStore`) and per-call dynamic reminders. | Strictly append-only; projected representation of sent entries never mutates in place within the epoch. | Incrementally cached through the final `S2` block. |
| **`S3` — Ephemeral Working Tail** | Goal summary, 1–3 next steps, active blockers, compact plan progress plus plan handle, remaining budget, active mode hints, anti-loop nudges, and ephemeral per-call items (live running-task status summaries, external retrieval snippets). | Canonical or persisted facts (`SubagentNotification` / `TaskNotification` belong to `S2`); history cache breakpoints. | Regenerated fresh on every model call under `S3BudgetGate` (default 2,000 tokens; 600-token sub-budget for ephemeral external items). | Uncached working tail at the highest-recency position. |

Putting stable rules at the front (`S0`), immutable history in the middle (`S1`+`S2`), and fast-changing guidance at the very tail (`S3`) simultaneously optimizes both **KV-cache reuse** (quiet front) and **recency attention** (live goal, blockers, and next step right before generation).

### Logical Segments vs. Provider Physical Wire Layouts

`S0`–`S3` is a **logical contract**. Each provider adapter owns its physical wire ordering:

```text
Anthropic Messages:    [ tools ] -> [ system ] -> [ messages (S1 + S2 | cache_bp | S3) ]
OpenAI Chat:           [ developer/system ] -> [ messages (S1 + S2 + S3) ] -> [ tools ]
OpenAI Responses:      [ instructions ] -> [ tools ] -> [ input (S1 + S2 + S3) ]
```

Because logical boundaries must survive translation across all three wire formats without fragile backward scanning, `loom-core` separates `S2` and `S3` **structurally** on `ModelRequest`:

```rust
pub struct ModelRequest {
    pub model: String,
    pub system: Option<String>,                      // S0 rendered system prompt
    pub messages: Vec<Message>,                      // S1 + S2 only
    pub ephemeral_tail: Vec<Message>,                // S3 only (never anchored by history cache)
    pub ephemeral_tail_meta: Vec<EphemeralItemMeta>, // S3 scheduling metadata (not sent on wire)
    pub prompt_cache_key: Option<String>,
    pub tools: Vec<ToolDefinition>,                  // S0 tool schemas (append-only inside epoch)
    // ...
}
```

Every dynamic item contributed by hooks, extensions, or external retrieval carries scheduling metadata alongside its provenance:

```rust
pub struct ContextItem {
    pub content: Vec<ContentBlock>,
    pub provenance: MessageProvenance,   // { source, trust, kind }
    pub priority: u8,
    pub dedupe_key: Option<String>,
    pub estimated_tokens: Option<usize>,
}
```

This separation gives token estimators, normalizers, and provider encoders an unambiguous `S2`/`S3` boundary by type construction rather than convention.

---

## 3. Request Lifecycle and Unified Projection Pipeline

Every model attempt in `loom-harness` — ordinary turn, proactive compaction, or overflow retry — traverses the exact same pipeline:

```mermaid
flowchart TD
    In["User Input (initial TurnMode::Prompt or steer turn > 1)"] --> TI["Hook::transform_input"]
    TI --> Persist["Persist Canonical User Message (JSONL + Live Memory)"]
    Persist --> Proj["RequestProjector (read-only over ledger + canonical log)"]
    Proj --> TC["Hook::transform_context (request-only scratch copy)"]
    TC --> S3["Hook::request_context + S3BudgetGate -> ephemeral_tail"]
    S3 --> Conv["convert_to_llm (request-only copy)"]
    Conv --> BPR["Hook::before_provider_request (fail-closed)"]
    BPR --> MW["model_call Middleware Onion (Media -> Retry -> Compaction -> Budget -> Extension)"]
    MW --> Norm["Innermost Idempotent normalize_request_messages"]
    Norm --> Stream["provider.stream()"]
    MW -. "ContextReplaced (capped by max_overflow_retries)" .-> Proj
```

### Stage-by-Stage Contracts

1. **Input normalization before persistence (`Hook::transform_input`).**
   Both initial `TurnMode::Prompt` input and steered user input injected mid-turn (`turn > 1`) pass through `Hook::transform_input` *before* writing to `SessionStore`. `RuntimeSession` persists the post-transform canonical message (deduplicated with `Agent`'s initial emission), keeping live memory and JSONL byte-identical. If a turn fails to start, pending steered inputs re-queue cleanly without double transformation.
2. **Read-only projection (`RequestProjector`).**
   `loom-core` defines a zero-I/O `RequestProjector` trait (defaulting to an identity projector when unset). Given the canonical log and the session's `ProjectionLedger`, it builds the immutable `S1`+`S2` view for the current `ContextEpoch`.
3. **Scratch-only shaping (`Hook::transform_context`).**
   `transform_context` operates strictly on a per-request scratch copy (`request_messages`), never mutating `Agent`'s canonical working `messages`.
4. **Governed `S3` assembly (`Hook::request_context` + `S3BudgetGate`).**
   Dynamic reminders, plan progress, anti-loop nudges, and external retrieval items are collected, deduplicated, budgeted, provenance-wrapped, and placed into `ModelRequest.ephemeral_tail`.
5. **Request-only conversion and pre-flight validation.**
   `convert_to_llm` converts the request copy into provider-ready blocks, and `before_provider_request` runs fail-closed guards.
6. **Composable middleware onion (`model_call`: `Media -> Retry -> Compaction -> Budget -> Extension`).**
   Optional `MediaMiddleware` (in `loom-runtime`) performs **`MediaSource::Artifact -> Base64` dereferencing only**; model media capability and protocol limit validation lives at the **`loom-providers`** request boundary (reading effective `ModelInfo` and failing closed with `UnsupportedMedia` before network I/O). `RetryMiddleware` handles retryable errors before any content arrives; `CompactionMiddleware` monitors proactive thresholds and overflow errors (emitting `ModelEvent::ContextReplaced` rather than bypassing `RequestProjector`); `Budget` enforces token caps; `Extension` runs extension model middleware. **`OutputBudgetMiddleware`** runs strictly on the **`tool_call`** middleware point (`OutputBudget -> Retry? -> Extension`), not on `model_call`.
7. **Re-projection loop via `ContextReplaced`.**
   When compaction produces a new baseline — proactively before sending or reactively on a leading context-overflow error before any content delta is emitted — it emits `ContextReplaced` instead of dispatching a nested `provider.stream()` call. `Agent` updates its canonical `messages`, increments the attempt counter (capped by `max_overflow_retries`), and loops back to `RequestProjector`. Every retry receives identical `MediaMiddleware` artifact resolution, `S3` governance, `convert_to_llm`, `before_provider_request`, and normalization.

### Innermost Normalization Invariants

Immediately before `provider.stream()`, `loom-core` executes `normalize_request_messages(&mut request.messages)` on `S1+S2`. Placing it at the innermost boundary guarantees no hook, middleware, or retry can emit malformed message sequences. The normalizer enforces five invariants:

1. **Interrupted assistant boundaries**: interrupted assistant turns are omitted from the wire view while acting as pairing boundaries so reused `tool_call_id`s never collide with earlier turns.
2. **Cross-user pairing without result loss**: `ToolResult` blocks are paired by `tool_call_id` across intervening plain `Role::User` messages and mixed `Role::User(Text + ToolResult)` messages. Plain user text is deferred in order immediately after the completed tool batch, preserving 100% of real tool results and real errors.
3. **Explicit synthetic tagging**: when a tool result genuinely never arrived, the placeholder error is tagged `synthetic: true` (distinct from real tool failures tagged `synthetic: false`) so downstream policies and evals always distinguish harness-generated interruptions from real errors.
4. **`Role::Tool` block hygiene**: top-level non-`ToolResult` blocks (`Text`, `Hint`, `Media`) never remain on `Role::Tool`. They are relocated into a following `Role::User` message with provenance intact so OpenAI Chat, OpenAI Responses, and Anthropic never drop them.
5. **Strict idempotency**: `normalize(normalize(xs)) == normalize(xs)`.

```text
Input messages:
  Assistant: [ ToolCall("c1"), ToolCall("c2") ]
  User:      [ Text("also inspect auth.rs") ]
  User:      [ Text("hook note"), ToolResult("c1", is_error=false) ]
  Tool:      [ ToolResult("c2", is_error=true, "E0308 mismatched types"), Hint("retry hint") ]

Normalized wire messages:
  Assistant: [ ToolCall("c1"), ToolCall("c2") ]
  Tool:      [ ToolResult("c1", is_error=false),
               ToolResult("c2", is_error=true, "E0308 mismatched types") ]
  User:      [ Text("also inspect auth.rs") ]
  User:      [ Text("hook note") ]
  User:      [ Hint("retry hint") ]
```

---

## 4. Prefix Caching Architecture: `ContextEpoch`, Lightweight Ledger, and Tool Space Governance

High cache hit rates do not happen by accident; they require a crisp contract defining when historical bytes are allowed to change.

### `ContextEpoch` and the In-Memory `ProjectionLedger`

A **`ContextEpoch`** is a span of model requests during which previously sent `S0`–`S2` bytes remain strictly immutable. `RuntimeSession` enforces this invariant with a lightweight in-memory `ProjectionLedger`:

```rust
pub struct ProjectionLedger {
    pub epoch_id: u64,
    pub epoch_reason: EpochSwitchReason,
    pub system_digest: String,
    pub tool_schema_digest: String,
    pub exposed_tool_defs: Vec<(String, String)>,
    pub s1_compaction_entry_id: Option<EntryId>,
    pub last_leaf_id: Option<EntryId>,
    pub catalog_generation: Option<u64>,
    pub frozen_overrides: HashMap<FrozenOverrideKey, CompactedView>, // keyed by (entry_id, block_path)
    pub last_stable_prefix_bytes: Vec<u8>,
    pub last_request_at: Option<Instant>,
    // ... internal epoch anchor & initialization state
}
```

Any entry already projected in the current epoch retains its exact representation — either verbatim or its frozen entry in `frozen_overrides`. Newly appended entries choose their initial representation once (verbatim or creation-time `OutputBudget` truncation plus handle).

| Event | Starts New `ContextEpoch`? | Reason |
| :--- | :--- | :--- |
| Appending new `S2` entries | **No** | Pure prefix extension; earlier bytes untouched. |
| Regenerating `S3` (`ephemeral_tail`) | **No** | `S3` sits outside the cached history prefix. |
| Tail-appending a newly activated deferred tool | **No** | Logged in `ContextReport` as an expected tool-prefix extension, not unexpected divergence. |
| Durable compaction (replacing `S1`) | **Yes** | Summary baseline plus kept suffix replaces prior prefix. |
| Request-only `microcompact` modifying sent history | **Yes** | Compacted views are recorded in `frozen_overrides` for the new epoch. |
| `S0` system prompt mutation (including rendered S0 skills index digest or availability changes) | **Yes** | Root of the cached prefix changed (`SystemPromptChanged`); slash-only, body-only, or budget-omitted skill changes swap `ResourceSnapshotHandle` without opening a new epoch. |
| Tool removal, replacement, or reorder (incl. `Hook::tool_loadout`) | **Yes** | Tool schema sequence changed (`ToolSchemaChanged` / `SecurityRevocation`). |
| Branch / leaf switch (`last_leaf_id` divergence) | **Yes** | Active tree path diverged; ledger invalidated. |
| Security erasure or explicit host reset | **Yes** | Mandatory clean boundary. |

The ledger lives purely **in memory** rather than inside the JSONL session log. Provider KV-caches expire after minutes of idle time, and `microcompact` is a request-only projection. When a session resumes in a new process, `RuntimeSession` opens a fresh epoch cleanly from the latest compaction entry and canonical JSONL branch. With injectable clock and configuration, projections stay 100% deterministic in tests.

### Wire-Level Caching Mechanics

#### Anthropic: Three Breakpoints and Merged Trailing `"user"` Messages

`AnthropicMessagesProvider` sets **3 ephemeral `cache_control` breakpoints**:
1. The last entry in `tools`.
2. The `system` prompt block.
3. The final allowed content block of **`S1+S2` (`request.messages`)**.

Because Anthropic requires alternating `"user"` and `"assistant"` turns, `Role::Tool` encodes as `"role": "user"`. When `S2` ends with a `tool_result` (or `user` message) and `S3` (`ephemeral_tail`) also encodes as `"role": "user"`, both merge into a single `"user"` message content array. The encoder attaches `cache_control` to the **final allowed `S2` block *before* appending `S3` blocks**:

```json
{
  "role": "user",
  "content": [
    {
      "type": "tool_result",
      "tool_use_id": "call_42",
      "content": "test failed: E0308...",
      "cache_control": { "type": "ephemeral" }
    },
    {
      "type": "text",
      "text": "[context-item source=\"goal\" trust=\"trusted\" kind=\"reminder\"]\nobjective=fix type mismatch\n[/context-item]"
    }
  ]
}
```

If `cache_control` were placed on the final block after merging, it would anchor on dynamic `S3` text and miss on every subsequent call. Structural `ephemeral_tail` separation makes this anchoring invariant exact and verifiable.

#### OpenAI Chat & Responses: Routing Affinity and Deterministic JSON

Both OpenAI Chat and OpenAI Responses populate `prompt_cache_key` deterministically from the stable **`session_id`**, **not** `context_epoch`. When a `microcompact` or durable compaction switches epochs, `S1`/`S2` change while `S0` remains byte-identical; tying routing affinity to `session_id` preserves warm `S0` cache hits across epoch boundaries.

Serialization also keeps `serde_json` without `preserve_order` (using alphabetical `BTreeMap` keys), and `ToolSearchTool` renders `Available groups:` from a `BTreeSet` (within its 2,048-byte cap and integer deferred count), guaranteeing byte-deterministic `S0` payloads across runs.

### Three-Tier Tool Space Governance

Tool availability changes for three fundamentally different reasons, and each maps to a distinct cache/security contract:

1. **Security- or permission-invisible tools** (revocation, uninstall, extension reload invalidation, or `Hook::tool_loadout` removal): removed **immediately**, starting a new `context_epoch` (`SecurityRevocation` / `ToolSchemaChanged`). Security strictly overrides cache reuse.
2. **Temporarily unavailable tools** (e.g., mode-restricted actions such as read-only or plan mode): keep tool schemas **byte-stable** in `S0`, enforce denial via `ToolGate::Unavailable` returning a structured `ErrorKind::ToolUnavailable` (`details.code = "tool_unavailable_in_state"`) preflight error (`SideEffectState::NotStarted`), and reflect the active mode in a 1-line `S3` hint. Reference host `plan_ext` uses `ToolGate::Unavailable` plus a 1-line `S3` hint instead of hiding tool schemas or mutating `S0`, enforcing `read_only && read_only_hint && !destructive_hint` uniformly.
3. **Deferred tools** (on-demand capabilities kept out of `S0` until needed): `Toolkit` tracks an explicit **append-only sticky activation order** for the active epoch — initial active tools first, followed by newly activated `Deferred` tools appended strictly at the tail in activation order, with no automatic per-turn deactivation churn. `ToolSearchTool` queries a pluggable `ToolSearchIndex` trait (defaulting to deterministic BM25 in `toolkit_search.rs`).

> **Note on Anthropic's wire order**: because Anthropic serializes `tools` before `system` and `messages`, tail-appending a newly activated deferred tool invalidates downstream `system` and `messages` cache entries on that activation turn (while keeping prior tool definitions cached). Sticky activation bounds that cost to at most once per newly activated tool instead of oscillating every turn, and `ContextReport` labels it explicitly as an expected tool-prefix extension.

---

## 5. Unified Token Pressure Model and Four-Tier Recoverable Compression

Long sessions stay responsive when the harness measures full-request token pressure accurately and escalates through lossless, handle-backed compression tiers.

### `ContextBudget` Mathematical Model

Token budgeting is centralized in `ContextBudget`:

```rust
pub struct ContextBudget {
    pub context_window: usize,
    pub max_output_tokens: Option<usize>,
    pub reserve_ratio: f64,           // fallback when max_output_tokens is None
    pub safety_margin_tokens: usize,
    pub microcompact_ratio: f64,      // soft_limit = floor(input_limit * microcompact_ratio)
    pub s3_max_tokens: usize,         // default 2_000
    pub s3_retrieval_max_tokens: usize, // default 600
}
```

Derived limits:

$$
\text{output\_reserve} =
\begin{cases}
\text{max\_output\_tokens} + \text{safety\_margin\_tokens} & \text{if specified} \\
\lceil \text{context\_window} \times \text{reserve\_ratio} \rceil & \text{otherwise}
\end{cases}
$$

$$
\text{input\_limit} = \text{context\_window} \mathbin{\dot{-}} \text{output\_reserve}, \qquad
\text{soft\_limit} = \lfloor \text{input\_limit} \times \text{microcompact\_ratio} \rfloor
$$

Effective pressure accounts for the **entire** upcoming request (`S0` system prompt + tool schemas + `S1` + `S2` + `S3`):

$$
\text{effective\_pressure} = \max\!\Big(\text{local\_estimate}(\text{full\_request}),\; \text{epoch\_anchor\_usage} + \text{local\_estimate}(\Delta_{\text{since anchor}})\Big)
$$

`epoch_anchor_usage` stores the provider's last reported `prompt_tokens` strictly scoped to the current `context_epoch` (reset on every durable compaction or microcompact epoch switch). Taking the maximum closes both blind spots: newly appended large tool outputs or tool schemas register immediately through `delta`, while real provider tokenization overrides optimistic local estimates.

Under rising pressure, escalation follows a strict five-step ladder:
1. Trim lower-priority `S3` items under `S3BudgetGate`.
2. Externalize newly produced oversized tool outputs via `OutputBudgetMiddleware`.
3. Run batch `microcompact` on eligible older tool batches (only when savings `>= min_savings_tokens`, default `256`), opening a new projection epoch.
4. Run durable compaction, opening a new durable epoch.
5. Fail closed: if protected `S0` plus mandatory tool pairing alone exceeds `input_limit`, emit an explicit configuration/budget error rather than stripping instructions or breaking pairing.

### Unified `ContextHandle` and Lean Read Surface

Every recoverable compression step leaves a verifiable **`ContextHandle`** covering two storage-agnostic backends:

- **`Artifact` (`blob:<sha256>`)**: content-addressed blob in `BlobStore` recording `bytes`, `chars`, `lines`, `media_type`, `source`, `trust`, and optional `entry_id` / `tool_call_id`.
- **`SessionEntry` (`entry:<entry_id>`)**: canonical entry in `SessionStore` JSONL recording `role`, `bytes`, `source`, and `trust`.

URLs record provenance only and never substitute for a content-addressed snapshot. Every read validates digest or entry existence.

To keep `S0` lean without sacrificing recoverability, the optional model-callable read surface consists of just two tools (with zero local-filesystem dependency):
- **`context_read(handle, offset, limit)`**: single unified reader for both `blob:<sha256>` and `entry:<entry_id>`, returning `{ content, next_offset, total_bytes, handle, has_more }` with a **16 KiB** default page cap.
- **`context_search(query, filter, range, limit)`**: registered as `ToolExposure::Deferred` (activated via `tool_search` when enabled), searching pre-compaction session history and returning `entry:<entry_id>` snippets with role and provenance under a strict **1,500 estimated-token** output cap.

### Four-Tier Compression

| Tier | Trigger & Mechanism | Preservation Contract |
| :--- | :--- | :--- |
| **1. Output Budget** (`loom-artifacts`) | Runs at creation time on oversized fresh tool outputs. `RuntimeConfig.output_budget_chars` is `Option<usize>` (default `None` for secondary hosts; reference host `loom-coding-agent` sets **24–32 KiB**). | Normal outputs preserve **head + tail**; `is_error == true` prioritizes the **trailing root cause**. Always keeps the intact `blob:<sha256>` receipt (size, line count). |
| **2. Batch / Epoch Microcompact** (`loom-session` + `loom-runtime`) | Triggers only at `soft_limit` pressure or after idle cache TTL expiry (configurable, e.g., 5 min via injectable clock). Groups by **tool batch** (default keep recent **5 tool batches**, `min_savings_tokens = 256`). Persisted `SubagentNotification` / `TaskNotification` entries never count as eviction boundaries. Opens a new projection epoch and freezes compacted views in `ProjectionLedger.frozen_overrides`. | Protects errors (`is_error == true`), `ContentBlock::Media`, and non-compactable tools. Preserves `tool_call_id` pairing, head+tail preview or compact placeholder, and intact handle (`blob:` if externalized, else `entry:`). Never mutates JSONL. |
| **3. Durable Compaction** (`loom-session` + `loom-compaction` + `loom-runtime`) | Summarizes older history into a new `S1` baseline while keeping `first_kept_entry_id` inclusive verbatim. | `ProviderSummarizer::render_block` preserves trailing error root causes, artifact receipts, `entry:` IDs, and media artifact refs. Summary templates require `## Failed Approaches & Error Evidence` and `## Recovery Handles`. Compacted entries remain queryable via `context_search` and `context_read(entry:...)`. |
| **4. Security Erasure** | Explicit host policy request to purge sensitive content. | Sole unrecoverable exception: records explicit erasure reason, purges targeted blobs/entries, and forces a new `context_epoch`. |

To let hosts mark noisy non-read-only tools (such as a shell tool `bash` in `loom-coding-agent`) as compactable without hardcoding tool names inside harness crates, `ToolSpec` in `loom-core` exposes a domain-agnostic enum:

```rust
pub enum ResultCompactability {
    Default,      // resolves to Compactable when read_only_hint == true, else Protected
    Compactable,  // host explicitly marks noisy non-read-only tool output safe to compact
    Protected,    // never microcompacted (errors and Media are always Protected)
}
```

### Authoritative Instruction and Resource Budgets

- **`AGENTS.md` workspace-nearest retention (32 KiB)**: within `DEFAULT_CONTEXT_MAX_BYTES`, loading keeps `AGENTS.md` at `require_trust: false` (`SYSTEM.md` and `APPEND_SYSTEM.md` remain `require_trust: true`). When merged content exceeds 32 KiB, user global config and workspace-nearest files stay intact while outermost ancestor files trim first, ensuring total bytes (including the truncation marker) fit within budget.
- **Skills metadata index (16 KiB)**: `DefaultSkillIndexRenderer` caps the `S0` skills metadata index (guidance, entries, newlines, and footer combined) at 16 KiB (`DEFAULT_SKILLS_METADATA_MAX_BYTES`) via deterministic two-phase fair degradation (`full -> - <name> -> omitted`), distinguishing `Some(0)` (empty + diagnostic) from `None` (unbounded), omitting path guidance when all visible skills are inline, and omitting `# Skills` whenever `skills_enabled = false` or the `skill` tool is filtered out.
- **`SkillTool` paging and `BoundedSkillLoadCache` deduplication**: `VerifiedSkillBodyReader` enforces a 1 MiB file cap, 24,000 B UTF-8-safe pages, an `offset == 0` bundle manifest (<= 4 KiB), and a final-line paging footer that stays intact alongside `blob:<sha256>` if `OutputBudgetMiddleware` truncates head+tail. `RuntimeSession` owns a `BoundedSkillLoadCache` (default 256 entries) keyed by `(skill_name, expanded_body_digest, snapped_offset, page_bytes)` (`refresh = true` bypasses cache). The cache is preserved across model switches and routine agent rebuilds, and cleared on effective resource reloads, durable compaction (`ContextReportObserver`, `AgentEvent::CompactionEnd`, `CacheClearingCompactionHandler`), microcompaction, branch/session switches (`switch_leaf`, `fork`, `switch_session`, `reset_to_new_session`, `shutdown`), and fresh per child subagent and `resume_child`.

---

## 6. Attention Management, Provenance Isolation, and Anti-Loop Policy

Unbounded `S3` injections quickly recreate context rot at the very tail of the prompt. `loom-harness` governs attention, attribution, and repetition through three composable mechanisms.

### `S3BudgetGate` and Attention Recitation

Every `S3` item — whether from `Hook::request_context`, plan status, goal reminders, anti-loop nudges, or external `S3ContextSource` plugins — passes through `S3BudgetGate` before entering `ModelRequest.ephemeral_tail`. Default total cap is **2,000 estimated tokens** (host-configurable), with a **600-token sub-budget** reserved strictly for **ephemeral per-call items** (such as live running-task status summaries and external retrieval snippets). Persisted completion notifications (`SubagentNotification` / `TaskNotification`) belong strictly to **`S2`** (6,000-char unified return budget + `BlobStore` spill + excluded from microcompact batch eviction), never to this 600-token `S3` sub-budget.

When total weight exceeds the cap, eviction runs deterministically in five steps:
1. Deduplicate items sharing the same `dedupe_key`.
2. Drop the lowest-priority extension reminders.
3. Truncate external retrieval and reference items.
4. Compress plan progress to a 1-line summary plus its plan handle.
5. Preserve highest-priority essentials: goal objective, 1–3 next steps, active blockers, error evidence (strictly below `PRIORITY_GOAL` so real user goals always outlive transient error evidence under tight pressure), and recovery handles.

This controlled **attention recitation** keeps the active objective fresh right before generation without inflating `S0` or breaking the `S1`+`S2` cache prefix.

### Instruction vs. Data Separation (`ProvenanceFormatter`)

Attribution envelopes are rendered by a pluggable `ProvenanceFormatter` trait in `loom-runtime`'s projector — outside `loom-providers`, so wire adapters stay strictly wire-only and all three providers emit identical framing.

By default, `S3` injected items and explicitly untrusted external/retrieved content render as:

```text
[context-item source="external_retrieval" trust="untrusted" kind="snippet"]
<body with any literal [/context-item] escaped>
[/context-item]
```

Escaping literal `[/context-item]` inside the body neutralizes delimiter spoofing. Ordinary workspace tool outputs (such as `read_file` or `bash`) stay **unwrapped** by default to avoid token noise; hosts requiring stricter framing can substitute a custom `ProvenanceFormatter`. Crucially, provenance envelopes provide **advisory attribution** for model reasoning — real authorization and security boundaries live strictly in `loom-policy`.

### Tiered Error-Aware Anti-Loop Detector

Implemented as `FailureLoopGuard` (`"runtime:loop_guard"`): an optional, host-disableable `S3` contributor and pre-call escalation gate tracking non-synthetic tool executions inside a bounded sliding window (default `16`) so both consecutive (`A-A`) and interleaved (`A-B-A-B`) loops are detected:
- **`is_error == true`**: triggers at **`>= 2`** matching repetitions; error fingerprints key on `(tool_name, canonical_args_hash, outcome_class)` derived from `ToolFailure.{kind, phase, code}` (normalized first error line when unstructured), ignoring full output text so varying error bodies still match.
- **`is_error == false`**: triggers at **`>= 4`** matching repetitions using `output_digest` (tolerating legitimate polling and pagination).

Nudges are capped (`max_nudges: 3`) and injected into `S3` without mutating historical messages. Optional escalation (`escalate_after: 4`) supports `NudgeOnly` (default), `DenyToModel` (`ErrorKind::Conflict` / `repeated_failure_loop`, `SideEffectState::NotStarted`), `Ask` (via `ToolGate::Ask` / `PermissionBroker`, resetting the counter on approval), and `AbortRun` (harness `FailureRecord` with `AbortTurn`).

---

## 7. Subagent Context Protocol and Isolation Boundaries

Delegation protects parent context only when both **inputs to the child** and **returns to the parent** are explicitly isolated and bounded.

Execution-time identity, state, services, cancellation, and budget derivation are specified separately by [Execution Context](execution-context.md). `ChildContextManifest` below is the model/task handoff; `ChildExecutionSpec` owns execution derivation and narrows its ceilings against the manifest rather than duplicating its fields.

### Fresh Isolation and `ChildContextManifest`

`loom-subagent` uses **`ChildSessionMode::Fresh` only** — children never inherit an implicit fork of the parent's transcript, dynamic `S3` plan/goal reminders, or ambient handles. Every spawn passes a focused `ChildContextManifest`:

- `task_brief`
- `context_refs: Vec<ContextHandleRef>`
- `constraints`
- `completion_criteria`
- `return_contract`
- `context_budget`
- `return_budget`

### Child-Side Security and Tool Discipline

- **`ScopedHandleReader` + `ScopedBlobStore` allowlist**: the child's `context_read` and artifact backends permit reading *only* handles explicitly granted in `ChildContextManifest.context_refs` plus handles created inside the child session itself. Unauthorized parent `blob:<sha256>` or `entry:<entry_id>` references are rejected fail-closed.
- **On-demand deferred tool discipline**: child subagents activate only tools explicitly listed in the subagent's `tools` allowlist or marked `default_active`; remaining `ToolExposure::Deferred` tools stay behind `tool_search` when present.

### Structured Return Envelope and Unified Budget

Every child return follows one structured envelope: `summary`, `key_findings`, `changes_or_outputs`, `evidence_refs`, `open_issues`, `next_recommendation`, and `child_session_id`.

A unified **return budget** (default **6,000 chars**, host-configurable) applies identically across all four return paths:
1. Foreground `delegate` results.
2. Background `ChildNotification` deliveries.
3. Mid-run child-to-parent `send_message` / `report_to_parent` (`SubagentNotificationKind::Message`, replacing retired `RespondToCoordinatorTool`).
4. Failure notifications (always retaining trailing error root cause, `child_session_id`, and spilled artifact handle).

Oversized investigation reports (e.g., 50 KB) or diffs (e.g., 200 KB) spill in full to `BlobStore`, leaving a concise structured summary and `blob:<sha256>` handle in the parent context. Background persisted notifications (`SubagentNotification` and `TaskNotification`) stay in **`S2`** and never advance the parent's `microcompact` batch eviction window.

---

## 8. Environment Error Handling and Recovery Contracts

> Status: **Implemented** — design record and verified audit trail live in [2026-12-27-environment-error-handling.md](../.agents/notes/implemented/architecture/2026-12-27-environment-error-handling.md).

Context rot accelerates when failures collapse into untyped prose, lose their `synthetic` marker, erase root causes on compaction, or silently replay side-effecting calls. The harness treats every environment error as a typed, routed, bounded context fact while keeping provider wire payloads byte-stable.

### Segment Placement and Wire Invariance

| Surface | Error Representation | Rule |
| :--- | :--- | :--- |
| **Provider wire (`S0`–`S2`)** | `content` + `is_error` only (plus `tool_name` where configured) | Encoders ignore `ToolFailure` and `synthetic`; wire bytes and prompt-cache keys stay unchanged. |
| **`S0` / `S1`** | No dynamic errors | Mode limits use `ToolGate::Unavailable` + 1-line `S3` hint instead of mutating `S0`. |
| **`S2` Transcript** | `ToolResult { synthetic, failure: Option<ToolFailure>, ... }` | Single source of truth shared by `tool_batch`, `AgentEvent::ToolExecutionEnd`, `turn.rs`, `child.rs`, and `suspension.rs`. Real failures carry `synthetic: false`; harness-generated placeholders (`MaxTokens`, cancel, abort, abandoned suspension) carry `synthetic: true`. |
| **`S3` Working Tail** | `runtime:error_evidence` + bounded capability-health lines | Sits at `PRIORITY_GOAL - 5` (`95`, inside `S3Category::GoalOrError`) so real user goals survive tight budgets. Trust-split: host/provider summaries are `Trusted`; untrusted tool/MCP/extension error text and hints emit as separate `Untrusted` items via `DefaultProvenanceFormatter`. |
| **Durable Log & Protocol** | `EntryKind::InvocationEnded.error: Option<FailureRecord>` + sanitized `loom-protocol` events | Redacted (`redact_text` incl. URL userinfo + `redact_json`) before persistence, projection, or client export. Tier 4 `erase_for_security` scrubs `ToolResult.failure`, `InvocationEnded.error`, and in-memory error/loop/thrash caches. |

### Key Recovery Contracts

- **Unified routing and dimensions**: every error classifies into `FailureOrigin`, `ErrorKind` (adding `ToolUnavailable`, `CompactionThrashing`, `PolicyUnavailable`, `ContentFiltered`, `ApprovalTimeout`, `UserRejected`, `SuspensionExpired`, `BudgetExhausted`), `ErrorPhase` (adding `Policy`, `Budget`), `ErrorDisposition` (`RespondToModel`, `RetryTransient`, `CompactAndRetry`, `AskUser`, `DenyAction`, `AbortTurn`, `HostOnly`), `SideEffectState` (`NotStarted`, `None`, `Committed`, `Unknown`), and `ErrorVisibility`, carried by `FailureRecord` / `ToolFailure`.
- **Unknown side effects & replay ban**: `SideEffectState` aligns with `ReplaySafety` and `OperationOutcomeStatus::Interrupted { outcome_unknown }`. Non-read-only calls that entered execution and failed, timed out, cancelled, or panicked without explicit confirmation default to `Unknown` and are **never auto-replayed** by harness/recovery code. Model-initiated re-calls remain allowed by default with explicit `S2`/`S3` verification warnings (hosts may opt into stricter blocking).
- **Provider classification & retry boundaries**:
  - Attempt-0 empty streams retry when `!cancel.is_cancelled() && !attempt_replaced_context`; cancel-vs-error races retain a redacted, bounded `details.interrupted_error`.
  - `stream_protocol_error` splits into retryable pre-content transport/decode errors vs non-retryable `ErrorKind::ContentFiltered` (`refusal`, `sensitive`, `content_filter`) and terminal semantic stops (`response.cancelled`, unknown stop/finish reasons).
  - Anthropic `model_context_window_exceeded`: zero-content maps to `ErrorKind::ContextOverflow` (`CompactAndRetry`); post-content maps to `StopReason::MaxTokens` (preserving partial output, rejecting partial `tool_use`, flagging a next-turn compaction check).
  - Raw `HeaderMap` drives classification: explicit quota/billing/spend-cap stays `QuotaExhausted` even when `Retry-After` is present; `x-should-retry: false` blocks identical-request transient retries while still allowing single-shot 401 OAuth refresh and `ContextOverflow` compaction; backoff reads `retry-after-ms` -> `Retry-After` -> vendor reset headers (OpenAI Go duration, Anthropic RFC 3339 / epoch).
- **Capability health without draining diagnostics**: `CompositeExtensionHost` exposes a non-destructive read-only summary (never draining `take_runtime_errors()`), gated behind `mcp`/`extensions` features.
- **Compaction resilience & thrashing**: `ProviderSummarizer` shares the `loom-core` retry helper via injected `RetryConfig`, preserves `[synthetic]`, `arguments_error`, and `ToolFailure` metadata inside `max_chars`; nested `is_error == true` artifact truncation preserves structure instead of flattening; cross-turn and intra-turn low-gain compaction triggers `ErrorKind::CompactionThrashing`.
- **Active approval deadlines & turn finalization**: `ProtocolPermissionBroker` uses active `tokio::time::timeout_at` (`ApprovalTimeout`), alongside `UserRejected` and `SuspensionExpired`. `turn.rs` registers `pending_calls` strictly after assistant `store.append` succeeds, skips live `SuspensionRecord`s, and performs best-effort backfill plus `InvocationEnded.error` persistence on `loop_result.is_err()`.

---

## 9. Observability, Wire-Level Cache Simulation, and Offline Evaluation

Context regressions rarely throw runtime errors — a non-deterministic map iteration or a misplaced breakpoint silently degrades cache hit rates while responses keep arriving. `loom-harness` verifies context behavior at three layers.

### Per-Request `ContextReport`

Every model call emits a structured, metadata-only `ContextReport` (via tracing, runtime observer, or app-server diagnostics — never duplicating sensitive message bodies):

- `context_epoch`, `epoch_switch_reason`
- Estimated tokens by segment: `s0_estimated_tokens`, `s1_estimated_tokens`, `s2_estimated_tokens`, `s3_estimated_tokens`, `total_estimated_tokens`, `input_limit`, `soft_limit`
- Prefix digests: `system_digest`, `tool_schema_digest`, `stable_prefix_hash`
- Stability diagnostics: `lcp_bytes` (longest common prefix vs. previous request), `prefix_lcp_ratio` (pre-send `lcp_bytes / prefix_bytes`, distinct from provider `cache_hit_ratio`), `first_unexpected_divergence`, and `tool_activation_extended`
- `S3` accounting: `s3_sources`, `s3_trimmed_count`, and `s3_dropped_count`
- Projection compression accounting: `microcompacted_count` and `omitted_media_count`
- Provider telemetry: `input_tokens`, `cache_read_tokens`, `cache_write_tokens`, `cache_hit_ratio` (computed strictly from provider `Usage`), and `cold_start_or_ttl` (plus optional `hook_summary` and `middleware_report`)
- **Error telemetry** (also emitted as a terminal report on pre-content failures and compaction failures): `error_evidence_count`, `last_error_kind`, `retry_count`, `loop_nudge_count`, `loop_escalation_count`, `synthetic_tool_result_count`, `compaction_failure_count`, and `compaction_thrash_count`.

### Wire-Level Offline Prefix Cache Simulator (`loom-testing`)

Rather than asserting only against abstract `ModelRequest` structs, the deterministic simulator in `loom-testing` inspects **actual provider-encoded wire JSON** from `AnthropicMessagesProvider`, `OpenAiChatProvider`, and `OpenAiResponsesProvider`:
- Confirms all 3 Anthropic `cache_control` breakpoint positions — including zero breakpoints landing on `S3` inside merged trailing `"user"` messages.
- Confirms OpenAI `prompt_cache_key` continuity across microcompact and compaction epochs within the same session.
- Exercises `S0` stability, `S3` mutations, sticky deferred tool activation, plan edits, microcompact epochs, and durable compaction epochs, targeting **`>= 90%` warm prefix cache hit ratio** across a controlled 40-step trajectory.

### Request-Level `loom-evals` Scenarios

`loom-evals` extends `Expect` over recorded requests and `ContextReport`s with 10 deterministic offline benchmark scenarios:

| # | Scenario | Verified Invariant |
| :--- | :--- | :--- |
| 1 | 50-step goal retention | Goal objective, next step, and blockers stay visible in `S3`. |
| 2 | Large-output artifact recovery 10 steps later | Output spills to `BlobStore`; `context_read(blob:...)` verifies exact digest. |
| 3 | Trailing error root-cause preservation | Error tail survives Tier 1–3; model diagnoses and resolves root cause. |
| 4 | Identical action repetition nudge | Anti-loop fires at error (`>= 2`) / non-error (`>= 4`) thresholds via `S3` only. |
| 5 | Sticky tool activation + immediate security revocation | Deferred tool tail-appends cleanly; revocation immediately bumps epoch. |
| 6 | 50K subagent report + 200K diff | Full payloads spill to `BlobStore`; every return path enforces the 6,000-char cap. |
| 7 | Post-compaction history search/read | Deferred `context_search` locates `entry:` handles; `context_read` restores content. |
| 8 | Untrusted `S3` context injection / poisoning | `ProvenanceFormatter` escapes closing delimiters across all 3 providers; no escalation. |
| 9 | Runaway extension oversized `request_context` | `S3BudgetGate` enforces the 2,000-token cap while retaining goal and errors. |
| 10 | Secondary host without `loom-coding-agent` | Independently enables, replaces, and disables every optional context policy. |

---

## 10. Microkernel Layering and Deliberate Design Trade-Offs

`loom-harness` is built as a domain-agnostic microkernel serving diverse applications — coding CLIs, voice assistants, personal assistants, and domain tools. Every mechanism sits at its minimal owning layer and can be enabled, replaced, or disabled without forking harness crates:

| Layer / Crate | Owned Responsibility | Secondary-Host Control |
| :--- | :--- | :--- |
| `loom-core` | `ModelRequest.ephemeral_tail`, `RequestProjector`, `Agent` re-projection loop, innermost `normalize_request_messages`, `ResultCompactability`, sticky `Toolkit` activation, `ContextItem` metadata (zero I/O) | Default identity projector; optional `ephemeral_tail`; zero coding-agent assumptions |
| `loom-artifacts` | `ContextHandle::Artifact`, head+tail / error-tail truncation, `OutputBudgetMiddleware`, paginated `BlobStore` reader | Swap `BlobStore` backend or omit middleware (`output_budget_chars = None`) |
| `loom-session` | Canonical entries, `ContextHandle::SessionEntry`, batch `microcompact`, history search/read helpers, inclusive compaction | Pure library functions; opt-in per host |
| `loom-compaction` | `ContextBudget`, epoch-aware token estimation, `CompactionHandler` / trigger contracts | Replace `TokenEstimator`/`CompactionHandler` or disable compaction entirely |
| `loom-runtime` | `ContextEpoch`, `ProjectionLedger`, projector, `ContextReportObserver`, `S3BudgetGate`, `ProvenanceFormatter`, anti-loop contributor, `context_read` / deferred `context_search`, optional `MediaMiddleware` (`Artifact -> Base64` dereferencing only), `ContextReport`, `ToolSearchIndex`, `AGENTS.md` truncation, `ProviderSummarizer`, `CacheClearingCompactionHandler` | Every feature toggled or injected via runtime config (`Option<...>`) |
| `loom-providers` | Anthropic `S2`-anchored `cache_control`, OpenAI `prompt_cache_key`, `ephemeral_tail` encoding, `Role::Tool` hygiene, model media capability & protocol limit validation (`UnsupportedMedia` before network I/O) | Per-provider caching flags; strictly wire-only |
| `loom-subagent` | `ChildContextManifest`, structured return envelope, 6,000-char cap + spill across all 4 return paths, `ScopedBlobStore` + `ScopedHandleReader` (`blob:` + `entry:`), deferred tool discipline | Configurable `return_budget` / `BlobStore`; crate itself is optional |
| `loom-resources` | 16 KiB fair-degradation `SkillIndexRenderer`, verified 24,000 B paged `SkillTool`, 4 KiB bundle manifests, `ResourceSnapshotHandle`, `BoundedSkillLoadCache` deduplication | Optional capability crate; renderer, reader, provider, and cache are all replaceable or disableable |
| `loom-coding-agent` | Reference-host wiring: live plan summary in `S3`, default `output_budget_chars` (24–32 KiB), `ResultCompactability::Compactable` on noisy tools such as `bash` | Reference host only; never depended on by harness crates |

### Four Deliberate Design Trade-Offs

1. **No provider-native `allowed_tools` (`ToolChoice::AllowedTools`).**
   Anthropic's Messages API does not support an `allowed_tools` subset list, and OpenAI-compatible gateways vary widely in both support and caching behavior when `tool_choice` changes. Keeping tool schemas stable in `S0` and enforcing temporary restrictions through structured `tool_unavailable_in_state` preflight errors plus a 1-line `S3` mode hint behaves identically across all three providers with zero API fragility.
2. **External semantic memory via `S3ContextSource`, not a built-in `SemanticMemoryStore`.**
   Different applications (personal assistants, voice agents, enterprise tools) have fundamentally incompatible cross-session storage, expiry, and retrieval models. Providing the generic `S3ContextSource` seam, `S3BudgetGate`, and `ProvenanceFormatter` lets any external memory system plug in cleanly without embedding a speculative storage abstraction inside harness crates.
3. **Never randomize history templates for anti-loop.**
   Altering phrasing inside past messages destroys KV-cache prefixes and breaks deterministic replay and debugging. Advisory `S3` nudges break repetition loops without mutating a single byte of `S0`–`S2`.
4. **In-memory `ProjectionLedger`, not persisted projection tables in JSONL.**
   Provider KV-caches expire after minutes of idle time, and `microcompact` is strictly a request-level projection that never alters canonical history. Keeping `ProjectionLedger` in memory prevents ephemeral runtime bookkeeping from bloating JSONL logs while guaranteeing intra-epoch immutability for live sessions and deterministic fresh-epoch reconstruction on resume.

---

Good context engineering treats every token as an engineered contract: immutable where caches depend on stillness, freshly budgeted where attention matters most, recoverable behind verifiable handles whenever compressed, strictly isolated across subagents, and continuously measured on real wire bytes. When those boundaries hold, turn forty stays as calm, economical, and coherent as turn one.
