# Agent Note: System Optimization Plan & Cross-Cutting Architecture

Status: proposed

## Problem

Eleven standalone subsystem specifications under `docs/` define target capabilities for `loom-harness`, drafted independently over time. Without a single cross-cutting reconciliation layer, those specifications drift on pipeline ordering, failure policies, budget accounting, handle naming, wire/schema evolution rules, and delivery sequencing:

1. **Middleware and pipeline drift.** `context-engineering`, `middleware`, and `model-provider` disagreed on `model_call` slot ordering, where `CompactionMiddleware` and `OutputBudgetMiddleware` sit, and whether `MediaMiddleware` also owns capability validation.
2. **Budget and epoch ambiguity.** Persistent notifications (`SubagentNotification` / `TaskNotification`) were placed in `S2` by some notes and charged against the 600-token `S3` external sub-budget by others; deferred/MCP tool activation conflicted with `ContextEpoch` switch rules.
3. **Control-plane and persistence overlaps.** `Execution Context` and `Middleware` both described carrying cancellation/deadline/attempt state; `Session Persistence` required write-ahead `OperationIntent`/`OperationOutcome` commits without assigning ownership outside middleware; cold `Resume load`, suspension resume, and crash `Continue work` diverged on `invocation_id` reuse and automatic retries.
4. **Hook and boundary inconsistencies.** `hooks.md` contradicted itself between its `Transform` dispatch failure-policy table and `turn.end`, and lacked `model.attempt_*` and `task.*`; `loom-subagent` still hardcoded coding-agent tool names (`ask_user`, `enter_plan_mode`, `exit_plan_mode`); `approval` proposed building an optional sandbox backend inside `loom-harness` and keeping `bypass` as the coding-agent default.
5. **Version and migration drift.** Because `0.1.0` is unreleased, some proposals planned optional-field wire shims or dual-method trait transitions instead of clean in-place contracts.
6. **Engineering hygiene bottlenecks.** Over 25 `.rs` files sit at 966–1,000 non-comment lines against `tools/check_file_size.py`, workspace dependencies are mostly duplicated, and feature-flag disabling and protocol schema drift lack CI gates.

The authoritative cross-cutting plan lives in [docs/system-optimization-plan.md](../../../../docs/system-optimization-plan.md). This note records the binding reconciliation decisions, global boundaries, rejected alternatives, and unified Phase 0–6 roadmap.

## Proposal

Adopt one cross-cutting architecture anchored on two foundational substrates — **Execution Context** ([2026-12-23-execution-context.md](../../implemented/architecture/2026-12-23-execution-context.md)) for the control/service plane and **Canonical Session Log** ([2026-12-23-session-persistence.md](../../implemented/architecture/2026-12-23-session-persistence.md)) for atomic commits and recovery — governed by the global boundaries, conflict resolutions (`C1`–`C14`), engineering pillars (`E1`–`E4`), and unified Phase 0–6 roadmap below.

### Global Boundaries and 0.1.0 Evolution Policy

- **Clean 0.1.0 refactor; no artificial version bumps.** Internal traits (`Hook`, `Middleware`, `Tool`, `ModelRequest`, `PermissionRequest`, `CompactionHandler`) drop legacy dual paths. Unreleased version numbers stay in place: `PROTOCOL_VERSION = 1`, `ABI_API_VERSION = 1`, lockfile version `1`, and `CURRENT_SCHEMA_VERSION = 2` are amended cleanly in place to required authoritative fields and atomic `Commit` envelopes (with a minimal offline reader/converter for pre-envelope local dev logs).
- **No sandboxing in `loom-harness`.** `loom-harness` ships no `loom-sandbox` crate, no `SandboxPolicy`/`SandboxBackend` contract, and no platform sandbox backends (Seatbelt, Landlock, bubblewrap, containers, VMs). OS/container/VM isolation is strictly an external host/environment responsibility applied around injectable seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, out-of-process RPC runners). Hosts report honestly that approval prompts and policy rules are UX/policy controls, not OS isolation boundaries.
- **Coding-agent default permission mode.** `loom-coding-agent` targets `permission_mode = default` (read-only allowed; mutating tools and shell commands prompt). `bypass` is an explicit opt-in configuration or CLI flag and still enforces `deny` rules, protected paths, and host ceilings. Harness crates define no default permission mode.
- **Minimal crate topology (29 to 30 crates).** Add only optional `crates/loom-tasks`. Ship no `loom-sandbox` and no standalone `loom-telemetry` crate; pure observability types live in `loom-core`, and aggregation/export live in `loom-runtime`.
- **Microkernel purity.** Every capability must be enableable, replaceable, and completely disableable without `loom-coding-agent`. No harness crate hardcodes `.loom`, plan-mode internals, coding tool names (`ask_user`, `enter_plan_mode`, `exit_plan_mode`, `bash`), or vendor/model defaults.

