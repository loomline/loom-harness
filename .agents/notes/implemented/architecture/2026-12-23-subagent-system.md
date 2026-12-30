# Agent Note: Subagent System

Status: implemented

## Problem

A parent agent delegates work to isolate noisy exploration, broad searches, and parallel sidecars into bounded child contexts. Before this architecture landed, building on [Subagent Definitions and Lifecycle](2026-12-18-subagent-definitions-lifecycle.md), delegation had concrete privilege-leak, coupling, and recovery gaps:

1. **Task data vs. execution authority coupling.** Caller-supplied task data (`ChildContextManifest`) was not separated from host-derived execution authority (`ChildExecutionSpec`), permission snapshots omitted workspace root, and child extension scopes rewrote `child_event_scope` to the root session ID instead of carrying the child's real `session_id` with lineage fields.
2. **Hardcoded coding-agent tool names inside `loom-subagent`.** `crates/loom-subagent/src/host.rs` previously hardcoded `SUBAGENT_EXCLUDED_TOOLS` (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) and special-cased `exit_plan_mode`, leaking coding-agent concepts into a harness crate.
3. **Artifact-only handle scoping.** `ScopedBlobStore` enforced a `blob:` allowlist but did not unify with `entry:` handles under `ScopedHandleReader`.
4. **Incomplete return, tool, and hook reuse.** Delegation tools and lifecycle hooks (`subagent.spawned`, `subagent.ended`, `subagent.progress`) were not uniformly owned by `loom-subagent`, and `ChildReturnEnvelope` was not enforced across every return path.
5. **No restart reconciliation for orphan children.** Process crashes could leave persisted child records in a `running` state indefinitely without reconciling them to `Interrupted` or reconstructing shared `RolloutBudget` usage from committed usage records.

This note is the companion to [docs/subagent.md](../../../../docs/subagent.md) and aligns with [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md), [Execution Context](../../proposed/architecture/2026-12-23-execution-context.md), [Session Persistence](../../proposed/architecture/2026-12-23-session-persistence.md), [Context Engineering](2026-12-23-context-engineering-system.md), [Approval System](../../proposed/architecture/2026-12-23-approval-system.md), and [Hooks System](../../proposed/architecture/2026-12-23-hooks-system.md).

> **Supersession / continuation**: [Subagent and Multi-Agent Collaboration](2026-12-24-subagent-and-multi-agent-collaboration.md) builds on and partially supersedes this note — notably retiring `respond_to_coordinator` in favor of unified `send_message`, expanding `SubagentDefinition` Markdown + YAML discovery and lifecycle states (`idle`, `paused`, `killed`), adding approval bubbling, and introducing `loom-collab` and Lua workflow orchestration.

## Decision

`loom-subagent` separates task handoff data from execution authority, eliminates hardcoded coding-agent tool names from harness crates, unifies handle scoping, and enforces bounded returns and crash reconciliation:

