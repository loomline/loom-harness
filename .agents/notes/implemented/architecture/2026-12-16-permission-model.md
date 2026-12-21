# Agent Note: Permission model

Status: implemented

## Problem

Tools can modify files and run shell commands, so a harness needs a shared,
framework-level answer to "may this tool call run?" that hooks, apps, policy
rules, and an interactive user can all participate in. The v2 architecture
also needs plan mode as a coding-agent workflow and durable pending/resolved
interaction state for suspendable approvals. This note is a subsystem record
of the [loom-harness v2 architecture](2026-12-16-loom-harness-v2.md). The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) adds sequential
tool preflight (argument coercion/validation and hook rewrites before the
permission gate) and `StopReason::MaxTokens` tool calls that never execute.

## Decision

### Core permission contracts

`crates/loom-core/src/permission.rs`, `interaction.rs`, and tool metadata in
`tool.rs` define the shared vocabulary:

- `PermissionMode` is a string newtype with builtin modes `default`,
  `accept-edits`, `bypass`, and `dont-ask` (`BUILTIN_MODES`); unset config
  defaults to `default` at the type level.
- `PermissionRequest { call_id, tool_name, arguments, mode, is_read_only,
  annotations }` (annotations are the resolved tool's `ToolAnnotations`);
  `PermissionDecision` is `Allow`, `Ask { reason }`, or `Deny { reason }`.
- `PermissionPolicy` is a synchronous `evaluate(&PermissionRequest)` point;
  `PermissionBroker` is an async `request_approval(&PermissionRequest)` point.
  A broker returning `Ask` is treated as fail-closed by the loop.
- `UserInputBroker` is an async `request_user_input(prompt) -> Result<String,
  LoomError>` point, plus `request_user_input_with_options(prompt, options)`
  whose default composes `- choice` prompt lines so text-only brokers keep
  working. `InteractionKind` carries both `tool_approval` and
  `user_input { prompt, options }` (`options` omitted on the wire when empty);
  `PendingInteraction::user_input` and `user_input_with_options` build
  user-input queue entries; brokers own pending persistence and must fail
  closed when no client can answer.
- `Tool` exposes `is_read_only()` (default false),
  `is_concurrency_safe()` (default true), and advisory `ToolAnnotations`
  (`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`,
  `file_edit_hint`, `shell_command_arg`, `path_arg`) so policies can classify
  calls without inspecting arguments or hardcoding tool names.
- `HookDecision` is `Continue`, `Deny(String)`, or `Ask(String)`;
  `before_tool_call` may return `Ask`, which routes into the same permission
  path.

### Agent gating and ordering

The loop in `crates/loom-core` runs a sequential preflight for each tool call
in assistant source order before any execution starts:

1. Resolve the tool name; unknown tools produce an `unknown tool: …` error
   result.
2. Coerce and validate arguments (`tool_validate.rs`); invalid or unsupported
   arguments produce an `invalid_request` result error.
3. `HookRegistry::before_tool_call` runs; a hook may rewrite the tool name or
   arguments, which are re-resolved and re-validated. `Deny` returns a
   `tool call denied: …` error result. `Ask(reason)` requires a permission
   broker; without one the call fails closed with
   `tool call denied: approval required: …`.
4. The configured `PermissionPolicy` evaluates the request; no policy means
   `Allow`. `Allow` proceeds; `Deny` returns the denial; `Ask` fails closed
   without a broker or goes through `request_approval`, raced against
   cancellation.
5. Broker approval requests race cancellation; a cancelled broker outcome
   marks the tool call cancelled (cancelling the child token and ending that
   call's outcome as cancelled). Failures never fall through to execution.

Tool calls in a `StopReason::MaxTokens` response are replaced with synthetic
`invalid_request` errors and never enter preflight or execute. Tool execution
itself races the timeout and middleware onion against the cancellation token;
denied, invalid, timed-out, cancelled, or panicking calls never run
`after_tool_call`. `after_tool_call` runs only after a tool body returns and
may rewrite the result.

### `loom-policy`

`crates/loom-policy` provides app-side policy tooling:

- `PolicyEngine { mode, rules }`: rules are `PermissionRule { tool,
  argument_contains: Option<String>, command: Option<String>, path:
  Option<String>, decision }` with builders `new`, `with_argument_contains`,
  `with_command`, and `with_path`. `tool` matches by name or `"*"`;
  `argument_contains` is a substring match against serialized JSON arguments;
  every specified matcher must match. `command` is a glob over a string
  command argument selected by `annotations.shell_command_arg` (falling back to
  `command`; `*` matches any sequence including `/`, `?` one character);
  `path` is a glob over a string path argument selected by
  `annotations.path_arg` (falling back to `path`) after stripping a leading
  `./` (`*` and `?` stay within one path segment, `**` crosses segments, and
  `**/` may match zero segments). A request without the required string
  argument never matches that matcher. The matching glob engine lives in
  `crates/loom-policy/src/glob.rs`, with `escape_glob` escaping `\`, `*`, and
  `?` for literal always-allow rules. The first matching rule wins. Without a
  matching rule, fallback order is: `bypass` allows everything; a dangerous
  command match asks for approval; read-only tools (including
  `annotations.read_only_hint`) are allowed; other tools ask for approval
  unless `dont-ask` turns the request into a denial, or `accept-edits` allows
  tools with `annotations.file_edit_hint`. Rule fallback `Ask` also maps
  through the mode (`bypass` allows, `dont-ask` denies).
- `dangerous_command_reason(arguments)` is a deterministic, dependency-free
  string/token heuristic. It reads the command argument selected by
  `shell_command_arg` (fallback `command`) or a bare string, strips
  quotes/backticks/semicolons/parentheses/commas, and detects recursive `rm`
  on root/home or system directories, `sudo`, `mkfs`, `dd if=`, fork bombs,
  `curl`/`wget` piped to a shell, writes to raw `/dev/sd*` devices, and
  recursive `chmod 777 /`. It is deliberately advisory — a prompt for human
  approval, not a security boundary.
- `GuardedTool` wraps any `Tool` with a policy and mode for hosts that use a
  tool outside the agent loop: `Allow` executes, `Deny` and `Ask` return error
  results (the brokerless-fail-closed behavior).

### Coding-agent policy, plan mode, and approval

`crates/loom-coding-agent` builds permission behavior on those contracts:

- `Config.permission_mode` is validated against `BUILTIN_MODES`; when omitted
  it resolves to `bypass` so pre-permission configs keep working, and an
  unknown value is a startup config error. `permission_mode`, `trust_project`,
  and `permissions` are taken only from the user config layer: the project
  `.loom/config.toml` layer cannot grant trust, change the mode, or define
  permission rules.
- `[permissions]` carries ordered `[[permissions.rules]]` entries
  (`PermissionRuleConfig { action, tool, command?, path?, argument_contains?,
  reason? }`) from the user config layer. `config::permission_rules` converts
  them to `PermissionRule`s: `action` is `allow`, `ask`, or `deny` (anything
  else is a config error), `ask`/`deny` use `reason` or a default message, and
  optional matchers are attached as-is. Rules are evaluated in listed order
  before mode fallback.
- The dangerous-command heuristic cannot be bypassed by an allow/read-only
  rule: it escalates a matching Allow to Ask (or Deny in `dont-ask`); an
  explicit Deny rule still wins, and `bypass` skips the heuristic. Built-in
  `read`/`glob`/`grep` declare `is_read_only = true` and concurrency safety;
  `write`/`edit`/`bash` declare `is_concurrency_safe = false`.
- `CodingPermissionPolicy` wraps a base `PolicyEngine` plus shared per-session
  `PlanModeState`. While plan mode is active: `exit_plan_mode` returns
  `Ask("approve plan before leaving plan mode")`; read-only tools
  (`read_only_hint`) and `enter_plan_mode`/`skill`/`tool_search` are allowed;
  tools with `file_edit_hint` are allowed only for lexically normalized
  workspace paths under `.loom/plans` selected by `path_arg` (falling back to
  `path`; missing or other paths are denied); all other non-read-only tools are
  denied. When plan mode is inactive it delegates to the base policy.
- Plan tools are `enter_plan_mode` (sets the active flag; sequential,
  read-only metadata, not concurrency safe) and `exit_plan_mode` (requires a
  `plan` string; writes `.loom/plans/<session_id>.md`, then clears the active
  flag once the user-approved call executes; sequential, not read-only).
- `PlanModeState` holds the active flag, workspace, plan directory, and plan
  path; `plan_contents()` returns non-empty plan text. Resuming starts outside
  plan mode, but an existing plan file is still shown through `PlanPromptHook`,
  which runs before extension hooks, re-reads the plan file on every model
  call, and inserts a `plan` section after the `workspace` section in the
  system prompt.
- `ChannelPermissionBroker` implements `PermissionBroker`: it appends a
  `PendingInteraction` entry to the session store, forwards an
  `ApprovalRequest` over an mpsc channel to the UI, awaits a oneshot
  `PermissionDecision`, and persists `InteractionResolved` via
  `resolve_interaction`. Append failures, missing clients, disconnected
  clients, and an `Ask` answer all resolve as `Deny`; resolution-record failures
  also deny.
- `ChannelUserInputBroker` implements `UserInputBroker` with the same persisted
  interaction pattern (`PendingInteraction::user_input`, `InteractionKind::
  UserInput { prompt, options }`), forwarding a `UserInputRequest` and awaiting
  an answer; absent/disconnected clients, failed persistence, or a `Denied`
  resolution return a `LoomError` so the tool call fails closed. The `ask_user`
  tool (`crates/loom-coding-agent/src/tools/ask_user.rs`, schema `{ question,
  options? }`, sequential, read-only metadata, not concurrency safe) reads the
  session's shared broker slot at execution time, calls
  `request_user_input_with_options` (text-only brokers compose `- option`
  bullets), returns the answer text, errors `"no interactive client available
  to answer questions"` when no broker is installed, and wraps broker failures
  as `"user input failed: …"`.
- The app-server `ProtocolPermissionBroker` serves the same persisted
  interactions over the wire. `interaction/resolve` accepts `approved_always`
  only for tool approvals, requires a backend `ApprovalRecorder` (otherwise
  `-32602`), calls `remember_tool_approval` fail-closed before persisting the
  resolution, and retains the returned `RememberedApproval` matcher so matching
  permission requests in the same runtime auto-allow before creating a pending
  interaction. The coding-agent recorder writes the same escaped
  `always_allow_rule` as the REPL into the user config (deduplicating repeated
  rules) and queues it for the session.
- The REPL installs the channel permission broker and
  `install_interactive_user_input` broker for the session and runs a `select!`
  loop during a turn: approval requests print `approve tool <name> <args>
  [y/N/a]` (arguments previewed to 200 chars), pending approvals queue in
  order; `y`/`yes` answers allow, `a`/`always` answers allow and appends an
  always-allow rule to the user config file via `append_permission_rule`
  (`[[permissions.rules]] action = "allow"`, with `command = escape_glob(...)`
  for `shell_command_arg` tools and `path = escape_glob(...)` for
  `file_edit_hint` tools with an annotated `path_arg`, otherwise a tool-name
  rule), and anything else denies; user-input prompts print their prompt and
  take the next line as the answer; end-of-input denies remaining pending
  interactions fail-closed; Ctrl-C cancels the turn. `/mode [name]` shows or
  changes the permission mode (rebuilding the agent); `/plan` prints the
  current plan path and contents.
- Permission mode/broker changes rebuild the agent with the new policy while
  keeping the same session, store, and plan state.

## Verification

- Core: `crates/loom-core/tests/permission.rs` covers modes, gating order,
  hook `Ask`, broker fail-closed behavior, and cancellation races;
  `preflight_and_hooks.rs` and `tool_validate.rs` cover preflight ordering,
  argument validation/coercion, `after_tool_call` rewrite semantics, and
  `MaxTokens` non-execution.
- Policy: `crates/loom-policy/tests/engine.rs`, `rules.rs`, `danger.rs`, and
  `guard.rs` cover rule matching (including typed command/path globs and
  escaping), mode fallbacks, dangerous-command cases (including
  quoting/wrapping), and guarded tool behavior.
- Coding agent: `crates/loom-coding-agent/tests/permissions_plan.rs` covers
  plan-mode policy paths, plan tools, approval flow, `/mode`, `/plan`, and
  interaction persistence; `permission_rules.rs` covers user-layer rule
  loading, config precedence, and rule matcher behavior; `ask_user.rs` covers
  broker installation, answers, and fail-closed paths; app-server tests cover
  `approved_always` persistence/auto-allow and user-input options. Tests are
  offline.
- TUI permission surfaces: `loom-tui` modal/picker tests cover approval choices
  and `ask_user` option selection; the coding-agent PTY test covers the real
  TUI path against the in-process app server. `crates/loom-core/tests/permission.rs`
  and `crates/loom-policy/tests` also cover annotation-driven command/path
  selection and plan/always-allow scoping.

## Alternatives considered

**Make plan mode a framework-level mode.** Rejected: plan files and
`enter_plan_mode`/`exit_plan_mode` semantics are coding-product concerns; the
framework supplies generic permission modes and policy points, and the coding
agent builds planning on them.

**Single all-in-one hook trait with interception at every point.** Rejected in
favor of hooks plus middleware and a dedicated sync policy / async broker
permission point: wrapping behavior and ask/approve behavior have different
calling conventions and failure semantics.

**Treat the dangerous-command heuristic as a security boundary.** Rejected: a
string/token check cannot reliably analyze arbitrary shell input (quoting,
wrapping, and encoding evade it); it is an advisory approval prompt, with
explicit rules and fail-closed broker handling providing the real gate.

**Let a broker return `Ask` to the loop.** Rejected: the loop has no further
place to ask; a broker `Ask` is converted to a denial so every path stays
fail-closed.

**Let project config define permission rules.** Rejected: repository-controlled
`.loom/config.toml` could otherwise allow commands or loosen approvals simply
by checking in a file; permission rules, mode, and trust stay in the user
layer, and the REPL's always-allow persistence writes there.

## Consequences

- The core loop has one fail-closed permission point; hooks, policies, and
  brokers compose without any tool implementing its own approval UI.
- Existing coding-agent configs without `permission_mode` remain bypassing by
  default; prompting is opt-in (`default`, `accept-edits`, `dont-ask`, or
  explicit rules), which is a deliberate compatibility trade-off.
- Plan mode's write/edit check is lexical rather than symlink-resolving, so
  paths under `.loom/plans` stay workspace-bound even when the plan file or
  target does not exist yet.
- Pending and resolved approvals and user-input requests are durable session
  entries, enabling audit/replay and suspendable interactions, at the cost of
  two extra session entries per approval or user-input prompt.
- Typed glob matchers let users express safe command/path exceptions without
  broad tool-level allows, while literal always-allow rules escape
  metacharacters so one approved command does not become a wildcard rule.

## Related

- [JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md)
- [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)
- [Harness completion](2026-12-16-harness-completion.md)