### Cross-Subsystem Conflict Resolutions (C1–C14)

Whenever a subsystem document disagrees with an older draft on a cross-cutting boundary, these 14 resolutions govern:

- **C1 (Middleware slots & `Compaction` / `OutputBudget`).** `CompactionMiddleware` on `model_call` already emits `ModelEvent::ContextReplaced` to re-enter `RequestProjector` (no raw `next(request)` bypass remains). `model_call` slot order is `Media -> Retry -> Compaction -> Budget -> Extension`. `OutputBudgetMiddleware` belongs strictly to `tool_call` (`OutputBudget -> Retry? -> Extension`). The `compaction` around-point wraps summarization calls only.
- **C2 (`model.request` returning `Ask`).** Routes through the unified confirmation suspension (`SuspensionRequest::ConfirmationRequired`), failing closed without an approval broker or on denial.
- **C3 (`model_call` rewrites after `model.request`).** Outbound request headers belong exclusively to `model.headers`. Rewrites to `model`, `tools`, or `messages` in `model_call` middleware must re-run catalog validation and final gate digest verification.
- **C4 (Persistent notifications in `S2` vs `S3`).** `SubagentNotification` and `TaskNotification` belong strictly to `S2` (append-only synthetic user messages under the unified 6,000-char return budget + `BlobStore` spill + `untrusted` provenance + excluded from microcompact batch eviction). The 600-token `S3` external sub-budget covers ephemeral per-call items only (live running-task summaries, external retrieval snippets).
- **C5 (Media dereferencing vs capability gating).** Optional `MediaMiddleware` moves to `loom-runtime` and performs `MediaSource::Artifact -> Base64` dereferencing only. Media capability and protocol limit validation lives in `loom-providers` at the request boundary, failing closed with `UnsupportedMedia` before network I/O.
- **C6 (Closed hook catalog gaps).** Formally admit `model.attempt_start` / `model.attempt_end` (`loom-core`, `Notify`) and `task.spawned` / `task.progress` / `task.ended` (optional `loom-tasks`, `Notify`, symmetric with `subagent.*`, zero cost when disabled).
- **C7 (`Hook` failure policy consistency).** `Transform` and `Claim` default to `FailClosed`. Liveness/fallback boundary exceptions (`turn.end`, `run.before_settle`, `compact.summary`) are explicitly declared `FailOpen` by point contract (recording errors, continuing/falling back, eligible for strike-count quarantine).
- **C8 (Execution carrier & extension `tool_call` phase).** Execution Context is the sole owner of `ExecutionRef`, `ExecutionFrame`, and `ExecutionControl`. `MiddlewareContext` is a lightweight read-only view over Execution Context plus point metadata and `Next` budget. Extension (Lua/RPC) `tool_call` middleware stays pre-call (`Proceed | ShortCircuit | Error`); post-execution result rewriting belongs to `tool.after` (in-process Rust host middleware like `OutputBudgetMiddleware` may still wrap return values).
- **C9 (Deferred/MCP activation vs `ContextEpoch`).** First-time activation of deferred tools or MCP groups strictly tail-appends and stays sticky without opening a new `ContextEpoch`. Any removal, schema change, replacement, reorder, or security revocation of an active tool (including `tools/list_changed` altering active tools) bumps `catalog_generation` and opens a new `ContextEpoch`. Background refreshes of inactive groups do not change epochs.
- **C10 (Subagent tool names & handle reader naming).** Remove hardcoded `SUBAGENT_EXCLUDED_TOOLS` (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) and `exit_plan_mode` special cases from `crates/loom-subagent/src/host.rs`; express child exclusions via `ToolScope::Main` plus host-injected exclusions/policy hooks, enforced by `tools/check_boundaries.py`. `ScopedBlobStore` (`blob:` allowlist) landed on `main`; the target evolves it into `ScopedHandleReader` covering both `blob:` and `entry:` handles.
- **C11 (`OperationIntent` / `OperationOutcome` write-ahead).** Moved out of `tool_call` middleware into an explicit core/runtime `OperationCommitPort` invoked at the loop/batch boundary (batch source-order intents after preflight/approval binding; per-call outcomes as each call settles).
- **C12 (Clean in-place envelope & wire fields).** `CURRENT_SCHEMA_VERSION = 2` and `PROTOCOL_VERSION = 1` are amended cleanly in place so atomic `Commit` envelopes and authoritative correlation fields are the canonical 0.1.0 format.
- **C13 (Restart `invocation_id` reuse vs creation).** Suspension resume (resolving `ConfirmationRequired` / `CredentialRequired` / `UserInput`) reuses the same logical `invocation_id` and `operation_id` with a new `attempt`. Crash continuation (`Continue work`) after closing an abandoned invocation as `Interrupted` creates a new `invocation_id` linked via `parent_invocation_id` / `root_invocation_id`.
- **C14 (No-side-effect `Resume load`, revision & admission).** Cold `Resume load` never executes tools or side effects automatically. Optional `replay-safe` idempotent retry runs only inside explicit host-triggered `Continue work` with current policy and digest re-check. `StateDelta.base_revision` and protocol `expected_revision` unify onto monotonic `CommitSeq`. Input admission follows `input.transform -> input.claim -> commit admission`.

