# Agent Note: Approval System

Status: proposed

## Problem

`loom-harness` has a working approval skeleton — a synchronous policy contract in [permission.rs](../../../../crates/loom-core/src/permission.rs), a rule engine in `loom-policy`, durable pending interactions in `loom-app-server`, and TUI/REPL/ACP frontends — but it is not a closed execution contract. Approval is an inline broker wait inside preflight, carries no execution identity or argument binding, and does not compose with the suspension, resume, and delegation semantics defined by [Execution Context](../../implemented/architecture/2026-12-23-execution-context.md).

Codebase inspection and comparison with Codex, pi, and current coding-agent security research surfaced concrete, interacting defects:

1. **Approval is not a suspension and has no execution identity.**
   - `preflight_tool_call` awaits `PermissionBroker` inline ([tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs)); without a broker an `Ask` becomes an `ErrorKind::Permission` tool error. There is no `SuspensionRequest::ConfirmationRequired`, no `ExecutionEffects.suspension`, and no `ToolContext::request_confirmation`.
   - `PermissionRequest` carries only `call_id`, tool name, arguments, mode, read-only flag, and annotations ([permission.rs](../../../../crates/loom-core/src/permission.rs)); it has no `ExecutionRef`, logical `operation_id`, attempt, extension generation, or `ToolOrigin`.
   - `run_tool_batch` serializes every preflight before any sibling executes ([tool_batch.rs](../../../../crates/loom-core/src/tool_batch.rs)), so a later approval blocks earlier approved calls and there is no aggregated batch suspension or completed-sibling-once commit.

2. **Approved action is not bound to executed action, and grants are over-broad.**
   - The broker receives raw arguments with no canonical digest ([broker.rs](../../../../crates/loom-app-server/src/broker.rs)); `tool_call` middleware can mutate arguments after preflight approval without revalidation ([middleware.rs](../../../../crates/loom-core/src/middleware/mod.rs), [tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs)).
   - `always_allow_rule` binds workdir only when present ([loom-runtime/src/permission.rs](../../../../crates/loom-runtime/src/permission.rs)); a remembered command-only match can short-circuit a `PolicyEngine` outside-workspace `Ask` because `remembered_approvals` returns `Allow` before presenting the prompt ([broker.rs](../../../../crates/loom-app-server/src/broker.rs), [engine.rs](../../../../crates/loom-policy/src/engine.rs)). `exit_plan_mode` has only a `plan` argument, so "always" becomes a tool-wide allow.
   - Unannotated and MCP tools fall back to tool-wide rules ([loom-runtime/src/permission.rs](../../../../crates/loom-runtime/src/permission.rs), [loom-mcp/src/tool.rs](../../../../crates/loom-mcp/src/tool.rs), [tool_meta.rs](../../../../crates/loom-script/src/tool_meta.rs)); the UI never shows the saved rule's scope.

3. **Rule evaluation and path handling are unsafe at policy boundaries.**
   - `PermissionRuleConfig` lacks `deny_unknown_fields` ([config.rs](../../../../crates/loom-runtime/src/config.rs)); a typo silently widens a rule to a tool-wide allow.
   - `CodingPermissionSnapshot`, `SubagentPermissionSnapshot`, and `narrowed_by_mode` omit the workspace root ([coding-agent/src/permission.rs](../../../../crates/loom-coding-agent/src/permission.rs), [loom-subagent/src/host.rs](../../../../crates/loom-subagent/src/host.rs)), disabling outside-workspace escalation in children.
   - Path rules are lexical only and ignore symlinks ([engine.rs](../../../../crates/loom-policy/src/engine.rs), [glob.rs](../../../../crates/loom-policy/src/glob.rs)); only workdir matching canonicalizes. A `src/**` allow escapes through a symlinked subdirectory.
   - `destructive_hint`, `idempotent_hint`, and `open_world_hint` are defined but not consumed; MCP hints bypass the `trust_annotations` gate that `read_only_hint` uses; `GuardedTool` drops `result_compactability` and uses generic errors ([guard.rs](../../../../crates/loom-policy/src/guard.rs)). The coding host defaults `permission_mode` to `bypass` ([coding-agent/src/config.rs](../../../../crates/loom-coding-agent/src/config.rs)), which widens explicit `Ask` rules under live bypass ([engine.rs](../../../../crates/loom-policy/src/engine.rs)).

