# Approval and Permission Architecture in `loom-harness`

English | [中文](zh/approval.md)

> Companion design record: [2026-12-23-approval-system.md](../.agents/notes/implemented/architecture/2026-12-23-approval-system.md) | Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md)
>
> Status: proposed architecture. This document specifies target contracts, not APIs that already exist. Approval suspension, execution identity, state, and resume are defined by [Execution Context](execution-context.md); canonical commit and recovery semantics by [Session Persistence](session-persistence.md); hook interception semantics by [Hooks](hooks.md); request projection by [Context Engineering](context-engineering.md).

Every agent harness eventually asks the same question: "may this tool call run?" A prompt asking a human to press `y` is only the most visible part of the answer. The complete answer spans rule evaluation, the validated request that will actually execute, the identity of the operation being approved, how that approval survives disconnects and restarts, how it is scoped or remembered, and how the host prevents the executed action from diverging from what was approved.

An approval dialog is a UX control, **not a security boundary**. If the executed action differs from the displayed action, or a broad "always allow" rule outlives the call the user saw, or a confirmation prompt is the only thing standing between a model and the filesystem, the system is not safe — it is merely talkative. A harness that treats approvals as first-class execution events, bound to a canonical action and carried through the same suspension, identity, and resume contracts as every other tool effect, can offer both usable autonomy and a defensible boundary.

`loom-harness` currently has the skeleton of such a system — a policy contract, a rule engine, durable pending interactions, and three interactive frontends — but the pieces are not yet a closed contract. This document specifies the target approval architecture and how it closes the loop with [Execution Context](execution-context.md): approval is a suspension, not an error; policy is deterministic and provenance-aware; and grants are scoped, single-use where needed, and re-checked on resume. OS, container, and VM sandboxing is out of scope for `loom-harness` — approval prompts and policy rules are UX and policy controls, not OS isolation boundaries.

---

## 1. Why Approval Needs an Execution Contract

The hard problem is not showing a modal. It is keeping five separate facts coherent around one tool call:

1. **Identity** — which session, invocation, operation, and attempt is asking.
2. **Action** — the exact validated tool name and arguments that will execute, after every rewrite.
3. **Decision** — who decided, under which rule or mode, and with what scope.
4. **Lifetime** — how a pending request survives cancellation, disconnect, reload, or process restart.
5. **Enforcement** — what stops the action from diverging after approval, or from exceeding the boundary policy intended.

Today's code fragments these facts across the loop, the broker, the session log, the protocol, and each frontend:

```text
Model returns tool call
  -> run_tool_batch preflights every call sequentially
  -> preflight_tool_call validates args, runs before_tool_call, re-validates
  -> PolicyEngine evaluates -> Ask
  -> preflight awaits PermissionBroker inline (no operation id, no digest)
  -> app-server broker persists PendingInteraction, emits event, awaits oneshot
  -> TUI renders modal, sends interaction/resolve by interaction id
  -> broker resolves waiter; preflight executes tool; middleware may still rewrite
  -> all calls finished preflight? execute prepared batch in parallel
```

Concrete failure modes of this shape:

- **Approval does not bind the action.** The broker receives raw arguments with no canonical digest, and a `tool_call` middleware running after preflight can still mutate arguments before execution (`crates/loom-core/src/middleware.rs`, `crates/loom-core/src/tool_exec.rs`). What the user approved is not provably what ran.
- **One argument restores authority the user never saw.** `Always allow` on `bash {"command":"cat foo"}` creates a command-only rule; a later call with `workdir:"/etc"` is escalated to `Ask` by `PolicyEngine`, then short-circuited back to `Allow` by `remembered_approvals` matching the command alone (`crates/loom-runtime/src/permission.rs`, `crates/loom-app-server/src/broker.rs`). Plan-mode `exit_plan_mode` has only a `plan` argument, so "always" silently becomes a tool-wide allow.
- **Escalation is lost in children.** `CodingPermissionSnapshot` and `SubagentPermissionSnapshot` build policy snapshots without the workspace root, so the outside-workspace `Ask` escalation never fires for a subagent (`crates/loom-coding-agent/src/permission.rs`, `crates/loom-subagent/src/host.rs`).
- **Lexical paths are not paths.** Path rules match normalized strings without resolving symlinks; a workspace containing `src/link -> /etc` lets a write allowed for `src/**` escape the workspace. Only workdir matching has a canonical check.
- **Stale-state handling is inverted.** Recovery denies every pending interaction (`resolve_stale_pending`), so crash-safe resume is impossible, while a second connection opening the same session denies a live approval waiting on the first connection.
- **Approval blocks siblings and never times out.** All preflight, including broker waits, happens before any sibling executes; a client that stops answering blocks the turn indefinitely because there is no approval deadline.
- **Children cannot ask.** A child agent receives policy but no broker, so an `Ask` becomes an immediate `approval required` tool error instead of a host-grantable suspension.
- **Privileged non-tool actions bypass policy.** Command execution RPCs, extension method calls, and hook-initiated model-request asks have no approval path.