### Unified Cross-Cutting Contracts

- **Canonical Session Log.** Atomic `Commit { commit_seq, writer_epoch, branch_id, head, record_ids, payload_hash, durability }` envelope; single-writer fencing lease; four recovery modes (`Read`, `Attach`, `Resume load`, `Continue work`); three pure projections (`Model`, `Client`, `Audit`); disposable derived indexes.
- **Protocol & Extension ABI.** `turn_id` unifies with `invocation_id`; `Snapshot` carries commit identity and pending interactions; `InteractionPending`/`InteractionResolve` require authoritative session/invocation/operation/attempt/digest fields with cross-runtime broadcast scanning removed; `model/list` carries first-class `api`, `capabilities`, and optional `pricing`; child sessions use real `child_session_id`. Extension callbacks carry explicit `AbiExecutionView` and opaque `CallLease`, sharing one `serde` decision schema across Rust, Lua, and RPC.
- **Unified Observability.** Pure metadata-only contracts in `loom-core`, aggregation/export in `loom-runtime`: canonical tracing span hierarchy (`agent.invocation` -> `agent.step` -> child spans), `ContextReport` (including `HookDispatchSummary`), `MiddlewareReport`, `ApprovalAuditEvent`, and `HookAuditRecord`.
- **Single-source ownership.** `loom-compaction` is the sole owner of shared chars-per-token and media-token constants consumed by `loom-providers`.

### Four Engineering Governance Pillars (E1–E4)

