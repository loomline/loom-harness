# Agent Note: Subagent and Multi-Agent Collaboration

Status: implemented

## Problem

`loom-harness` previously had foundational delegation contracts in `loom-subagent` (`ChildExecutionSpec`, `ChildContextManifest`, `ChildReturnEnvelope`, `RolloutBudget`, `SubagentRuntime`, reusable delegation tools, and restart reconciliation), as documented in [Subagent Definitions and Lifecycle](2026-12-18-subagent-definitions-lifecycle.md) and [Subagent System](../../proposed/architecture/2026-12-23-subagent-system.md). This note extends and partially supersedes those contracts to deliver full harness-level subagent definitions, interactive multi-turn child lifecycles, approval bubbling, collaboration primitives, Lua workflow orchestration, and bundled orchestrators (`Swarm`, `Boost`, `Teamwork`) in `loom-coding-agent`.

Gaps that previously blocked full multi-agent collaboration:

1. **Fragmented definitions and discovery.** Subagents were configured via TOML `[subagents.<name>]` and `.json`/`.toml` package files rather than a unified Markdown + YAML frontmatter `SubagentDefinition` with `agents.json` manifests, ancestor discovery, dependency declarations, `mainAgent` selection, session-local `define_subagent`, and CLI/UI management.
2. **Non-interactive, shallow child execution.** Children were capped at `max_depth = 1` by default (raising `max_depth` under the old foreground semaphore deadlocked), could not transition to a context-preserving `idle` state or `quota_paused` state, could not switch models mid-run, could not be messaged interactively from clients without split-brain session ownership, and could not bubble approvals to the parent UI or `loom-acp`.
3. **Missing collaboration and workflow primitives.** There was no durable multi-agent shared board, no generic timer/watchdog service for silent-swarm monitoring, no named milestone artifact index, no orchestrator successor handoff, and no non-blocking Lua workflow engine (`parallel()`/`pipeline()`). Existing `LuaRuntimeAdapter` VMs enforce a 30-second synchronous callback timeout and cannot run 30-minute concurrent subagents without deadlocking.
4. **Orchestrator coupling risk.** Building `Swarm`, `Boost`, or `Teamwork` directly into harness crates would violate microkernel boundaries, while putting Lua workflows into `loom-subagent` or `loom-runtime` would create a Cargo dependency cycle (`loom-script` already depends on `loom-subagent`, and `loom-runtime` cannot depend on `loom-script`).

## Decision

The shipped public subagent and collaboration stack follows a clean `SubagentDefinition` registry -> resolver -> `ChildExecutionSpec` -> `ChildAgentFactory` -> `SubagentRuntime` pipeline without legacy compatibility shims, preserving strict harness layering and secondary-host composability across 10 delivered slices.

### 1. Placement Gate and Crate Layering