4. **Pending state, grants, and resume are inconsistent.**
   - `ApprovedAlways` calls the recorder and adds the remembered matcher before resolving the interaction ([broker.rs](../../../../crates/loom-app-server/src/broker.rs), [host/approval.rs](../../../../crates/loom-coding-agent/src/host/approval.rs)); a resolve failure leaves a persisted rule while the interaction stays pending. `BackendCapabilities` advertises persistent approvals while the default runtime recorder is memory-only and the backend default returns `None` ([backend.rs](../../../../crates/loom-app-server/src/backend.rs), [runtime/src/app_server.rs](../../../../crates/loom-runtime/src/app_server.rs)).
   - Recovery denies every pending interaction via `resolve_stale_pending` ([loom-app-server/src/runtime/mod.rs](../../../../crates/loom-app-server/src/runtime/mod.rs)), so crash-safe resume is impossible; conversely a second connection loading the same session can kill a live approval waiting on the first connection ([handlers/session/mod.rs](../../../../crates/loom-app-server/src/handlers/session/mod.rs)).
   - Pending interactions store duplicated full arguments and annotations in JSONL and wire events ([loom-core/src/interaction.rs](../../../../crates/loom-core/src/interaction.rs), [loom-session/src/entry.rs](../../../../crates/loom-session/src/entry.rs)); there is no redaction or bound.
   - `interaction/resolve` scans every loaded runtime using only the interaction id ([handlers/session/mod.rs](../../../../crates/loom-app-server/src/handlers/session/mod.rs)) instead of authoritative session/invocation/operation identity.

5. **Lifecycle edges and non-tool surfaces are uncovered.**
   - There is no approval timeout; `await_broker` races only cancellation ([tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs)), and tool timeout starts after preflight.
   - `PlanModeState` resets to inactive on resume ([coding-agent/src/permission.rs](../../../../crates/loom-coding-agent/src/permission.rs)).
   - Children receive policy but no broker ([coding-agent/src/subagent/child.rs](../../../../crates/loom-coding-agent/src/subagent/child.rs)); `Ask` fails immediately with an unexplained `approval required` error and there is no child-scoped grant seam. Child extension scopes still rewrite to the root session ([derive.rs](../../../../crates/loom-coding-agent/src/subagent/derive.rs)).
   - Command RPCs, extension RPC methods, MCP configuration changes, and hook `Ask` paths bypass policy ([handlers/commands.rs](../../../../crates/loom-app-server/src/handlers/commands.rs), [handlers/registry.rs](../../../../crates/loom-app-server/src/handlers/registry.rs), [hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs)).
   - Frontends drop context: reasons are never populated ([tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs), [broker.rs](../../../../crates/loom-app-server/src/broker.rs)), REPL truncates arguments to 200 chars ([repl.rs](../../../../crates/loom-coding-agent/src/frontend/repl.rs)), TUI closes the modal before RPC success and ignores `Unknown`/`AlreadyResolved` ([dispatch.rs](../../../../crates/loom-tui/src/app/dispatch.rs), [update.rs](../../../../crates/loom-tui/src/app/update.rs), [view/modal.rs](../../../../crates/loom-tui/src/view/modal.rs)), and ACP's `reject_always` maps to a single denial ([acp/src/protocol.rs](../../../../crates/loom-acp/src/protocol.rs), [acp/src/app_client.rs](../../../../crates/loom-acp/src/app_client.rs)).
   - Sandboxing is out of scope for `loom-harness`. Research and the Codex/Claude Code designs agree that approval prompts are UX and policy controls, not OS isolation boundaries; symlink/TOCTOU escapes, prompt-injected dialog forging, and approval fatigue all target prompt-only systems, so external hosts must wrap execution seams in OS/container/VM isolation where required.

