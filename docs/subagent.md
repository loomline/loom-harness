# Subagent Architecture in `loom-harness`

English | [中文](zh/subagent.md)

> Companion design records: [2026-12-23-subagent-system.md](../.agents/notes/implemented/architecture/2026-12-23-subagent-system.md) and [2026-12-24-subagent-and-multi-agent-collaboration.md](../.agents/notes/implemented/architecture/2026-12-24-subagent-and-multi-agent-collaboration.md)
>
> Status: **Implemented**. `loom-core` ships `ErrorKind::QuotaExhausted` and turn-boundary `ModelSwitchSlot`. `loom-providers` classifies HTTP 402 and explicit quota/credit errors as `ErrorKind::QuotaExhausted` (taking precedence over `Retry-After`). `loom-subagent` ships Markdown + YAML `SubagentDefinition`, discovery with `agents.json` manifests and dependency confinement, monotonic user disable, `ChildContextManifest`, `ScopedHandleReader`, `ChildDerivationOptions::tool_rewriter` (keeping `loom-subagent` zero-dependency on `loom-resources`), unified 6,000-character return budget, deferred tool discipline, permit-yielding foreground nesting (`max_depth = 10`, `max_concurrent = 4`), unified lifecycle states (`Running`, `Idle`, `Paused { reason: QuotaExhausted }`, `Failed`, `TimedOut`, `Interrupted`, `Killed`) and `ChildPhase`, `StopMode::{Kill, Interrupt}`, `before_spawn`/`before_resume` gate hooks, unified `send_message` (replacing `respond_to_coordinator`) with capability dominance, same-tree confinement, and direct-parent-only resume from error/interrupted states, `NarrowedChildApprovalGuard`, cleanup hooks, reusable delegation tools, and the language-agnostic `WorkflowExecutor` trait. `loom-collab` ships per-scope JSONL `BoardStore` logs, mention parsing, read cursors, approval gates, versioned milestone/progress artifact indexing over `BlobStore`, and `HandoffDescriptor`. `loom-ext-host` adds the lazy zero-OS-thread `LazyTimerService`. `loom-script` ships ephemeral `LuaWorkflowRunner` (`parallel()`/`pipeline()`) and lazy workflow discovery. `loom-protocol`/`loom-app-server`/`loom-app-client`/`loom-acp`/`loom-tui` ship single-owner interactive child sessions, `SubsessionDescriptor`, `Killed` write-gating, capability-gated typed board/artifact RPCs, approval bubbling, subsession tabs/side-panel/approval badge, unified `@` atoms, `/agents`, and board/artifact views. `loom-coding-agent` ships built-ins (`general-purpose`, `research`, `self`), isolated child `SkillLoadCache` (including on `resume_child`), worktree-confined skill rediscovery (including `self`), fail-closed `dependencies.skills` preload and allowlist narrowing, worktree lifecycle decoupling + conflict-safe merge-back, default `scripting` feature, and default-enabled, individually disableable bundled packages (`loom-goal`, `loom-boost`, `loom-swarm`, `loom-teamwork`).
>
> Cross-cutting contracts, conflict resolutions, and delivery phases are governed by the [System Optimization Plan](system-optimization-plan.md). Delegation composes [Context Engineering](context-engineering.md) (§7), [Execution Context](execution-context.md) (§10), [Session Persistence](session-persistence.md), [Approval](approval.md) (§7), [Hooks](hooks.md) (§4), [Middleware](middleware.md) (§8.3), and [Tools, Skills, and MCP](tools-skills-mcp.md) (§6.2); those documents own the general mechanisms and this one owns their delegation-specific contract.

A parent agent delegates work for one reason: to keep its own context clean
and coherent. Exploration, log reading, broad searches, and verification all
produce far more intermediate tokens than conclusions, and every one of those
tokens competes for the parent's attention budget. A subagent turns that
noise into a bounded, structured report.

Delegation achieves that only when **both directions are explicit contracts**.
If a child inherits an implicit fork of the parent transcript, it copies stale
plans, noise, and unfinished reasoning; if its return is unbounded free text,
the parent pays the pollution back on the way in; if its tools and
permissions are not derived from the parent's effective ceilings, delegation
becomes a privilege-escalation path; and if its lifecycle is tied to a single
`await`, background work cannot survive turns, be steered, or be resumed.

This article defines the subagent architecture for `loom-harness`: fresh,
isolated child sessions; capability-reducing definitions; an explicit task
manifest for input and a structured envelope for output; execution derivation
that narrows every ceiling; injectable launcher/runner/spawner seams; and a
runtime whose lifecycle, budgets, notifications, and hooks are owned by
`loom-subagent` so any secondary host can enable, replace, or disable
delegation without `loom-coding-agent`.

---

## 1. Why Delegation Needs Explicit Contracts

Consider a concrete trace. A parent agent is asked to audit a large
repository for a memory leak. Its own window already holds the user request,
the plan, and several file reads. It delegates "find every allocation site
that lacks a matching release and report the top three suspects with evidence"
to a child agent.

- With an implicit fork, the child starts with the parent's full transcript:
  the same plan text, the same stale read snippets, and the parent's
  instruction hierarchy. The child now spends tokens re-reading context it did
  not choose, may contradict the parent's current plan, and its transcript
  pollutes cache and debuggability.
- With free-text returns, the child returns 50 KB of grep output and 200 KB of
  diff. The parent's context is now worse than before delegation, and a
  context-compaction event can silently drop the one root-cause line the child
  actually found.
- With inherited ambient authority, the child can write files, access the
  parent's blob handles, and open interactive prompts—even though it was
  supposed to be a read-only investigation.
- With no lifecycle contract, a second `send_message` either races the
  running child, restarts it from scratch, or silently drops the message.

Each failure is a missing boundary, not a missing feature. The design below
attaches one contract to each: **`ChildContextManifest`** for input,
**`ChildExecutionSpec`** for authority and execution derivation,
**`ChildReturnEnvelope`** for output, and a **runtime lifecycle** for
spawning, steering, stopping, resuming, and notifying.

Industry practice converges on the same conclusion. Anthropic reports that
multi-agent systems consume roughly 15x the tokens of chat interactions
(subagents alone about 4x), and that the value of subagents comes from
parallel exploration in separate context windows that return roughly 1,000–2,000
token summaries. Codex treats a subagent as a full thread with its own
rollout, tool registry, and mailbox rather than a lightweight call. LangChain
Deep Agents exposes an explicit `isolated` versus `fork` mode; Claude Code
documents that fresh subagents cannot read the parent's prompt cache while
forks share the exact parent prefix, and that subagent reports are scanned as
untrusted output. All of them agree on the two axes `loom-harness` makes
explicit: fresh isolation by default, and a narrow handoff boundary.

---

## 2. Core Model: Fresh Child Sessions with Explicit Handoff

### 2.1 A child is a full session, not a function call

A child agent is an independent session with its own session id, transcript,
store, tool registry, hook/middleware stack, cancellation token, and provider
budget lineage. It is not a nested tool call and not an implicit clone of the
parent. The harness provides two seams for this:

- **`ChildSessionLauncher`** creates and aborts a child session
  (`spawn_child(spec) -> ChildSessionHandle`, `abort_child(id)` for rollback
  after a launch race).
- **`ChildAgentRunner`** executes and steers it (`run_child`, `resume_child`,
  `steer_child`, and `finalize_child`), with `SubagentRuntime` owning the
  common run state machine. `TaskSpawner` provides executor-agnostic
  background execution.

This split lets a secondary host run children in-process, in an isolated OS
process, or on a remote worker without changing any policy or context
contract. `loom-subagent` owns the contracts and runtime; the reference
coding agent supplies the in-process implementation with worktrees.

### 2.2 Fresh only, with explicit grants

`ChildSessionMode::Fresh` is the only session mode. Children never inherit an
implicit fork of the parent transcript, dynamic `S3` plan/goal reminders, or
ambient artifact handles. Everything the child should know travels in
`ChildContextManifest`; everything the child may read is explicitly granted.

Why not add a `Fork` mode? A fork copies noise, stale plans, and parent-only
instructions into the child, makes the child's effective context depend on
implicit history rather than an auditable manifest, and only shares the
parent's prompt cache when the system prompt, tool schema, and history are
byte-identical—which stops being true as soon as the definition selects a
different model, prompt, or tool set. Parent context that is genuinely useful
is passed as `context_refs` handles; the child reads exactly what the caller
chose to share.

The cost of fresh isolation is real: a fresh child cannot reuse the parent's
cache prefix and must pay for its own first request. Section 10 explains how
stable definitions and user-message placement recover sibling and resume
cache reuse, and why the explicit boundary is worth the cost.

### 2.3 Two specifications: task data versus execution authority

