# Agent Note: System Optimization Plan & Cross-Cutting Architecture

Status: implemented

## Problem

Eleven standalone subsystem specifications under `docs/` defined target capabilities for `loom-harness` independently. Without one cross-cutting reconciliation layer, drafts drifted on middleware slot order, `S2` vs `S3` notification budgets, `ContextEpoch` rules, `Hook` failure policies, hardcoded coding tool names in harness crates, version evolution policy, and file-size / boundary hygiene.

The authoritative cross-cutting plan lives in [docs/system-optimization-plan.md](../../../../docs/system-optimization-plan.md) and [docs/zh/system-optimization-plan.md](../../../../docs/zh/system-optimization-plan.md).

## Decision

Phases 0–6 are implemented across the workspace under one unified cross-cutting architecture anchored on **Execution Context** ([2026-12-23-execution-context.md](2026-12-23-execution-context.md)) and **Canonical Session Log** ([2026-12-23-session-persistence.md](2026-12-23-session-persistence.md)).

### Crate topology (31 crates)

The workspace contains 31 crates under `crates/`: `loom-acp`, `loom-app-client`, `loom-app-server`, `loom-artifacts`, `loom-coding-agent`, `loom-collab`, `loom-compaction`, `loom-core`, `loom-embed`, `loom-evals`, `loom-ext`, `loom-ext-host`, `loom-ext-rpc`, `loom-layout`, `loom-mcp`, `loom-packages`, `loom-policy`, `loom-protocol`, `loom-providers`, `loom-resources`, `loom-runtime`, `loom-script`, `loom-secondary-host`, `loom-session`, `loom-structured`, `loom-subagent`, `loom-tasks`, `loom-testing`, `loom-tools`, `loom-tui`, and `loom-ui-contract`.

No `loom-sandbox` or standalone `loom-telemetry` crate exists. Pure observability types live in `loom-core`, and aggregation/export live in `loom-runtime`.

Future external-extension migration boundary: optional domain/orchestration crates (`loom-tasks`, `loom-collab`, `loom-tools`, and host-specific orchestration layers) stay optional and cleanly separable so future external hosts can disable or move them out to external extensions/packages without touching `loom-core` or core runtime contracts.

### Global boundaries and confirmed rulings

- **Clean 0.1.0 contracts in place**: `PROTOCOL_VERSION = 1`, `ABI_API_VERSION = 1`, lockfile version `1`, and `CURRENT_SCHEMA_VERSION = 2` carry authoritative required fields and atomic `Commit` envelopes without legacy optional-field security shims.
- **No sandboxing in `loom-harness`**: OS/container/VM isolation stays an external host/environment responsibility around injectable seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, out-of-process RPC runners).
- **Confirmed `bypass` permission ruling**: `loom-coding-agent` defaults `permission_mode` to `default` (read-only allowed; mutating tools and shell commands prompt). `bypass` is an explicit opt-in config or CLI flag and continues enforcing `deny` rules, protected paths, and host ceilings. Harness crates define no default permission mode.
- **Cross-cutting conflict resolutions `C1`–`C14` implemented**:
  - `C1`: `model_call` order is `Media -> Retry (with optional CredentialRefresh inside Retry) -> Compaction -> Budget -> Extension`; `OutputBudget` lives strictly in `tool_call`.
  - `C2`–`C3`: `model.request` `Ask` routes through `SuspensionRequest::ConfirmationRequired`; outbound headers belong to `model.headers` with post-rewrite validation and digest checks.
  - `C4`–`C5`: persisted completion notifications live in `S2`; `MediaMiddleware` in `loom-runtime` dereferences `Artifact -> Base64` while `loom-providers` enforces capability/limit validation.
  - `C6`–`C8`: closed hook catalog, explicit `FailOpen` exceptions, and lightweight `MiddlewareContext` over Execution Context.
  - `C9`–`C10`: sticky tail-appended deferred/MCP activations preserve epochs; revocations/schema edits bump `catalog_generation`; hardcoded coding tool names are removed from `loom-subagent`.
  - `C11`–`C14`: `OperationCommitPort` write-ahead intents/outcomes, clean in-place envelope/wire fields, suspension `invocation_id` reuse vs crash continuation new `invocation_id`, and no-side-effect cold `Resume load`.