- **E1 (Hot-module pre-splits).** Split 950–1,000-line production and test files down to a 500–700-line band before landing new contracts, keeping `tools/file-size-baseline.json` empty.
- **E2 (Dependency convergence, toolchain pin, feature matrix).** Centralize recurring dependencies into root `[workspace.dependencies]`, add `rust-toolchain.toml`, and add a CI/script feature-flag matrix over `loom-runtime` and `loom-embed` (`--no-default-features`, each individual feature including `tasks`, and `--all-features`).
- **E3 (Automated contract and conformance gates).** Protocol `docs/protocol/schema.json` drift gate; hardened `tools/check_boundaries.py` (no coding tool names in harness crates, no shell/coding strings in `loom-tasks`, no duplicate token/media constants in `loom-providers`, no sandbox dependencies); shared Native/Lua/RPC extension conformance suite and `SessionStore` conformance suite in `loom-testing`; secondary-host proof matrix in `loom-secondary-host` and `loom-embed`.
- **E4 (Observability & offline evals).** Unified span tree, reports, and audit events verified deterministically in `loom-evals` plus wire-level cache simulation (`>= 90%` warm prefix hit ratio across all three providers).

### Unified Phased Roadmap (Phase 0–6)

1. **Phase 0 — Engineering Foundations.** Hot-file pre-splits, `[workspace.dependencies]`, `rust-toolchain.toml`, feature-flag matrix, `schema.json` drift gate, hardened `check_boundaries.py`.
2. **Phase 1 — Execution Context & Atomic Persistence.** `ExecutionRef`/`ExecutionFrame`/`ExecutionControl`, capability-scoped views, `StateScope`/`StateDelta`/`ExecutionEffects`, `SuspensionRequest`, `OperationCommitPort`, atomic `Commit` envelope + `CommitSeq` + `writer_epoch` fencing, `SessionStore` conformance suite, explicit recovery modes.
3. **Phase 2 — Hooks, Middleware & ABI/RPC Parity.** Five hook dispatch semantics + closed catalog (`model.attempt_*`, `task.*`) + explicit `FailOpen` exceptions + quarantine + cancellation; unified middleware slots + lightweight `MiddlewareContext` + bounded `Next` + rewrite revalidation + `MiddlewareReport`; ABI/RPC v1 clean refactor (`CallLease`, shared `serde` decisions, reload rollback).
4. **Phase 3 — Approval Suspensions & Policy Hardening.** `SuspensionRequest::ConfirmationRequired` (including `model.request` `Ask` and privileged non-tool actions), canonical `argument_digest`, parallel batch suspension aggregation, `deny > ask > allow` source precedence, symlink checks, atomic monotonic grant persistence, `loom-coding-agent` default `permission_mode = default`.
5. **Phase 4A — Model & Provider Decoupling** *(parallel with Phase 3)*. `WireApi`/`ProviderId`/composite catalog key, composable `compat` switches, extension `catalog_models` merge, `AuthProvider::apply_auth` + 401 refresh-once, single-source token/media constants, media capability gating in `loom-providers` + `MediaMiddleware` (`Artifact -> Base64`) in `loom-runtime`, stream idle timeout and error classification, capability-driven `structured_output`.
6. **Phase 4B — Tools, Skills & MCP Hardening** *(parallel with Phase 3)*. `ToolCatalog` generation linked to `ContextEpoch` under C9, MCP call binding to `(catalog_generation, server, tool, client)`, `SKILL.md` validation + body load cap, MCP credential isolation, failed `list_changed` retaining old tools, progress-reset idle timeouts, cancellation propagation.
7. **Phase 5 — Subagent Cleanup & `loom-tasks`.** Remove hardcoded coding tool names from `loom-subagent`, `ChildExecutionSpec`, real `child_session_id`, default-deny child approval/UI/input, evolve `ScopedBlobStore` to `ScopedHandleReader`, `ChildReturnEnvelope` + 6K budget, reusable delegation tools, `subagent.*` hooks, restart reconciliation; add optional `crates/loom-tasks` (five clocks, bounded head/tail buffers, `S2` `TaskNotification` + wake, re-reviewed control, `Interrupted` recovery).
8. **Phase 6 — Server Ownership, Protocol, Frontends & Final Sign-Off.** Server-level session ownership registry, clean in-place `PROTOCOL_VERSION = 1` + `docs/protocol/schema.json`, client/TUI/ACP modal queue/resync/honest capabilities, optional rebuildable indexes, unified observability export, docs sync (`docs/architecture.md`, `docs/protocol.md`, `docs/zh/`), full `loom-evals` and `python tools/check_changes.py --all`.