- **Two separate specs.** `ChildContextManifest` carries caller/model task data (`task_brief`, `context_refs`, `constraints`, `completion_criteria`, `return_contract`, optional narrowing `context_budget`/`return_budget`). `ChildExecutionSpec` models host-derived authority using four verbs — **Inherit** (trace/root lineage, shared monotonic `RolloutBudget`), **Reset** (fresh `child_session_id`, transcript, session/invocation/operation state, host metadata), **Narrow** (permissions, tool ceilings, deadlines, run limits, context budgets), and **Grant** (explicitly allowed handles, app/user reads, memory, credential leases, child-scoped approval/UI/input brokers). Task data never becomes authority. (Full end-to-end threading of `ChildExecutionSpec` into `ChildAgentRunner` is tracked under `## Deferred`.)
- **No hardcoded coding tool names (`C10`).** `SUBAGENT_EXCLUDED_TOOLS` (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) and `exit_plan_mode` special cases were removed from `crates/loom-subagent/src/host.rs`. Exclusions are expressed generically through `ToolScope::Main` on tool specs plus host-injected `excluded_tools` / policy hooks, enforced by `tools/check_boundaries.py`.
- **`ScopedHandleReader` (`C10`).** Alongside `ScopedBlobStore`, `ScopedHandleReader` enforces the non-transitive allowlist (`context_refs` plus child-created handles) across both `blob:<sha256>` and `entry:<entry_id>` handles so neither `context_read` nor artifact facades can bypass the grant.
- **Real `child_session_id` and `ParentChildRecord`.** Every tool, hook, middleware, header hook, job, event, notification, and persisted entry carries the child's real `child_session_id`; correlation lives in lineage fields (`parent_session_id`, `root_session_id`, `depth`, optional validated `agent_path`). `ParentChildRecord` **intentionally persists via `EntryKind::Custom { namespace: Some("subagent"), .. }`** rather than a dedicated `loom-session` variant, keeping `loom-session` domain-agnostic so subagent orchestration can be migrated to an external/optional crate in the future without changing the canonical session schema. Protocol exposure stays under `PROTOCOL_VERSION = 1` (`C12`) via generic session relationship and activity descriptors.
- **Default-deny child services with non-transitive grants.** Children receive no approval, UI, user-input, or ambient credential services unless explicitly granted a child-scoped broker. Grants never cascade to grandchildren. Brokerless `Ask` resolves as a structured denial with reason. Permission snapshots include workspace root; `ask` stays `ask`, plan mode propagates, and definition `permission_mode` may only narrow.
- **Unified `ChildReturnEnvelope` and `S2` notification delivery (`C4`).** Foreground `delegate`, background `ChildNotification`, and failure notifications render `ChildReturnEnvelope` within the unified 6,000-char return budget (spilling overflow to `BlobStore`, keeping trailing error root cause, and marking output as untrusted provenance). Persisted `SubagentNotification` entries live strictly in `S2` (never charged against the 600-token `S3` external sub-budget) and never advance parent microcompact batch eviction windows.
- **Reusable delegation tools and lifecycle.** `loom-subagent` owns parameterized `delegate`, `send_message` (which replaced the retired `respond_to_coordinator` per [2026-12-24-subagent-and-multi-agent-collaboration.md](2026-12-24-subagent-and-multi-agent-collaboration.md)), `stop_subagent`, `list_subagents`, and `define_subagent`. Every exit path invokes `finalize_child` exactly once outside registry locks before permits release or notifications emit. Child extension scopes use `subagent_default` policy (child-scoped jobs cancelled on drop/reload; bus publish denied unless relayed).
- **Lifecycle hooks.** `subagent.spawned`, `subagent.ended`, and `subagent.progress` emit as `Notify` hooks carrying the real `child_session_id`, definition, depth, and outcome; handler errors are recorded and swallowed.
- **Restart reconciliation.** On `Resume load`, orphan `running` child records reconcile to `Interrupted` (without auto-spawning or running side effects) and shared `RolloutBudget` usage reconstructs from committed usage entries. Residency eviction remains host-owned.
- **Disable switch.** Disabling subagents loads no delegation tools, hooks, or runtime; turns continue normally.

## Alternatives considered

### Why `ChildSessionMode::Fresh` only instead of adding a `Fork` mode?

An implicit transcript fork copies stale plans, noisy tool output, and parent-only instructions into the child, making effective context depend on implicit history instead of an auditable manifest. A fork only reuses the parent's prompt cache when model, system prompt, tool schemas, and history are byte-identical — which fails as soon as a capability-reducing definition changes prompt, model, or tools. Fresh isolation with explicit `context_refs` keeps authority auditable and preserves sibling/resume cache reuse by placing `ChildContextManifest` in the first user message rather than the system prompt.

### Why remove hardcoded coding tool names instead of keeping `SUBAGENT_EXCLUDED_TOOLS`?

Hardcoding `ask_user`, `enter_plan_mode`, and `exit_plan_mode` inside `crates/loom-subagent/src/host.rs` leaked `loom-coding-agent` concepts into a harness crate. Any secondary host with different interactive or mode tools gets zero protection from those names, while coding-agent assumptions become permanent harness invariants. Using `ToolScope::Main` plus host-injected `excluded_tools` and policy hooks expresses the same restriction generically and is checkable by `tools/check_boundaries.py`.

