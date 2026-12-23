# Agent Note: Subagent System

Status: proposed

## Problem

A parent agent delegates work to isolate noisy exploration, broad searches, and parallel sidecars into bounded child contexts. On `main`, `loom-subagent` already implements part of that boundary (`ChildContextManifest`, `ScopedBlobStore`, the unified 6,000-char return budget, and deferred tool discipline), building on [Subagent Definitions and Lifecycle](../../implemented/architecture/2026-12-18-subagent-definitions-lifecycle.md). Remaining gaps leave delegation open to privilege leaks, implicit coupling, and broken recovery:

1. **No `ChildExecutionSpec` derivation contract.** Child creation does not yet separate caller-supplied task data (`ChildContextManifest`) from host-derived execution authority (`ChildExecutionSpec`). Permission snapshots omit workspace root, child approval/UI/input services lack an explicit default-deny + non-transitive grant seam, and reference host derivation still rewrites some extension scopes (`child_event_scope`) to the root session ID instead of using the child's real `session_id` with lineage fields.
2. **Hardcoded coding-agent tool names inside `loom-subagent`.** `crates/loom-subagent/src/host.rs` hardcodes `SUBAGENT_EXCLUDED_TOOLS` (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) and special-cases `exit_plan_mode`, violating microkernel domain-agnosticism and preventing secondary hosts from owning their own interactive/mode tool exclusions.
3. **Artifact-only handle scoping.** `ScopedBlobStore` enforces a `blob:` allowlist, but does not yet unify with `entry:` handles under `ScopedHandleReader` so child `context_read` calls enforce one allowlist across both `BlobStore` artifacts and `SessionStore` entries.
4. **Incomplete return, tool, and hook reuse.** Reusable delegation tools (`delegate`, `send_message`, `stop_subagent`, `list_subagents`) and lifecycle hooks (`subagent.spawned`, `subagent.ended`, `subagent.progress`) are not yet uniformly owned by `loom-subagent`. `ChildReturnEnvelope` is not enforced end-to-end across all four return paths (foreground `delegate`, background `ChildNotification`, `respond_to_coordinator`, and failure notifications).
5. **No restart reconciliation for orphan children.** Process crashes can leave persisted child records in a `running` state indefinitely, and budget reconstruction does not yet reconcile strictly from committed usage records. Parent/child linkage is not yet exposed via a first-class `ParentChildRecord` domain across session persistence and protocol.

This proposal is the companion note to [docs/subagent.md](../../../../docs/subagent.md) and aligns with [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md), [Execution Context](2026-12-23-execution-context.md), [Session Persistence](2026-12-23-session-persistence.md), [Context Engineering](2026-12-23-context-engineering-system.md), [Approval System](2026-12-23-approval-system.md), and [Hooks System](2026-12-23-hooks-system.md).

## Proposal

Complete the subagent architecture on top of what already landed on `main`, separating task handoff data from execution authority and eliminating coding-agent leaks from `loom-subagent`.

### Status vs `main`

- **Landed on `main`:** `ChildSessionMode::Fresh`, `ChildContextManifest` rendering into the first user message, `ScopedBlobStore` (`blob:` allowlist), unified 6,000-char return budget with `BlobStore` spill and error-tail preservation, `SubagentNotification` exclusion from microcompact batch eviction, and deferred tool non-auto-activation.
- **Target contract (this proposal):** `ChildExecutionSpec`, removal of hardcoded coding tool names in `crates/loom-subagent/src/host.rs`, evolution from `ScopedBlobStore` to `ScopedHandleReader` (`blob:` + `entry:`), default-deny child approval/UI/input with non-transitive grants, real `child_session_id` everywhere, first-class `ParentChildRecord`, reusable delegation tools, `ChildReturnEnvelope` across all four paths, `subagent.*` `Notify` hooks, and restart reconciliation with committed-usage budget reconstruction.

### Target Contracts

