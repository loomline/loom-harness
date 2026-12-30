# Agent Note: Permission modes, shell classification, and approval ergonomics

Status: implemented

## Problem

End-to-end auditing of the permission and `/mode` pipeline across `loom-core`, `loom-policy`, `loom-runtime`, `loom-app-server`, `loom-tui`, and `loom-coding-agent` surfaced two compounding UX and contract failures:

### 1. Broken `/mode` switching
- **Label/behavior contradiction**: `coding_permission_mode_descriptors()` previously labeled `dont-ask` (which fail-closed **denies** every unruled tool call) as `"Auto"`, while `ModeCommandHandler` aliased `"auto"` to `accept-edits`. Selecting `"Auto"` in the TUI picker caused every `bash` and edit call to immediately fail.
- **Aliases failed in TUI**: `loom-tui` intercepted `/mode` locally and sent raw arguments to `session/set_permission_mode`, bypassing `ModeCommandHandler` so `/mode auto`, `/mode turbo`, and `/mode review` failed with `unknown permission mode`.
- **Missing confirmation, completions, feedback, and persistence**: Direct `/mode bypass` skipped the high-risk confirmation modal; `mode` had no Tab completions; `RpcOutcome::Mutation` emitted no confirmation notice; footer rendered raw mode IDs; `BackendCapabilities::default().permission_modes` order disagreed with descriptor order; mode changes were memory-only; and `handlers/control.rs` rejected mode switches whenever a turn was running.

### 2. Constant `bash` approval fatigue
- **No read-only shell classification**: `BashTool` was always non-read-only, so even `git status`, `git diff`, `ls`, `rg`, `cat`, and `date` prompted in `default` and `accept-edits`.
- **Exact-token-only command rules**: `suggest_command_rules` escaped and joined every token verbatim with no trailing wildcard (`*`). Approving `cargo test -p loom-policy` never covered `cargo test -p loom-core`.
- **Unwired `SessionGrantCache` and opaque approval prompts**: `SessionGrantCache` was not wired into `RuntimeSession` or `ProtocolPermissionBroker`; `loom-core` dropped `ask_reason` before calling the broker; `scope_options` was left empty or collapsed without explanation; newly approved `pending_rules` did not reach `PolicyEngine` until the next `run_turn` (missing mid-turn subagents); and REPL silently downgraded multi-rule compound approvals.

## Decision

### Placement gate
- **Layer 1 (`loom-core`)**: Populates `PermissionRequest.reason`, `ApprovalMode::{Standard, UserOnce}`, and optional opaque `execution_scope: Option<String>` / `execution_scope_label: Option<String>` before calling `broker.request_approval`. Keeps `PermissionMode(String)` generic; zero mode names, tool names, sandbox, or SSH concepts.
- **Layer 2 (`loom-policy`, `loom-session`)**: Implements `guarded` policy semantics (strictest-wins: `Deny` > dangerous/escalation `Ask(UserOnce)` > `Ask` > `Allow` > mode fallback); provides an **opt-in** fail-closed read-only shell classifier driven generically by `ToolAnnotations.shell_command_arg` (disabled by default in `PolicyEngine::new`); upgrades `command_rules.rs` with subcommand-aware prefix derivation, trailing ` *` (0+ args) token-boundary matching, compound all-segments `Allow` semantics, exact-policy simulation, and `\n`/`\r` control-char anti-spoofing; persists branch-aware `EntryKind::PermissionMode` in `loom-session`.
- **Layer 3 (`loom-runtime`, `loom-protocol`, `loom-app-server`, `loom-tui`)**: Wires policy-fingerprinted and `execution_scope`-keyed `SessionGrantCache` uniformly across all tools with immediate mid-turn and subagent visibility; allows mid-turn `session/set_permission_mode` via atomic live policy/mode swap; adds `aliases` and `cycle_eligible` to `PermissionModeDescriptor` with `BackendCapabilities::resolve_permission_mode` as the single source of truth; enforces `UserOnce` on the executor/broker side by rejecting `Session`/`Persistent` grant updates; populates `reason`, `approval_mode`, `scope_options`, `suggestions` (exact rule previews), `always_allow_unavailable_reason`, and `execution_scope_label` directly on `loom-protocol`'s `PendingInteraction` (with idempotent first-winner multi-client settlement and disconnect-safe `KeepAlive` parking); resolves aliases in `loom-tui`, requires high-risk confirmation for both picker and `/mode <arg>`, provides `/mode <Tab>` completions, cycles only `cycle_eligible` modes on `Shift+Tab`, emits transcript notices, renders descriptor labels and `execution_scope_label`, and displays 4 transparent approval options (`Once` / `Session: <prefix>` / `Always (project): <prefix>` / `Deny`).
- **Layer 4 (`loom-coding-agent`)**: Consolidates the single-source-of-truth 5-mode descriptor table (`default`, `accept-edits`, `guarded`, `dont-ask`, `bypass`), enables the opt-in read-only shell classifier, persists project-scoped rules via `project_grant_store` (`crates/loom-coding-agent/src/permission_modes.rs`) keyed on `canonicalize(workspace)` (worktree-scoped, falling back to `config_dir/grants.json` when no workspace root is set), enforces monotonic subagent mode inheritance (`guarded` downgrades internal `bypass`), and uses `scoped_always_allow_rules_checked(&approval.request, None, &[])` in REPL (`crates/loom-coding-agent/src/frontend/repl.rs`).
- **Secondary-host proof (`loom-secondary-host`)**: Harness-only tests (no `loom-coding-agent`) exercise custom mode descriptors/aliases, `guarded` `UserOnce`, opt-in/disableable read-only shell classification, prefix simulation, `SessionGrantCache` fingerprinting, mid-turn mode switching, and branch-aware persistence.

