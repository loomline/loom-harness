# `loom-harness` System Optimization Plan & Cross-Cutting Architecture

English | [中文](zh/system-optimization-plan.md)

> Companion design record: [2026-12-23-system-optimization-roadmap.md](../.agents/notes/proposed/architecture/2026-12-23-system-optimization-roadmap.md)
>
> Status: authoritative cross-cutting plan and conflict-resolution index for the 11 subsystem architecture specifications in `docs/`. This document reconciles cross-subsystem contracts, defines shared cross-cutting standards (persistence, wire protocol, observability, crate topology), establishes four engineering governance pillars, and unifies implementation into one dependency-ordered roadmap (Phase 0–6).

`loom-harness` is a microkernel + plugin Rust agent harness framework designed for many future applications; `loom-coding-agent` is only one reference host, never the product center. Eleven standalone subsystem documents define the target capabilities of the harness. Without a single reconciliation layer, independently drafted subsystem specifications drift on pipeline ordering, failure policies, budget accounting, and delivery sequencing.

This document is that reconciliation layer. Whenever a subsystem document and an older section disagree on a cross-cutting boundary, the unified contracts in Sections 1–4 govern.

---

## 1. Architectural Foundations and Global Boundaries

### 1.1 Dual Substrates

Two foundational substrates anchor the entire harness lifecycle; every other subsystem composes on top of them rather than inventing parallel context, scope, or persistence channels:

1. **Execution Context ([execution-context.md](execution-context.md))** — the single control-plane and service-plane contract spanning the complete execution lifecycle: input admission, hooks, middleware, model attempts, tools, web search, approvals, extension callbacks, commands, background tasks, compaction, and subagent delegation. Ambient mutable slots (`active_scope`), deepest-active-call heuristics, and root-session fallbacks are eliminated.
2. **Canonical Session Log ([session-persistence.md](session-persistence.md))** — the single durable source of truth built on atomic `Commit` envelopes, monotonic `CommitSeq`, `writer_epoch` fencing leases, explicit `OperationIntent`/`OperationOutcome` write-ahead commits, and three pure projections (`Model`, `Client`, `Audit`). Derived indexes and event buffers are always rebuildable and disposable.

```mermaid
flowchart TD
    EC["Execution Context (Control & Service Plane Substrate)"]
    SL["Canonical Session Log (Atomic Commit & Recovery Substrate)"]
    CE["Context Engineering (S0-S3 Projection, Cache, Compression)"]
    HM["Hooks & Middleware + Extension ABI/RPC"]
    AP["Approval & Policy (Suspensions & Scoped Grants)"]
    MP["Model & Provider Layer (WireApi / ProviderId / Catalog)"]
    TSM["Tools, Skills & MCP (Catalog & Loadout)"]
    SA["Subagents (Fresh Isolation & ChildExecutionSpec)"]
    BT["Background Tasks (loom-tasks)"]
    PR["App-Server Protocol, Clients & Unified Observability"]

    EC --> HM
    EC --> AP
    EC --> MP
    EC --> TSM
    EC --> SA
    EC --> BT
    SL --> CE
    SL --> AP
    SL --> SA
    SL --> BT
    SL --> PR
    HM --> AP
    HM --> CE
    MP --> CE
    TSM --> CE
    AP --> PR
    SA --> PR
    BT --> PR
```

### 1.2 Global Boundaries and 0.1.0 Evolution Policy