| Layer / Crate | Owned Capabilities | Secondary-Host Enable / Replace / Disable |
| --- | --- | --- |
| `loom-core` | `ErrorKind::QuotaExhausted` (`default_retryable() => false`); turn-boundary `ModelSwitchSlot` seam for `AgentLoop`. No subagent, board, or coding-agent types. | Always minimal; providers classify quota errors uniformly. |
| `loom-providers` | Classifies HTTP 402 and explicit quota codes (`insufficient_quota`, `quota_exceeded`, `billing_hard_limit`, `credit_balance_too_low`, Anthropic credit HTTP 400) as `ErrorKind::QuotaExhausted`, taking precedence over `Retry-After`. Keeps `RolloutBudget` local exhaustion distinct. | Host chooses providers; retry behavior stays in `RetryMiddleware`. |
| `loom-subagent` | `SubagentDefinition` schema, Markdown + YAML parser, host-parameterized discovery/manifest/override engine, `ChildExecutionSpec`, `ChildAgentFactory`, unified `SubagentRuntime` (foreground + background), `before_spawn`/`before_resume` hooks, `ChildReturnEnvelope`, delegation tools (`delegate`, `send_message`, `stop_subagent`, `list_subagents`, `define_subagent`), and language-agnostic `WorkflowExecutor` trait. No `loom-mcp`, `loom-packages`, `loom-runtime`, `loom-script`, or `git` dependencies. | Secondary hosts enable, replace factory/discovery/workspace traits, or disable completely. |
| `loom-collab` *(optional crate)* | `BoardStore` trait + file-backed per-scope board store (`<state_dir>/boards/<board_id>.jsonl`), `@name`/`@group`/`@all` parsing, member read cursors, wake triggers, search/filter/adjacency thread queries, generic approval-gate helper, named milestone/progress artifact index over `BlobStore`, and orchestrator successor-handoff descriptor. | Optional crate parallel to `loom-tasks`; single-agent hosts omit it entirely. |
| `loom-ext` & `loom-ext-host` | `AbiManifest.workflows`, `.md` subagent entries, `subagent.*` and `board.*` lifecycle events, `ServiceHandler` contracts for `subagent`, `board`, `timer` (`LazyTimerService`, generation/session-scoped lazy Tokio timer), `artifacts` (named milestones), and `session_control.handoff`. | Capability-gated on `ScopedServiceRouter`; zero OS threads when unused. |
| `loom-script` | Ephemeral `LuaWorkflowRunner` (separate from `LuaRuntimeAdapter`), lazy `workflows/*.lua` and `workflows.json` discovery, `parallel(specs, opts)` and `pipeline(stages, opts)` bindings backed by host `WorkflowExecutor`. | Feature-gated behind `scripting`. |
| `loom-packages` | Parses Markdown + YAML subagent definitions (`.md`) and `workflows` entries in package manifests. | Optional package subsystem. |
| `loom-runtime` & `loom-embed` | Host wiring for `SubagentRuntime`, `loom-collab` services (behind `collab`), `McpManager` snapshot inheritance + per-agent MCP spawning (behind `mcp`), `before_spawn`/`before_resume` extension bridges, and optional `EmbeddingBuilder::with_subagent_runtime` / `with_collab`. | Feature-gated; secondary hosts wire via public builders and traits. |
| `loom-protocol` & `loom-app-server` & `loom-app-client` & `loom-acp` | Single-owner interactive child sessions in `SessionOwnershipRegistry`; `SubsessionDescriptor`, `SessionListParams.parent_session_id`, live runtime list decoration, generic `SessionStatus::Paused { reason }`, `Killed` write-gating (`-32003 INVALID_STATE`), `SessionCreateParams`/`SessionForkParams` optional `profile`, generic trigger/mention descriptors, `CommandActionKind` additions, capability-gated typed board & artifact RPCs, approval bubbling (`PendingInteraction` + `loom-acp` parent-prompt forwarding). | Single-agent hosts disable collab capabilities in `initialize`; ACP opts into parent-prompt bubbling or keeps broker disabled. |
| `loom-tui` | Status capsules, conversation cards, live/finished subsession directory, state-driven `read_only` interactive child tabs, read-only side panel with one-key promote to tab, non-blocking child approval badge + quick-jump/approve, generic `/agents` action modal, unified `@` typed-Atom completion, Fullscreen-only selection quoting, capability-gated board (search/filter/follow/New divider/adjacency thread view) and artifact views. Zero hardcoded coding-agent or orchestrator names. | Pure protocol client over `loom-protocol`/`loom-app-client`. |
| `loom-coding-agent` | Default-enabled `scripting` feature; path policy (`.agents/agents/`, repo-root walk, `AGENTS.md` mapping for `inject_context_files`), git worktree isolation + conflict-safe merge-back, built-in definitions (`general-purpose`, `research`, `self`), `loom agents` CLI, consolidated delegation tools + restart reconciliation, and bundled orchestrator packages (`loom-boost`, `loom-swarm`, `loom-teamwork`) enabled by default and individually disableable. | Reference CLI host only; zero assumptions leaked to harness crates. |

### 2. Definition System (`SubagentDefinition`)

