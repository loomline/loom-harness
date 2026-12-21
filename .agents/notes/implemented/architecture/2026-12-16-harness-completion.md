# Agent Note: Harness completion: rules, user input, context, MCP, models, subagents and evals

Status: implemented

## Problem

The v2 architecture established the core loop, contracts, session schema,
compaction, media, permissions, provider adapters, app-server protocol, Lua
extensions, and MCP client library. A coding agent built only out of those
pieces still lacked the last mile that makes the harness usable end-to-end:

- Permission rules could only be edited as Rust values; there were no typed
  matchers, no user-config persistence, and no path for a REPL "always allow".
- Tools could ask for approval, but there was no way for a tool to ask the user
  free-form questions and no persisted user-input interaction.
- The system prompt had default sections and skills, but no workspace
  instruction files (`AGENTS.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`) and no
  prompt templates or `/init`.
- `loom-mcp` existed as a client library, but the coding agent had no MCP
  configuration, lifecycle, tool groups, resource tool, or token store.
- Providers, thinking levels, prompt caching, and pricing were hardwired rather
  than configurable through `[providers.<name>]`; there was no schema-validated
  structured output path.
- The app-server exposed session flow and interactions, but clients could not
  list models or sessions, change model or permission mode, fork, toggle plan
  mode, name or delete sessions, and event replay did not survive a process
  restart.
- There was no non-interactive single-turn mode, no bounded subagent
  delegation, no offline scenario runner for the loop, and no trace spans in
  libraries.

Each gap had to be closed without moving I/O into `loom-core` or coupling the
app-server host to the coding agent. The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) partially
supersedes this note: structured output, subagent runtime, and `ScriptedProvider`
moved out of core into `loom-structured`, `loom-subagent`, and `loom-testing`;
extension packages ship through `loom-packages`/`/ext`/`loom ext`; the protocol
grows to 26 methods with command/extension discovery and `api_version`;
coding-agent built-ins are registered through `loom-ext`. The
[TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md) note
adds `loom-app-client`/`loom-tui`, `session/set_thinking` and workspace file
search (`files/search`, `files/search/cancel`), snapshot `info`/`state_changed`
and context usage, structured user-input options, and `approved_always`
persistence. Extension custom UI adds bounded declarative UI documents,
`extension/ui/show`/`update`/`close` notifications, and `extension/ui/resolve`;
connection-scoped `session/unsubscribe` detaches a session runtime (34 methods
total).

## Decision

Each capability lives at the layer that already owns its concerns:

- **Core contracts**: `UserInputBroker` and other pure contracts.
- **Libraries**: `loom-policy` owns rule matching and glob escaping;
  `loom-session` owns usage totals, microcompaction, branch summaries, and
  session deletion; `loom-resources` owns template rendering and
  package-bundled loading; `loom-providers` owns provider kinds, thinking
  budgets, auth, catalog pricing/refresh, token counters, prompt-cache
  breakpoints, and native schema mapping; `loom-mcp` owns the client,
  host-parameterized config loader, and OAuth stores; `loom-structured` owns
  `run_structured`; `loom-subagent` owns the bounded `SubagentRuntime`, host
  derivation helpers, notifications, settings, and a private async semaphore;
  `loom-artifacts` and `loom-compaction` own output-budget/blob and compaction
  middleware pieces; `loom-ext`/`loom-packages`/`loom-script` own extensions
  and packages; `loom-testing` owns `ScriptedProvider`.
- **App host**: `loom-app-server` implements control/command/extension methods,
  durable journal, replay, and the combined permission/user-input broker.
- **Runtime**: `loom-runtime` owns `RuntimeSession`, extension host loading,
  MCP session lifecycle, layered config loading, bus/cache sinks, `tool_search`,
  extension UI slot, and app-server backend/factory seams.
- **Coding agent**: wires config layering over runtime config, context-file
  policy, MCP config paths, built-in extension metadata, packages, subagents,
  headless mode, REPL slash commands, and interactive brokers, and wraps
  `RuntimeSession` through host hooks.