| Dimension | Binding Decision | Architectural Consequence |
| :--- | :--- | :--- |
| **0.1.0 Refactor & Version Numbers** | **Clean breaking refactor; unreleased version numbers stay in place** | Internal Rust traits (`Hook`, `Middleware`, `Tool`, `ModelRequest`, `PermissionRequest`, `CompactionHandler`) drop legacy dual paths (`before_tool_call` vs `before_tool_call_typed`, `Middleware::after_assistant_message`, `ModelRequest.cancel`). Because `0.1.0` is unreleased, `PROTOCOL_VERSION = 1`, `ABI_API_VERSION = 1`, lockfile version `1`, and `CURRENT_SCHEMA_VERSION = 2` are **amended cleanly in place** to first-class required fields and atomic `Commit` envelopes (with a minimal offline reader for existing local bare-JSONL logs) rather than adding optional-field workarounds or artificial version bumps. |
| **Sandboxing Boundary** | **Sandboxing is out of scope for `loom-harness`** | `loom-harness` ships no `loom-sandbox` crate, no `SandboxPolicy`/`SandboxBackend` contract, and no platform sandbox backends (Seatbelt, Landlock, bubblewrap, containers, VMs). OS/container/VM isolation is strictly an external host/environment responsibility applied around injectable execution seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, out-of-process RPC runners). Hosts must report honestly that approval prompts and policy rules are UX and policy controls, not OS isolation boundaries. |
| **Reference Host Default Mode** | **`loom-coding-agent` defaults `permission_mode` to `default`** | Workspace read-only calls allow; mutating tools and shell commands prompt. `bypass` is an explicit opt-in configuration or CLI flag (and still enforces `deny` rules, protected paths, and host ceilings). Harness crates define no default permission mode. |
| **Workspace Crate Topology** | **Add only optional `loom-tasks`** (29 → 30 crates) | No `loom-sandbox` and no standalone `loom-telemetry` crate. Unified observability pure types live in `loom-core`; aggregation and export live in `loom-runtime`. |
| **Microkernel Purity** | **Strict secondary-host composability** | Every capability must be enableable, replaceable, and completely disableable without `loom-coding-agent`. No harness crate may hardcode `.loom`, plan-mode internals, coding tool names (`ask_user`, `enter_plan_mode`, `exit_plan_mode`, `bash`), or vendor/model defaults. |
| **Documentation Authority** | **English `docs/*.md` authoritative; `docs/zh/` batch-synced after stabilization** | All 11 subsystem docs calibrate section-level status (`Implemented`, `Partially Implemented`, `Proposed`, `Deferred`) against `main` and maintain companion notes under `.agents/notes/proposed/architecture/`. |

---

## 2. Authoritative Conflict Resolutions (C1–C14)

Cross-document auditing across all 11 subsystem specifications surfaced 14 concrete conflicts and red-line leaks. Every document in `docs/` conforms to these binding decisions:

| ID | Conflict | Authoritative Resolution |
| :--- | :--- | :--- |
| **C1** | **Middleware slot order & `Compaction` / `OutputBudget` ownership** (`context-engineering`, `middleware`, `model-provider`) | `CompactionMiddleware` on `model_call` already emits `ModelEvent::ContextReplaced` to re-enter `RequestProjector` (no raw `next(request)` bypass remains). `model_call` slot order is **`Media -> Retry -> Compaction -> Budget -> Extension`**. `OutputBudgetMiddleware` belongs strictly to **`tool_call`** (`OutputBudget -> Retry? -> Extension`). The dedicated **`compaction`** around-point wraps summarization calls only (retry/fallback/cache). |
| **C2** | **`model.request` hook returning `Ask`** (`hooks` vs `approval`, `model-provider`) | `model.request` returning `Ask` routes through the unified confirmation suspension (`SuspensionRequest::ConfirmationRequired`). Without an approval broker (or on denial), it fails closed. |
| **C3** | **`model_call` middleware rewrites after `model.request`** (`middleware` vs `model-provider`) | Outbound request headers belong exclusively to `model.headers`. If a `model_call` middleware rewrites `model`, `tools`, or `messages` after `model.request`, the runtime must re-run catalog validation and final gate digest verification so middleware cannot bypass `model.request`. |
| **C4** | **Persistent notifications (`SubagentNotification` / `TaskNotification`) in `S2` vs `S3`** (`context-engineering`, `subagent` vs `background-tasks`, `model-provider`) | Persisted completion notifications belong strictly to **`S2`** (append-only synthetic user messages governed by the unified **6,000-char** return budget + `BlobStore` spill + `untrusted` provenance + excluded from microcompact batch eviction). The **600-token `S3` external sub-budget** governs ephemeral per-call items only (e.g., live running-task status summaries, external retrieval snippets). |
| **C5** | **Media resolution vs model capability gating** (`context-engineering`, `middleware` vs `model-provider`) | Split responsibilities: optional `MediaMiddleware` moves up to **`loom-runtime`** (not `loom-coding-agent`-private) and performs **`MediaSource::Artifact -> Base64` dereferencing only**. Media capability and protocol limit validation moves down to **`loom-providers`** at the request boundary (reading effective `ModelInfo` and failing closed with `UnsupportedMedia` before network I/O). |
| **C6** | **Closed Hook catalog gaps** (`hooks` vs `middleware`, `background-tasks`, `extension-system`) | The closed hook catalog in [hooks.md](hooks.md) formally admits **`model.attempt_start` / `model.attempt_end`** (`loom-core`, `Notify`) and **`task.spawned` / `task.progress` / `task.ended`** (optional `loom-tasks`, `Notify`, symmetric with `subagent.*`, zero cost when disabled). |
| **C7** | **`hooks.md` failure-policy table self-contradiction** (`hooks` §2 vs §4) | `Transform` and `Claim` points default to **`FailClosed`**; liveness/fallback boundary exceptions (**`turn.end`**, **`run.before_settle`**, **`compact.summary`**) are explicitly declared **`FailOpen`** by point contract (recording errors, continuing/falling back, and eligible for strike-count quarantine). |
| **C8** | **Duplicate execution carriers & extension `tool_call` response phase** (`execution-context` vs `middleware`) | Execution Context is the single source of truth for `ExecutionRef`, `ExecutionFrame`, and `ExecutionControl` (`cancel`, `deadline`, `budget`, `trace`). `MiddlewareContext` is a lightweight read-only view referencing the active execution context plus point metadata and `Next` budget—never a second copy of `cancel`/`deadline`/`attempt`. Extension (Lua/RPC) `tool_call` middleware stays pre-call (`Proceed \| ShortCircuit \| Error`); post-execution tool result rewriting belongs to `tool.after` (in-process Rust host middleware such as `OutputBudgetMiddleware` may still wrap return values). |
| **C9** | **Deferred/MCP tool activation vs `ContextEpoch`** (`context-engineering` vs `tools-skills-mcp`) | Strict dichotomy: first-time activation of deferred tools or MCP groups strictly **tail-appends** and stays sticky **without opening a new `ContextEpoch`** (logged as an expected tool-prefix extension). Any removal, schema change, replacement, reorder, or security revocation of an active tool (including `tools/list_changed` altering active tools) bumps `catalog_generation` and **opens a new `ContextEpoch`**. Background refreshes of inactive groups do not change epochs. |
| **C10** | **Hardcoded coding tool names in `loom-subagent` & handle reader naming** (`subagent`, `context-engineering`, `execution-context`) | Remove hardcoded `SUBAGENT_EXCLUDED_TOOLS` (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) and `exit_plan_mode` special cases from `crates/loom-subagent/src/host.rs`; express child exclusions via `ToolScope::Main` plus host-injected `excluded_tools`/policy hooks, guarded by `tools/check_boundaries.py`. Docs explicitly note that **`ScopedBlobStore`** (`blob:` allowlist) is implemented on `main`, and the target evolves it into **`ScopedHandleReader`** covering both `blob:` and `entry:` handles. |
| **C11** | **`OperationIntent` / `OperationOutcome` write-ahead ownership** (`session-persistence` vs `middleware`) | Middleware never writes canonical session JSONL, and parallel batches require committing all `OperationIntent` records in assistant source order before any sibling executes. Move operation write-ahead out of `tool_call` middleware into an explicit core/runtime **`OperationCommitPort`** invoked at the loop/batch boundary (batch source-order intents after preflight/approval binding; per-call outcomes as each call settles). |
| **C12** | **Atomic `Commit` envelope under unreleased version policy** (`session-persistence` vs 0.1.0 policy) | `CURRENT_SCHEMA_VERSION` stays `2` and `PROTOCOL_VERSION` stays `1`, amended cleanly in place so atomic `Commit` envelopes and authoritative correlation fields are the canonical 0.1.0 format (with a minimal offline reader/converter for pre-envelope local dev logs). |
| **C13** | **Restart `invocation_id` reuse vs creation** (`execution-context` vs `session-persistence`) | Distinguish two recovery paths explicitly: **Suspension resume** (resolving `ConfirmationRequired` / `CredentialRequired` / `UserInput`, in-process or after crash) re-instantiates the **same logical `invocation_id`** and `operation_id` with a new `attempt`. **Crash continuation (`Continue work`)** after closing an abandoned invocation as `Interrupted` creates a **new `invocation_id`** linked via `parent_invocation_id` / `root_invocation_id`. |
| **C14** | **Replay-safe auto-retry vs no-side-effect `Resume load` + revision/admission alignment** (`session-persistence`, `execution-context`, `hooks`) | Cold **`Resume load`** never executes tools or side effects automatically—it only validates, reconstructs projections, closes orphan intents, and re-checks suspensions. Optional `replay-safe` idempotent retry runs **only** inside an explicit host-triggered **`Continue work`** invocation and re-runs current policy + digest validation. `StateDelta.base_revision` and protocol `expected_revision` unify onto monotonic **`CommitSeq`**. Input admission follows `input.transform -> input.claim -> commit admission` (claimed inputs acknowledge without persisting a model-bound turn). |