[Execution Context](execution-context.md) already defines the missing substrate: invocation and operation lineage, structured tool effects, `SuspensionRequest::ConfirmationRequired`, argument digest binding, single-use grants, deterministic resume, parallel batch suspension semantics, child default-deny derivation, and first-class wire correlation. This document makes approval a consumer of that substrate rather than an independent island.

---

## 2. Approval as Suspension

### 2.1 Request shape

Policy evaluation and broker consultation stop happening as an inline `await` inside preflight. The permission gate becomes a pure decision step that produces either a result or a **confirmation suspension**.

```rust
pub struct PermissionRequest {
    pub execution: ExecutionRef,            // session/branch/agent/invocation/operation
    pub frame: ExecutionFrame,              // step/model-call/operation attempt
    pub call_id: String,
    pub operation_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub argument_digest: [u8; 32],          // canonical JSON digest after all rewrites
    pub mode: PermissionMode,
    pub is_read_only: bool,
    pub annotations: ToolAnnotations,       // host-resolved, advisory
    pub origin: ToolOrigin,                 // host-stamped
    pub extension_generation: Option<u64>,
    pub reason: Option<ApprovalReason>,
    pub suggestions: Vec<PermissionUpdate>, // exact rules "always" would add
    pub policy_fingerprint: String,
    pub deadline: Option<Deadline>,
}

pub enum ApprovalReason {
    PolicyRule { rule_id: String, source: RuleSource },
    DangerousCommand { detail: String },
    WorkdirOutsideWorkspace { workdir: PathBuf },
    ProtectedPath { path: PathBuf },
    HookAsk { source: String },
    ToolRequested,
    HostPolicy,
}

pub struct SuspensionRequest {
    // ... existing CredentialRequired variant
    ConfirmationRequired {
        call_id: String,
        operation_id: String,
        tool_name: String,
        argument_digest: [u8; 32],
        reason: Option<ApprovalReason>,
        suggestions: Vec<PermissionUpdate>,
        scope_options: Vec<GrantScope>,
        extension_generation: Option<u64>,
        expiry: Option<Deadline>,
    },
}
```

The request deliberately carries no UI state and no raw model prose. Everything needed for display is the trusted, host-computed request; everything needed for enforcement is the digest and identity.

### 2.2 Preflight and batch semantics