### Mode matrix (reference host `loom-coding-agent`)
1. `default` — **Default (Ask)** (`review`, `request-review`; `Low`; `cycle_eligible: true`): auto-allows read-only tools and safe read-only shell commands; asks for edits and mutating commands.
2. `accept-edits` — **Accept Edits** (`auto`, `edits`; `Low`; `cycle_eligible: true`): auto-allows workspace edits and safe read-only shell commands; asks for mutating commands.
3. `guarded` — **Guarded** (`safe-auto`; `Medium`; `cycle_eligible: true`): auto-allows workspace edits and normal commands; forces single-use (`UserOnce`) approval on dangerous commands, protected paths, and outside-workspace actions (never bypassed by `Allow` rules and never creates persistent grants). Explicit `Deny` rules always win.
4. `dont-ask` — **Don't Ask (Deny)** (`ci`, `headless`; `Medium`; `cycle_eligible: false`): auto-allows read-only tools and explicit `Allow` rules; denies everything else without prompting.
5. `bypass` — **Bypass All (Turbo)** (`turbo`, `yolo`; `High`; `cycle_eligible: false`): allows tool calls unconditionally **except** explicit `Deny` rules and host `PermissionOverlay` ceilings (does **not** add automatic `protected_paths` prompts); requires explicit confirmation modal whether selected via picker or `/mode bypass`.

### Shell classification & prefix derivation invariants
- **Two-layer separation**: Read-only classification and prefix-rule suggestion stay strictly separate so a prefix registry can never elevate a command to read-only.
- **Fail-closed read-only classifier**: Rejects length > 10,000 chars, parse errors, file-writing redirections (`>`, `>>`, `>|`, `<>`, `&>` to real paths), subshells, brace groups, background `&`, `$()`/backticks/`<()`/variable/arithmetic/brace expansions, `cd && git`, mutating flags (`rg --pre`, `git -c/-C`, `tree -o`), and requires every segment in a compound command (`&&`, `||`, `;`, `|`) to be read-only. Allows sink-only/stream-merge redirections (`2>&1`, `1>&2`, `2>/dev/null`, `>/dev/null`, `|| true` / `|| :`), whitelisted diagnostic env vars and benign wrappers (`time`, `timeout <num>`), in-workspace `cd <path> && <cmd>` (rejecting `cd && git`), and strict argv-level whitelists for `find` and `sed`.
- **Safe prefix derivation**: Skips already-read-only and already-covered rule segments (incremental compound suggestions), strips whitelisted diagnostic env vars and benign wrappers before matching/deriving, derives subcommand-aware prefixes matching 0+ args on token boundaries, refuses prefixing for configurable high-risk roots (falling back to exact command), simulates the candidate rule against a cloned `PolicyEngine` to confirm all segments evaluate to `Allow`, and suppresses any suggestion containing `\n`/`\r`/control characters.
- **Immediate rule & mode effect**: `Session` grants update shared `SessionGrantCache` immediately; `Persistent` grants write to project rules (or user fallback) and atomically update the live `PolicyEngine` (publishing `Deny` before disk write and `Allow` after disk write succeeds).