---

## 3. Unified Cross-Cutting Contracts

### 3.1 Canonical Session Log and Atomic Commit (`loom-session`, `loom-runtime`)

Full semantics live in [session-persistence.md](session-persistence.md). Cross-cutting contract summary:

- **Atomic `Commit` envelope** (Schema v2, amended in place): immutable records + `Commit { commit_seq, writer_epoch, branch_id, head, record_ids, payload_hash, durability }` are committed atomically, removing the entry/leaf tear window. Uncommitted trailing fragments are discarded on open; mid-log damage fails closed.
- **First-class typed record domains**: messages, invocations, operations (`OperationIntent` / `OperationOutcome` via `OperationCommitPort`), suspensions (`SuspensionRecord` / `SuspensionResolved`), branch-scoped `StateDelta` (`base_revision: CommitSeq`), compaction (inclusive `first_kept_entry_id`), metadata, usage, notifications (`SubagentNotification` / `TaskNotification`), branches, and `ParentChildRecord`.
- **Single-writer ownership & fencing**: server-level session registry owns at most one live writer per session (`writer_epoch` fencing); multi-client connections subscribe and fan out through the owner.
- **Four explicit recovery modes**: `Read` (pure cold read, no lease), `Attach` (join live owner), `Resume load` (cold load, close orphans, re-check suspensions, zero automatic side effects), `Continue work` (explicit new invocation with recovery note).
- **Three pure projections**: `Model`, `Client`, and `Audit`; optional SQLite/list/search indexes are strictly disposable derived state tagged with `commit_seq`.

### 3.2 App-Server Protocol and Extension ABI/RPC (`loom-protocol`, `loom-ext`, `loom-ext-rpc`)

- **App-Server Protocol (`PROTOCOL_VERSION = 1`, amended cleanly in place)**:
  - Unify `turn_id` with `invocation_id`. `SessionEventParams` carries first-class `execution: ExecutionRef` and `frame: ExecutionFrame`.
  - `Snapshot` carries `commit_seq`, `writer_epoch`, `branch_id`, `head`, client transcript, branch-scoped state, and pending interactions. Write requests carry `client_request_id` for idempotency; mutations carry `expected_revision: CommitSeq`.
  - `InteractionPending` and `InteractionResolve` require authoritative `session_id`, `invocation_id`, `operation_id`, `attempt`, `argument_digest`, `reason`, `suggestions`, `scope_options`, and `remaining_timeout_ms`. Cross-runtime broadcast scanning in `interaction/resolve` is removed.
  - `model/list` returns first-class `api`, `capabilities` (modalities, reasoning levels, prompt caching, structured output), and optional `pricing`.
  - Child sessions expose their real `child_session_id` plus generic `relationship` metadata; root-session ID rewriting is removed.
  - Regenerate [`docs/protocol/schema.json`](protocol/schema.json) from code and enforce zero-drift in CI.
- **Extension ABI / RPC (`ABI_API_VERSION = 1`, amended cleanly in place)**:
  - Every native, Lua, and RPC callback receives an explicit per-call `AbiExecutionView` and opaque `CallLease` bound to `(extension_id, generation, session_id, invocation_id, operation_id)`. Ambient `active_scope` and deepest-active-call heuristics are deleted.
  - One shared `serde` decision schema (`Verdict`, `ToolGate`, `ToolResultAction`, `TurnEndAction`, `ModelCallDecision`, `ToolCallDecision`) and strict single-document JSON across Rust, Lua, and RPC. Handshake validates `api_version`, `host_compat`, and exact supported hook/middleware sets.

### 3.3 Unified Observability and Diagnostics (`loom-core`, `loom-runtime`)

Pure metadata-only report and audit contracts live in `loom-core`; aggregation, tracing, and optional diagnostic export live in `loom-runtime`. Raw secrets, credentials, call leases, and full sensitive message/argument payloads are strictly excluded:

1. **Canonical Tracing Span Hierarchy**: `agent.invocation` → `agent.step` → `{model.call -> model.attempt -> middleware.call, tool.call -> middleware.call, hook.dispatch, extension.callback, subagent.invocation, task.run, session.commit}`, each tagged with `ExecutionRef` and `ExecutionFrame`.
2. **`ContextReport`**: `context_epoch`, `epoch_switch_reason`, `s0`–`s3` token estimates, prefix digests and `lcp_bytes`, `S3` trim counts, compression/spill counts, provider cache hit ratio, and embedded `HookDispatchSummary` (counts of dispatches, timeouts, quarantines, continuation-cap refusals, cancellations).
3. **`MiddlewareReport`**: `point`, ordered `chain`, `next_calls`, `adopted_attempt`, `short_circuited_by`, `buffered`, `ttft_cost_ms`, `error`, `cancelled`.
4. **First-Class Audit Events**: `ApprovalAuditEvent` (execution ref/frame, tool/action identity, `argument_digest`, rule/reason, decision, source, scope, expiry, execution outcome) and `HookAuditRecord` (sequence, point, registration name, decision, reason, content hash).