Preflight order stays deterministic and sequential in assistant source order: validate arguments, run `before_tool_call` rewrites and re-validate, resolve effective tool metadata, evaluate policy and hook gates, then either proceed or emit a suspension. The rules are the ones in [Execution Context §8.1](execution-context.md#81-credential-and-confirmation-requests):

1. Every admitted tool runs to a completed result or a suspension; a first suspension never cancels siblings.
2. Outcomes are collected in source order. Completed siblings' state and artifact effects commit once at suspension time. A suspended attempt's uncommitted overlay is discarded, so the resumed attempt commits exactly once.
3. Completed results and one aggregated suspension record are persisted canonically. No next model call occurs until every suspension in the batch resolves.
4. On resolution, operations resume as new attempts with the same logical `operation_id`; completed siblings keep their persisted results.
5. If the invocation is cancelled, unresolved operations receive structured `Cancelled` outcomes and tool-call/result pairing is restored before any later model request.

A tool body may also request a confirmation through the tool-only `ToolContext::request_confirmation` capability. Likewise, a `model.request` hook returning `Ask` routes through the same `SuspensionRequest::ConfirmationRequired` path (failing closed without a broker or on denial). Policy asks, hook asks, and tool asks all produce the same suspension shape, so the host has one resolution path.

### 2.3 Resolution outcomes

Resolution is a structured outcome, not a boolean:

```rust
pub enum ConfirmationOutcome {
    Approved(GrantRef),
    Denied { reason: String, deny_rule: Option<RuleSpec> },
    Cancelled,
    TimedOut,
    Deferred { until: Option<Deadline> },
}
```

- `Approved` carries a single-use grant consumed when the operation attempt begins. If the host has no approval capability (headless without a policy decision, disabled approval service, `dont-ask`), the suspension resolves immediately as `Denied` with a structured reason — the request itself is never represented as a tool error; the *decision* becomes a paired tool result with `ErrorKind::Permission`.
- `Denied` returns a model-visible reason so the model can change approach instead of retrying the same call. Denial with feedback is a first-class path.
- `Cancelled` follows parent cancellation and must not be collapsed into a user denial.
- `TimedOut` is distinct from denial: a host-configured approval deadline, reported with timeout semantics in the model-visible result.
- `Deferred` is for hosts that end the turn with a pending call (out-of-process approval), at most one deferred call per response, later resolved on resume and re-running the gate chain.

Resume follows [Execution Context §8.1](execution-context.md#81-credential-and-confirmation-requests) exactly: resolve authoritative session/invocation/operation, re-check extension generation and current policy, verify the argument digest and single-use grant, create a new operation attempt under the same logical `operation_id`, and preserve tool-call/result pairing before continuing.

```mermaid
sequenceDiagram
    participant Loop as Core loop
    participant Gate as Permission gate
    participant Host as Host approval service
    participant UI as Client (TUI/REPL/ACP)
    Loop->>Gate: preflight(call, args, digest)
    Gate->>Gate: before_tool_call + validate + policy
    alt Allow
        Gate-->>Loop: execute
    else Ask
        Gate-->>Loop: SuspensionRequest::ConfirmationRequired
        Loop->>Host: persist suspension record (no duplicated args)
        Host->>UI: InteractionPending {execution, frame, digest, reason, suggestions}
        UI-->>Host: resolve {grant scope, optional feedback}
        Host->>Host: re-check policy/generation/digest, persist grant atomically
        Host-->>Loop: ConfirmationOutcome
        Loop->>Gate: final digest re-check before execute
        Gate-->>Loop: execute or re-suspend
    end
```

---

## 3. Canonical Action, Digest, and Grants

### 3.1 The approved action equals the executed action

Three invariants make approval binding real:

1. **Digest after every rewrite.** The `argument_digest` is computed from canonical JSON (deterministic key ordering) of the final validated tool name and arguments after all hook and middleware rewrites. Hooks that rewrite must re-resolve, re-validate, and re-evaluate policy; the approval record binds the digest.
2. **Re-check immediately before execution.** Right before entering `tool.execute`, the runtime re-hashes the current arguments and name. If they differ from the approved digest, the call does not execute: it re-runs policy and, if still required, emits a new confirmation suspension for the new digest. This closes the post-approval middleware rewrite hole without trusting any middleware.
3. **Host-stamped identity.** `origin`, `extension_generation`, `mode`, and execution identity are stamped by the host. Model arguments, extension payloads, and client metadata cannot elevate session, agent, tool origin, or permission identity.

### 3.2 Grant scopes

An approval records a `Grant`, not just a decision:

```rust
pub struct ApprovalKey {
    pub tool_name: String,
    pub executable: Option<String>,         // resolved program identity for shell-like tools
    pub canonical_command: Option<Vec<String>>, // parsed argv prefix / full argv
    pub cwd: Option<PathBuf>,
    pub path_args: Vec<PathBuf>,            // resolved path parameters
    pub extension_generation: Option<u64>,
    pub policy_fingerprint: String,         // rules + mode + workspace config
}

pub enum GrantScope {
    Once,                                   // single-use; default for approvals
    Session { key: ApprovalKey },           // in-memory for the current session
    RuleAmendment { rule: RuleSpec },       // proposed narrow rule, validated before save
    Persistent { rule: RuleSpec, destination: RuleDestination },
    Deny { rule: Option<RuleSpec> },        // session or persistent deny
}

pub struct ApprovalGrant {
    pub id: GrantId,
    pub scope: GrantScope,
    pub single_use: bool,
    pub expires_at: Option<Instant>,
    pub provenance: GrantProvenance,        // user interaction, hook, host policy
}
```

Grant rules:

- **No silent tool-wide fallback.** "Always allow" is offered only when a precise scoped rule can be computed (exact command prefix, exact resolved path set, exact workdir). For unannotated tools or arguments that cannot be bounded, the UI offers only once/session-deny options. The UI shows the exact rule text that will be saved.
- **Command rules are parsed rules.** Shell commands are split into subcommands; compound commands produce per-subcommand rules (bounded count) and never one rule for the whole compound string. Shell-launcher prefixes (`sh`, `bash`, `python -c`, `sudo`, `env`, `xargs`, and similar) are rejected as persistent command rules.
- **Session grants are keyed precisely**, like Codex's exec approval cache: environment, executable, canonicalized command, cwd, additional permissions, and policy fingerprint. Session grants live in memory and are labeled as session-scoped in the UI; they are never described as persistent.
- **Persistence is atomic and monotonic.** A grant is persisted before the interaction is marked resolved; if persistence fails the grant does not exist and the interaction stays pending or resolves denied. Persistent rule writes are file-locked, merged, and deduplicated. A permission reply may only add restrictions or allow within existing policy: removing a deny/ask rule requires user configuration editing with provenance, never an approval reply.
- **Single-use consumption.** `Once` and any grant bound to one operation carry `single_use`; the operation attempt consumes them at execution start, so a late reply to an earlier attempt cannot authorize a retried attempt. Retries receive fresh interaction ids.

### 3.3 Durable suspension records

A `SuspensionRecord` stores execution lineage, tool name, `argument_digest`, extension generation, structured reason, suggested rules, scope options, expiry policy, and operation attempt. Arguments are referenced from the canonical assistant tool call rather than duplicated. The record persists the minimal facts needed for crash-safe resume; live waiters, cancellation handles, and secrets never appear in durable storage, events, `ExecutionEnvelope`, or baggage.

Pending interaction display payloads are bounded projections: command/argv, cwd, resolved targets, edit diff summary, reason, and exact proposed rule. A host redaction policy controls what display projection is stored and emitted; the same policy bounds payload sizes.

---

## 4. Policy Evaluation

### 4.1 Rule model and precedence

Rules carry an explicit source and a decision:

```rust
pub enum RuleSource { Managed, Cli, User, Project, Session, Grant }
pub enum RuleDecision { Allow, Ask, Deny }
pub enum RuleDestination { Session, LocalSettings, ProjectSettings, UserSettings, Managed }
```

Evaluation checks **deny → ask → allow** across all applicable sources; a deny from any source beats an allow from any other source. Within one decision, source priority and then deterministic rule order select the first match. This replaces the current "first matching rule wins" rule, which lets a broad early allow shadow a narrower later deny. Project- or session-sourced `Allow` rules require project trust; `Deny` and `Ask` apply immediately. Managed/CLI deny rules are immutable to prompt replies.

Configuration parsing is strict: rule structs reject unknown fields so a typo such as `commandn="git *"` fails load instead of widening the rule to the whole tool.

### 4.2 Typed matchers

One generic substring/glob matcher over JSON is not enough. Matchers are typed:

| Matcher | Semantics |
| :--- | :--- |
| `tool` | Exact tool name or wildcard. |
| `command_prefix` | Token prefix over the parsed command, not a raw string glob. All subcommands of a compound command must match. |
| `path` | Path glob with explicit anchor (`workspace`-relative by default, `~/`, or absolute) and symlink handling. |
| `workdir` | Glob over normalized workdir, resolved against the session workspace root. |
| `argument_equals` / `argument_contains` | Scalar/top-level argument matchers, explicit and documented as coarse. |
| `domain` | Network destination for tools that declare a host argument or proxy boundary. |

Path and command safety rules:

- **Resolve before matching.** Both the requested path and its resolved symlink target are checked. An allow requires both to match; a deny applies if either matches. A write whose requested path is itself a symlink is refused; a write through a symlinked parent is checked at its resolved location. At execution time the resolved location is re-verified immediately before the write, binding path identity rather than trusting the earlier string.
- **Command parsing is conservative.** Split `&&`, `||`, `;`, `|`, `|&`, `&`, newlines, and subshell boundaries; strip known safe wrappers (`timeout`, `time`, `nice`, `nohup`, `stdbuf`, `command`, `builtin`); treat unknown wrappers, `find -exec/-delete`, `xargs`, unparseable input, or over-long commands as `Ask`. All subcommands must be allowed for an automatic allow.
- **Workspace root is always present.** Every policy snapshot, including narrowed child snapshots, carries the workspace root so relative normalization and outside-workspace escalation behave identically in parent and child.
- **Annotations are advisory with conservative defaults.** Missing `destructive_hint` or `open_world_hint` on tools that opted into annotation-driven policy is treated conservatively; MCP-reported hints pass through the same trust gate as `read_only_hint`. `destructive_hint` escalates approval. `GuardedTool` forwards all trait metadata and maps denials to `ErrorKind::Permission`.
- **Protected authority-bearing paths.** Writes to `.git`, hook/config directories, MCP/extension configuration, and permission-policy files always prompt unless an explicit managed rule or `bypass` permits them; ordinary allow rules never pre-approve them.

### 4.3 Dangerous heuristics and modes

Dangerous-command heuristics remain advisory prompt-reduction, not a boundary. Modes are presets, not permission bypasses:

- `default`: unmatched mutating calls ask; read-only calls within the workspace allow.
- `accept-edits`: file-edit tools plus common workspace filesystem commands allow; protected paths, outside paths, symlink-escaping writes, and dangerous commands still prompt.
- `plan`: read-only plus plan-directory writes allowed; mutating tools denied; exiting plan mode asks. Plan state is session state and survives resume.
- `dont-ask`: prompt-bound calls resolve as denied without a prompt.
- `bypass`: prompts skipped, but deny rules, protected-path rules, and host ceilings still apply.
- `auto` *(Deferred / Future Track)*: deterministic rules first, bounded automated reviewer second; see Section 7.3.

`loom-coding-agent`'s target default `permission_mode` is `default`: workspace read-only calls allow, while mutating tools and shell commands prompt. `bypass` is an explicit opt-in configuration or CLI flag (and still enforces `deny` rules, protected paths, and host ceilings). Harness crates define no default permission mode.

---

## 5. Host Approval Service, Authority, and Persistence

### 5.1 Service contract

Approval and user-input are execution services, matching [Execution Context §6](execution-context.md#6-services-typed-optional-and-capability-scoped). The service receives execution identity, cancellation, and deadline, owns pending state, and is the only authority that resolves a suspension. Host implementations live in `loom-runtime` and `loom-app-server`; `loom-core` owns only the contracts.

- `PermissionPolicy::evaluate` receives the context-bearing request and returns a pure decision.
- `PermissionBroker` is replaced at the core boundary by the suspension path; the host's approval service resolves suspensions and returns `ConfirmationOutcome`.
- Resolution requests are addressed by authoritative identity: session, invocation, operation, attempt, interaction/grant id. `interaction/resolve` no longer scans every loaded runtime; a request lacking a matching pending operation fails closed with a resync status.
- Cross-connection reads never resolve another live connection's pending interaction. Staleness is determined by absence of a live owning invocation (e.g., after process restart), not by any connection loading the session.

### 5.2 Concurrency, replay, and timeouts

- **One visible prompt per conversation/resource key; the rest queue.** Identical requests sharing a scope key and policy fingerprint are coalesced; the resolved grant satisfies the queued waiters. Requests are presented FIFO in source order.
- **Pending requests are replayable.** A reconnect receives the pending interactions in order; external resolution emits a resolved notification so clients dismiss or resync without inventing a decision. Clients that receive `Unknown`/`AlreadyResolved` resync the pending snapshot instead of closing the modal and stranding local state.
- **Timeout and cancellation.** The host may set an approval deadline (propagated as a suspension expiry); on expiry the suspension resolves `TimedOut`. Invocation cancellation resolves unresolved suspensions `Cancelled`. Neither is reported as a plain denial.
- **Fresh id per attempt.** A late client reply addressed to an earlier attempt never authorizes a retried operation.

### 5.3 Audit and observability

Approval decisions emit metadata-only structured events: execution ref/frame, tool identity, `argument_digest`, matched rule or policy reason, decision, decision source (`Policy`, `Hook`, `User`, `AutoReviewer`, `Config`), scope, expiry, and the subsequent execution outcome. Secrets and full argument payloads are excluded; transient prompts are not re-projected into model messages by default. The audit event is a first-class host event, not a log line.

---

## 6. Interactive Surfaces, Wire Protocol, and Hooks

### 6.1 Canonical `PROTOCOL_VERSION = 1` wire fields (in-place amendment)

Under the unreleased `0.1.0` policy, `PROTOCOL_VERSION` stays `1` and is amended cleanly in place with first-class required authoritative fields (no optional-field workarounds):

- `SessionEventParams` carries required `execution` and `frame` correlation fields.
- `InteractionPending` and pending interaction snapshots carry required `execution`, `frame`, `session_id`, `invocation_id`, `operation_id`, `attempt`, `argument_digest`, structured `reason`, `suggestions` (exact rule text and destination), `scope_options`, and `remaining_timeout_ms`.
- `InteractionResolveParams` requires authoritative `session_id`, `invocation_id`, `operation_id`, and `attempt`; the server validates them against its authoritative pending state, removes cross-runtime broadcast scanning, and fails closed on mismatch.
- `docs/protocol/schema.json` is regenerated from code and checked for zero drift in CI.

Approval decisions, permission snapshots, and full arguments never enter `ExecutionEnvelope` or baggage.

### 6.2 What the prompt shows

The prompt is rendered from the canonical action and host-computed reason, not from model prose:

- Tool name, origin, and source session/agent (with lineage for child approvals).
- Canonical command or argv, cwd, and resolved destination paths.
- A bounded diff summary for file edits.
- Structured reason: which rule matched, dangerous-command detail, outside-workspace workdir, protected path, hook ask, or tool request.
- For each "allow for session/persist" choice: the exact rule text and destination, plus whether it is session-scoped or persisted.
- Bounded length, no Markdown/HTML interpretation, no untrusted trailing content that can push dangerous material off-screen.

Deny accepts optional feedback text that becomes the model-visible denial reason. `Deferred` is offered only by hosts configured for out-of-process approval.

### 6.3 Frontends

- **TUI**: one modal with a queue; the modal stays open until the RPC resolves; `Unknown`/`AlreadyResolved` triggers a pending snapshot resync; choices map to `Approved`/`ApprovedAlways` only when the server supplied a valid scoped suggestion; long payloads open in a full-screen viewer.
- **REPL**: shows full arguments (no truncation), reason, and scope preview; supports deny with feedback.
- **ACP**: `allow_always` is advertised only when the server exposes persistent-grant capability; `reject_always` either persists/records the deny as advertised or is omitted from the offered options. Unsupported user input still fails closed.
- **Headless**: no approval broker means prompt-bound calls resolve denied by default; an explicit allow rule, hook decision, or host callback can approve.

### 6.4 Hooks and extensions

Hooks use the typed gate decisions from [Hooks](hooks.md): `Allow`, `Rewrite`, `DenyToModel`, `Ask`, `AbortRun`. Hook `Allow` cannot override a policy `Deny` or `Ask`; hook `Deny` wins; hook failures fail closed. `Ask` — including when returned from `model.request` — produces a `SuspensionRequest::ConfirmationRequired` suspension instead of terminating the run, and fails closed when no approval broker is available. `Rewrite` re-resolves, re-validates, recomputes the digest, and re-evaluates policy; approvals bind the rewritten action.

Extension service callbacks and tool bodies carry per-call ABI context and an opaque call lease bound to `(extension_id, generation, session_id, invocation_id, operation_id)`. Confirmation callbacks re-check capability and generation; a stale generation fails closed. Non-tool privileged actions — command execution, extension RPC methods, MCP configuration changes — pass through the same permission service with their own execution identity rather than bypassing policy.

---

## 7. Subagents, External Host Isolation Boundary, and Automated Review

### 7.1 Child derivation

[Execution Context §10](execution-context.md#10-subagent-derivation-and-isolation) defines `ChildExecutionSpec`. For approval specifically:

- Child approval, UI, and user-input services are **denied by default**; a host may explicitly grant a child-scoped approval broker that routes requests to the parent-facing approval flow with child lineage attached.
- Grants are non-transitive: a grandchild receives only what the child explicitly grants.
- Child permission snapshots carry workspace root, narrowed policy, plan state, and extension generation.
- Child execution uses its real session id; root correlation lives in lineage fields, never in rewriting `session_id`.
- An `Ask` in a child with no granted broker resolves as a structured denial with reason, not an unexplained `approval required` error.

### 7.2 External Host Isolation Boundary (Out of Scope)

OS, container, and VM sandboxing does **not** live in `loom-harness`. The repository ships no `loom-sandbox` crate, no `SandboxPolicy` or `SandboxBackend` contract, and no platform sandbox backends (Seatbelt, Landlock, bubblewrap, containers, or VMs).

- External hosts that require OS-level isolation apply it outside `loom-harness` by wrapping injectable execution seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, and out-of-process RPC runners) or running the host inside an external container/VM.
- Approval prompts and policy rules are **UX and policy controls, not OS security boundaries**. Hosts and frontends must state this honestly rather than presenting policy-checked execution as sandboxed execution.

### 7.3 Optional automated reviewer *(Deferred / Future Track)*

> Status: **Deferred / Future Track** (outside Phases 0–6 in [System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)).

A host may eventually substitute a bounded automated reviewer for some explicit prompts (Codex Guardian / Claude Code auto-mode shape): it sees only user messages and canonical actions, not assistant prose or tool output; it returns a reason-bearing decision; timeouts and errors fail closed; consecutive or total denials escalate to a human; it is never counted as an OS isolation boundary and never satisfies a host-declared human-only checkpoint. An approval model's decision source is recorded in the audit event as `AutoReviewer`.

---

## 8. Crate Ownership and Secondary-Host Composability

| Layer / Crate | Owned Responsibility | Secondary-Host Control |
| :--- | :--- | :--- |
| `loom-core` | `PermissionRequest` with execution identity/digest/reason, `SuspensionRequest::ConfirmationRequired`, `ExecutionEffects.suspension`, `ToolContext::request_confirmation`, `PermissionDecision`, digests, confirmation outcome and grant contracts, preflight/batch suspension semantics | Inject policy, approval service port, and context factory; no I/O or application assumptions |
| `loom-policy` | Rule engine with sources and `deny > ask > allow`, typed matchers (`command_prefix`, path anchors + symlink resolution, workdir), dangerous-command heuristic, rule generation for scoped "always", protected-path set, narrowing | Replace rule set or engine; disable policy by supplying an allow-all or deny-all implementation |
| `loom-runtime` | Approval service facade, session grants, `SuspensionRecord` and resume, durable grant writer, audit events, payload redaction, layered config validation | Replace/disable approval service and grant store; all optional via runtime config |
| `loom-session` | Durable suspension/resolved entries referencing canonical tool calls; replay across branches | Choose store implementation; omit durable suspension persistence if not needed |
| `loom-app-server` | `ProtocolPermissionBroker` as suspension resolver, authoritative resolution by session/invocation/operation, pending replay and resolved notification, timeouts, honest capability advertisement | Replace with custom backend; custom recorder/grant store; approval service disable switch |
| `loom-protocol` / `loom-app-client` | Clean in-place `PROTOCOL_VERSION = 1` required `execution`/`frame`/digest/reason/suggestion/scope/timeout fields; regenerated `docs/protocol/schema.json`; typed pending/resolve clients; resync handling | Custom client or method registry |
| `loom-tui` / `loom-acp` | Queueing, resync, full-screen payloads, denial feedback, scope previews, ACP `reject_always`/`allow_always` honesty | Frontends depend only on protocol/client; no core or coding-agent dependency |
| `loom-ext` / `loom-ext-host` / `loom-script` / `loom-ext-rpc` | Per-call context and call leases, typed `ToolGate`, generation/capability checks for confirmation callbacks, complete annotation exposure | Custom adapters or hosts; disable extensions without losing approval invariants |
| `loom-subagent` | `ChildExecutionSpec` approval/UI/input default-deny, explicit child broker grants, non-transitivity, workspace-root snapshots, no root-session rewrite | Replace child derivation policy or grants; disable subagent approval channels |
| `loom-coding-agent` | Reference host: `permission_mode = default`, rule defaults, protected paths, plan-mode overlay, TUI/REPL wording | Never a harness dependency |
| `loom-testing` / `loom-secondary-host` / `loom-embed` | Offline approval simulators, concurrency/replay fixtures, secondary-host enable/replace/disable proofs | Proves every seam works without `loom-coding-agent` |

---

## 9. Implementation Order and Verification

Implementation follows the Execution Context crate order so approval is not an independent island:

1. **Core contracts** (`loom-core`): execution identity/frame in permission requests, canonical digest and pre-execution re-check, `SuspensionRequest::ConfirmationRequired`, `ExecutionEffects.suspension`, `ToolContext::request_confirmation`, batch suspension/aggregation, `Cancelled`/`TimedOut` outcomes, grant contracts, reason propagation, `GuardedTool` metadata fidelity.
2. **Runtime and persistence** (`loom-runtime`, `loom-session`): strict rule config parsing, workspace-root propagation through snapshots, `SuspensionRecord` and resume re-check (replacing blanket stale denial), session/persistent grant keys and atomic monotonic writes, multi-connection safe pending ownership, plan-state durability, payload redaction, audit events.
3. **Extensions and hooks** (`loom-ext`, `loom-ext-host`, `loom-script`, `loom-ext-rpc`): per-call context/lease, typed gate rewrite re-approval, complete annotation exposure, non-tool privileged actions gated.
4. **Protocol and clients** (`loom-protocol`, `loom-app-server`, `loom-app-client`, `loom-tui`, `loom-acp`, coding REPL/headless): clean in-place `PROTOCOL_VERSION = 1` required correlation/approval fields, regenerated `docs/protocol/schema.json`, authoritative resolve, pending replay/resolved notification/timeouts, TUI queue/resync/scope preview/deny feedback, ACP honesty, full REPL display.
5. **Subagents** (`loom-subagent`): `ChildExecutionSpec`, default-deny services, explicit broker grants, lineage.
6. **Reference host policy and secondary-host proof**: `loom-coding-agent` default `permission_mode = default` with protected-path/always-allow behavior aligned with the new rule engine; end-to-end secondary-host enable/replace/disable proofs.

Verification mirrors [Execution Context §14](execution-context.md#14-verification-strategy) with approval-specific cases:

- **Core contract tests**: invocation/operation identity observed from preflight through permission, middleware, tool body, after-hooks, and emitted events; middleware rewriting arguments after approval triggers digest mismatch, re-policy, and a new suspension; parallel batches aggregate suspensions, commit completed siblings once, discard suspended overlays, and issue no model call until all resolve; cancellation produces paired `Cancelled` outcomes.
- **Rule and scope tests**: deny-over-allow precedence across sources, unknown-field rejection, workdir escalation not bypassed by remembered approvals, child snapshots carrying workspace root, symlink escape and absolute/relative path matching, compound-command sub-rules and banned launcher prefixes, no tool-wide "always" fallback.
- **Grant and resume tests**: atomic persistence ordering (recorder failure leaves no grant and pending intact), session vs persistent semantics, monotonic updates (a reply cannot delete a deny), single-use consumption, crash/resume re-checking policy and extension generation, second-connection reads not killing live approvals, timeout and cancellation distinction.
- **Wire and client tests**: canonical `PROTOCOL_VERSION = 1` required fields match `docs/protocol/schema.json`; replay after reconnect; `Unknown`/`AlreadyResolved` resync; stale reply rejected; ACP `reject_always` behavior; headless fail-closed.
- **Subagent and secondary-host tests**: child default-deny, explicit child broker grant, grandchild non-transitivity, structured denial when no broker is granted; secondary host replaces/disables policy, approval service, and grant store; no coding-agent dependency and no coding-agent assumptions in harness crates.

---

## 10. Deliberate Design Trade-Offs

1. **Suspension over inline await.** Preflight no longer blocks on a broker; the batch must carry suspensions, durable records, and resumed attempts. The cost is loop and persistence complexity; the benefit is crash-safe resume, parallel progress, and one identity across approval boundaries.
2. **Digest binding and re-check over trusting rewrite order.** Computing and re-verifying a canonical digest immediately before execution costs a hash and one more gate pass; it eliminates the approval-to-execution divergence class that static review cannot fully prevent.
3. **Deny-first provenance-aware evaluation over first-match simplicity.** Adding rule sources and precedence changes some existing rule outcomes (notably a broad allow shadowing a narrow deny). The migration is explicit and documented; the benefit is predictable security policy.
4. **Scoped grants over tool-wide convenience.** Refusing to offer "always" when no precise rule exists adds a prompt for odd tools; it prevents one keypress from permanently authorizing arbitrary arguments.
5. **Authoritative resolution over broadcast scanning.** Requiring session/invocation/operation identity in resolution can reject malformed legacy clients; it prevents cross-session authority and makes multi-connection behavior deterministic.
6. **OS sandboxing out of scope for `loom-harness`.** OS/container/VM isolation belongs strictly to external hosts wrapping injectable execution seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, RPC process isolation). The trade-off is that `loom-harness` ships no built-in sandbox, so hosts must report honestly that approval prompts and policy rules are UX and policy controls rather than OS isolation boundaries.
7. **Clean in-place `PROTOCOL_VERSION = 1` amendment under unreleased `0.1.0`.** Amending `PROTOCOL_VERSION = 1` directly with first-class required authoritative fields avoids both artificial version bumps and the security risk of hiding correlation, digest, and approval scope fields inside optional additive payloads.

---

## References

- [Claude Code permissions](https://code.claude.com/docs/en/permissions)
- [Claude Code permission modes](https://code.claude.com/docs/en/permission-modes)
- [Claude Code hooks reference](https://code.claude.com/docs/en/hooks)
- [Claude Code Bash sandboxing](https://code.claude.com/docs/en/sandboxing)
- [Claude Code security](https://code.claude.com/docs/en/security)
- [Beyond permission prompts: making Claude Code more secure and autonomous](https://claude.com/blog/beyond-permission-prompts-making-claude-code-more-secure-and-autonomous)
- [Making Claude Code safer with sandboxing](https://www.anthropic.com/research/claude-code-sandboxing)
- [How we contain Claude across products](https://www.anthropic.com/research/how-we-contain-claude)
- [How we built Claude Code auto mode](https://www.anthropic.com/research/claude-code-auto-mode)
- [OpenAI Codex approvals source](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/approvals.rs)
- [OpenAI Codex exec policy source](https://github.com/openai/codex/blob/main/codex-rs/core/src/exec_policy.rs)
- [OpenAI Codex sandboxing](https://learn.chatgpt.com/docs/sandboxing)
- [OpenAI Codex agent approvals and security](https://learn.chatgpt.com/docs/agent-approvals-security)
- [Checkmarx: HITL dialog forging](https://checkmarx.com/zero-post/turning-ai-safeguards-into-weapons-with-hitl-dialog-forging/)
- [Adversa: symlink hijack in approval prompts](https://adversa.ai/blog/the-approval-prompt-is-lying-to-you-symlink-rce-in-five-ai-coding-agents-claude-code-cursor-antigravity-copilot-grok-build/)
- [From Approval to Abuse: privilege escalation attacks on harness-protected coding agents](https://arxiv.org/abs/2610.22987)
- [When Answering Is Administering: permission replies that rewrite coding-agent policy](https://arxiv.org/abs/2611.32195)
- [Simon Willison: the lethal trifecta for AI agents](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/)