- **Testing**: `loom-evals` runs TOML scenarios against
  `loom_testing::ScriptedProvider`.

These capabilities ship in the same `0.1.0` workspace and are documented by
behavior; they introduce no new deployment or gating concept.

### Permission rule matchers and user-layer persistence

`loom-policy::PermissionRule` matches on tool name (`"*"` wildcard allowed)
plus optional typed matchers: `argument_contains` (substring over serialized
arguments), `command` (glob over the string command argument selected by
`ToolAnnotations.shell_command_arg`, falling back to `command`, where `*` and
`?` cross `/`), and `path` (glob over the string path argument selected by
`ToolAnnotations.path_arg`, falling back to `path`, after stripping a leading
`./`, where `*`/`?` stay within a path segment and `**` crosses segments).
`escape_glob` literalizes metacharacters for generated rules.
`PolicyEngine` applies the first matching rule, then the mode fallback and
dangerous-command escalation. Coding-agent config adds
`[[permissions.rules]]` entries (`action` allow/ask/deny, `tool`, optional
`command`, `path`, `argument_contains`, `reason`); those entries are read only
from the user config layer — project `.loom/config.toml` cannot define rules,
`permission_mode`, or `trust_project`. REPL `a`/`always` answers build an allow
rule (bash `command` literalized with `escape_glob`, otherwise a `path` rule
when present), auto-allow matching calls for the rest of the turn, and persist
the rule to the user config after the turn via `add_permission_rule`.

### User input and `ask_user`

Core adds `UserInputBroker::request_user_input`, `PendingInteraction::user_input`,
`InteractionKind::UserInput`, and `InteractionResolution::Answered`;
`request_user_input_with_options` and `InteractionKind::UserInput { prompt,
options }` carry structured choices (options omitted when empty).
`ask_user` (sequential, read-only, not concurrency-safe) accepts a question and
optional options, forwards them to the broker, requires an installed broker,
and turns broker failure into a tool error. In the coding agent,
`ChannelUserInputBroker` persists the pending interaction, prompts the REPL,
and persists the resolution like approvals, failing closed on persistence
errors, missing interaction entries, disconnect, or EOF; text-only surfaces
compose options as `- choice` bullets. The app-server
`ProtocolPermissionBroker` implements both `PermissionBroker` and
`UserInputBroker`, serving both over `interaction_pending` /
`interaction/resolve` with the same idempotent resolve statuses and stale-pending
cleanup (`"session resumed after interruption"`) used for approvals;
`approved_always` persists an allow rule through the backend `ApprovalRecorder`
before resolving (failing closed when absent) and retains a
`RememberedApproval` matcher for same-runtime auto-allow.

### Context instruction files and prompt templates

`loom-runtime` loads instruction files through a host-parameterized
`ContextFilePolicy`; the coding agent supplies the policy that builds three
request-time prompt sections: nearest `SYSTEM.md` (searching workspace ancestors
then the user resource directory) as `system` and removing the default
`role`/`guidelines`; all `AGENTS.md` files from the user resource directory plus
workspace ancestors outermost to innermost as `context`, each prefixed with
`# <path>` and combined under a 32 KiB cap cut on a char boundary with
`\n[context truncated]`; and nearest `APPEND_SYSTEM.md` as `system_append`.
Symlinks and non-regular files are ignored. `ContextPromptHook` re-applies
these sections on every model call, so edits apply to a running
session. Prompt templates add positional argument
rendering (`render_args`: whitespace-split `$1`..`$9`, `${N}`, `${N:-default}`,
supporting one through nine arguments) and REPL dispatch `/<name> [args]`;
`/init` sends a fixed prompt asking the model to create or update the workspace
`AGENTS.md`.

### MCP wiring