### 3.4 Crate Topology and Single-Source Ownership

- **Only one new optional crate**: `crates/loom-tasks` (generic detached background task registry, five-clock state machine, bounded head/tail buffers, completion delivery, zero shell/coding assumptions).
- **Single-source token/media constants**: `loom-compaction` is the sole owner of shared chars-per-token and media-token constants; `loom-providers` consumes them directly.
- **Media separation**: `MediaMiddleware` (`Artifact -> Base64` dereferencing only) moves to optional `loom-runtime`; media capability & limit enforcement lives at the `loom-providers` request boundary.

---

## 4. Four Engineering Governance Pillars (E1–E4)

Functional changes are paired with four workspace-wide engineering improvements:

### E1. Pre-Splitting 950+ Line Hot Modules (1,000-Line Ratchet Hygiene)
Over 25 `.rs` files currently sit between 966 and 1,000 non-comment lines right against `tools/check_file_size.py` (with an empty `tools/file-size-baseline.json`). Before landing new contracts into those crates, split hot production and test files by cohesion down to a 500–700 line working band without adding baseline entries:
- Production hot spots: `crates/loom-app-client/src/client.rs` (1000), `crates/loom-subagent/src/runtime.rs` (997), `crates/loom-protocol/src/schema.rs` (996), `crates/loom-runtime/src/mcp/manager.rs` (993), `crates/loom-providers/src/openai_responses_stream.rs` (992), `crates/loom-ext-rpc/src/adapter/transport.rs` (991), `crates/loom-ext-rpc/src/adapter/contributions.rs` (966), `crates/loom-tui/src/transcript/mod.rs` (982).
- Test hot spots: `crates/loom-subagent/tests/background.rs` (999), `crates/loom-subagent/tests/lifecycle_races.rs` (996), `crates/loom-app-server/tests/session_flow.rs` (984), `crates/loom-core/tests/agent_loop.rs` (983), and `loom-coding-agent/tests/{subagent_definitions,subagent_delegate,session,subagent_messaging,subagent_budget,tools,packages}.rs`.

### E2. Workspace Dependency Convergence, Toolchain Pinning, and Feature-Flag Matrix
- Centralize recurring dependencies (`tokio`, `reqwest`, `tracing`, `uuid`, `sha2`, `toml`, `mlua`, `regex`, `globset`, etc.) into root `Cargo.toml` `[workspace.dependencies]` (currently only 9 crates are centralized).
- Add `rust-toolchain.toml` to pin the workspace Rust toolchain across local development and CI.
- Add a CI & `tools/check_changes.py` **feature-flag compilation matrix** covering `loom-runtime` and `loom-embed` with `--no-default-features`, each individual feature (`extensions`, `packages`, `mcp`, `app-server`, `scripting`, `tasks`), and `--all-features` to enforce zero-cost feature disabling.

### E3. Automated Contract and Conformance CI Gates
- **Protocol schema drift gate**: CI asserts generated JSON Schema matches `docs/protocol/schema.json`.
- **Hardened `tools/check_boundaries.py`**: scan harness crates against hardcoded coding tool names (`ask_user`, `enter_plan_mode`, `exit_plan_mode`), ensure `loom-tasks` carries zero shell/coding strings, prevent duplicate token/media constants in `loom-providers`, and block platform sandbox dependencies in harness crates.
- **Shared conformance suites (`loom-testing`)**:
  - Cross-runtime extension conformance matrix running identical scripted scenarios against Native, Lua, and RPC adapters for byte-identical decisions, ordering, cancellation, and error isolation.
  - `SessionStore` conformance suite shared by `MemorySessionStore`, `FileSessionStore`, and secondary-host stores (atomic commit visibility, byte-offset crash-tail truncation, mid-file corruption fail-closed, writer fencing).
- **Secondary-host proof matrix (`loom-secondary-host` + `loom-embed`)**: every phase ships enable / replace / disable proofs with zero `loom-coding-agent` dependency.