### Why use `Notify` hooks instead of an `Around` middleware point for delegation?

A subagent run is an independent child session lifecycle, not a single in-process function call that can be safely retried or wrapped in an onion chain. Putting delegation behind an `Around` middleware would invite smuggling child authority across layers and duplicate lifecycle handling. `before_tool_call`/policy preflight gates spawning, `subagent.*` `Notify` hooks observe lifecycle transitions, and `ChildReturnEnvelope` bounds outputs.

### Why require `ChildContextManifest` instead of prompt-only delegation?

Missing objectives, constraints, and completion criteria are the primary failure mode of multi-agent delegation. Requiring a manifest (with a minimal constructor in `delegate` when optional fields are omitted) ensures every child receives an explicit brief while preserving a stable cacheable system prompt.

### Why one tree-wide `RolloutBudget` instead of independent per-child budgets?

Per-child budgets let a parent or recursive tree multiply total token spend unchecked. One shared monotonic `RolloutBudget` (weighted tokens, compaction charged, exhaustion non-retryable, never cancelling siblings) bounds total delegation cost while allowing `ChildContextManifest.context_budget` to narrow individual children further.

### Why default-deny child approval/UI/input services instead of inheriting the parent's broker?

Unattended or parallel children sharing the parent's interactive broker can stall behind prompts, confuse users with unattributed dialogs, or escalate privileges. Default-deny with explicit, non-transitive child-scoped broker grants keeps unattended runs predictable (structured denial with reason) while allowing hosts that want interactive children to opt in explicitly.

### Why persist `ParentChildRecord` via `EntryKind::Custom { namespace: Some("subagent"), .. }` instead of a dedicated `loom-session` variant?

Adding a subagent-specific variant to `loom-session` would couple the canonical session log schema to delegation concepts. Persisting under `EntryKind::Custom { namespace: Some("subagent"), .. }` keeps `loom-session` domain-agnostic and preserves the option to move subagent orchestration out of core harness crates later.

## Consequences

- **Domain-agnostic delegation boundary**: `loom-subagent` contains zero coding-agent tool names, `loom-session` contains no subagent-specific entry variants, and secondary hosts can enable, replace, or disable delegation without `loom-coding-agent`.
- **Fresh-child cold-cache cost**: Fresh isolation cannot reuse the parent's prompt cache prefix, paying cold-start input tokens on each distinct spawn; keeping task briefs in the first user message allows sibling reuse with identical definitions and warm resume caches.
- **Host-declared exclusions**: Removing `SUBAGENT_EXCLUDED_TOOLS` shifts responsibility to `loom-coding-agent` and secondary hosts to mark interactive/mode tools `ToolScope::Main` or pass `excluded_tools`.
- **Parallel workspace write conflicts**: Shared-workspace children observe each other's filesystem mutations; worktree mechanics remain host-owned rather than inside harness crates.
- **Wake burst bounding**: Persist-then-wake with owner binding, reserved slots, and a bounded consecutive wake-turn cap prevents background completion storms from flooding the parent.

## Deferred

- **End-to-end `ChildExecutionSpec` threading into `ChildAgentRunner`**: `ChildExecutionSpec` is defined and used at derivation/contract tests, while full end-to-end threading through `ChildAgentRunner` remains deferred.

## Verification

- `crates/loom-subagent/tests/` (`parent_child.rs`, `context_manifest.rs`, `context_manifest_attenuation.rs`, `execution_isolation.rs`) and `crates/loom-secondary-host/tests/subagent_delegation.rs` verify `ParentChildRecord`, `ChildContextManifest` attenuation, `ChildExecutionSpec` narrowing, `ScopedHandleReader` allowlists, unified 6,000-char return budgets, restart reconciliation, and secondary-host disable/replace behavior without `loom-coding-agent`.
- `tools/check_boundaries.py` enforces zero hardcoded coding-agent tool names in `crates/loom-subagent/`.