- **Two separate specs.** `ChildContextManifest` carries caller/model task data (`task_brief`, `context_refs`, `constraints`, `completion_criteria`, `return_contract`, optional narrowing `context_budget`/`return_budget`). `ChildExecutionSpec` is built by host derivation policy using four verbs — **Inherit** (trace/root lineage, shared monotonic `RolloutBudget`), **Reset** (fresh `child_session_id`, transcript, session/invocation/operation state, host metadata), **Narrow** (permissions, tool ceilings, deadlines, run limits, context budgets), and **Grant** (explicitly allowed handles, app/user reads, memory, credential leases, child-scoped approval/UI/input brokers). Task data never becomes authority.
- **Remove hardcoded coding tool names (`C10`).** Delete `SUBAGENT_EXCLUDED_TOOLS` (`ask_user`, `enter_plan_mode`, `exit_plan_mode`) and `exit_plan_mode` special cases from `crates/loom-subagent/src/host.rs`. Express exclusions through `ToolScope::Main` on tool specs plus host-injected `excluded_tools` / policy hooks, enforced by `tools/check_boundaries.py`.
- **Evolve `ScopedBlobStore` to `ScopedHandleReader` (`C10`).** Enforce the non-transitive allowlist (`context_refs` plus child-created handles) across both `blob:<sha256>` and `entry:<entry_id>` handles so neither `context_read` nor general artifact facades can bypass the grant.
- **Real `child_session_id` and `ParentChildRecord`.** Remove root-session `child_event_scope` rewriting. Every tool, hook, middleware, header hook, job, event, notification, and persisted entry carries the child's real `child_session_id`; correlation lives in lineage fields (`parent_session_id`, `root_session_id`, `depth`, optional validated `agent_path`). Persist a first-class `ParentChildRecord` in the canonical session log (`loom-session`), and expose it cleanly under `PROTOCOL_VERSION = 1` (`C12`) via `SessionListEntry.relationship` and generic activity metadata without adding subagent-only RPC methods.
- **Default-deny child services with non-transitive grants.** Children receive no approval, UI, user-input, or ambient credential services unless explicitly granted a child-scoped broker. Grants never cascade to grandchildren. An `Ask` in a child without a granted broker resolves as a structured denial with reason (never a hang or opaque error). Permission snapshots always include workspace root; `ask` stays `ask`, plan mode propagates, and definition `permission_mode` may only narrow.
- **Unified `ChildReturnEnvelope` and `S2` notification delivery (`C4`).** All four return paths (foreground `delegate`, background `ChildNotification`, `respond_to_coordinator`, and failure notifications) render `ChildReturnEnvelope` within the unified 6,000-char return budget (spilling overflow to `BlobStore`, keeping trailing error root cause, and marking output as untrusted provenance). Persisted `SubagentNotification` entries live strictly in `S2` (never charged against the 600-token `S3` external sub-budget) and never advance parent microcompact batch eviction windows.
- **Reusable delegation tools and lifecycle.** `loom-subagent` owns parameterized `delegate`, `send_message` (queue-by-default with explicit `steer`), `stop_subagent` (recursive descendant cancellation), `list_subagents`, and non-removable `respond_to_coordinator` (injected last). Every exit path invokes `finalize_child` exactly once outside registry locks before permits release or notifications emit. Child extension scopes use `subagent_default` policy (child-scoped jobs cancelled on drop/reload; bus publish denied unless relayed).
- **Lifecycle hooks.** Emit `Notify` points `subagent.spawned`, `subagent.ended`, and `subagent.progress` carrying the real `child_session_id`, definition, depth, and outcome. Handler errors are recorded and swallowed.
- **Restart reconciliation.** On `Resume load`, reconcile orphan `running` child records to `Interrupted` (without auto-spawning or running side effects) and reconstruct shared `RolloutBudget` usage strictly from committed usage entries. Residency eviction remains host-owned rather than built into `loom-subagent`.
- **Disable switch.** Disabling subagents loads no delegation tools, hooks, or runtime; turns continue normally.

## Alternatives considered

### Why `ChildSessionMode::Fresh` only instead of adding a `Fork` mode?

An implicit transcript fork copies stale plans, noisy tool output, and parent-only instructions into the child, making effective context depend on implicit history instead of an auditable manifest. A fork only reuses the parent's prompt cache when model, system prompt, tool schemas, and history are byte-identical — which fails as soon as a capability-reducing definition changes prompt, model, or tools. Fresh isolation with explicit `context_refs` keeps authority auditable and preserves sibling/resume cache reuse by placing `ChildContextManifest` in the first user message rather than the system prompt.

### Why remove hardcoded coding tool names instead of keeping `SUBAGENT_EXCLUDED_TOOLS`?

Hardcoding `ask_user`, `enter_plan_mode`, and `exit_plan_mode` inside `crates/loom-subagent/src/host.rs` leaks `loom-coding-agent` concepts into a harness crate. Any secondary host with different interactive or mode tools gets zero protection from those names, while coding-agent assumptions become permanent harness invariants. Using `ToolScope::Main` plus host-injected `excluded_tools` and policy hooks expresses the same restriction generically and is checkable by `tools/check_boundaries.py`.

### Why use `Notify` hooks instead of an `Around` middleware point for delegation?

A subagent run is an independent child session lifecycle, not a single in-process function call that can be safely retried or wrapped in an onion chain. Putting delegation behind an `Around` middleware would invite smuggling child authority across layers and duplicate lifecycle handling. `before_tool_call`/policy preflight gates spawning, `subagent.*` `Notify` hooks observe lifecycle transitions, and `ChildReturnEnvelope` bounds outputs.