`loom-mcp` owns the parameterized config loader over explicit host-chosen
paths; `loom-runtime::mcp` owns session lifecycle, `/mcp` commands, and
`McpConfig`, and the coding agent's `mcp` module keeps a facade that supplies
user `<config_dir>/mcp.json` always and project `<workspace>/.loom/mcp.json`
only when `trust_project` is enabled, with project entries overriding user
entries by server name. Each entry sets exactly
one of `command` (stdio; optional `args`, `env`) or `url` (streamable HTTP;
optional `headers`) and an optional `disabled` flag. `McpManager` connects in
the background when a Tokio runtime exists or lazily via `ensure_ready()` with
a 10 s connect timeout, guards connection panics, and reports
`Pending`/`Connected{tools, resources}`/`Failed{error}` statuses. Tools are
prefixed `mcp__<server>__<tool>`; each server becomes a deferred `ToolGroup`
named `mcp:<server>` (`default_active = false`) that `tool_search` activates;
servers whose `resources/list` succeeds also expose a sequential
`mcp__<server>__read_resource` synthetic tool (`{uri}`). `RuntimeSession`
exposes the `/mcp` command handler and coding-agent built-in metadata
advertises `mcp`; `/mcp` formats status,
and `/mcp add|remove|enable|disable|reload` edits the user `mcp.json`
atomically (temporary file plus rename), with disable/enable copying the
effective fallback entry when absent. `FileOAuthTokenStore` persists HTTP OAuth
tokens in `<config_dir>/mcp-auth.json` and fails closed on corrupt or
unreadable token files. A session rebuilds its agent and toolkit when MCP
tools or groups change.

### Model configuration, caching, thinking, cost, and structured output

Coding-agent config adds top-level `thinking`, `prompt_cache`, `[models.<id>]`
overrides, and `[providers.<name>]` with `kind` (`anthropic`, `openai`,
`openai-compatible`, `openai-responses`), `base_url`, `api_key_env`,
`prompt_cache`, and per-provider model entries carrying context limits,
modalities, capabilities, and pricing. Configured provider models join the
catalog under the provider name, with `[models.<id>]` overrides applied last;
`openai-compatible` requires `base_url` and uses the OpenAI Chat adapter. Model
params also carry `top_p`, `stop`, `tool_choice`, and `extra` (merged last);
provider auth supports API-key/OAuth with token refresh, the catalog supports
conditional refresh (ETag/Last-Modified/304), and providers expose token
counters (heuristic and Anthropic `count_tokens`). `ThinkingConfig::from_level`
maps `off`, `low` (1024), `medium` (4096), and `high` (8192), clamps the budget
below `max_tokens`, and is switchable with `/thinking`; `LOOM_MODEL`,
`LOOM_PROVIDER`, and `LOOM_BASE_URL` override model selection and endpoints.
Anthropic prompt caching is an opt-in request-shape change adding at most two
ephemeral breakpoints (system prompt and last content block of the last mapped
message), with the effective flag resolved from provider `prompt_cache`, then
top-level `prompt_cache`, then the model's catalog `prompt_caching` capability;
OpenAI adapters do not consume the flag. `loom_session::usage_totals`
aggregates lifetime usage on the current branch by model (compaction does not
reset it), `/cost` prices those totals with catalog pricing, and app-server
snapshots expose `usage: SessionUsageSummary` (tokens plus optional
`cost_usd`).

