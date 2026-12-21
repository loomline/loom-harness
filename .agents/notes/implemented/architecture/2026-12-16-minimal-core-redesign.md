# Agent Note: Minimal core redesign

Status: implemented

## Problem

The [v2 architecture](2026-12-16-loom-harness-v2.md) validated a broad feature
set, but its `loom-core` accumulated capabilities that are not part of a
minimal agent loop: compaction middleware, output budgets and blob storage,
structured output loops, subagent runtime coordination, memory/workspace/
scheduler contracts, and personal-assistant (PA) vocabulary. Those modules
brought dependencies and policy decisions into the crate meant to stay small
and reusable. At the same time, the extension layer needed stronger capability
and lifecycle semantics, extensions had no installable package path, tool
arguments were not validated before hooks or execution, and the coding agent
hard-coded capabilities that third-party extensions could not replace.

The target philosophy is pi-style minimalism: a small, well-tested core loop
with explicit extension seams, and everything opinionated shipped as separate
crates or extensions that can be composed, replaced, or omitted. Personal
assistants are a separate product that consumes the harness crates rather than
a built-in contract surface.

## Decision

### Core boundary and crate split

`loom-core` is reduced to the loop and provider-agnostic contracts with no
I/O: `agent`, `artifact` (`ArtifactRef` only), `cancellation`, `error`,
`event`, `guard`, `hooks`, `interaction`, `message`, `middleware`,
`permission`, `prompt`, `provider`, `retry`, `streaming_json`, `tool`,
`tool_validate`, `toolkit`, plus private tool batch/execution helpers.
Everything else moved to focused crates that depend on core:

- `loom-artifacts` — `Artifact`, `BlobStore`, `OutputBudgetConfig`,
  `apply_output_budget`, `OutputBudgetMiddleware`, and
  `file::FileBlobStore` (`.loom/blobs/<sha256>`).
- `loom-compaction` — `CompactionHandler`, `CompactionMiddleware`, token
  estimators, and media token constants. `CompactionTrigger`,
  `CompactionOutcome`, and compaction lifecycle events stay in core so the
  event contract does not depend on the implementation crate.
- `loom-structured` — `run_structured<T>` with the `final_answer` tool and text
  fallback (3 attempts).
- `loom-subagent` — `SubagentRuntime`, bounded limits, child launcher/runner,
  subagent contract types, host derivation helpers, notification delivery,
  child-event forwarding, and `[subagent]`/`[subagents.<name>]` settings. Git
  worktree behavior stays in the coding-agent `delegate` tool.
- `loom-testing` — `ScriptedProvider` for offline tests.
- `loom-ext` — extension manifest, API version, capabilities, generation
  registry, host/API/event/context types, and lifecycle.
- `loom-packages` — package sources, registry index, lockfile, installer, and
  capability consent.
- `loom-script` — Lua extension runtime on `loom-ext`.

PA contracts (`Workspace`, `MemoryBackend`, `Scheduler`, sub-agent contracts)
and the `loom-pa` crate are removed from the workspace. The harness remains
tool- and provider-agnostic so a personal-assistant project can be built
externally on top of the loop, session, providers, and app-server crates.

### Context pipeline and hooks

Request-time context assembly is a two-stage pipeline:

1. `Hook::on_system_prompt` and the system-prompt middleware chain build
   `PromptSection`/`SystemPrompt`; `Middleware::system_prompt` now returns a
   `Result` and errors fail closed.
2. `Hook::transform_context(&mut ContextTransform)` mutates the working
   transcript (messages, system prompt, tools, params). A request-only copy then
   passes through `Hook::convert_to_llm(&mut Vec<Message>)`,
   `Hook::before_provider_request(&mut ModelRequest) -> HookDecision` (`Ask`
   fails closed), and `Hook::after_provider_response(&mut Message)`.

`transform_input` still runs on `AgentInput`. Request-only `convert_to_llm`
mutations never leak into session history, and the system prompt is never
stored as a transcript `Role::System` message.

### Tool preflight and execution

Tool batches run a sequential preflight in assistant source order before any
execution starts:

1. Resolve the tool name (unknown tools become errors).
2. Coerce and validate arguments (`tool_validate.rs`): string values are
   coerced to integer/number/boolean only when the schema type excludes string,
   recursing into properties/items/`prefixItems`/`additionalProperties` and
   local `$ref`/`allOf`; validation uses the `jsonschema` crate under
   `catch_unwind`, and unsupported external `$ref`, compile errors, validation
   failures, and panics become `InvalidRequest` tool errors.