### External ecosystem composition
- **Orthogonal Sandbox × `/mode` precedence**: External sandbox overlays auto-allow regular in-sandbox commands only under `guarded` (or the sandbox host's default preset). Switching explicitly to `/mode default` or `/mode dont-ask` wins. Unsandboxed escalations use `ApprovalMode::UserOnce`.
- **Opaque `execution_scope` grant isolation**: Binding `SessionGrantCache` and persistent `GrantStore` keys to `(policy_fingerprint, execution_scope, ...)` keeps sandbox, remote, and local grants isolated; frontends display `execution_scope_label` generically.
- **Multi-client & proxy approval parity over `loom-protocol`**: `PendingInteraction` carries the full approval contract so TUI, remote web clients, and proxy approvals share one wire format, with idempotent first-winner settlement, `SessionDetachPolicy::KeepAlive` parking, and server-side mode ceilings via `BackendCapabilities.permission_modes`.

Related notes: [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md), [Subagent and multi-agent collaboration](2026-12-24-subagent-and-multi-agent-collaboration.md).

## Alternatives considered

1. **Keep only 4 modes without `guarded`**: Rejected because users frequently want frictionless workspace edits + normal build/test commands while still forcing a non-bypassable human confirmation on destructive commands (`rm -rf`, `git push --force`, `git reset --hard`, `dd`), without dropping all the way to unrestricted `bypass`.
2. **No read-only shell classifier (rely purely on OS sandboxing + prefix rules like `codex`)**: Rejected because `loom-coding-agent` does not require an OS sandbox by default, and prompting on every `git status`/`ls`/`rg` in `default` and `accept-edits` creates unnecessary friction; making the classifier strictly fail-closed and opt-in at the policy layer preserves safety and secondary-host composability.
3. **Persist "Always allow" rules only to global `~/.loom/config.toml`**: Rejected because project-specific build/test commands belong to the project workspace rather than leaking across projects; `project_grant_store` keys on `canonicalize(workspace)` with user config as fallback.
4. **Block `/mode` switching while a turn is running (`ensure_idle`)**: Rejected because users often realize they want `accept-edits` or `guarded` mid-turn or right after an approval prompt; atomic live mode updates avoid disrupting running turns while taking effect immediately on subsequent tool calls.
5. **Persist `/mode` changes to global `config.toml` automatically**: Rejected to avoid silently altering the default mode of future unrelated sessions; persisting per-session in `loom-session` (branch-aware) keeps each session self-contained.

## Consequences

- **Transparent approvals and predictable modes**: Fixing the `dont-ask` label contradiction, unifying alias resolution via `BackendCapabilities::resolve_permission_mode`, and exposing `reason`, rule previews, and `always_allow_unavailable_reason` on `PendingInteraction` align UI behavior with actual enforcement.
- **Explicit `bypass` ceiling contract**: `bypass` enforces only explicit `Deny` rules and host `PermissionOverlay` ceilings (not automatic `protected_paths` prompts); hosts requiring interactive confirmation on protected paths should use `guarded` or supply a `PermissionOverlay`.
- **Worktree-scoped persistent grants**: Because `project_grant_store` keys on `canonicalize(workspace)`, grants in a git worktree are scoped to that worktree path rather than automatically shared with the main repository checkout.
- **Mid-turn mode switch safety**: Switching mode while an approval modal is already open does not retroactively auto-approve the parked prompt; it applies to all subsequent tool calls.
- **Opt-in classifier safety boundary**: Keeping the read-only shell classifier strictly fail-closed and opt-in in `loom-policy` prevents unexpected auto-allows for secondary hosts while eliminating routine read-only shell prompts in `loom-coding-agent`.

## Deferred

- **`PatternToken::Alts` rule syntax and opt-in ecosystem presets (`rust`, `node`, `python`)**: Intentionally omitted to avoid adding host-specific preset tables and extra rule grammar complexity before demonstrated demand.

## Verification

- `loom-core`, `loom-policy`, `loom-session`, `loom-runtime`, `loom-app-server`, `loom-tui`, `loom-coding-agent`, and `loom-secondary-host` tests verify `PermissionRequest.reason`/`ApprovalMode::UserOnce`, `guarded` precedence, fail-closed read-only shell classification (positive and adversarial), prefix derivation and simulation, `SessionGrantCache` fingerprinting and immediate mid-turn visibility, mid-turn `session/set_permission_mode` with branch-aware persistence, TUI alias resolution/confirmation/`Shift+Tab` cycling/4-option modal, REPL `scoped_always_allow_rules_checked(&approval.request, None, &[])`, and `project_grant_store` canonical-workspace keying.