This proposal builds on and refines [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md), [Execution Context](../../implemented/architecture/2026-12-23-execution-context.md), [Session Persistence](../../implemented/architecture/2026-12-23-session-persistence.md), [Hooks System](../../implemented/architecture/2026-12-23-hooks-system.md), and the rule/engine portions of [Permission Model](../../implemented/architecture/2026-12-16-permission-model.md). Execution Context remains authoritative for invocation identity, state, services, suspension framing, and child derivation; Hooks remains authoritative for interception semantics. This note records the approval-specific decisions and rejected alternatives. The full target contract is in [Approval Architecture](../../../../docs/approval.md) and its [Chinese translation](../../../../docs/zh/approval.md).

## Proposal

Implement approval as a first-class consumer of Execution Context rather than an independent module:

- **Approval is a suspension.** Preflight produces `SuspensionRequest::ConfirmationRequired` carrying execution identity, logical `operation_id`, attempt, validated argument digest, structured reason, scope suggestions, extension generation, and expiry. `ToolContext::request_confirmation` emits the same shape from tool bodies. The host's approval service resolves it to `Approved(GrantRef)` / `Denied{reason}` / `Cancelled` / `TimedOut` / `Deferred`; a disabled or absent host capability resolves as a structured denial, never an error against the request itself.
- **Canonical action and digest binding.** A canonical JSON digest of the final validated tool name and arguments is computed after all hook and middleware rewrites and re-checked immediately before `tool.execute`; a mismatch re-evaluates policy and re-suspends. Extension generation and tool origin are host-stamped.
- **Policy engine hardening.** Rules gain sources (`Managed`, `Cli`, `User`, `Project`, `Session`, `Grant`), `deny > ask > allow` precedence, `deny_unknown_fields`, typed matchers (parsed `command_prefix`, anchored `path` with requested+resolved symlink checks and execution-time re-verification, `workdir` with workspace root always present), conservative annotation defaults, and a protected authority-bearing path set. Dangerous-command heuristics stay advisory.
- **Scoped, monotonic grants.** `GrantScope::{Once, Session{key}, RuleAmendment, Persistent, Deny}`; only precise rule computations are offered as "always" and the UI shows the exact rule; command rules are per-subcommand and reject shell-launcher prefixes; session keys match Codex's detailed approval keys; persistent writes are atomic, locked, deduplicated, and monotonic (a reply cannot remove a deny); single-use grants are consumed at attempt start and retries get fresh ids.
- **Authoritative host service.** Resolution is addressed by session/invocation/operation/attempt; no cross-runtime scan; multi-connection reads never kill live pending state; pending requests replay on reconnect and resolved notifications drive client resync; approvals have host deadlines; payloads are bounded display projections with host redaction; durable `SuspensionRecord`s reference the canonical assistant tool call instead of duplicating arguments; audit events record decision source.
- **Clean in-place wire fields and honest UX (`C12`).** Keep `PROTOCOL_VERSION = 1` and amend it cleanly in place with required authoritative execution/frame/digest/reason/suggestion/timeout fields (no optional-field security workarounds); render prompts from trusted canonical actions and host reasons; support deny-with-feedback, scope previews, diff summaries, queueing, and resync; make ACP's `reject_always` real or omit it; full argument display in REPL; fail-closed headless.
- **Child default-deny with explicit grants.** `ChildExecutionSpec` gives children no approval/UI/input service unless a host explicitly grants a child-scoped broker; grants are non-transitive; child snapshots keep workspace root; lineage replaces root-session rewriting.
- **External-host isolation boundary (no built-in sandboxing).** Sandboxing is out of scope for `loom-harness`: the workspace ships no `loom-sandbox` crate, no `SandboxPolicy`/`SandboxBackend` contract, and no platform sandbox backends (Seatbelt, Landlock, bubblewrap, containers, VMs). OS/container/VM isolation is strictly an external host/environment responsibility applied around injectable execution seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, out-of-process RPC runners), and hosts must report honestly that approval prompts and policy rules are UX and policy controls, not OS isolation boundaries. An automated reviewer (`auto` mode / `AutoReviewer`) is explicitly **Deferred / Future Track** per [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md).

### Target core contracts