- **Format and fields.** Markdown body (system prompt) + YAML frontmatter supporting `name`, `description`, `model`, `thoughtLevel`, `tools`, `disallowedTools`, `readOnly`, `permissionMode`, `maxTurns`, `timeoutMs`, `background`, `injectContextFiles` (coding-agent alias: `injectAgentsMd`), `mcpServers`, `returnBudget`, `enabled`, `color` (theme semantic token), `excludeDefaultComponents`, `mainAgent`, `subagent`, and `dependencies` (`skills`, `plugins`, `rules`, `agents`, `hooks`).
- **Naming and validation.** Lowercase `[a-z0-9-]{3,50}` (safe on case-insensitive filesystems and aligned with `loom-resources`). Unknown frontmatter fields are ignored with a diagnostic; invalid known fields fail closed for that definition without blocking the session.
- **Discovery and precedence.** Host supplies workspace discovery roots (coding-agent: `.agents/agents/<name>.md` and `<name>/agent.md`, walking ancestors to repo root one level per ancestor), global `<config_dir>/agents/`, `agents.json` manifest (`entries`, `inherits`, `exclude`, `include_only`, no wildcards, plus sanitized `{user}` expansion for `personal_customization_dir`), and enabled plugin/package `agents/`. Precedence: repo-root `personal_customization_dir` > workspace (including manifest) > personal global > plugin > built-in. Workspace definitions require `trust_project`.
- **Dependency security boundaries.**
  - `skills` and `agents`: named references or confined relative / `//` repo-root paths (rejecting symlinks outside root).
  - `rules`: plain-text rule fragments loaded via confined relative / `//` paths.
  - `plugins` and `hooks`: references to installed, lockfile-verified package/extension IDs only.
  - `/` absolute paths are permitted only in personal global and `personal_customization_dir` definitions and rejected in workspace definitions.