### Why require `ChildContextManifest` instead of prompt-only delegation?

Missing objectives, constraints, and completion criteria are the primary failure mode of multi-agent delegation. Requiring a manifest (with a minimal constructor in `delegate` when optional fields are omitted) ensures every child receives an explicit brief while preserving a stable cacheable system prompt.

### Why one tree-wide `RolloutBudget` instead of independent per-child budgets?

Per-child budgets let a parent or recursive tree multiply total token spend unchecked. One shared monotonic `RolloutBudget` (weighted tokens, compaction charged, exhaustion non-retryable, never cancelling siblings) bounds total delegation cost while allowing `ChildContextManifest.context_budget` to narrow individual children further.

### Why default-deny child approval/UI/input services instead of inheriting the parent's broker?

Unattended or parallel children sharing the parent's interactive broker can stall behind prompts, confuse users with unattributed dialogs, or escalate privileges. Default-deny with explicit, non-transitive child-scoped broker grants keeps unattended runs predictable (structured denial with reason) while allowing hosts that want interactive children to opt in explicitly.

## Acceptance criteria

- `ChildExecutionSpec` enforces Inherit/Reset/Narrow/Grant rules; `ChildContextManifest` task data can never widen policy, tool ceilings, budgets, or handle access.
- `crates/loom-subagent/src/host.rs` contains zero hardcoded coding-agent tool names (`ask_user`, `enter_plan_mode`, `exit_plan_mode`); `tools/check_boundaries.py` blocks reintroduction.
- `ScopedHandleReader` rejects unauthorized parent `blob:` and `entry:` handles while allowing `context_refs` and child-created handles; grandchild grants are non-transitive.
- Every child tool call, hook, middleware, header hook, job, event, notification, and persisted record carries the real `child_session_id`; root-session `child_event_scope` rewriting is removed.
- First-class `ParentChildRecord` persists in `loom-session`; `Resume load` reconciles orphan `running` children to `Interrupted` without auto-spawning and reconstructs `RolloutBudget` from committed usage records.
- Default-deny child approval/UI/input resolves brokerless `Ask` as a structured denial with reason; explicit child-scoped broker grants work and do not cascade to grandchildren; child permission snapshots always include workspace root.
- All four return paths enforce `ChildReturnEnvelope` and the unified 6,000-char return budget with `BlobStore` spill, error-tail preservation, and untrusted provenance; `SubagentNotification` stays in `S2` and never advances microcompact batch eviction.
- Reusable delegation tools (`delegate`, `send_message` queue-by-default + explicit `steer`, `stop_subagent`, `list_subagents`) and non-removable `respond_to_coordinator` live in `loom-subagent`; `finalize_child` runs exactly once on every exit path.
- `subagent.spawned`, `subagent.ended`, and `subagent.progress` emit as `Notify` hooks with error isolation; disabling subagents registers no tools, hooks, or runtime.
- `loom-secondary-host` and `loom-embed` prove enable, replace, and disable of delegation, launcher, runner, spawner, definitions, and exclusions without `loom-coding-agent`.

## Risks

- **Fresh-child cold-cache cost.** Fresh isolation cannot reuse the parent's prompt cache prefix, paying cold-start input tokens on every distinct spawn. Mitigation: keep task briefs in the first user message so siblings with the same definition share a prefix and resumed children warm their own cache.
- **Migration from hardcoded exclusions.** Removing `SUBAGENT_EXCLUDED_TOOLS` requires `loom-coding-agent` and any secondary host to declare `ToolScope::Main` or pass `excluded_tools` explicitly. Mitigation: ship failing regression tests verifying interactive/mode tools are excluded via `ToolScope::Main` and host config before deleting the hardcoded list.
- **File-size ratchet pressure.** `crates/loom-subagent/src/runtime.rs` (997 lines) and test files `background.rs` (999) / `lifecycle_races.rs` (996) sit at the 1,000-line limit. Mitigation: split them into cohesive submodules during Phase 0 before landing Phase 5 changes.
- **Parallel workspace write conflicts.** Shared-workspace children observe each other's filesystem mutations. Mitigation: keep workspace/worktree mechanics out of harness crates (coding hosts supply per-child worktrees via workspace root overrides) and instruct models to prefer disjoint write sets.
- **Wake bursts from background completions.** Many background children completing together could flood the parent with wake turns. Mitigation: persist-then-wake with owner binding, reserved slots, and a bounded consecutive wake-turn cap (default 8).
- **Orphaned child jobs on crash.** Crash recovery must close `running` children and clean child-scoped jobs without duplicating spawns or losing committed usage. Mitigation: test simulated crashes between launch, execution, usage commit, and notification persistence.