```rust
pub struct PermissionRequest {
    pub execution: ExecutionRef,
    pub frame: ExecutionFrame,
    pub call_id: String,
    pub operation_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub argument_digest: [u8; 32],
    pub mode: PermissionMode,
    pub is_read_only: bool,
    pub annotations: ToolAnnotations,
    pub origin: ToolOrigin,
    pub extension_generation: Option<u64>,
    pub reason: Option<ApprovalReason>,
    pub suggestions: Vec<PermissionUpdate>,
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

pub enum ConfirmationOutcome {
    Approved(GrantRef),
    Denied { reason: String, deny_rule: Option<RuleSpec> },
    Cancelled,
    TimedOut,
    Deferred { until: Option<Deadline> },
}
```

### Rule evaluation and grant scope decisions

- Precedence is deny-first across sources, first match within one decision; source priority is deterministic. This intentionally changes current first-match behavior where a wide allow could shadow a narrow deny; the migration marks existing user rules as `User` and documents the change.
- Path safety resolves both requested and target paths, denies writes whose requested path is a symlink, and re-verifies the resolved location at execution time. This requires the tools that perform writes to expose resolved-path verification through the policy request contract; policy alone cannot prevent a post-check symlink swap.
- Writes to authority-bearing state (`.git`, hook/config directories, MCP/extension config, permission policy files) are protected regardless of ordinary allow rules. Exact host-owned paths are configured by the host; no coding-agent path is hardcoded in harness crates.
- "Always" is never offered as an unannotated tool-level rule. If a tool cannot expose a safe scoping argument, only once/session options are presented.
- Permission replies are monotonic: with rule provenance absent, a reply may not widen or delete existing `Deny`/`Ask` rules; editing them requires user config changes.

### Durable, authority, and concurrency decisions

- `SuspensionRecord` stores execution lineage, tool name, digest, generation, structured reason, suggestions, scope options, expiry, and attempt; arguments are referenced from the canonical assistant tool call.
- Pending interaction persistence is display-bounded and redaction-aware; it does not duplicate raw arguments into every event and snapshot.
- Grant persistence happens before the interaction is marked resolved; the recorder capability is advertised only when persistence is real; session grants are in-memory and labeled accordingly.
- Cross-connection reads establish staleness only when no live invocation owns the pending operation; a second connection loading a session cannot resolve a live approval.
- `interaction/resolve` requires authoritative session/invocation/operation/attempt identity; old clients omitting them are accepted only when the interaction id uniquely identifies a pending record in the target session, otherwise fail closed with a resync status.

### Wire, hooks, and UX decisions

- Clean in-place required authoritative fields on `SessionEventParams`, pending interaction payloads, and `InteractionResolveParams`; `PROTOCOL_VERSION` stays `1` (`C12`, no optional-field security workarounds).
- Prompts render host-computed canonical action, resolved paths, diff summary, structured reason, and exact rule text; never model prose. Bounded length; no Markdown rendering; deny accepts feedback.
- TUI keeps the modal until acceptance and resyncs on `Unknown`/`AlreadyResolved`; queue order is FIFO; one visible prompt per conversation/resource key with identical-request coalescing.
- Hooks use typed `ToolGate`; `Ask` (including `model.request` returning `Ask`, per `C2`) routes to `SuspensionRequest::ConfirmationRequired` and fails closed without an approval broker or on denial; `Rewrite` re-validates and re-evaluates; hook `Allow` cannot override policy `Deny`/`Ask`; stale extension generation fails closed.
- Non-tool privileged actions (command execution, extension RPC methods, MCP configuration changes) run through the same permission service with their own execution ref.

### Implementation order

1. **Core contracts** (`loom-core`): execution identity/frame in permission requests, digest computation and pre-execution re-check, `SuspensionRequest::ConfirmationRequired`, `ExecutionEffects.suspension`, `ToolContext::request_confirmation`, batch suspension/aggregation, outcomes (`Cancelled`/`TimedOut`), grant contracts, reason propagation, `GuardedTool` fidelity.
2. **Runtime and persistence** (`loom-runtime`, `loom-session`): strict config parsing, workspace-root propagation, `SuspensionRecord` and resume re-check, session/persistent grant keys and atomic monotonic writes, multi-connection safe pending ownership, plan-state durability, redaction, audit events.
3. **Extensions and hooks** (`loom-ext`, `loom-ext-host`, `loom-script`, `loom-ext-rpc`): per-call context/lease, typed gate rewrite re-approval, complete annotations, non-tool privileged actions gated.
4. **Protocol and clients** (`loom-protocol`, `loom-app-server`, `loom-app-client`, `loom-tui`, `loom-acp`, coding REPL/headless): additive fields, authoritative resolve, pending replay/resolved notification/timeouts, TUI queue/resync/scope preview/deny feedback, ACP honesty, full REPL display.
5. **Subagents** (`loom-subagent`): `ChildExecutionSpec`, default-deny services, explicit broker grants, lineage.
6. **External-host isolation docs and reference host policy** (`loom-coding-agent`, `loom-secondary-host`): document honest external-host isolation around injectable seams (no harness sandbox); set `loom-coding-agent` default `permission_mode = default` (with explicit `bypass` opt-in that still enforces `deny` rules, protected paths, and host ceilings), align protected paths and always-allow behavior with the rule engine, and add secondary-host proofs.