- **Prompt, tool, MCP, and override semantics.**
  - Body appends after the harness base system prompt; `excludeDefaultComponents = true` keeps only the body and explicit tools, suppresses `ContextPromptHook` boilerplate re-injection, and never disables harness safety floors.
  - Omitted `tools` inherits active/deferred tools including MCP; explicit `tools` matches exact names and `mcp__<server>__<tool>` against original `(server_name, remote_name)` metadata; `disallowedTools` takes precedence; `readOnly` filters by `read_only_hint` (untrusted MCP tools without `trust_annotations` are excluded).
  - **MCP inheritance under `OnDemand`:** Children inherit the parent's configured and enabled MCP server snapshot at session start. Per-agent `mcpServers` inline configs require `trust_project` when project-sourced, enforce `loom-mcp::validate_project_override`, fail closed on spawn if missing/invalid, disconnect on child `idle`, and destroy on `killed`.
  - **Overrides and monotonicity:** Built-in and plugin definitions are read-only; user preferences live in config overrides. User-layer `enabled = false` is monotonic and cannot be re-enabled by project overrides or `agents.json`.
  - **Built-ins and `define_subagent`:** Coding-agent provides `general-purpose`, `research` (read-only, `inject_context_files = false`), and `self` (clones immediate parent's narrowed prompt/model/thinking/tools minus `ToolScope::Main`, with a `Fresh` transcript). No implicit `default` definition; `delegate` requires explicit `subagent`. Session-temporary `define_subagent` is immutable, non-persisted, capability-narrowing only, and forbids `mcpServers`, `dependencies`, `excludeDefaultComponents = true`, and shadowing existing definitions.
  - **Reload and CLI:** Changes apply on new session or `/reload` while running children remain pinned. `loom agents list|show|validate|enable|disable` and `/agents` display source, overrides, ignore diagnostics, and token estimates. `mainAgent: true` definitions are selectable via `profile` on root session create/fork.

### 3. Unified Runtime, Concurrency, Messaging, and Lifecycle

- **States and phases.** Lifecycle states: `running`, `idle` (retains context, auto-wakes on authorized message/user input), `paused` (`pause_reason = "quota_exhausted"` on `ErrorKind::QuotaExhausted`, no auto-retry, wakes only on new post/model switch/user message), error terminals (`failed`, `timed_out`, `interrupted` — resumable by direct parent or user until killed), and `killed` (permanent, non-wakeable, read-only transcript, worktree cleaned up). Descriptors expose `phase`: `starting | running | returning | finished`.
- **Deadlock-free nesting (`max_depth = 10`, `max_concurrent = 4`).** Foreground and background children share one unified registry and FIFO `tokio::sync::Semaphore`. When a running child blocks awaiting a foreground `delegate` call, it yields its concurrency permit before awaiting and re-acquires a permit upon return.
- **Messaging vs resume and confused-deputy defense.**
  - Lifecycle control (`resume` from error/cold state, `stop_subagent`, `model switch`) is restricted to the direct parent and user UI.
  - `send_message` replaces `respond_to_coordinator` (`max_depth` strips only `delegate`, never `send_message`). Default messaging allows direct parent <-> child; peer/cross-layer messaging requires explicit authorization and enforces capability dominance. Unknown or cross-tree targets fail closed.
- **Stopping, killing, and worktree lifecycle.** `stop_subagent` supports `mode = "kill" | "interrupt"` (default `"kill"`). `branch` worktrees stay alive across `idle` and error states and are diffed/removed on permanent `killed`; in `loom-coding-agent`, active owned child worktree paths are exempted from `.loom/**` protection for the owning parent while concurrent parent writes are blocked whenever the child is `running`.
- **Mid-run model switching.** `ModelSwitchSlot` applies switches immediately on `idle`/`paused` (recording `EntryKind::ModelChange`, refreshing `MediaMiddleware`/`CompactionMiddleware`, and waking `quota_paused`) and at the next turn boundary when `running`.
- **Approval bubbling.** Opt-in via `ChildServiceGrants::with_approval_broker`. Child brokers bind to real `child_session_id`, always clean up pending approvals on exit via `ChildApprovalCleanupHook`, and clamp `approved_always` so persistent parent/global `config.toml` is never widened. `loom-acp` forwards child `InteractionPending` events into the parent ACP prompt and resolves against `child_session_id`.
- **Hooks and budgets.** `before_spawn` (allow/deny/narrowing-patch, fail-closed) and `before_resume` (allow/deny) live in `loom-subagent` and bridge via `loom-ext`. Lifecycle `Notify` hooks (`subagent.spawned`, `subagent.progress`, `subagent.ended`) swallow handler errors. Defaults: `timeout_ms = 1_800_000` (30 min; `0` disables), `max_turns = 20`, `max_background = 64`, `return_budget = 6000`, `RolloutBudget` disabled by default.

### 4. Protocol, App-Server, and TUI

- **Single-owner interactive child sessions.** Each `child_session_id` has one child-aware owner in `SessionOwnershipRegistry` emitting one canonical `(log_epoch, seq)` journal stream. Mutating RPCs on `Killed` sessions fail with `-32003 INVALID_STATE` (`details.reason = "session_killed"`) while `session/read` and `session/history` remain open.
- **Descriptors and live list filtering.** `SubsessionDescriptor` decorates `Snapshot` and `SessionListEntry`, with `SessionListParams.parent_session_id` pre-filtering and a live-state decorator merging in-memory runtime status with persisted metadata.
- **Capability-gated board and artifact RPCs.** Domain-agnostic typed board/channel and artifact-index RPCs in `loom-protocol` are gated by `initialize` capabilities and omitted/unsupported when `loom-collab` is disabled.
- **TUI interaction model.** Full child tabs use state-driven `read_only` (`true` only for `Killed` or cold `session/read`). `SubagentSidePanel` provides a lightweight read-only preview with one-key promotion. Background/child approvals display a non-blocking status capsule badge with quick-jump/approve. `/agents` binds through a generic `CommandActionKind`. Unified `@` completion merges host trigger descriptors with `files/search` into typed `Composer` `Atom`s. Selection quoting is Fullscreen-only; the board mention view renders as a structured adjacency/thread filter view.

### 5. Collaboration Primitives, Lua Workflow Engine, and Bundled Orchestrators

- **Shared board (`loom-collab`).** Each orchestration scope owns an append-only `BoardStore` log (`<state_dir>/boards/<board_id>.jsonl`, plus an in-memory test double) storing posts and member read cursors.
- **Timers, artifacts, and handoff.** `loom-ext-host` ships the lazy zero-OS-thread `LazyTimerService`. `loom-collab` ships versioned milestone/progress artifact indexing over `BlobStore`, approval-gate helpers, and `HandoffDescriptor` (wired via `session_control.handoff`).
- **Ephemeral `LuaWorkflowRunner` (`loom-script`).** Workflows discovered lazily from workspace/global `workflows/*.lua`, `workflows.json`, and package/extension `workflows` (trust-gated for project sources) run in an ephemeral VM that drops on completion. `parallel(specs, opts)` runs concurrently on the host Tokio runtime via `WorkflowExecutor` (`fail_fast = false` by default); `pipeline(stages, opts)` supports synchronous Lua transforms/branching between stages.
- **Bundled coding-agent packages (default-enabled, individually disableable, `scripting` default on `loom-coding-agent`):**
  - `loom-boost`: configurable `implement -> challenge/fix -> independent verify` pipeline template (`workflows/boost.lua`) and 3 role definitions.
  - `loom-swarm`: coordinator-only orchestration, named/numbered worker groups, public board briefs, `@verifier` ratio tracking (default 1:3, configurable 2–4), `@monitor` silence watchdog via `LazyTimerService` (default 2 min), and conflict-safe `branch` worktree merge-back.
  - `loom-teamwork`: two-phase scope interview + reviewable `request` artifact + Phase 1 approval gate, 8 role definitions (`teamwork-sentinel`, `teamwork-orchestrator`, `teamwork-explorer`, `teamwork-worker`, `teamwork-critic`, `teamwork-challenger`, `teamwork-auditor`, `teamwork-success-auditor`), `<workspace>/.loom/teamwork/<project-slug>` layout, per-agent scratch dirs, milestone gates, successor handoff via `session_control.handoff`, integrity modes (`development` default, `demo`, `benchmark`), templates (`default`, `doc-review`, `math-proof`, `large-team`), and tool-layer exclusive file ownership + write-capable `bash` restriction via `before_tool_call` (explicitly documented as tool-layer enforcement, not OS sandboxing).

### 6. Shipped Defaults Summary

`max_depth = 10` (hard cap 10), `max_concurrent = 4`, `max_background = 64`, `max_turns = 20`, `timeout_ms = 1_800_000` (30 min; `0` disables), `default_background = false`, `return_budget = 6000`, `RolloutBudget` disabled by default, retention disabled by default, child sessions retained by default, workspace mode `inherit` by default, Swarm verifier 1 per 3 workers, monitor silence 2 min, Teamwork dir `<workspace>/.loom/teamwork/<project-slug>`, integrity mode `development`, workflow `fail_fast = false`.

### 7. Delivered Slices

1. **Definitions, discovery, overrides, CLI, and coding-agent tool cleanup** (`c22d9e9`).
2. **Core runtime, quota pause, and approval bubbling** (`8f14ff7`).
3. **Protocol and App-Server single-owner child sessions** (`1a38e77`).
4. **TUI subsession layer, `/agents`, unified `@` atoms, and selection quoting** (`db6a194`).
5. **`loom-collab`, `LazyTimerService`, and ABI services** (`b828368`).
6. **Capability-gated board and artifact protocol + TUI views** (`9c7a85c`).
7. **`WorkflowExecutor`, ephemeral `LuaWorkflowRunner`, and lazy workflow discovery** (`0dee01b`).
8. **Built-ins (`general-purpose`, `research`, `self`), `.md` subagents in `AbiManifest`, and `loom-boost`** (`8d24a6b`).
9. **Conflict-safe worktree merge-back and `loom-swarm`** (`d66a879`).
10. **`loom-teamwork` bundled package, docs synchronization ([docs/subagent.md](../../../../docs/subagent.md), [docs/architecture.md](../../../../docs/architecture.md), [docs/embedding.md](../../../../docs/embedding.md)), and promotion of this note.**

## Alternatives considered

### Putting collaboration primitives and Lua workflows inside `loom-subagent`
Rejected because `loom-script` already depends unconditionally on `loom-subagent`, and `loom-runtime` is forbidden from depending on `loom-script`. Extracting `loom-collab` and keeping `LuaWorkflowRunner` in `loom-script` keeps the Cargo DAG acyclic and avoids forcing multi-agent board/milestone code onto single-child secondary hosts.

### Storing shared board posts directly in the coordinator's schema v2 JSONL log
Rejected because `FileSessionStore` enforces single-writer leases (`lock.rs`), every append advances `session.leaf` (breaking concurrent `compact_session` and `fork_checked` and losing posts on branch navigation), and `commit_batch` re-parses the full JSONL on every write ($O(N^2)$ amplification). A dedicated `BoardStore` log with a single coordinator pointer entry preserves replayability without session-log contention.

### Running `parallel()` / `pipeline()` inside `LuaRuntimeAdapter`
Rejected because `LuaRuntimeAdapter` enforces a 30-second synchronous callback timeout on a single-threaded `!Send` VM where `block_on_context` deadlocks reentrant callbacks and `router_pump` breaks `tokio::spawn`. An ephemeral `LuaWorkflowRunner` delegating concurrency to Rust `WorkflowExecutor` on the host Tokio runtime avoids all three failure modes.

### Flat any-to-any session-tree messaging without capability dominance
Rejected because it contradicted direct-parent-only resume and allowed a read-only sibling (`research`) to wake and command a writable sibling (`worker`), bypassing permission narrowing. Restricting default messaging to parent-child and gating peer messaging on explicit authorization plus capability dominance closes the confused-deputy hole.

### Dual interactive side panel and read-only full tab
Rejected because it contradicted interactive child sessions and required a fragile dual-composer focus model in 24–60 column split panes and Inline terminal mode. Driving `read_only` from child state on standard `Tab` views while keeping the side panel as a lightweight preview with one-key promotion is consistent and works in both Fullscreen and Inline modes.

## Consequences

- **Delivered capabilities and isolation.** Harness crates remain domain-agnostic (zero `Teamwork`, `Swarm`, `Boost`, or `.loom` defaults inside harness crates); single-agent hosts omit `loom-collab` and `with_subagent_runtime` cleanly. Secondary-host composability is proven in `loom-secondary-host` and `loom-embed`.
- **Deadlock freedom and fairness.** Yielding FIFO semaphore permits while awaiting foreground children eliminates nesting deadlocks up to `max_depth = 10` under `max_concurrent = 4`, at the cost of allowing suspended parents to wait in the FIFO queue upon child return.
- **Tool-layer vs OS sandboxing in `loom-teamwork`.** Without OS sandboxing (forbidden by repository boundary policy), `bash` cannot be kernel-confined to owned file paths. Restricting write-capable `bash` for owned-file workers when `allow_worker_write_bash = false` (template/config-overridable) and enforcing path ownership on mutating structured file tools via `before_tool_call` mitigates accidental boundary crossings while remaining explicitly documented as tool-layer enforcement, not OS sandboxing.
- **File-size discipline.** High-traffic files (`shell_loop.rs`, `runtime.rs`, `handlers/session.rs`, `derive.rs`) were split across their respective slices to stay under the 1,000-line ratchet enforced by `tools/check_file_size.py`.
- **Ongoing maintenance.** Any future `loom-protocol` change continues to update `crates/loom-protocol/src/schema/`, `docs/protocol/schema.json`, `loom-app-client`, and `loom-acp` together.