3. Run `before_tool_call`; a hook may rewrite the tool name or arguments, which
   are re-resolved and re-validated.
4. Evaluate the fail-closed permission policy/broker gate.

Then calls execute in parallel unless any tool in the batch declares
`ExecutionMode::Sequential`, in which case the whole batch is sequential, with
results recorded in source order. `after_tool_call(&ToolCallContext,
&mut ToolResult)` runs only after a tool body returns and may rewrite the
result; preflight failures, denials, timeouts, cancellations, and panics skip
it. Tool calls in a `StopReason::MaxTokens` reply are replaced with synthetic
`InvalidRequest` errors and never executed because their arguments may be
truncated. `streaming_json.rs` provides a streaming tool-argument parser for
partial previews.

### Errors, models, and providers

`LoomError` drops the dedicated `http_status` field; providers and MCP attach
HTTP status under `details.http_status` (`attach_http_status` /
`HTTP_STATUS_DETAIL_KEY`). `Retry-After` parsing (integer/fractional seconds,
IMF-fixdate/RFC 850/asctime HTTP dates) moves to
`loom-providers::retry_after`; core `RetryMiddleware` remains the single retry
owner and honors `retry_after_ms`.

`Message` gains optional `provider`/`model` source metadata. Adapters drop
`Thinking` blocks from an assistant message whose source differs from the
request's provider/model (cross-provider/model handoff), while unannotated
messages keep old behavior. `ModelParams` adds `top_p`, `stop`, `tool_choice`,
and `extra` (merged last, wins collisions). Providers add API-key/OAuth auth
with token refresh, conditional catalog refresh (ETag/Last-Modified/304), and
token counters (heuristic plus Anthropic `count_tokens`). They still make one
attempt per request and classify failures.

### Extensions: capabilities, generations, and Lua actor runtime

`loom-ext` defines the extension contract:

- `manifest.toml` carries `name`, `version`, optional `api_version` range,
  `entry` (default `main.lua`), optional `runtime` identifier, `requires`,
  `sha256`, `description`, `skills`, `prompts`, themes, subagent files,
  `resource_filters`, and optional `config_schema`; `EXTENSION_API_VERSION = 1`.
  Invalid names, versions, escaping paths, or bad digests fail validation; the
  Lua loader accepts only an absent or `"lua"` runtime and refuses other
  runtimes before entry execution.
- Capability tokens are explicit (`session:write`, `event:subscribe`,
  `tool:register`, `command:register`, `provider:register`, `hook:register`,
  `middleware:register`, `resource:register`, `skill:register`,
  `template:register`, `ui:request`); host compatibility requirements use
  `mode:*`, `skill:*`, `feature:*`, and `tool:*`. Load fails closed with
  `missing requirement: <token>`; unauthorized API calls return `Permission`.
- `ExtensionContext` carries an optional `ExtensionUiBroker` (wire-shaped
  `UiDocument`/`UiNode`/response types and a `show`/`update`/`close`/`wait`
  trait) supplied by `ExtensionHost`/`ExtensionOptions`; `show_ui`,
  `update_ui`, `close_ui`, `wait_ui`, and `request_ui` enforce `ui:request`,
  the active generation, broker presence, and handle ownership, failing closed
  with structured `LoomError`s.
- `ExtensionHost` publishes immutable generations; `GenerationClock` makes the
  new generation active for setup/load-time writes and rejects stale callbacks
  or registrations with `stale extension generation`.
- The `Extension` lifecycle runs `setup`, `session_start`, and
  `session_shutdown`; the host supports initial load and reload reasons.