## Alternatives considered

### Why not keep the broker inline in preflight and just add fields?

Adding identity and a digest to the existing inline `await` leaves the core loop with no suspension semantics: crash-safe resume, parallel batch aggregation, deferred external approval, and the distinction between cancellation, timeout, and denial all remain impossible without a durable batch record and resumed attempts. Execution Context §8.1 already defines these semantics for credential suspensions; approval must share them or the two suspension paths will diverge.

### Why not keep first-match rule evaluation and add deny rules first in the list?

First-match with implicit ordering makes policy correctness depend on rule ordering the user edits manually. A deny from any source must win over an allow from any other source, which requires typed rule sources and explicit precedence. This is a behavior change for some configurations, so it is migrated and documented rather than silently retained.

### Why change `loom-coding-agent`'s default `permission_mode` from `bypass` to `default`?

Harness crates define no default permission mode; the reference host `loom-coding-agent` targets `permission_mode = default` (workspace read-only calls allow; mutating tools and shell commands prompt) so out-of-the-box behavior enforces policy rules and protected paths. `bypass` remains an explicit opt-in configuration or CLI flag and still enforces `deny` rules, protected paths, and host ceilings.

### Why not implement an extension-provided approval system like pi?

pi deliberately omits a built-in permission system and exposes a generic `tool_call` hook, asking deployments to sandbox instead. That is a coherent stance for a minimal coding CLI, but a microkernel harness with multiple hosts needs core-level guarantees — suspension identity, argument binding, grant persistence, child default-deny, wire correlation — that every host and extension must share. Plugins remain free to add policy hooks and custom gates on top of the core contract.

### Why is sandboxing out of scope for `loom-harness`?

OS/container/VM isolation (Seatbelt, Landlock, bubblewrap, containers, VMs) carries heavy platform-specific I/O and privilege assumptions that belong to the deploying host environment, not a microkernel harness. `loom-harness` ships no `loom-sandbox` crate, no `SandboxPolicy`/`SandboxBackend` contract, and no platform backends. External hosts wrap injectable execution seams (`ShellBackend`, `TaskBackend`, custom tool wrappers, out-of-process RPC runners) and report honestly that approval prompts and policy rules are UX and policy controls, not OS isolation boundaries.

### Why not persist full approval arguments inside the pending interaction?

Arguments are already present in the canonical assistant tool call entry. Duplicating them in pending records and events creates secret-leak and size-bounding problems (an API token in an edit argument was copied into JSONL, journals, and client UI). Referencing the call and emitting a bounded display project preserves resume while removing the leak multiplier.

### Why defer an automated reviewer (`AutoReviewer`) instead of shipping one in Phases 0–6?

Approval fatigue data and published error rates show automated reviewers are optional host policy, not a deterministic boundary. If built later, an `AutoReviewer` must be blind to tool outputs and assistant prose, fail closed on error/timeout, escalate repeated denials to a human, and never satisfy human-only checkpoints. It is explicitly **Deferred / Future Track** per [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md) so the deterministic approval and suspension substrate lands cleanly first.

### Why not allow "always" to fall back to a tool-wide rule?

Tool-wide grants are how broad permanent authority crept in for MCP/Lua/unannotated tools. If a tool cannot express a precise scope (command prefix, resolved path, workdir), the safe answer is to offer only once/session options. This is less convenient for a few extension tools but removes the one-keypress privilege escalation path.