### Deferred / Future Track

Five capabilities are explicitly deferred outside Phases 0–6:

1. Automated approval reviewer (`auto` mode / `AutoReviewer`).
2. Advanced package ecosystem extensions (Agent Plugins 1.1 / Agent Skills / MCP config import, full semver `depends_on` solver, immutable `<id>/<version|digest>` cache + `data/<id>` directories).
3. MCP `2026-07-28` stateless protocol revision (`server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`).
4. Optional cross-provider model routing / fallback middleware outside `RetryMiddleware`.
5. Coding-agent built-in migration to `NativeExtension` across `StaticRustAdapter`.

### Subsystem Specification Index

- [Execution Context](../../implemented/architecture/2026-12-23-execution-context.md) — Phase 1, 2, 5, 6
- [Session Persistence and Recovery](../../implemented/architecture/2026-12-23-session-persistence.md) — Phase 1, 3, 5, 6
- [Context Engineering System](../../implemented/architecture/2026-12-23-context-engineering-system.md) — Phase 1, 4A, 4B, 6 (implemented; partially superseded by [Context Management and Cache Stability](../../implemented/architecture/2026-12-29-context-management-and-cache-stability.md))
- [Unified Hooks Architecture](../../implemented/architecture/2026-12-23-hooks-system.md) — Phase 2, 6
- [Middleware System](../../implemented/architecture/2026-12-23-middleware-system.md) — Phase 2, 6
- [Microkernel Extension Architecture Redesign](../../implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md) — Phase 2, 4B, 5 (ABI/host/adapters/packages landed; leases/parity/catalog-epoch proposed)
- [Approval System](../../implemented/architecture/2026-12-23-approval-system.md) — Phase 3, 5, 6
- [Model and Provider Layer](2026-12-23-model-provider-layer.md) — Phase 4A, 6
- [Tools, Skills, and MCP](../../implemented/architecture/2026-12-23-tools-skills-mcp.md) — Phase 4B
- [Subagent System](../../implemented/architecture/2026-12-23-subagent-system.md) — Phase 5, 6 (implemented; extended by [Subagent and Multi-Agent Collaboration](../../implemented/architecture/2026-12-24-subagent-and-multi-agent-collaboration.md))
- [Background Tasks](../../implemented/architecture/2026-12-23-background-tasks.md) — Phase 5, 6

## Alternatives considered

### Why not bump `PROTOCOL_VERSION`, `ABI_API_VERSION`, or `CURRENT_SCHEMA_VERSION`?

`0.1.0` is unreleased. Introducing version 2/3 envelopes alongside legacy optional-field shims would force permanent dual-code paths, weaker optional-field security validation, and extra migration matrix tests before any external consumer ships. Amending `PROTOCOL_VERSION = 1`, `ABI_API_VERSION = 1`, and `CURRENT_SCHEMA_VERSION = 2` cleanly in place (plus a minimal offline reader/converter for local pre-envelope dev logs) yields one strict canonical contract.

### Why exclude sandboxing (`loom-sandbox` / `SandboxBackend`) from `loom-harness`?

Platform sandboxes (Seatbelt, Landlock, bubblewrap, containers, VMs) carry heavy OS-specific I/O, kernel version assumptions, and privilege boundaries that vary per deployment host. Baking a partial sandbox layer into the harness risks giving hosts a false sense of OS isolation while duplicating container/runtime orchestration they already own. Keeping sandboxing strictly external around injectable seams (`ShellBackend`, `TaskBackend`, RPC runners) preserves microkernel purity and forces honest UX reporting.

### Why keep `CompactionMiddleware` in the `model_call` slot instead of removing it?