`loom_structured::run_structured<T>` sends `ModelParams.response_schema`
natively where the provider supports it (OpenAI Chat `response_format` json
schema, OpenAI Responses `text.format` json schema; Anthropic intentionally
ignores it) and always derives an agent carrying a schema-describing
`final_answer` tool. Validation failures retry up to three attempts total with
schema feedback, accepting either a `final_answer` call or assistant text
parsed as raw JSON, a fenced ```json block, or the span from first `{` to last
`}`. Non-validation errors are returned without retry.

### App-server control methods and durable journal

`loom-protocol` adds `model/list`, `session/list`, `session/set_model`,
`session/set_permission_mode`, `session/fork`, `session/plan`,
`session/set_name`, and `session/delete`; the redesign adds `command/list`,
`command/run`, `extension/list`, and `extension/reload`; the TUI note adds
`session/set_thinking`, workspace file search adds `files/search` and
`files/search/cancel`, extension custom UI adds `extension/ui/resolve`, and
connection-scoped `session/unsubscribe` detaches a runtime (34 request methods
total). `loom-app-server`
implements them via default `SessionBackend` hooks, requiring idle sessions for
mutations; session names are persisted as a custom entry in the `session`
namespace. `initialize` capabilities advertise `methods` (built-ins filtered by
`BackendCapabilities` plus gated custom methods), `api_version`,
`durable_journal`, host `permission_modes`, and `approval_recorder`; snapshots
include `info: SessionInfo` (with host `metadata`), `messages:
Vec<SnapshotMessage>`, and `usage: Option<SessionUsageSummary>`
refreshed from the backend at runtime creation and after each turn, and visible
metadata changes emit `state_changed`. Command descriptors carry
`output_action`, generic UI actions, `hidden`, and `overrides_local`;
`session/list` entries carry generic `relationship`; `session/create`/`load`
accept optional `cwd`. Durable `seq` counts persisted events only; transient
`tool_update` events carry the current durable `seq` without advancing it, and
every event carries `log_epoch`. The journal is still always kept in memory and
bounded by `max_journal_events` (default 4096); when the host configures
`ServerConfig::with_journal_dir` (the reference CLI `--app-server` enables it
under `<workspace>/.loom/sessions/journal` alongside the file session store and
model catalog), events persist to
`<journal_dir>/<session_id>.jsonl` with the epoch in
`<session_id>.epoch`. The file appends and flushes while under the bound, then
rewrites atomically with the retained tail; a malformed line is treated as a
truncated tail and the valid prefix is rewritten. Replay via
`session/subscribe`/`session/resume` happens only when the caller's
`log_epoch` matches and the journal covers `after_seq + 1` contiguously through
the current durable `seq`; otherwise the server returns a fresh snapshot with
`replayed: false`. `session/delete` cancels the runtime, resolves pending
interactions, closes and removes journal files, cleans session uploads, and
deletes the stored session.

### Headless mode

`loom-coding-agent --print`/`-p` runs a single turn through `run_headless` with
no interactive brokers, so approvals fail closed and tool calls requiring
approval become tool errors unless the permission mode does not ask. Slash
commands run through the session command path without a model call, and JSON
output emits a command result line for them. `--output-format text` (default)
writes the final assistant text after the turn; `json` writes each translated
`SessionEventParams` as one compact JSON line flushed immediately, with
diagnostics on stderr. `--session` resumes an existing session by id; `--model`
and `--permission-mode` override config for the process and cannot be combined
with `--app-server`; `--print` cannot be combined with `--app-server` or
`--resume`. Exit status is 0 only when the turn ends `completed`, 1 for
configuration/runtime errors or other end reasons, and 2 for CLI usage errors.

### Subagent delegation

`loom_subagent::SubagentRuntime` bounds concurrent delegations with
`SubagentLimits` (default `max_concurrent = 4`, `max_turns = 20`, both floored
at 1) using a private cancel-aware semaphore, and emits
`SubAgentEvent::{Started, Completed, Failed}` around
`ChildSessionLauncher::spawn_child` and `ChildAgentRunner::run_child`; the
subagent contract types, host derivation helpers, notification delivery,
settings schema, and child-event forwarding live in `loom-subagent`. The coding
agent's `delegate` tool creates a fresh child session (no fork mode) persisted
in the same store with a `subagent`-namespaced `ParentChildRecord` and pinned
child metadata recording parent session/entry, definition, mode, name, depth,
and worktree flag. Child context is derived from the immediate parent's
effective tools, narrowed permission snapshot, workspace/worktree, and resolved
model, with interactive and depth-limited tools removed; the default shares the
parent workspace, while `worktree: true` creates a detached git worktree at
`.loom/worktrees/<child_session_id>`, keeps it according to
`[subagent] worktree_cleanup`, and records a `git diff --stat HEAD` summary.
Child progress is forwarded as tool updates; background completion and child
reports persist schema v2 `SubagentNotification` entries and queue/wake parent
turns; cancel, max-turns, and error outcomes become tool errors or
notifications, and the result names the child session id. The
[subagent definitions record](2026-12-18-subagent-definitions-lifecycle.md)
records the current control, budget, and lifecycle details.

### Evals and tracing

`loom-evals` provides the `loom-eval` binary and library functions
(`run_paths`, `run_scenario`, `load_scenario`, `parse_scenario`). Scenarios are
TOML with `name`, `prompt`, optional `system_prompt` and `max_turns`, a required
non-empty `responses` array (`text` and/or `tool_calls` with deterministic
`call_1` ids when omitted), and `expect` assertions (`end_reason`,
`final_text_equals`, `final_text_contains`, `tool_calls`, `tool_error_count`,
`request_count`). The runner drives the core `Agent` with
`loom_testing::ScriptedProvider` and built-in `echo`/`fail` tools under
`bypass` mode. Shipped scenarios under
`evals/` cover text response, tool call, tool error, max turns, and exhausted
responses. Libraries emit debug-level `tracing` spans (`agent.run`,
`agent.turn`, `model.call`, `tool.call`, `provider.request`) and never
install subscribers or exporters; hosts choose filtering and export.

## Alternatives considered

**Project-level permission rules.** Allowing repository `.loom/config.toml` to
define permission rules, permission mode, or trust would let a checked-out
repository grant itself tool execution or weaken user deny rules. Rules and
trust are user-layer only; project config is limited to non-security policy
such as model, tools settings, retry, media, and subagent limits.

**Ephemeral-only always-allow.** Keeping REPL `a`/`always` answers in memory
would force the user to re-approve identical commands every session. Persisting
an escaped allow rule to the user config keeps the convenience while avoiding
glob injection; the same-turn in-memory copy avoids duplicate prompts.

**RAG or knowledge-base retrieval.** Retrieval-augmented generation and
vector/knowledge-base search are explicitly out of scope for the agent harness.
Context enters through instruction files, skills, prompt templates, resources,
tool results, and session history; indexing, embeddings, and retrieval services
belong to host applications and can be exposed as tools.

**Sandboxing tool execution.** OS-level sandboxing (seccomp, containers, landlock,
network isolation) is deferred. The shipped boundary is the fail-closed
permission policy plus the advisory dangerous-command heuristic; strong
isolation is a host or platform concern, not a core contract.

**Server-initiated JSON-RPC requests for approvals and questions.** Reverse-RPC
for `ask_user` or approvals would add a second request direction and would not
survive reconnects. Persisted `PendingInteraction` entries plus
`interaction_pending` notifications and idempotent `interaction/resolve` keep
one direction, support stale-interaction cleanup on load/resume, and let the
same broker serve both permissions and user input.

**Native-only structured output.** Requiring provider-native JSON schemas
would make structured output impossible on Anthropic's Messages API and brittle
across OpenAI-compatible endpoints. Sending `response_schema` when supported
and always deriving the schema-carrying `final_answer` tool with a bounded
validation retry loop works everywhere at the cost of at most three attempts.

**Mid-run mailbox or team orchestration.** Giving subagents mailboxes, mid-run
steering, or shared mutable state would add scheduler,
deadlock, and cost-control complexity. The shipped model is bounded delegation
with fresh persisted child sessions, configurable `max_depth` (default 1),
parent-provided context derived from the immediate parent, inherited narrowed
permission rules, and persisted notifications rather than mid-run mailboxes; the
delegate tool returns a final text or optional diff summary, and background
children report through notification wake turns.

**Worktrees by default.** Always creating a worktree would force git
availability and disk copies on every delegation. Sharing the workspace is the
default; `worktree: true` is opt-in for isolated edits and reports a diff
summary instead of auto-merging.

**Auto-activating every MCP server's tools.** Exposing all MCP tools
immediately bloats tool definitions and adds server startup failures to the
default prompt. Deferring each server behind `mcp:<server>` and
`tool_search`, with a 10 s background connect and status reporting, keeps the
default surface small and consistent with toolkit groups; the resource tool is
added only when the server answers `resources/list`.

**TOML/YAML MCP configuration.** MCP configuration is JSON (`mcp.json`) to
match the MCP ecosystem and to allow `/mcp` commands to edit the user file
atomically without rewriting the layered TOML config. Project MCP entries sit
behind `trust_project` like other project resources.

**Always-on durable journal or replacing snapshots.** Writing journal files for
every host would impose disk I/O and lifecycle management on embedded and test
hosts. The journal is opt-in via `journal_dir`, advertises `durable_journal`,
and remains a bounded replay optimization; an epoch mismatch or evicted cursor
falls back to the snapshot instead of treating the journal as authoritative.

**Headless mode implemented as an app-server subprocess client.** Running
`--print` by spawning a protocol server would add framing, handshake, and
process overhead for a one-turn CLI mode. In-process `run_headless` reuses the
server's `Translator` directly and documents its incompatibility with
`--app-server`/`--resume`; the trade-off is that headless JSON output mirrors
`session/event` shapes without full server semantics.

**Live-provider eval scenarios.** Running evals against real APIs is
non-deterministic and requires credentials. `loom-evals` drives the core loop
with `ScriptedProvider` and deterministic built-in tools, committing `evals/`
TOML expectations so regressions in loop end reasons, tool call ordering, tool
errors, and request counts are caught offline.

**Libraries installing an OpenTelemetry exporter.** Bundling an exporter or
subscriber in `loom-core` or `loom-providers` would pull observability and async
runtime dependencies into libraries and force a logging policy on hosts.
Libraries only emit cheap debug spans; applications install and filter their
own subscriber/exporter.

**Deferred surfaces: web apps, hosted package marketplace, Google/Bedrock
adapters.** The terminal frontend ships as `loom-tui` with `loom-app-client`
(see [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md));
`loom-coding-agent` is the only in-repo application and other hosts (web or
otherwise) are built downstream on the harness crates. The minimal core
redesign ships a package installer (`loom-packages`, `/ext`, `loom ext`) with
installs from local/git/archive/registry-index sources and capability consent,
while a hosted marketplace and dependency resolution remain deferred; provider
coverage stays Anthropic plus OpenAI Chat/Responses with custom endpoint
support via `[providers.<name>]` rather than adding Google or Bedrock adapters
now; WASM extension runtimes remain deferred.

## Consequences

- The library-first boundary holds: core keeps only contracts and the loop
  (`UserInputBroker` and other pure contracts); the structured loop, subagent
  runtime, output budget, compaction middleware, and testing helpers live in
  focused crates, and all filesystem, git, HTTP, MCP, and protocol concerns
  stay in app/support crates.
- Permission rules are safer by construction: project config cannot grant
  permissions, generated always-allow rules escape glob metacharacters, and
  fail-closed behavior remains the default when no broker is installed (headless
  and non-interactive clients).
- Clients that want `ask_user` or approvals must install a broker and resolve
  persisted interactions; a missing client yields tool errors, never hanging
  approvals.
- Context instruction files are re-read on every model call, so live edits take
  effect immediately; this costs a few file reads per call and silently ignores
  symlinked files.
- MCP servers connect lazily/in the background and stay hidden until activated
  by `tool_search`; `/mcp` status and user-file edits are the operational
  surface, and OAuth tokens live in `mcp-auth.json` with no browser flow.
- Provider/model configuration is more expressive (custom kinds, endpoints,
  catalog metadata, pricing, thinking levels, prompt caching), but config
  validation now fails fast on unknown provider kinds, missing
  `openai-compatible` base URLs, unknown tool groups, and unknown thinking
  levels.
- Structured output costs up to three model attempts on validation failure and
  may parse fenced or embedded JSON from text when a provider does not call
  `final_answer`.
- Subagent delegation is bounded and predictable (4 concurrent, 20 turns,
  `max_depth` default 1); child sessions are persisted and discoverable,
  worktree retention follows `[subagent] worktree_cleanup`, and child context
  derives from the immediate parent rather than copying the full transcript.
- Headless mode is predictable for scripts: fail-closed approvals, exit code
  0/1/2 semantics, line-delimited JSON events with diagnostics on stderr, and
  no interactive prompts.
- Durable app-server replay survives restarts when `journal_dir` is enabled
  (the reference CLI enables it by default); embedded hosts that leave it unset
  still replay from memory within a process and
  fall back to snapshots after restarts or journal eviction. The bounded
  journal trades exact long-history replay for fixed disk usage.
- Evals give offline regression coverage for loop semantics but only exercise
  the core loop with scripted responses and two synthetic tools; provider HTTP
  behavior remains covered by provider wiremock/fixture tests.
- Tracing spans are free when no subscriber is installed and filtered out at
  default levels (`debug`), at the cost of requiring hosts to opt in to
  visibility.

## Verification

- `python3 tools/verify_agent_notes.py` validates this note and all active
  notes.
- `cargo test -p loom-structured` covers `structured_output.rs` and
  `cargo test -p loom-subagent` covers `subagent_runtime.rs`; core tests cover
  the loop, contracts, media, preflight, and retry surfaces.
- `cargo test -p loom-policy` covers rule matchers, globs, escaping, and
  dangerous-command escalation.
- `cargo test -p loom-session` covers usage totals, microcompaction, branch
  summaries, and session deletion.
- `cargo test -p loom-protocol` and `cargo test -p loom-app-server` cover the
  methods (including commands/extensions), capabilities/`api_version`, journal
  replay, usage summaries, and user input.
- `cargo test -p loom-app-client` and `cargo test -p loom-tui` cover the client
  over duplex streams and TUI rendering/state; coding-agent PTY tests in
  `tests/tui_e2e.rs` exercise the real TUI and `--repl` fallback.
- `cargo test --workspace --all-features` (or
  `cargo test -p loom-coding-agent --features scripting`) covers context files,
  permission rules, `ask_user`, packages/extensions/commands, headless
  CLI/output, MCP config/manager/session (runtime and coding-agent suites),
  subagent delegation, custom
  providers, thinking/cost, config settings, and TUI/PTY flows.
- `cargo run -p loom-evals -- evals/` runs the committed offline scenarios.
- `docs/protocol.md` documents the wire surface for clients.

## Deferred

- Sandboxed tool execution and stronger isolation boundaries.
- Hosted package marketplace and dependency resolution beyond the shipped
  `loom-packages` installer (`/ext`, `loom ext`).
- WASM extension tier.
- Google and Bedrock provider adapters; provider OAuth browser flow;
  automatic 401 refresh/retry in the model loop.
- OpenTelemetry exporter or subscriber shipped from libraries.
- Mid-run subagent mailboxes, steering, recursion, and team orchestration.
- Blob-store and worktree garbage collection.
- RAG/knowledge-base retrieval remains explicitly out of scope for the harness.

## Related

- [loom-harness v2 architecture](2026-12-16-loom-harness-v2.md)
- [Minimal core redesign](2026-12-16-minimal-core-redesign.md)
- [Permission model](2026-12-16-permission-model.md)
- [Session v2 schema](2026-12-16-session-v2-schema.md)
- [Compaction and tool context](2026-12-16-compaction-and-tool-context.md)
- [MCP client](../feature/2026-12-16-mcp-client.md)
- [JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md)
- [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)
- [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md)
- [Multimodal media contract](2026-12-16-multimodal-media-contract.md)
- [Protocol user documentation](../../../../docs/protocol.md)