`loom-script` runs each generation as a dedicated actor: one OS thread owns the
`!Send` Lua state on a current-thread runtime/local set, and JSON messages
carry the generation id. Scripts remain trusted code (no sandbox). Preview uses
the same load path with inert sinks, never publishes, and dispatches no
lifecycle events. Reload drains outgoing bus events, fingerprints regular
files, runs `session_shutdown(reload)` while the old generation is current,
builds and validates the new generation under the lock, swaps `current()` before
releasing the lock (load-time registrations and `append_entry` succeed), then
runs `session_start(reload)` without holding it; nested/reentrant callbacks
share the outer deadline. Transform hooks and middleware fail closed on runtime
errors; notification and lifecycle errors are recorded and swallowed. Canonical hook event names
(`transform_context`, `convert_to_llm`, `before_provider_request`, etc.) keep
legacy aliases. Extension directories are user then workspace
(`<config_dir>/extensions`, `.loom/extensions`, sorted, symlinks rejected)
plus package directories; loose top-level `*.lua` files are user-trusted
extensions. Lua tool, command, hook, event, and middleware context tables
expose UI calls backed by the host broker; because callbacks run on the actor's
current-thread runtime, each broker call runs on a scoped helper OS thread with
its own current-thread runtime and is joined, so the actor blocks for the call
(bounded by broker wait timeouts; the Lua instruction timeout hook cannot
preempt it). WASM plugin runtimes are deferred.

### Packages and consent

`loom-packages` installs extension packages from local directories, git
repositories, sha256-verified `.tar.gz` archives, or a static JSON registry
index (`[packages].registry` in the user config layer). Installed layouts are
`<config_dir>/packages/<name>/<version>` and, only when trusted,
`<workspace>/.loom/packages/<name>/<version>`, each scope tracked by a
deterministic sorted `packages.lock` written atomically. Runtime package
discovery is lockfile-driven: installed trees load only when the lockfile entry
verifies the tree digest and manifest identity; malformed lockfiles fail closed
for the scope, and unlocked or tampered directories are skipped with
diagnostics. `remove`/`unlink_local` validate the dependency graph before
saving, and `rollback` restores dependencies and provenance and revalidates
them. Manifest-bundled
skills and prompts load through `loom-resources::load_package_resources`
(rejecting symlinks and escapes).

Fresh installs auto-grant declared capabilities after host-capability
validation. Reinstalling over an existing package or updating it when new
capabilities appear fails closed unless consent approves exactly the added
tokens: REPL `/ext` prompts interactively, while the CLI requires the exact
`--approve-added-capabilities` list. Package management never edits permission
rules. The coding agent exposes `/ext
list|search|install|remove|update ... [--project]` and `loom ext ... [--project]
[--workspace DIR] [--approve-added-capabilities ...]`.

### Coding-agent built-ins and frontends

The coding agent moves its default capabilities into a built-in extension layer
implemented through `loom-ext` (`builtin:*` names, source `"builtin"`): plan
mode tools/hooks, `ask_user`, `delegate`, `tool_search` metadata, MCP metadata
and command registration, compaction middleware, skills, context-file hooks,
and related metadata. The runtime owns the `tool_search` implementation, MCP
session lifecycle and `/mcp` handler, extension host loading, and the generic
session loop; the coding agent wires them through `RuntimeHooks` and
`RuntimeSession` and keeps built-in protocol metadata. Each agent build or
reload reconstructs fresh immutable state so plan state, resources, session ids,
and MCP tools cannot go stale across new sessions, reloads, or model switches.
The base tools stay read/write/edit/bash/glob/grep. Built-ins load before
Lua/package extensions:
same-name tools/commands/providers from Lua/package replace built-ins
deterministically; built-in hooks and middlewares run in established order
ahead of Lua hooks/middlewares; resource precedence is disk < package-bundled
< extension-registered.

The library keeps coding-specific host wiring (`src/host/**`) over
`loom_runtime::RuntimeSession`, while frontend modules under `frontend/` (`tui`,
`repl`, `headless`, `cli`, `ext_cli`, `ext_commands`, `render`, `app_server`)
and `main.rs` are thin frontends. The
[TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)
note adds `loom-tui`/`loom-app-client`, the terminal frontend default on a TTY,
and the `session/set_thinking`/state-metadata/always-allow protocol additions;
`loom-tui` is generic over server descriptors, `SessionInfo.metadata`, and host
renderers and depends only on `loom-protocol`/`loom-app-client`.
`main.rs` parses CLI arguments and dispatches; slash-command headless prompts
run through the session command path without a model call.

### Protocol extensions