### E4. Unified Observability and Offline Evaluation
- Ship the unified Span tree, `ContextReport`, `MiddlewareReport`, `ApprovalAuditEvent`, and `HookAuditRecord` (Section 3.3), backed by deterministic offline assertions in `loom-evals` and wire-level cache simulation (`>= 90%` warm prefix hit ratio across Anthropic, OpenAI Chat, and OpenAI Responses).

---

## 5. Unified Phased Implementation Roadmap (Phase 0 – Phase 6)

This roadmap replaces overlapping per-document implementation orders with one authoritative dependency graph. Regression tests precede every behavioral change.

```mermaid
flowchart TD
    P0["Phase 0: Engineering Foundations & Hot-File Pre-Splits"] --> P1["Phase 1: Execution Context Substrate + Atomic Session Persistence"]
    P1 --> P2["Phase 2: Hooks & Middleware Unification + ABI/RPC Leases & Parity"]
    P1 --> P4A["Phase 4A (Parallel): Model & Provider Three-Axis Decoupling"]
    P2 --> P3["Phase 3: Approval Suspensions & Policy Hardening"]
    P2 --> P4B["Phase 4B (Parallel): Tools, Skills & MCP Hardening"]
    P3 --> P5["Phase 5: Subagent Derivation Cleanup + loom-tasks"]
    P4A --> P5
    P4B --> P5
    P5 --> P6["Phase 6: Server Ownership, Protocol, Frontends, Observability & Evals"]
```