An earlier draft proposed removing `CompactionMiddleware` from `model_call` because it bypassed `RequestProjector` via a raw `next(request)` call. On `main`, `CompactionMiddleware` already emits `ModelEvent::ContextReplaced` to re-enter `RequestProjector`, closing the bypass while remaining optional and replaceable inside `Media -> Retry -> Compaction -> Budget -> Extension`. Removing it now would discard a working composable slot without solving a live defect.

### Why defer the five peripheral features instead of including them in Phases 0–6?

`AutoReviewer`, advanced package import/semver solvers, MCP `2026-07-28`, cross-provider fallback routing, and built-in coding-agent migration all layer on top of the dual substrates (Execution Context + Atomic Session Log) and the hardened hook/middleware/approval/provider contracts. Including them in Phases 0–6 would expand the critical path, blur gate ownership, and risk stabilizing higher-level UX before the lower-level security and recovery invariants land.

### Why not add a standalone `loom-telemetry` crate?

Pure metadata-only report and audit structs (`ContextReport`, `MiddlewareReport`, `ApprovalAuditEvent`, `HookAuditRecord`) are tiny zero-I/O contracts belonging in `loom-core`, and tracing/export belongs in `loom-runtime`. Adding a separate crate would introduce another dependency edge across the workspace without delivering independent optionality.

## Acceptance criteria

- All 11 subsystem specifications in `docs/` and their companion notes under `.agents/notes/` agree 100% with conflict resolutions `C1`–`C14` and global boundaries in `docs/system-optimization-plan.md`.
- Only `crates/loom-tasks` is added to the workspace (29 to 30 crates); zero `loom-sandbox` or `loom-telemetry` crates exist, and zero platform sandbox dependencies appear in harness crates.
- `PROTOCOL_VERSION = 1`, `ABI_API_VERSION = 1`, and `CURRENT_SCHEMA_VERSION = 2` carry clean required authoritative fields and atomic `Commit` envelopes with zero legacy optional-field security workarounds.
- `loom-coding-agent` defaults `permission_mode` to `default`; harness crates carry no default permission mode and no hardcoded coding tool names (`ask_user`, `enter_plan_mode`, `exit_plan_mode`).
- Engineering gates E1–E4 pass: hot modules split under 800 lines with empty baseline, `[workspace.dependencies]` centralized, `rust-toolchain.toml` present, CI feature-flag matrix and `docs/protocol/schema.json` drift gate green, Native/Lua/RPC and `SessionStore` conformance suites passing, and secondary-host enable/replace/disable proofs passing without `loom-coding-agent`.
- Final pre-merge `python tools/check_changes.py --all` passes after Phase 6, including offline wire cache simulator (`>= 90%` warm prefix hit ratio) and `loom-evals` scenarios.

## Risks

- **Cross-phase coordination overhead.** Fourteen conflict resolutions and six phases span nearly every crate in the workspace. Mitigation: strictly obey the dependency graph (Phase 0 -> 1 -> 2/4A -> 3/4B -> 5 -> 6) and gate each phase with targeted tests plus `loom-secondary-host` proofs before advancing.
- **Breaking unreleased contracts.** Dropping dual trait methods and amending `PROTOCOL_VERSION = 1` / `CURRENT_SCHEMA_VERSION = 2` in place touches tests, examples, and local dev logs simultaneously. Mitigation: land each contract break atomically with its crate consumers and keep a minimal offline converter for existing local bare-JSONL logs.
- **No built-in sandbox boundary.** External hosts that fail to wrap execution seams in OS/container isolation rely solely on policy rules and human approval. Mitigation: document and surface this boundary honestly across docs, protocol capability flags, and host UI.
- **File-size ratchet pressure during refactoring.** Adding execution identity, commit envelopes, and reports pushes hot files past 1,000 lines. Mitigation: Phase 0 pre-splits all 950+ line hot files down to 500–700 lines before Phase 1 begins.
- **Scope creep from deferred items.** Any of the five deferred items could sneak back into core phases. Mitigation: track them explicitly in Deferred / Future Track and require completion of their prerequisite phases before scheduling.