`loom-protocol` now defines 34 request methods, adding `command/list`,
`command/run`, `extension/list`, `extension/reload`, `files/search`,
`files/search/cancel`, `extension/ui/resolve`, `session/unsubscribe`, and (with
the TUI note) `session/set_thinking`.
`initialize` results
include `api_version` alongside `protocol_version`, host capability gates, and
custom permission mode names. `command/list` descriptors carry `source`,
`argument_hint`, `output_action` (`display`/`submit_to_model`), optional
generic `action` kinds, `hidden`, and `overrides_local`; `command/run` returns
text output; `extension/list` returns the generation plus extension metadata
and errors; `extension/reload` reports `reloaded`. Command/extension mutations
require an idle session, while `command/list` and `extension/list` are
read-only and load on demand. Durable `seq` counts persisted events only,
transient `tool_update` events carry the current durable `seq` without advancing
it, and every event carries `log_epoch`. `SessionListEntry.relationship` carries
generic parent/child relationships from host decorators, `SessionInfo.metadata`
flows through snapshots/events, and session create/load accept optional `cwd`.
Workspace file search (`files/search`,
`files/search/cancel`) is session-free and bounds traversal by entries, depth,
and time. Extension custom UI uses bounded declarative documents and
descriptor slots with `extension/ui/show`/`update`/`close` notifications and
idempotent client resolution; `ui://` resources are session-scoped declaration
metadata cleared on close/reload with no message channel or rendering.

### Personal-assistant rationale consolidated

The removed PA note argued that a second, non-coding consumer validates that
core contracts are not coding-agent-specific, that narrow `Workspace`,
`MemoryBackend`, `Scheduler`, and subagent types keep product concerns out of
the loop, and that minimal local reference implementations (in-memory context,
file JSONL memory, in-process timers, offline demo) were enough to exercise
them. Its rationale for keeping I/O-free traits in core and file/scheduler
implementations outside core still informs the new crate boundaries: the core
remains free of filesystem and scheduler assumptions, and a separate PA project
can define those contracts and backends without binding coding agents to
unused traits. Its consequences — minimal non-persistent references, deferred
channels/cron/multi-tenancy/mid-run mailbox orchestration — remain deferred
downstream.

### CI and documentation

The CI workflow adds a Rust job running `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets --all-features -- -D warnings`, and
`cargo test --workspace --all-features`, alongside the existing Agent Notes and
file-size gates (including tool self-tests).

## Alternatives considered

**WASM plugin runtime now.** A WASM sandbox would give untrusted extensions an
isolation boundary and cross-language support, but binary size, toolchain,
host-import surface, and async/callback bridging are substantial. Lua remains
the single shipped runtime; WASM stays deferred.

**Rhai or another embedded scripting language.** Lua's table-based API and
existing `mlua` integration already match the extension surface; switching
would rewrite scripts and bindings without a capability benefit.

**Native dynamic libraries for extensions.** Platform-specific ABI, symbol
loading, and crash isolation would complicate distribution and safety far
beyond the manifest/package model; native plugins are rejected.

**Keep output budget, compaction, structured output, subagents, and artifacts
in `loom-core`.** Convenient for a single crate, but it bloats core
dependencies and mixes policy with the minimal loop; moving them to focused
crates keeps core small and lets apps choose features.

**Keep PA contracts in core.** Personal-assistant traits are not needed by
coding agents and pulled domain vocabulary into the shared layer; a separate
project can define and evolve them.

**Self-built JSON Schema validation.** A hand-rolled validator would be hard to
keep compatible with real schemas; using the `jsonschema` crate plus explicit
coercion covers validation with panic isolation around compilation and
evaluation.

**Keep kind:value requirements only.** A single `modes/skills/features/tools`
capability bag could not express APIs that need distinct session/event/
registration permissions; explicit capability tokens plus compatibility
categories make grants auditable.

**A single long-lived Lua state with mutexes.** Shared state and `!Send` Lua
values across async tasks caused lock contention and made reload isolation
hard; per-generation actor threads with JSON messages isolate states and make
generation checks natural.

**Reject package management until a marketplace exists.** Installing local,
git, archive, and registry-index packages without a marketplace still gives
extensions a usable distribution path while deferring curation and hosted
services.

**Require user trust for all project packages or auto-grant new capabilities on
update.** Project packages follow the existing project trust boundary; updates
that add capabilities fail closed because an update must not silently widen
permissions.

**Add Google/Bedrock adapters and provider auto-retry with the redesign.**
Provider coverage stays Anthropic and OpenAI Chat/Responses with custom
endpoints; authentication failures stay explicit errors rather than automatic
token refreshes/retries in this change.

## Consequences

- `loom-core` stays small and I/O-free; feature crates can be consumed
  independently, at the cost of more workspace crates and feature wiring in the
  coding agent and tests.