| Phase | Core Deliverables | Primary Crates | Exit Gate |
| :--- | :--- | :--- | :--- |
| **Phase 0: Engineering Foundations** | Split 950+ line hot files; centralize `[workspace.dependencies]`; add `rust-toolchain.toml`; add CI feature-flag matrix, `schema.json` drift gate, and hardened `check_boundaries.py` rules. | Workspace root, `tools/`, `.github/`, hot modules | `python tools/check_changes.py --all` green; split hot modules under 800 lines; feature matrix passes. |
| **Phase 1: Execution Context & Atomic Persistence** | `ExecutionRef`/`ExecutionFrame`/`ExecutionControl`, capability-scoped views (`ReadonlyContext`, `Context`, `ToolContext`, `ModelAttemptContext`), `StateScope`/`StateDelta`/`ExecutionEffects`, `SuspensionRequest`, `AgentEventEnvelope`, `OperationCommitPort`; `loom-session` atomic `Commit` envelope, `CommitSeq`, `writer_epoch` fencing, `Process`/`PowerLoss` durability, first-class record domains, `Model`/`Client`/`Audit` projections, `SessionStore` conformance suite; `loom-runtime` admission-first commit, batch intent + per-call outcome commits, state overlays + source-order conflict detection, explicit `Read`/`Attach`/`Resume load`/`Continue work` separation. | `loom-core`, `loom-session`, `loom-artifacts`, `loom-compaction`, `loom-runtime`, `loom-testing` | `SessionStore` conformance (including byte-offset crash-tail truncation & mid-log corruption), fault-injection tests at every commit point, writer fencing, parallel state conflict tests, secondary-host proof. |
| **Phase 2: Hooks, Middleware & ABI/RPC Parity** | Five hook dispatch semantics + complete closed catalog (including `model.attempt_*`, `task.*`) + explicit `FailOpen` exceptions (`turn.end`, `run.before_settle`, `compact.summary`) + quarantine + end-to-end cancellation; unified middleware slots (`model_call` keeps `Compaction`, `tool_call` owns `OutputBudget`, `compaction` wraps summarization) + lightweight read-only `MiddlewareContext` + bounded `Next<Req, Resp>` + `model_call` rewrite revalidation + `MiddlewareReport`; ABI/RPC v1 clean refactor (`CallLease`, remove `active_scope`, shared `serde` decisions across Rust/Lua/RPC, data-plane capability tiers, keep old generation active on candidate reload failure, stable `branch_id` and non-swallowed write errors on extension jobs). | `loom-core`, `loom-compaction`, `loom-ext`, `loom-ext-host`, `loom-script`, `loom-ext-rpc`, `loom-runtime`, `loom-testing` | Native/Lua/RPC conformance matrix byte-identical; stale-lease and reload-rollback tests pass; secondary-host enable/replace/disable proofs. |
| **Phase 3: Approval Suspensions & Policy Hardening** | Approval as `SuspensionRequest::ConfirmationRequired` (including `model.request` `Ask` and privileged non-tool RPCs/commands); canonical `argument_digest` binding + pre-execute re-check; parallel batch suspension aggregation; `loom-policy` `deny > ask > allow` source precedence, `deny_unknown_fields`, symlink-resolved path matching + write-time re-verification, compound-command sub-rules + banned launcher prefixes, no silent tool-wide "always" fallback, protected paths; atomic monotonic grant persistence + `ApprovalAuditEvent`; `loom-coding-agent` default `permission_mode = default`. | `loom-core`, `loom-policy`, `loom-runtime`, `loom-session`, `loom-coding-agent` | TOCTOU post-approval rewrite test, symlink escape test, atomic grant rollback test, crash/resume re-check, secondary-host policy replace/disable proof. |
| **Phase 4A: Model & Provider Decoupling** *(parallel with Phase 3)* | `WireApi` / `ProviderId` / composite `(api, provider, model_id)` catalog; composable `compat` switches replacing `OpenAiRequestFlavor`; merge extension `catalog_models`; `AuthProvider::apply_auth` request signing + 401 refresh-once policy; single-source token/media constants in `loom-compaction`; media capability validation at `loom-providers` boundary + `MediaMiddleware` (`Artifact -> Base64` only) in optional `loom-runtime`; stream idle timeout + 529/408/409/quota-429 error classification; capability-driven `structured_output`. | `loom-core`, `loom-providers`, `loom-compaction`, `loom-runtime` | Wiremock compat matrix, composite-key coexistence, single-source estimator tests, offline wire cache simulator (`>= 90%` warm prefix hit ratio). |
| **Phase 4B: Tools, Skills & MCP Hardening** *(parallel with Phase 3)* | `ToolCatalog` generation linked to `ContextEpoch` under C9 (first deferred/MCP activation tail-appends without epoch switch; active tool removal/change/revocation bumps generation + epoch); MCP calls bound to `(catalog_generation, server, tool, client)`; `SKILL.md` validation + body load cap; MCP credential layer isolation, `list_changed` failure retaining old tools, progress-reset idle timeouts and cancellation propagation. | `loom-core`, `loom-tools`, `loom-resources`, `loom-mcp`, `loom-runtime` | Fake MCP lifecycle/refresh/collision/cancel tests, skill trust/dedupe tests, secondary-host MCP/Skills disable proofs. |
| **Phase 5: Subagent Cleanup & `loom-tasks`** | Remove hardcoded coding tool names from `loom-subagent` (`ToolScope::Main` + host-injected exclusions); `ChildExecutionSpec` with real `child_session_id`, workspace-root snapshots, default-deny child approval/UI/input (explicit non-transitive grants), evolve `ScopedBlobStore` to `ScopedHandleReader` (`blob:` + `entry:`), unified `ChildReturnEnvelope` + 6K budget across all 4 paths, reusable delegation tools in `loom-subagent`, `subagent.*` hooks, restart reconciliation of orphan `running` children + committed-usage budget reconstruction; add `crates/loom-tasks` (five clocks, independent cancellation, bounded head/tail buffers + artifact spill, `S2` `TaskNotification` + generic wake, re-reviewed post-spawn control, restart `Interrupted` recovery). | `loom-subagent`, `loom-tasks` (new), `loom-tools`, `loom-session`, `loom-runtime`, `loom-coding-agent` | Child isolation & non-transitive grant tests, restart reconciliation tests, `loom-tasks` fake-backend + process-group teardown + wake convergence tests, secondary-host full-chain proofs. |
| **Phase 6: Server Ownership, Protocol, Frontends & Final Sign-Off** | Server-level session ownership registry in `loom-app-server` (multi-connection fan-out, `Read`/`Attach`/`Resume`/`Continue`, remove pending-input memory overlay & derived seq drift, extension-independent wake listener, authoritative `interaction/resolve`, pending replay & timeouts, idle reporting with active tasks); clean in-place `loom-protocol` (`PROTOCOL_VERSION = 1`) + regenerated `docs/protocol/schema.json`; `loom-app-client`/`loom-tui`/`loom-acp` modal queue, gap/epoch snapshot adoption + local UI separation, deny feedback, scope preview, honest capabilities; optional rebuildable derived indexes; unified observability export; sync `docs/architecture.md`, `docs/protocol.md`, and `docs/zh/`; full end-to-end `loom-evals` scenarios. | `loom-protocol`, `loom-app-server`, `loom-app-client`, `loom-tui`, `loom-acp`, `loom-embed`, `loom-evals`, `docs/` | `python tools/check_changes.py --all` (fmt, clippy, workspace tests, file-size, boundaries, agent-notes, schema drift, feature matrix) green; multi-client reconnect & `loom-secondary-host` full pass. |