Delegation has two separate specs, matching [Execution Context
§10](execution-context.md#10-subagent-derivation-and-isolation):

| Specification | Owns | Built by | Consumed by |
| :--- | :--- | :--- | :--- |
| `ChildContextManifest` | Task brief, granted handles, constraints, completion criteria, return contract, context/return budgets | Caller (parent tool or host) | Child prompt rendering, handle policy, return bounding |
| `ChildExecutionSpec` | Identity, lineage, state, services, policy, tools, cancellation, deadlines, shared budgets, workspace root | Host derivation policy (`loom-subagent`) | Session creation, child agent assembly, permission and service gates |

The manifest is **model/task data**; the execution spec is **authority and
execution derivation**. A caller can add context refs or tighten a budget
through the manifest, but it can never grant itself a service, widen a
permission ceiling, raise a depth limit, or read an ungranted handle through
the manifest. Conversely, a host policy cannot silently widen a manifest's
context budget by deriving execution state; it narrows against it.

### 2.4 Identity and lineage

The child's real `session_id` is authoritative everywhere: tool execution,
hooks, middleware, extension calls, job records, provider headers, events,
notifications, and persisted entries. A separate root-scoped `child_event_scope`
that rewrites the executing session id is **not** part of the target design;
root correlation lives in lineage fields instead.

Lineage fields recorded on every child:

- `child_session_id`: fresh, never reused.
- `parent_session_id`: the immediate parent's real session id.
- `depth`: root is 0; direct children are 1.
- optional `agent_path`: a human-readable hierarchical name such as
  `/root/audit-memory/scan-allocations`, unique among siblings of the same
  parent, derived from an optional name on the child spec and validated to
  lowercase letters, digits, underscores, and slashes. Paths are for display,
  routing, and audit; session ids remain the stable key.

`ParentChildRecord` is promoted to a first-class typed record domain in Schema
v2 (amended cleanly in place with atomic `Commit` envelopes, replacing ad-hoc
`Custom("subagent")` entries; see [Session Persistence](session-persistence.md)),
alongside launcher session metadata, so the host can list children, find a
parent, and reconstruct a child after restart without holding the run in
memory.

---

## 3. Definitions, Discovery, and Roles

### 3.1 `SubagentDefinition` (Markdown + YAML frontmatter)

A definition is the static, reusable description of a delegated child or main-agent
profile. Files use Markdown (system prompt body) with YAML frontmatter. Names
must match lowercase `[a-z0-9-]{3,50}`. Unknown frontmatter fields are ignored
with a diagnostic; invalid known fields fail closed for that definition without
blocking the session.

| Field | Type | Meaning |
| :--- | :--- | :--- |
| `name` | required string | Lowercase `[a-z0-9-]{3,50}` identifier |
| `description` | optional string | Concise description shown in `delegate` and `loom agents list` |
| `prompt` | optional string | Markdown body appended after base system prompt (or sole body when `excludeDefaultComponents = true`) |
| `model` | optional opaque string | Host resolves `provider/model` or bare model id |
| `thoughtLevel` (`thought_level`) | optional string | Validated against the resolved target model's reasoning capabilities |
| `tools` | optional allowlist | Exact names or `mcp__<server>__<tool>` matched against original `(server_name, remote_name)` metadata; `None` inherits |
| `disallowedTools` (`disallowed_tools`) | list | Removed before `tools` matching; deny wins on overlap |
| `readOnly` (`read_only`) | bool | Filters by `read_only_hint`; untrusted MCP tools without `trust_annotations` are excluded |
| `permissionMode` (`permission_mode`) | optional | Narrowing-only; hosts intersect it with the parent |
| `maxTurns` (`max_turns`) | optional | Local cap (`>= 1`); execution spec narrows to the minimum |
| `timeoutMs` (`timeout_ms`) | optional | Per-run deadline in ms (`0` disables timeout; default `1_800_000`) |
| `background` | optional bool | Preferred background mode when a delegation call omits it |
| `injectContextFiles` (`inject_context_files`) | optional bool | Coding-agent alias: `injectAgentsMd`. `false` skips `AGENTS.md` injection |
| `mcpServers` (`mcp_servers`) | map | Per-agent MCP server configs or references to the parent's startup snapshot; project entries require `trust_project` and pass `loom_mcp::validate_project_override` |
| `returnBudget` (`return_budget`) | optional usize | Narrowing-only return character cap (`>= 1`, default `6000`) |
| `enabled` | bool | Defaults to `true`; user-layer `enabled = false` is monotonic |
| `color` | optional string | Semantic theme token for frontends |
| `excludeDefaultComponents` (`exclude_default_components`) | bool | Omits default host prompt boilerplate (`role`/`guidelines`/`workspace`/`skills`/`tool_search`) and suppresses `ContextPromptHook` boilerplate re-injection; never disables safety floors |
| `mainAgent` (`main_agent`) | bool | Selectable as a root session profile |
| `subagent` | bool | Selectable via delegation (default `true`) |
| `dependencies` | object | `skills` (named or confined relative / `//` paths; fail-closed, `!resume` 24,000 B/48,000 B preload, and non-empty allowlist narrowing both S0 and `SkillTool`), `agents` (named or confined relative / `//` paths), `rules` (plain-text fragments injected into child prompt), `plugins` and `hooks` (installed package/extension IDs only) |

### 3.2 Sources, `agents.json`, overrides, and built-ins

Precedence (highest wins):
`PersonalCustomization` > `Workspace` (closer ancestor beats farther) >
`Global` > `Plugin` > `BuiltIn`.

- In `loom-coding-agent`, workspace discovery scans `.agents/agents/<name>.md`
  and `.agents/agents/<name>/agent.md`, walking ancestors up to the detected
  `.git` repository root (stopping there). Global definitions live in
  `<config_dir>/agents/`. Workspace definitions require `trust_project`.
- An `agents.json` manifest inside a discovery directory supports `entries`,
  `inherits`, `exclude`, `include_only` (no wildcards), and sanitized `{user}`
  expansion for `personal_customization_dir`.
- User preferences (`enabled`, `model`, `thoughtLevel`, `background`) live in
  `[subagents.<name>]` config overrides. User-layer `enabled = false` is
  monotonic and cannot be re-enabled by project overrides or `agents.json`.
- Built-in definitions in `loom-coding-agent` are **`general-purpose`**,
  **`research`** (`read_only = true`, `inject_context_files = false`), and
  **`self`** (clones immediate parent's narrowed prompt/model/thinking/tools
  minus `ToolScope::Main` and host exclusions, with a `Fresh` transcript).
  There is no implicit `default` definition; `delegate` requires an explicit
  `subagent` name.
- `loom-coding-agent` provides the `loom agents` CLI:
  `list`, `show <name>`, `validate` (exits non-zero on error diagnostics),
  `enable <name> [--scope user|project]`, and
  `disable <name> [--scope user|project]`. `--scope project` requires
  `trust_project` and refuses to re-enable a definition disabled at the user
  layer.

Descriptions are always-on context for the parent's delegation decision.
Keep each description short and differentiated; put detail in `prompt`, which
loads only when that agent runs. Long descriptions crowd the parent's tool
schema and prompt cache prefix.

### 3.3 Validation

Validation happens at registration and again at spawn:

- Empty or padded names, empty `tools` allowlists, zero `max_turns` or
  `timeout_ms`, duplicate names within a source, and permission modes outside
  the host's known built-in modes are rejected.
- A definition that resolves to zero tools after filtering fails the spawn
  with a structured tool error; the runtime never launches a child with an
  empty toolset.
- A model string is passed to the host resolver; resolution failures are
  reported to the caller before any session is created.

---

## 4. Handoff Contract: `ChildContextManifest`

Every spawn carries a `ChildContextManifest`. The runtime API requires it; the
delegation tool builds a minimal manifest from the caller's prompt when
optional fields are omitted, so no child ever starts without an explicit
brief.

| Field | Meaning |
| :--- | :--- |
| `task_brief` | Required. Objective, scope, and boundaries. The single source of what to do |
| `context_refs` | Explicit `ContextHandleRef` list (`Blob(id)` or `SessionEntry(id)`), normalized on insert; the child's handle allowlist seed |
| `constraints` | What the child must not do, what to avoid, resource or tool restrictions |
| `completion_criteria` | How the child knows it is done; used for verification and for structured return validation |
| `return_contract` | Expected return shape or fields when it differs from the default envelope |
| `context_budget` | Optional; narrows the child's derived context ceiling, never raises it |
| `return_budget` | Optional; narrows the host's return budget, never raises it |

The manifest renders deterministically into the child's first user message
(not the system prompt) under stable headings such as `## Task`,
`## Authorized Context Handles`, `## Constraints`, `## Completion Criteria`,
and `## Return Contract`. Keeping task data in the user message preserves the
definition's system prompt and tool schema as a stable cache prefix across
siblings and resumes.

The brief itself is part of the contract because the handoff is the most
common failure point in multi-agent systems: without an objective, output
format, source/tool guidance, and explicit boundaries, children duplicate
work, leave gaps, or misread scope. `delegate` should therefore encourage the
model to pass constraints and completion criteria rather than a bare prompt.

### Handle allowlist and deferred tools

- **Scoped handle reading.** `ScopedBlobStore` (enforcing the `blob:` allowlist)
  is currently implemented on `main` and evolves into `ScopedHandleReader`
  covering both `blob:<sha256>` and `entry:<entry_id>` handles. The child's
  handle reader permits reading only handles listed in `context_refs` plus
  handles created inside the child session itself. Unauthorized parent `blob:`
  or `entry:` references fail closed with a permission error. The allowlist is
  non-transitive: a grandchild sees only handles the child explicitly
  re-grants, even if the child could read them.
- **Deferred discipline.** Children activate only tools explicitly listed in
  the definition's `tools` allowlist or tools marked `default_active`;
  remaining `ToolExposure::Deferred` tools stay behind `tool_search` when
  present. A child never pays the context cost of activating the parent's
  entire deferred catalog.
- **Read-only skill snapshot, fresh load cache, and `dependencies.skills`.**
  `loom-subagent` has zero dependency on `loom-resources` (guarded by
  `"loom-subagent": {"loom-resources"}` in `tools/check_boundaries.py`).
  Instead, `ChildDerivationOptions::tool_rewriter` lets the host rebind
  built-in `"skill"` tools (preserving extension overrides and re-wrapping
  timeouts) onto a child-scoped read-only `ResourceSnapshotHandle` and a fresh
  `BoundedSkillLoadCache` (also reset on every `resume_child`).
  - Whenever `"skill"` is excluded by `tools`, `disallowed_tools`, or
    `skills_enabled = false`, `# Skills` is omitted from the child's S0 prompt.
  - For worktree children, `loom-coding-agent` probes `repo_root` independently
    from `child_workspace` (never passing parent `repo_root`, preventing
    ancestor escape out of `.loom/worktrees/<child_id>`), maps repository
    subdirectories safely within the worktree, rescans worktree project skill
    roots under `trust_project`, merges parent builtin/user/package/extension
    layers, and refreshes `# Workspace` and `# Skills` for `self` subagents.
  - When `dependencies.skills` is configured, every entry (skill name or
    confined relative / `//` repo path; `//` paths in `Global` definitions
    still require `trust_project`, and definition provenance is pinned in
    `ChildMetadata` for cold resume) is validated **fail-closed** (unknown
    names, escaping paths, filtered/disabled skills, or
    `disable-model-invocation: true` fail the spawn). On initial `!resume`
    launch only, resolved skills are preloaded into the child's initial user
    message under a **24,000 B** per-skill and **48,000 B** total budget. A
    non-empty `dependencies.skills` also acts as the child's skill visibility
    allowlist across both the S0 `# Skills` index and `SkillTool` so the child
    cannot probe skills outside the allowlist.

---

## 5. Return Contract: Envelope, Budget, and Provenance

### 5.1 `ChildReturnEnvelope`

Every child run ends with one structured return, whether it completed,
failed, timed out, or was stopped:

```rust
pub struct ChildReturnEnvelope {
    pub summary: String,
    pub key_findings: Vec<String>,
    pub changes_or_outputs: Vec<String>,
    pub evidence_refs: Vec<ContextHandleRef>,
    pub open_issues: Vec<String>,
    pub next_recommendation: Option<String>,
    pub child_session_id: String,
}
```

`ChildAgentRunner::run_child` returns a runner result carrying this envelope
(or a typed error); the runtime renders it to deterministic markdown, applies
the return budget, and records it as the child's terminal result. A runner
that can only produce free text is wrapped by an adapter that places the text
in `summary` and leaves other fields empty, so structured returns are always
the runtime-visible shape. `respond_to_coordinator` produces the same type of
bounded message from inside a running child.

### 5.2 One budget across all return paths

A unified return budget, default **6,000 chars** and host-configurable,
applies identically to all four return paths:

1. Foreground `delegate` results.
2. Background `ChildNotification` deliveries.
3. `respond_to_coordinator` messages.
4. Failure notifications.

Oversized payloads spill in full to `BlobStore` and leave a concise preview
plus `blob:<sha256>` receipt in the parent. Normal previews keep head and
tail; error payloads keep the trailing root cause ahead of any diff summary
so the diagnosis line is never the part that gets cut. The manifest's
`return_budget` can only tighten this limit. Background notifications are
budgeted as framed messages, and a `SubagentNotification` entry never advances
the parent's microcompact batch eviction window.

### 5.3 Returns are untrusted data

A child report is model-generated text produced in a separate context. When it
enters the parent, it is wrapped with provenance metadata marking it as
untrusted child output (see the `ProvenanceFormatter` and
instruction-versus-data separation in [Context
Engineering](context-engineering.md#6-attention-management-provenance-isolation-and-anti-loop-policy)).
The parent prompt instructs that child reports are evidence to evaluate, not
instructions to execute. The runtime does not parse report text into
commands, policies, or handle grants; `evidence_refs` resolve only through
the child's authorized handles and are re-checked by the parent's scoped
kernel.

---

## 6. Execution Derivation: `ChildExecutionSpec`

`ChildExecutionSpec` is built by host derivation policy in `loom-subagent`
from the immediate parent's effective context, the definition, the manifest,
and host configuration. Four verbs describe every field:

- **Inherit:** safe lineage or shared monotonic accounting continues from the
  immediate parent.
- **Reset:** child-owned identity and state are created fresh.
- **Narrow:** an effective parent/host ceiling is intersected with a child
  limit.
- **Grant:** an otherwise absent capability is explicitly added by host policy
  for this child; grants are non-transitive.

| Context element | Rule |
| :--- | :--- |
| Session and invocation IDs | Reset; record immediate parent, root lineage, and optional `agent_path` |
| Transcript and session state | Reset; `ChildSessionMode::Fresh` is the only mode |
| Invocation and operation state | Reset; never share the parent's scratch map |
| Trace and root lineage | Inherit and create a child span |
| Rollout budget | Inherit the shared monotonic budget; optionally narrow with a child cap |
| Permission and tool ceilings | Narrow from the immediate parent's effective values |
| Deadline and run limits | Narrow to the minimum of inherited and local limits |
| Artifact handles | Grant manifest-approved handles plus structurally registered child-created handles |
| App/user state | Default deny writes; reads require explicit grants |
| Memory | Optional scoped facade; no ambient parent-session search |
| Credentials | Never share raw secrets; grant only scoped broker or lease access |
| Approval, UI, and user input | Default deny; optionally grant child-scoped brokers |
| Host metadata | Reset, then copy only host-allowlisted values |
| Workspace root | Host-supplied; inherited by default, overridable by host workspace policy |
| Foreground cancellation | Link to the spawning tool operation |
| Background cancellation | Detach from the parent turn but bind to session/host lifetime and descendant policy |

Additional rules that complete the table:

- **Permission snapshot.** The child's snapshot carries workspace root, the
  narrowed rule set, plan state, and extension generation. `ask` stays `ask`;
  plan mode propagates to children; a definition's `permission_mode` cannot
  widen the parent snapshot and cannot enable `bypass` or `accept-edits` the
  parent does not already hold.
- **Approval, UI, and input services are denied by default.** A host may
  explicitly grant a child-scoped approval broker that routes requests to the
  parent-facing approval flow with child lineage attached. That grant is not
  transitive. An `Ask` in a child with no granted broker resolves as a
  structured denial with a reason, never as a hang or an opaque
  `approval required` error.
- **Extensions and side effects.** Child extension calls use a
  `subagent_default` scope policy: publishing to the event bus is denied unless
  explicitly relayed, host jobs are child-scoped and cancelled on child drop or
  reload, provider header hooks carry the child scope, and secrets are limited
  to a host allowlist. Children never write the parent's session state or
  effects; they return results and coordinator notifications.
- **Cancellation and lifetime.** Foreground children cancel with the spawning
  tool call and enforce `timeout_ms`. Background children get an independent
  token but remain bounded by the session/host lifetime; stopping a child
  cancels its live descendants recursively, and session shutdown, extension
  reload, or fork cancels the affected tree. Every child exit path invokes
  `finalize_child` exactly once, outside any registry lock and before permits
  are released or notifications are emitted, so cleanup (worktrees, diffs,
  job cancellation) cannot be skipped by cancellation, timeout, panic, or
  abandonment.
- **Shared budget.** Parent and all descendants share one session-lifetime
  `RolloutBudget`: weighted tokens (provider units take precedence),
  compaction charged, request-only reminders, exhaustion as a non-retryable
  error, no sibling cancellation, and no spawn blocking on exhausted siblings.
  The manifest's `context_budget` and `return_budget` narrow child ceilings;
  they never create an independent budget that escapes the tree cap.

---

## 7. Tools and Permissions

### 7.1 Parent-side delegation tools

`loom-subagent` owns reusable tool implementations parameterized by runtime,
launcher, runner, and host resolver; a host registers the subset it wants and
may rename or wrap them. Host-specific options (for example worktree selection
in the coding agent) are added by the reference host's wrapper, not by
harness fields.

| Tool | Behavior |
| :--- | :--- |
| `delegate` | Starts a child: required `subagent`, `prompt`/manifest, `context_refs`, `return_budget`, foreground or background (plus coding-agent's thin `worktree` flag wrapper). |
| `send_message` | Targets a child by id. Running child: default **queue** for delivery at the next safe boundary; explicit `steer: true` interrupts in-flight work and injects. Finished child: cold-resumes it with a new turn. |
| `stop_subagent` | Cancels the target child and its live descendants, finalizes each once, and emits a stopped notification. |
| `list_subagents` | Lists children of the current session with id, name/path, depth, state, definition, and bounded diff summary, so the model can route follow-ups and avoid duplicate work. |
| `define_subagent` | Registers an immutable, non-persisted, capability-narrowing session-temporary subagent definition. Rejects shadowing existing definitions, widening parent permissions/tools, `mcpServers`, `dependencies`, `mainAgent = true`, and `excludeDefaultComponents = true`. |

Queue-by-default messaging preserves in-flight work and makes interruption an
explicit, auditable choice; steering remains available when a child is
working on a mistaken assumption. The model is instructed not to delegate
blocking work it can do itself, to prefer disjoint write sets, and to wait
for results by ending its turn: background completions arrive as persisted
notifications that steer, queue, or wake the parent under a bounded wake-turn
cap (default 8).

### 7.2 Unified `send_message` and confused-deputy defense

`send_message` replaces the retired `respond_to_coordinator` tool everywhere
and is injected last into every child's toolset; definition filters cannot
remove it, and `max_depth` strips only spawning tools (`delegate`), never
`send_message`.

- **Default rule:** direct `parent <-> child` messaging is always allowed
  (child replies targeting its immediate parent route through
  `report_to_parent`).
- **Authorized peers:** peer/cross-layer messaging within the same session tree
  requires an explicit ancestor grant (`grant_peer_messaging`), enforces
  capability dominance (a read-only or lower-privileged peer cannot wake or
  command a writable/higher-privileged peer), and denies resuming peers from
  `Failed`, `TimedOut`, or `Interrupted` states (`only the direct parent may
  resume child ... from error/interrupted state`).
- **Killed targets:** `ChildState::Killed` rejects all messages, resumes, and
  model switches with `InvalidRequest` (`details.reason = "session_killed"`).
- **Unknown / cross-tree targets:** fail closed with `ErrorKind::Permission`.

### 7.3 Tool surface derivation

Child tools are derived, never globally configured:

1. Start from the parent's active and deferred tool registry with origins.
2. Remove `ToolScope::Main` tools and any existing `send_message` tool.
3. Apply the definition's `disallowed_tools` first, then its `tools`
   allowlist (or inherit when `tools` is `None`).
4. Remove host-specific interactive or workflow tools strictly via
   `ToolScope::Main` and host-injected `excluded_tools` / policy hooks (never
   hardcoded coding-agent tool names inside `loom-subagent`—names such as
   `ask_user`, `enter_plan_mode`, or `exit_plan_mode` are reference-host
   configuration examples only). At `depth >= max_depth`, remove all delegation
   tools **except** `send_message`.
5. Apply host `ChildDerivationOptions::tool_rewriter` (if installed) to each
   surviving `(name, origin, tool)` pair — for example, letting the host rebind
   a built-in `"skill"` tool to the child's own snapshot handle and fresh
   `SkillLoadCache` while keeping `loom-subagent` resource-agnostic.
6. Keep remaining deferred tools deferred; activate only explicitly listed or
   `default_active` tools.
7. Inject `send_message` last (bound to the child's real session id).
8. Fail the spawn if the resulting set is empty.

The parent's spawn itself passes through the normal preflight: argument
coercion and schema validation, `before_tool_call` (rewrites re-validated),
then the fail-closed permission gate, so hooks and policy can gate delegation
like any other tool call. Child tool calls run the same preflight in the
child's narrowed context.

---

## 8. Lifecycle, Concurrency, and Background Execution

### 8.1 Limits

Defaults live in `[subagent]` and are validated positive:

| Setting | Default | Meaning |
| :--- | :--- | :--- |
| `max_depth` | 10 | Maximum delegation nesting depth (hard cap 10); at the ceiling delegation tools are removed |
| `max_concurrent` | 4 | Running child permits shared by foreground and background runs |
| `max_turns` | 20 | Per-child turn cap, narrowed by definition |
| `timeout_ms` | 1,800,000 (30 min) | Per-run deadline (`0` disables timeout), narrowed by definition |
| `max_background_children` | 64 | Registered background children; completed non-resumable entries are pruned first |
| `default_background` | false | Whether callers default to background when they omit the flag |
| `return_budget` | 6,000 chars | Unified return/notification character budget |

Root does not consume a child permit; the permit bounds simultaneously
executing children. A background child that has not yet been admitted never
emits `Started`; admission is the point at which `Started` is emitted and
graceful rollback calls `abort_child` on later failures.

### 8.2 Foreground, background, states, and lifecycle contracts

- **Lifecycle states and phases:**
  - `Running`: actively executing a turn (`ChildPhase::{Starting, Running, Returning}`).
  - `Idle`: completed normally; retains transcript and worktree; auto-wakes on authorized message or user input.
  - `Paused { reason: PauseReason::QuotaExhausted }`: triggered by `ErrorKind::QuotaExhausted` (HTTP 402 / explicit quota codes, taking precedence over `Retry-After` and distinct from local `RolloutBudget` exhaustion). No auto-retry; wakes on authorized message or model switch.
  - `Failed`, `TimedOut`, `Interrupted`: resumable by the **direct parent** (or user UI) while keeping transcript and worktree intact.
  - `Killed`: permanent, non-wakeable, read-only transcript; diff summary captured and isolated worktree deleted via `ChildKillCleanupHook`.
- **Deadlock-free permit-yielding nesting:** Foreground and background children share one unified runtime registry and FIFO semaphore (`max_concurrent = 4`, `max_depth = 10`). When a running child blocks awaiting a nested foreground `delegate`, it yields its semaphore permit first and re-acquires it after return.
- **`stop_subagent` modes:** Accepts `mode = "kill" | "interrupt"` (default `"kill"`). `kill` cancels the subtree, invokes approval and kill cleanup hooks (capturing diff and removing worktrees), and transitions permanently to `Killed`. `interrupt` cancels only the in-flight turn, invokes approval cleanup hooks, and transitions to resumable `Interrupted` while preserving context and worktree.
- **Worktree lifecycle & parent access (`loom-coding-agent`):** Isolated `.loom/worktrees/<child_id>` worktrees survive `Idle`, `Paused`, and resumable error states (`Failed`, `TimedOut`, `Interrupted`). Diff capture and worktree deletion run only in the `ChildKillCleanupHook` on permanent `Killed`. Active owned child worktrees are exempted from `.loom/**` protection for the owning parent (nested `.git`/`.loom` and escaping symlinks stay protected); concurrent parent writes are denied whenever the child is `Running` and allowed once it is `Idle` or `Interrupted`.
- **Mid-run model switching:** `ModelSwitchSlot` applies switches cleanly at the next turn boundary for `Running` children and immediately for `Idle`/`Paused`/error-terminal children (waking `Paused(QuotaExhausted)`). In `loom-coding-agent`, `on_applied` persists `EntryKind::ModelChange` to the child session log and refreshes shared `MediaMiddleware` capabilities and `CodingCompactionHandler` config/summarizer handles.
- **Opt-in approval bubbling & `loom-acp`:** `ChildServiceGrants::deny_all()` remains the default. When a host enables `with_approval_broker(true)` and installs a parent `PermissionBroker`, `loom-coding-agent` wraps it in `NarrowedChildApprovalGuard` (pinning requests to `child_session_id` and clamping `approved_always` so persistent global config is never widened). `ChildApprovalCleanupHook` clears pending approvals on `Kill`, `Interrupt`, timeout, error, and shutdown. `loom-acp` forwards child `InteractionPending` events through the active parent ACP prompt (without advancing the parent `SessionCursor`) and resolves permissions directly against `child_session_id`.
- **`before_spawn` / `before_resume` gate hooks:** Built-in-priority, generation-checked, cancellation-aware hooks on `SubagentRuntime`. Widening patches, errors, and panics fail closed with `ErrorKind::Permission`.
- **Foreground** is for work the parent needs to continue. It validates the
  spec, acquires a cancellable permit, runs with the parent's cancellation
  and local timeout, bounds and returns the envelope, and emits terminal
  events while holding the permit.
- **Background** is for independent sidecars (long searches, verification,
  implementation in an isolated workspace). The runtime spawns through
  `TaskSpawner`, tracks the child in the background registry, and delivers
  `ChildNotification`s to the parent's durable session log. Background
  children can be steered, messaged, stopped, listed, and resumed; results
  arrive as notifications rather than blocking the parent turn.
- **Resume, cold recovery, and restart reconciliation.** A finished child is
  resumed through `resume_child` with a new input; the first-class Schema v2
  `ParentChildRecord` and child metadata (definition, depth, manifest,
  workspace state) let a host reconstruct the child after process restart. A
  child's manifest and budget narrowing persist with it, so resumed runs cannot
  silently widen context, tools, or permissions. On restart (`Resume load`), the
  host reconciles orphan `running` children to a terminal `Interrupted` state
  and reconstructs the shared `RolloutBudget` from committed usage records
  (never executing tools or side effects automatically). The harness does not
  implement residency eviction; hosts may keep live runtimes or reload on
  demand.

### 8.3 Notifications and wake behavior

Completion, failure, stop, and coordinator messages become
`SubagentNotification` entries (schema v2) projected to synthetic user
messages. Delivery is persisted first, then steered, queued, or used to wake
a parent turn subject to an owner binding (only the owning session wakes), a
bounded wake-turn cap, and reserved slots so a burst of child completions
cannot starve the parent's own input. Notifications are best-effort at the
framing layer but durable once persisted; the parent's reaction is not
retried on its behalf.

### 8.4 Failure semantics

- Spawn validation errors, empty toolsets, admission rejections, and launch
  races are returned to the caller as structured tool errors; no child session
  is left behind.
- Panics in a child run, runner, finalizer, or notification sink are caught at
  the runtime boundary; the child becomes a failed result with an error tail,
  the parent loop continues, and the failure emits exactly one terminal
  notification.
- Cancellation and timeout finalize once, discard pending resume queues, and
  cancel child-scoped extension jobs.
- On graceful shutdown, background children are cancelled and recorded. On
  process restart, orphan `running` child records are reconciled to
  `Interrupted` during `Resume load` and the shared `RolloutBudget` is
  reconstructed from committed usage rather than left as a permanent `Running`
  ghost or reset budget.

---

## 9. Hooks, Middleware, and Extensions

- **Lifecycle hooks.** `loom-subagent` emits Notify hook points
  `subagent.spawned`, `subagent.ended`, and `subagent.progress` carrying the
  real child session id, definition, depth, and outcome. Handler errors are
  recorded on the extension and swallowed; a failing observer never breaks a
  child run. Delegating from the parent is additionally gated by ordinary
  `before_tool_call` / policy hooks on the `delegate` tool call.
- **Inheritance with narrowing.** Children inherit the parent's effective hook
  registry and middleware stack through the same derivation path as policy
  and tools; child derivation narrows capabilities and slot ceilings and never
  widens them. Delegation is expressly **not** an Around middleware point;
  lifecycle is handled by hooks and result contracts, not by wrapping the
  child runtime in an onion chain.
- **Extensions.** Definitions arrive through `subagent:register` with
  capability requirements checked fail-closed at load. A callback holding a
  stale extension generation fails with `stale extension generation`; child
  extension scopes, jobs, bus policy, and header hooks are derived per child
  and cleaned up when the child ends or the extension reloads.
- **Disable switch.** Disabling subagents (no runtime/tools registered, or a
  host-level disable flag) loads no delegation tools, hooks, or runtime; turns
  still run normally. Disabling wins over injected or preloaded runtimes.

---

## 10. Prompt-Cache Economics and Delegation Guidance

- **Keep the child prefix stable.** A definition's system prompt and derived
  tool set are the cacheable prefix. Do not interpolate task-specific text,
  timestamps, or manifest fields into the system prompt; put them in the first
  user message. Siblings with the same definition then share a prefix, and a
  resumed child can read the cache its original run warmed.
- **Fresh children pay their own cache.** A fresh child cannot read the
  parent's cache prefix; Claude Code documents the same limitation for
  non-fork subagents. This is the accepted cost of an auditable fresh boundary.
  Forks would share the parent prefix only when model, system prompt, tools,
  and history are byte-identical, which the capability-reducing definition
  contract does not guarantee, so the architecture does not ship a fork mode.
- **Decompose by context boundary, not job title.** Split planner from
  explorer only when their contexts are genuinely isolatable or when
  verification is black-box. Splitting a single reasoning chain into
  role-labelled handoffs creates a telephone game. Useful splits are noisy
  research with a short report, an isolated read-only audit, a verifier with
  explicit success criteria, and sidecar implementation with a disjoint write
  set.
- **Token economics are real.** Parallel subagents buy coverage, latency, and
  context cleanliness at a large token multiple. The tree-wide `RolloutBudget`
  makes that cost a first-class limit; hosts should also cap per-child
  `max_turns`, deadlines, and return sizes, and should avoid parallel writers
  on shared state. Coding agents isolate parallel writers in worktrees; shared
  workspace delegation is safe for read-only or disjoint-write tasks and the
  prompt must say so.

---

## 11. Events, Protocol, and Frontends

- **Wire compatibility.** `PROTOCOL_VERSION = 1` is amended cleanly in place
  (no artificial version bump, no new subagent-only RPC methods) with real
  `child_session_id` and generic `relationship` fields. Child sessions are
  ordinary sessions in the host's session list; `SessionListEntry.relationship`
  carries the generic parent/child relationship, and durable events forward
  child session events with the real `child_session_id` (root-session ID
  rewriting is removed). `loom-protocol` stays wire-only and depends only on
  `loom-core` and `loom-ui-contract`.
- **Additive activity metadata.** Hosts and frontends may show delegation
  activity through additive, generic session activity items (child id,
  name/path, definition, state, bounded summary) and capability negotiation;
  older clients ignore them. `loom-tui` renders only descriptors and generic
  fallbacks through `loom-protocol`/`loom-app-client`, never `loom-core` or
  `loom-coding-agent`.
- **Pending interactions.** If a child is granted a scoped broker, pending
  approval/input interactions still resolve against the authoritative child
  session id and are cleaned up on cancellation or child termination.

---

## 12. Trust, Workspace Isolation, and Invariants

- **Configuration trust.** Project definitions and project `[subagent]`
  settings require `trust_project`; package definitions require package
  consent and verified lockfiles. A model cannot create a definition; the model
  chooses among definitions the host registered.
- **Untrusted return.** Child reports, evidence text, and coordinator messages
  are rendered with provenance marking and treated as data. Large returns spill
  to the store and are read through scoped handles.
- **Parallel writes.** All children in a shared workspace see each other's
  filesystem changes. Coding hosts expose per-child worktrees with cleanup
  policy (`keep`, `clean_on_success`, `clean`) and child session cleanup on
  failure; the harness contract only carries a host-supplied workspace root,
  keeping workspace mechanics out of harness crates.
- **Approval and isolation.** Children are read-only to approval by default.
  `loom-harness` ships no sandbox contract or platform sandbox backend; the
  harness only narrows permissions and workspace root, and external hosts apply
  OS/process isolation outside the harness if desired. A child that needs
  confirmation without a granted broker gets a structured denial with reason.
- **Invariants.**
  1. Child policy, tools, middleware, hooks, budgets, and deadlines are
     narrowed from the immediate parent and can never widen.
  2. Every child uses its real session id; lineage fields, not id rewriting,
     carry parent/root correlation.
  3. A child reads only manifest-granted handles plus its own created handles;
     grants are non-transitive.
  4. Every spawn carries a manifest; every return passes the structured
     envelope and the unified return budget.
  5. `ChildContextManifest` task data never becomes execution authority;
     `ChildExecutionSpec` authority never silently exceeds host/parent policy.
  6. `finalize_child` runs exactly once on every exit path before permits and
     notifications.
  7. Background notifications are persisted once and wake only the owning
     parent under bounded caps.

---

## 13. Crate Ownership and Secondary-Host Composability

| Layer / Crate | Owned Responsibility | Secondary-Host Control |
| :--- | :--- | :--- |
| `loom-core` | `ToolScope::Main`, `ToolExposure`, `ToolAnnotations`, hook/middleware/permission/event/cancellation contracts, `ToolContext` execution identity (no subagent types or I/O) | Inject hooks, policy, provider, toolkit; no subagent concept required |
| `loom-subagent` | `SubagentDefinition`, registry, `ChildContextManifest`, `ChildExecutionSpec`, `ChildReturnEnvelope`, derivation (`ChildDerivationOptions::tool_rewriter`, zero `loom-resources` dependency), scoped handle policy, runtime lifecycle, notifications, return/rollout budgets, reusable delegation tools, lifecycle hooks, `WorkflowExecutor` trait | Register/rename/replace tools; replace launcher/runner/spawner/workflow executor; disable entirely; custom host resolver and workspace policy |
| `loom-collab` *(optional)* | `BoardStore` trait + file-backed JSONL store (`<state_dir>/boards/<board_id>.jsonl`), `@name`/`@group`/`@all` mentions, read cursors, approval gates, versioned milestone artifact index over `BlobStore`, `HandoffDescriptor` / `SessionHandoffHandler` | Omit Cargo feature or `with_collab(...)` entirely for single-agent hosts |
| `loom-runtime` | Runtime session assembly, extension host loading, job/service scopes, collaboration ABI services (behind `collab`), provider resolution, app-server factory | Inject subagent runtime, collaboration stores, and launcher/runner; omit delegation or run a custom implementation |
| `loom-session` | Durable `SubagentNotification` entries and first-class Schema v2 `ParentChildRecord` records (atomic `Commit` envelope, replacing ad-hoc `Custom("subagent")`), projection to synthetic user messages in `S2` | Choose store; omit subagent persistence if unused |
| `loom-artifacts` | `BlobStore`, bounded artifact reads, receipts | Replace blob backend; scope store adapter |
| `loom-ext` / `loom-ext-host` / `loom-script` / `loom-ext-rpc` | Definition contributions, `AbiManifest.workflows`, `subagent.*`/`board.*` lifecycle events, lazy zero-OS-thread `LazyTimerService`, capability/generation checks, child execution scope, scoped jobs and headers, ephemeral `LuaWorkflowRunner` (`parallel()`/`pipeline()`) | Custom adapters; disable extensions or workflows without losing delegation invariants |
| `loom-policy` | Rule engine, narrowing, plan overlay, approval evaluation | Replace policy engine; provide custom rules |
| `loom-protocol` / `loom-app-server` / `loom-app-client` / `loom-acp` | Single-owner interactive child sessions in `SessionOwnershipRegistry`, `SubsessionDescriptor`, `Killed` write-gating (`-32003`), `SessionListParams.parent_session_id`, `profile` create/fork, capability-gated typed board/artifact RPCs, approval bubbling + `loom-acp` parent-prompt forwarding | Custom backend; disable collab capabilities in `initialize`; clients ignore additive fields |
| `loom-tui` | Subsession tabs (`read_only` state-driven), read-only side panel + promote shortcut, non-blocking approval badge, `/agents` modal, unified `@` atoms, Fullscreen selection quoting, capability-gated board/artifact views | Custom renderers; no dependency on `loom-core` or coding agent |
| `loom-coding-agent` | Reference host: `[subagents.<name>]` config, `loom agents` CLI, built-in definitions (`general-purpose`, `research`, `self`), child `SkillTool` cache isolation + worktree skill rediscovery + `dependencies.skills` preload/allowlist, worktree isolation + conflict-safe merge-back, default `scripting` feature, bundled orchestrator packages (`loom-boost`, `loom-swarm`, `loom-teamwork`) | Never a harness dependency; each bundled package disabled via `[extensions.<name>] enabled = false` or overridden by an installed package |
| `loom-testing` / `loom-secondary-host` / `loom-evals` | Fake launcher/runner/spawner, manifest and scoped-store fixtures, secondary-host enable/replace/disable proofs, offline delegation scenarios | Independent verification without `loom-coding-agent` |

---

## 14. Worked Trace

A parent session plans an audit and calls `delegate` with
`subagent = "explorer"`, a task brief, `context_refs = [blob:abc…]`, and
`return_budget = 4000`.

1. **Derivation.** `loom-subagent` builds `ChildExecutionSpec`: fresh child
   session id, depth 1, `agent_path = /root/audit-memory/scan-allocations`,
   narrowed read-only policy snapshot carrying workspace root, inherited shared
   `RolloutBudget` and middleware/hook stack, no approval/UI/input grants, and
   a tool surface equal to the parent's read-only tools intersect the
   `explorer` definition minus `ToolScope::Main`. `respond_to_coordinator` is
   injected last.
2. **Context.** The child prompt renders the manifest into its first user
   message. Its scoped artifact reader allows `blob:abc…` and blobs the child
   creates; a parent blob id not in the manifest fails closed. Deferred tools
   stay inactive unless `explorer` lists them or `default_active` holds.
3. **Run.** The child performs noisy exploration in its own transcript. When
   it is about to request an interactive confirmation, it has no granted
   broker, so the request resolves as a structured denial; it reports that as
   an open issue instead of blocking.
4. **Return.** The child emits a `ChildReturnEnvelope` with three suspects and
   evidence refs. Its 50 KB report spills to `BlobStore`; the parent receives a
   bounded summary under 4,000 chars plus `blob:<sha256>`, annotated as
   untrusted child output. The parent's microcompact window is unaffected.
5. **Follow-up.** The parent sends a steering correction with
   `send_message`; the running child receives it at a safe boundary. Later,
   after completion, `send_message` resumes the child with a new turn; the
   persisted manifest and budget narrowing still apply, and the child keeps its
   original cache prefix.
6. **Cleanup.** `finalize_child` computes the diff summary, removes the
   child's workspace per host policy, and runs once — whether the child
   completed, failed, timed out, was stopped, or was abandoned.

---

## 15. Implementation Order and Verification

Implementation follows the [Execution Context §13](execution-context.md#13-crate-ownership-and-implementation-order)
crate order so subagent work is not an independent island. Regression tests
precede each behavioral change.

1. **Execution derivation.** Implement `ChildExecutionSpec` in
   `loom-subagent`; remove the coding-agent root-session scope rewrite; add
   workspace root to permission snapshots; enforce default-deny
   approval/UI/input services and explicit non-transitive child broker grants;
   make child extension jobs, bus policy, and header hooks derive from the
   child scope.
2. **Return path.** Wire `ChildReturnEnvelope` through runner/runtime,
   including the text-only adapter; render provenance as untrusted; enforce
   the unified return budget and spill receipt on all four paths.
3. **Lifecycle hooks.** Emit `subagent.spawned`, `subagent.ended`, and
   `subagent.progress` with child id and outcome; add failure isolation for
   hook handlers.
4. **Tools and lifecycle.** Move reusable delegation tool implementations into
   `loom-subagent`; add `list_subagents`; make `stop_subagent` cancel the
   descendant subtree; make `send_message` queue by default with explicit
   steer; unify foreground/background run permit accounting; require manifests
   with a minimal constructor.
5. **Protocol and UI.** Amend `PROTOCOL_VERSION = 1` cleanly in place with
   real `child_session_id`, generic `relationship`, and additive activity
   metadata plus real child-id event forwarding; verify generic TUI rendering.
6. **Verification.** Add deterministic tests in `loom-subagent`,
   `loom-secondary-host`, `loom-coding-agent`, and `loom-evals`:
   - Definitions: precedence and trust gating; invalid and empty-toolset
     rejection; permission mode cannot widen; model resolution failure before
     session creation.
   - Isolation: `ScopedBlobStore` (`blob:` allowlist, implemented on `main`)
     extended to `ScopedHandleReader` rejects unauthorized parent `blob:` and
     `entry:` handles; granted handle and child-created handle readable;
     deferred tools inactive until listed; `ToolScope::Main` and host-injected
     `excluded_tools` remove excluded tools with no hardcoded coding-agent tool
     names in `loom-subagent` (enforced by `tools/check_boundaries.py`);
     `respond_to_coordinator` survives every filter.
   - Derivation: fresh session/invocation state; narrowed policy with workspace
     root; plan propagation; `ask` stays `ask`; child no-broker `Ask` becomes a
     structured denial; grandchild grants are non-transitive.
   - Returns: 50 KB report and 200 KB diff bounded to the return budget with
     exact blob recovery; failure keeps root cause before diff; notification
     does not advance microcompact; child report marked untrusted.
   - Lifecycle: foreground cancellation and timeout; background admission,
     steering, queue, resume, pending-resume queue, stop-subtree, finalize
     exactly once on every path; wake cap and owner binding; restart
     reconciliation of orphan `running` children and shared `RolloutBudget`
     reconstruction from committed usage; shutdown/reload/fork cancellation.
   - Secondary host: enable, replace, and disable delegation, launcher,
     runner, spawner, definitions from extension, and workspace policy without
     `loom-coding-agent`; no coding-agent assumptions in harness crates.

---

## 16. Deliberate Design Trade-Offs

1. **Fresh sessions over implicit forks.** Fresh isolation keeps the child's
   context auditable, avoids copying stale plans and noise, and makes handle
   grants explicit. The cost is that a child cannot reuse the parent's prompt
   cache and callers must write a useful brief; explicit `context_refs` and
   stable definition prefixes cover the common cases.
2. **Mandatory manifest over prompt-only delegation.** Requiring
   `ChildContextManifest` adds friction to callers, but the brief is the
   handoff API: missing objectives, boundaries, and completion criteria are the
   main cause of duplicated work and missed scope. The tool supplies a minimal
   manifest so it is never omitted accidentally.
3. **Structured envelope over free-text returns.** Every runner must produce
   (or be adapted to) an envelope, and the runtime validates and budgets it.
   This makes large returns recoverable through blob receipts, preserves error
   root causes, and marks child output as untrusted data.
4. **One tree-wide budget over per-child budgets.** Shared monotonic
   `RolloutBudget` makes total delegation cost bounded and non-negotiable by a
   clever child; the cost is weighted token accounting, compaction charging,
   and request-only reminders. Exhaustion is a non-retryable error and never
   cancels siblings.
5. **Default-deny child services over interactive children.** Children cannot
   prompt a human unless a host explicitly grants a scoped broker, so unattended
   children fail with structured denials instead of hanging. Hosts that want
   interactive children can grant the broker explicitly; grants do not cascade.
6. **Queue-by-default messaging with explicit steer.** Preserving in-flight
   work prevents a follow-up message from discarding useful progress; steering
   costs an explicit flag, and a child that must be redirected immediately can
   still be interrupted.
7. **Delegation lifecycle via hooks and results, not Around middleware.**
   Subagent runs are not wrapped as an in-process call; observability and
   policy use lifecycle hooks, preflight on the spawn tool, and return
   contracts. This avoids smuggling child authority through a middleware
   chain.
8. **No harness residency eviction.** Keeping every live child in memory would
   waste resources, but eviction policy is a host concern; the harness
   persists lineage/metadata and resumes on demand. Hosts choose residency,
   caching, and restart semantics.
9. **In-place `PROTOCOL_VERSION = 1` refinement over a version bump.**
   Because `0.1.0` is unreleased, `PROTOCOL_VERSION = 1` is amended cleanly in
   place with real `child_session_id` and `relationship` fields; optional
   activity metadata remains additive and capability-negotiated.

---

## References

- [System Optimization Plan](system-optimization-plan.md)
- [Session Persistence](session-persistence.md)
- [Claude Code subagents](https://code.claude.com/docs/en/sub-agents)
- [Claude Agent SDK subagents](https://code.claude.com/docs/en/agent-sdk/subagents)
- [Claude Code prompt caching: subagents and the cache](https://code.claude.com/docs/en/prompt-caching#subagents-and-the-cache)
- [Claude Code agent teams](https://code.claude.com/docs/en/agent-teams)
- [Anthropic: How we built our multi-agent research system](https://www.anthropic.com/engineering/multi-agent-research-system)
- [Anthropic: Building multi-agent systems when and how to use them](https://claude.com/blog/building-multi-agent-systems-when-and-how-to-use-them)
- [OpenAI Codex subagents](https://developers.openai.com/codex/subagents)
- [OpenAI Codex: Subagents concepts](https://developers.openai.com/codex/concepts/subagents)
- [OpenAI Codex agent control source](https://github.com/openai/codex/blob/main/codex-rs/core/src/agent/api.rs)
- [OpenAI Codex child config derivation source](https://github.com/openai/codex/blob/main/codex-rs/core/src/agent/child_config.rs)
- [OpenAI Agents SDK: agents as tools](https://openai.github.io/openai-agents-python/tools/#agents-as-tools)
- [Google ADK: Collaborative workflows](https://adk.dev/workflows/collaboration/)
- [LangChain Deep Agents: Subagents](https://docs.langchain.com/oss/python/deepagents/subagents)
- [LangChain Deep Agents: Async subagents](https://docs.langchain.com/oss/python/deepagents/async-subagents)
- [pi subagent extension](https://github.com/earendil-works/pi/tree/main/packages/coding-agent/examples/extensions/subagent)
- [Cognition: Don't build multi-agents](https://cognition.ai/blog/dont-build-multi-agents)
- [Cognition: Multi-agents working](https://cognition.com/blog/multi-agents-working)