- Context transformations are split clearly between working-transcript hooks
  and request-only conversion, and system-prompt middleware failures fail
  closed.
- Tool arguments now fail early with structured errors, and malformed or
  truncated (`MaxTokens`) tool calls never execute; `after_tool_call` only sees
  tools that actually ran.
- Removing `LoomError.http_status` is a breaking wire/serde change; HTTP status
  lives in `details.http_status`. `Retry-After` parsing is provider-owned.
- Cross-provider/model handoffs drop foreign thinking blocks, avoiding provider
  signature errors at the cost of losing prior reasoning traces on handoff.
- Extension manifests require explicit capability tokens and API-version
  ranges; old compatibility requirements remain accepted through host
  capability kinds. Stale-generation callbacks fail instead of writing through a
  reloaded extension.
- Lua extensions retain trusted, unsandboxed execution. Per-generation actor
  threads add a thread per generation and JSON conversion overhead at callback
  boundaries.
- Packages are installable without a marketplace; project packages stay behind
  `trust_project`, and updates that add capabilities require exact consent,
  which adds friction to non-interactive automation.
- Built-in coding-agent capabilities become inspectable/replaceable extensions
  and rebuilt per session state, at the cost of careful merge ordering and
  snapshot invalidation during reloads/model switches.
- Protocol clients gain command and extension methods and `api_version`; older
  servers report `api_version` as absent/0.
- CI now enforces formatting, clippy with all features, and the full
  all-features test suite in addition to documentation and file-size gates.

## Verification

- `cargo test --workspace --all-features` covers all crates, including Lua
  integration tests.
- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
  --all-features -- -D warnings`, and `cargo test --workspace --all-features`
  run in the CI `rust` job.
- Core tests cover the context pipeline (`context_pipeline.rs`),
  preflight/hooks (`preflight_and_hooks.rs`), argument coercion/validation
  (`tool_validate.rs`), streaming JSON (`streaming_json.rs`), and existing loop,
  contract, retry, media, and panic surfaces.
- Capability crate tests cover artifacts (`output_budget.rs`), compaction
  (`compaction_middleware.rs`, `compaction_events.rs`), structured output
  (`structured_output.rs`), subagent runtime (`subagent_runtime.rs`), extension
  host manifests/capabilities/registry/host, package sources/lockfile/consent,
  and Lua hooks/middleware/lifecycle/stale generations/resources.
- Protocol and app-server tests cover wire formats, commands, extension
  listings/reload, handshake versions, and session flows; `loom-app-client` and
  `loom-tui` tests cover the client over duplex streams and TUI rendering/state;
  coding-agent tests cover built-in listings/overrides, package management
  (`/ext` and `loom ext`), headless command execution, provider configuration,
  and PTY TUI/--repl flows.
- `python3 tools/verify_agent_notes.py`, `python3 tools/check_file_size.py`,
  and `python3 -m unittest discover -s tools/tests -p 'test_*.py'` validate
  documentation, the file-size ratchet, and gate tooling.

## Deferred

- Google and Bedrock provider adapters; additional provider auth flows.
- WASM extension tier.
- Audio/video provider encoding, automatic image resize/recompression, and
  provider URL fetching.
- Automatic 401 token refresh/retry in the model loop.
- Mid-run subagent mailboxes, team orchestration, and durable workflows.
- Personal-assistant channels/IM gateways, cron scheduling, and multi-tenancy
  (separate project).
- Blob-store and worktree garbage collection; sandboxed tool or process
  isolation; RAG/knowledge-base retrieval remains out of scope.
- Multi-workspace app-server routing and server-initiated protocol requests.

## Related

- [loom-harness v2 architecture](2026-12-16-loom-harness-v2.md)
- [Session v2 schema](2026-12-16-session-v2-schema.md)
- [Compaction and tool context](2026-12-16-compaction-and-tool-context.md)
- [Permission model](2026-12-16-permission-model.md)
- [Lua extension v2](2026-12-16-lua-extension-v2.md)
- [Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md)
- [Multimodal media contract](2026-12-16-multimodal-media-contract.md)
- [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md)
- [JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md)
- [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)
- [Harness completion](2026-12-16-harness-completion.md)
- [MCP client](../feature/2026-12-16-mcp-client.md)
- [User-facing app-server protocol reference](../../../../docs/protocol.md)