---

## 6. Deferred / Future Track

To keep Phases 0–6 tightly focused on the core microkernel foundation, the following five capabilities are explicitly deferred outside the current delivery track:

1. **Automated Approval Reviewer (`auto` mode / `AutoReviewer`)** — bounded LLM reviewer substituting for human prompts (see [approval.md](approval.md)).
2. **Advanced Package Ecosystem Extensions** — portable Agent Plugins 1.1 / Agent Skills / MCP config import layer, full semver `depends_on` solver, and immutable `<id>/<version|digest>` cache + cross-update `data/<id>` directories (see [extension-system.md](extension-system.md)).
3. **MCP 2026-07-28 Stateless Protocol Revision** — `server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope` (see [tools-skills-mcp.md](tools-skills-mcp.md) and [extension-system.md](extension-system.md)).
4. **Optional Model Routing / Fallback Middleware** — cross-provider/model candidate fallback outside `RetryMiddleware` (see [model-provider.md](model-provider.md)).
5. **Coding-Agent Builtin Migration to `NativeExtension`** — migrating `loom-coding-agent` built-in tool/hook/middleware/command bodies across `StaticRustAdapter` (see [extension-system.md](extension-system.md)).

---

## 7. Subsystem Specification Index

| Document | Current Status (vs `main`) | Companion Proposed Note | Primary Roadmap Phases |
| :--- | :--- | :--- | :--- |
| [Execution Context](execution-context.md) | Proposed (foundational substrate) | [2026-12-23-execution-context.md](../.agents/notes/proposed/architecture/2026-12-23-execution-context.md) | Phase 1, 2, 5, 6 |
| [Session Persistence & Recovery](session-persistence.md) | Proposed (foundational substrate) | [2026-12-23-session-persistence.md](../.agents/notes/proposed/architecture/2026-12-23-session-persistence.md) | Phase 1, 3, 5, 6 |
| [Context Engineering](context-engineering.md) | Mostly Implemented (Phases 1–3B on `main`) | [2026-12-23-context-engineering-system.md](../.agents/notes/proposed/architecture/2026-12-23-context-engineering-system.md) | Phase 1, 4A, 4B, 6 |
| [Hooks](hooks.md) | Proposed (target over shipped `Hook` trait) | [2026-12-23-hooks-system.md](../.agents/notes/proposed/architecture/2026-12-23-hooks-system.md) | Phase 2, 6 |
| [Middleware](middleware.md) | Proposed (target over shipped onion) | [2026-12-23-middleware-system.md](../.agents/notes/proposed/architecture/2026-12-23-middleware-system.md) | Phase 2, 6 |
| [Extension System](extension-system.md) | Partially Implemented (ABI/host/adapters/packages landed; leases/parity/catalog-epoch proposed) | [2026-12-21-microkernel-extension-architecture-redesign.md](../.agents/notes/implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md) | Phase 2, 4B, 5 |
| [Approval & Permission](approval.md) | Proposed | [2026-12-23-approval-system.md](../.agents/notes/proposed/architecture/2026-12-23-approval-system.md) | Phase 3, 5, 6 |
| [Model & Provider Layer](model-provider.md) | Proposed (target over shipped 3 adapters) | [2026-12-23-model-provider-layer.md](../.agents/notes/proposed/architecture/2026-12-23-model-provider-layer.md) | Phase 4A, 6 |
| [Tools, Skills & MCP](tools-skills-mcp.md) | Partially Implemented (catalog/loadout/search/skills/MCP client landed; generation-epoch & trust hardening proposed) | [2026-12-23-tools-skills-mcp.md](../.agents/notes/proposed/architecture/2026-12-23-tools-skills-mcp.md) | Phase 4B |
| [Subagent Architecture](subagent.md) | Partially Implemented (`ChildContextManifest`/`ScopedBlobStore`/6K budget landed; `ChildExecutionSpec`/tool cleanup/reusable tools proposed) | [2026-12-23-subagent-system.md](../.agents/notes/proposed/architecture/2026-12-23-subagent-system.md) | Phase 5, 6 |
| [Background Tasks](background-tasks.md) | Proposed (new optional `loom-tasks` crate) | [2026-12-23-background-tasks.md](../.agents/notes/proposed/architecture/2026-12-23-background-tasks.md) | Phase 5, 6 |