### Why not let `interaction/resolve` keep scanning all runtimes?

Scanning is simple but lets any connection resolve a pending interaction in any loaded session and makes multi-connection behavior depend on load order. Requiring authoritative session/invocation/operation/attempt identity is the Execution Context §11.3 rule and makes resolution deterministic and auditable.

## Acceptance criteria

- Approval surfaces as `SuspensionRequest::ConfirmationRequired`; no inline broker wait remains in core preflight; brokerless or disabled approval resolves `Denied` with a structured reason and paired tool result, never an error against the request.
- The executed tool name and arguments match the approved digest at execution start; a post-approval rewrite re-evaluates policy and re-suspends.
- Parallel batches aggregate suspensions, commit completed siblings once, discard suspended overlays, issue no model call before resolution, and produce paired `Cancelled` results on cancellation.
- Rules evaluate deny → ask → allow across sources; unknown config fields fail load; workdir escalation is never bypassed by remembered approvals; child snapshots include workspace root; symlink escapes are blocked; compound commands produce per-subcommand rules and reject shell-launcher prefixes; unannotated tools never get tool-wide "always" rules.
- Grants persist atomically before resolution, are monotonic, consume single-use on attempt start, and distinguish session from persistent scopes in API and UI.
- Resume re-checks policy and extension generation, validates digest and grant, and a second connection cannot resolve a live pending approval.
- Wire changes amend `PROTOCOL_VERSION = 1` cleanly in place with required authoritative fields (`C12`, no optional-field security workarounds); `model.request` returning `Ask` routes to `SuspensionRequest::ConfirmationRequired` (`C2`); TUI/REPL/ACP show full trusted action details, structured reasons, scope previews, and deny feedback; ACP `reject_always` semantics are honest; headless fails closed.
- Children have no approval/UI/input services unless explicitly granted; grandchild grants are non-transitive; child asks resolve as granted suspensions or structured denials.
- `loom-coding-agent` defaults `permission_mode` to `default` (explicit `bypass` opt-in still enforces `deny`, protected paths, and host ceilings); harness crates define no default permission mode and ship no `loom-sandbox` crate or `SandboxPolicy`/`SandboxBackend` seam.
- Secondary-host tests prove replacing/disabling policy, approval service, and grant store without `loom-coding-agent`, and no coding-agent paths or assumptions exist in harness crates.

## Risks

- **Behavior change in rule evaluation**: deny-first precedence and stricter config parsing will change some existing user configurations. Mitigation: explicit rule-source migration layer, clear documentation, and regression tests covering old allow-shadowing cases.
- **Core suspension refactor**: moving approval out of inline preflight touches `loom-core` loop, tool batch, middleware, and persistence; the file-size ratchet is already tight. Mitigation: dedicated approval/suspension modules and tests-first migration, reusing Execution Context's batch semantics rather than inventing a parallel path.
- **Prompt fatigue**: stricter rule generation, protected paths, and `permission_mode = default` will increase prompts if no session grants exist. Mitigation: session grants, precise scoped "always" suggestions, explicit `bypass` opt-in where appropriate, and advisory-only heuristics.
- **No built-in sandbox**: because sandboxing is out of scope for `loom-harness`, deployments that do not wrap execution seams (`ShellBackend`, `TaskBackend`, RPC runners) in external OS/container/VM isolation rely solely on policy and approval. Mitigation: report actual enforcement honestly in host UX and docs.
- **Protocol and client compatibility**: amending `PROTOCOL_VERSION = 1` cleanly in place breaks pre-0.1.0 clients expecting omitted authoritative fields. Mitigation: `0.1.0` is unreleased; regenerate `docs/protocol/schema.json` from code, enforce zero drift in CI, and update workspace clients together.
- **Durable-record growth**: suspension records and audit events add JSONL entries; unbounded logging would bloat sessions. Mitigation: records reference canonical calls, display payloads are bounded/redacted, and audit events are metadata-only and optional per host.
- **Approval fatigue and prompt injection of dialogs**: even well-formed prompts can be normalized into rubber-stamping. Mitigation: prompts derive from trusted canonical actions, are bounded, support deny-with-feedback, and are backed by sandbox/allow-rule defaults rather than per-call human review as the sole control.