- **Single-source token constants**: `loom-compaction` owns chars-per-token and media-token constants consumed by `loom-providers`.

### Subsystem specification index

- [Execution Context](2026-12-23-execution-context.md) — Phase 1, 2, 5, 6
- [Session Persistence and Recovery](2026-12-23-session-persistence.md) — Phase 1, 3, 5, 6
- [Context Engineering System](2026-12-23-context-engineering-system.md) — Phase 1, 4A, 4B, 6 (extended by [Context Management and Cache Stability](2026-12-29-context-management-and-cache-stability.md))
- [Unified Hooks Architecture](2026-12-23-hooks-system.md) — Phase 2, 6
- [Middleware System](2026-12-23-middleware-system.md) — Phase 2, 6
- [Microkernel Extension Architecture Redesign](2026-12-21-microkernel-extension-architecture-redesign.md) — Phase 2, 4B, 5
- [Approval System](2026-12-23-approval-system.md) — Phase 3, 5, 6
- [Model and Provider Layer](2026-12-23-model-provider-layer.md) — Phase 4A, 6
- [Tools, Skills, and MCP](2026-12-23-tools-skills-mcp.md) — Phase 4B
- [Subagent System](2026-12-23-subagent-system.md) — Phase 5, 6 (extended by [Subagent and Multi-Agent Collaboration](2026-12-24-subagent-and-multi-agent-collaboration.md))
- [Background Tasks](2026-12-23-background-tasks.md) — Phase 5, 6

## Alternatives considered

- **Bump protocol/ABI/schema versions during unreleased `0.1.0`**: rejected because dual-format shims weaken security validation and add maintenance churn before external release.
- **Ship platform sandboxing inside `loom-harness`**: rejected to preserve microkernel purity and avoid misleading partial OS isolation guarantees.
- **Add a standalone `loom-telemetry` crate**: rejected because pure metadata structs belong in `loom-core` and sinks/export belong in `loom-runtime`.
- **Keep `bypass` as the coding-agent default**: rejected in favor of explicit opt-in `bypass` with `default` prompting on mutations while always enforcing `deny` rules, protected paths, and host ceilings.

## Consequences

- `.agents/notes/proposed/` reaches zero pending proposals.
- Secondary-host enable/replace/disable proofs pass across `loom-secondary-host` and `loom-embed` without `loom-coding-agent`.
- Automated boundary, file-size (<= 1000 non-comment/non-blank lines, empty baseline), agent-note, and protocol schema gates guard the cross-cutting invariants continuously.

## Deferred

Consolidated list of explicitly deferred items tracked outside Phases 0–6:

1. **Five original future-track capabilities**:
   - Automated approval reviewer (`auto` mode / `AutoReviewer`).
   - Advanced package ecosystem extensions (Agent Plugins 1.1 / Agent Skills / MCP config import, full semver `depends_on` solver, immutable `<id>/<version|digest>` cache + `data/<id>` directories).
   - MCP `2026-07-28` stateless protocol revision (`server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`).
   - Optional cross-provider model routing / fallback middleware outside `RetryMiddleware`.
   - Coding-agent built-in migration to `NativeExtension` across `StaticRustAdapter`.
2. **Additional follow-up items**:
   - `S3ContextSource` dynamic pluggable source registry.
   - Optional SQLite derived index for session search/queries.
   - `journal.rs` retention and compaction policy.
   - `custom.emit` host event emitter surface.
   - `definition_hash` canonical pinning on dynamic tool/resource definitions.
   - Standalone `ToolCatalog` crate/module extraction.
   - Full `ContextReport` diagnostic RPC endpoint.
