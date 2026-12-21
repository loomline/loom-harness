# Agent Note: loom-harness v2 architecture

Status: implemented

## Problem

v1 proved the core loop, JSONL tree session store, provider adapters, Lua
extension layer, and a dogfood coding-agent CLI, but it only had to satisfy one
consumer. The next step was to make `loom-harness` a general agent harness
framework that supports two downstream product classes: a ZCode-style coding
agent and a QwenPaw-style personal assistant. Reference surveys of pi,
AgentScope, ZCode, and QwenPaw showed a wide gap between v1 and the contracts
those products require: lifecycle hooks and middleware, request-time system
prompt assembly, usage-driven compaction and overflow recovery, permission and
approval, skills and on-demand tool loading, MCP, a capability-first model
catalog, suspendable interactions, and personal-assistant contracts (memory,
workspace isolation, triggers).

The v1 core architecture is kept as history in the archived
[loom-harness core architecture](../../archived/architecture/2026-12-16-loom-harness-architecture.md),
and the extension layer in
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).
This note records the shipped v2 baseline that supersedes the v1 transcript,
hook, prompt, and session-entry decisions. "v2" names this architecture/design
generation, not a crate version bump: the workspace version remains `0.1.0`.
The [minimal core redesign](2026-12-16-minimal-core-redesign.md) partially
supersedes this note: `loom-core` keeps only the loop and contracts, feature
crates own compaction/artifacts/structured output/subagents/testing, extensions
and packages move to `loom-ext`/`loom-packages`/`loom-script` with the Lua actor
VM, coding-agent built-ins run through `loom-ext`, PA contracts and `loom-pa`
are removed, and the protocol adds command/extension methods.

## Decision

`loom-harness` ships the v2 architecture generation: a framework layer of
contracts and libraries, with minimal reference consumers for vertical
validation. Channels/IM gateways, cron services, and multi-tenant servers stay
downstream of this repository. `loom-coding-agent` is the only in-repo
application; the terminal frontend ships as `loom-tui` with
`loom-app-client`, and future hosts are built downstream on the harness crates
(see [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)).

Subsystem details live in:

- [Session v2 schema](2026-12-16-session-v2-schema.md)
- [Compaction and tool context](2026-12-16-compaction-and-tool-context.md)
- [Permission model](2026-12-16-permission-model.md)
- [Lua extension v2](2026-12-16-lua-extension-v2.md)
- [Minimal core redesign](2026-12-16-minimal-core-redesign.md)
- [MCP client](../feature/2026-12-16-mcp-client.md)
- [Multimodal media contract](2026-12-16-multimodal-media-contract.md)
- [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md)
- [JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md)
- [Harness completion: rules, user input, MCP wiring, controls, headless and delegation](2026-12-16-harness-completion.md)
- [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)
- [User-facing app-server protocol reference](../../../../docs/protocol.md)

### Scope and breaking changes

- v2 is the framework layer plus the reference coding agent and its terminal
  frontend (`loom-coding-agent` + `loom-tui`); channel/IM gateways,
  schedulers, and other product hosts are downstream, not in-repo
  implementations.
- Breaking changes to v1 contracts were taken in place (`AgentEvent`, `Hook`,
  `Message`/`ContentBlock`, `Tool`, `ModelProvider`, `LoomError`, session
  entries); no compatibility alias layer is kept (legacy `image` JSON and v1
  sessions deserialize through compatibility paths) and v1 sessions load
  through one-shot schema migration.
- Architectural invariants are kept: `loom-core` stays I/O-free and light,
  `Tool` remains object-safe, emitted `AgentEvent`s are immutable,
  `ToolSpec.timeout` stays `Option` with no global default, and Lua extensions
  stay trusted and unsandboxed; WASM plugin runtimes stay deferred.
- The crate split keeps opinionated capabilities outside `loom-core`; the
  redesign note records the boundaries and the removed PA surface.
- The workspace crate version is unchanged at `0.1.0`; the v2 generation is a
  design baseline, not a semver bump.
- RAG/knowledge-base retrieval is out of scope for the agent harness; document
  ingestion, indexing, and retrieval belong to host applications.

### Crate map

- `crates/loom-core` — minimal loop and contracts only, zero I/O: messages and
  content blocks (`Media`, `AgentInput`, `Hint`/`Custom`, optional
  `provider`/`model` metadata), prompt sections, hooks (`HookEvent`,
  `ContextTransform`) and middleware onion (model/tool/compaction/system
  prompt), pending interactions and `UserInputBroker`, permission
  decision/policy/broker types, thinking/tool-choice/extra model params, tool
  groups (`Toolkit`) and object-safe `Tool`, `ArtifactRef`, structured
  `LoomError` (`ErrorKind`/`ErrorPhase`), `RetryMiddleware`, panic guards,
  tool preflight/validation (`tool_validate.rs`) and streaming JSON parser
  (`streaming_json.rs`), compaction trigger/outcome event contracts, and
  tracing debug spans. No compaction middleware, output budget/blob store,
  structured-output loop, subagent runtime, or PA/workspace/memory/scheduler
  contracts.
- `crates/loom-artifacts` — `Artifact`, `BlobStore`,
  `OutputBudgetConfig`/`apply_output_budget`/`OutputBudgetMiddleware`, and
  `file::FileBlobStore` under `.loom/blobs/<sha256>` (`ArtifactRef` stays in
  core).
- `crates/loom-compaction` — `CompactionHandler`, `CompactionMiddleware`,
  token estimators, and media token constants; triggers/outcomes/events stay
  in core.
- `crates/loom-structured` — `run_structured<T>` with the `final_answer` tool
  and text fallback.
- `crates/loom-subagent` — bounded `SubagentRuntime`, child launcher/runner
  contracts, subagent contract types, host derivation helpers, notification
  delivery, child-event forwarding, and `[subagent]` settings; git worktrees
  stay in the coding agent.
- `crates/loom-testing` — `ScriptedProvider` for offline tests.
- `crates/loom-ext` — extension manifest, API version, capability tokens,
  generation registry/host, extension API/context/events, and lifecycle.
- `crates/loom-packages` — package sources, registry index, lockfile,
  installer, and capability consent.
- `crates/loom-script` — Lua extension layer on `loom-ext` behind `scripting`,
  one actor VM per generation.
- `crates/loom-session` — JSONL tree store with schema version 2, load-time
  migration and `SessionStore::delete`, System-free projection, compaction v2
  algorithms, context media budgeting, prompt snapshots, usage totals and
  interaction helpers, micro-compaction, branch summaries including
  `fork_with_summary`.
- `crates/loom-providers` — Anthropic, OpenAI Chat Completions, and OpenAI
  Responses (`openai_responses.rs`) HTTP adapters with single-attempt structured
  error classification, SSE, API-key/OAuth auth with token refresh, capability
  catalog with declared vs effective capabilities, pricing/cost estimation,
  conditional catalog refresh (ETag/Last-Modified/304), token counters
  (heuristic and Anthropic `count_tokens`), `Retry-After` parsing
  (`retry_after.rs`), prompt-cache breakpoints, `response_schema`/params
  mapping, handoff thinking filtering, and media request validation/capability
  gating.
- `crates/loom-protocol` — wire-only JSON-RPC 2.0 app-server protocol: envelope,
  LF codec, 34 methods (session, control, interaction, attachment, artifact,
  model catalog, command, extension, file search, extension UI), error codes,
  params/results, `InitializeResult` with `protocol_version`/`api_version`/
  host capability gates, command descriptors with `output_action` and generic
  actions, generic session `relationship`, `SessionInfo` with optional
  `metadata`, snapshot `info`/`messages`/usage summaries, `state_changed`,
  bounded extension UI documents/descriptors/resources, durable-only `seq` and
  `log_epoch` event envelopes, and streaming `SessionEvent` types (depends on
  `loom-core` contracts only).
- `crates/loom-app-server` — app-server host library: connection/session
  dispatch, event translation/journal/snapshots, permission and user-input
  broker bridge, control-method handlers (`handlers/control.rs`), command and
  extension handlers, bounded workspace file search (`search.rs`, session-free
  and cancellable per connection), durable journal (`journal.rs`), attachment
  staging, artifact reads, and tracked request/background task shutdown.
- `crates/loom-app-client` — typed protocol client over any async duplex stream:
  multiplexed requests, `EventStream` notifications, durable `SessionCursor`
  with gap/epoch snapshot adoption, `PendingInteractions`, attachment upload,
  and workspace file search (depends on `loom-core`/`loom-protocol` only).
- `crates/loom-tui` — generic terminal frontend over the app-server protocol:
  terminal engine/input/theme/frame/width, editor/composer,
  markdown/syntax/diff/tool renderers, transcript item renderers,
  descriptor-driven commands/footer/status/thinking, transcript/view/modals,
  app state/effects, and async runner (depends on
  `loom-app-client`/`loom-protocol` only, never on `loom-core` or the coding
  agent).
- `crates/loom-policy` — permission rule engine with annotation-driven
  command/path globs and escaping, dangerous-command heuristic, and guarded
  tool wrapper.
- `crates/loom-resources` — `SKILL.md` and prompt-template discovery with
  project trust, positional template rendering (`render_args`), package-bundled
  resource loading, plus the `Skill` tool.
- `crates/loom-mcp` — MCP client for stdio and streamable HTTP with tool
  adapters, request timeouts, classified errors, progress forwarding,
  host-parameterized config loading, and injectable OAuth token stores.
- `crates/loom-runtime` — generic host foundations and `RuntimeSession`:
  explicit paths/services/layered TOML config loader, model catalog/provider
  assembly, context files, prompt/tool/permission/middleware seams, extension
  host loading with bus/cache sinks and session-turn/control/settled dispatch,
  MCP lifecycle, `tool_search`, host hook seams, and app-server backend/factory.
- `crates/loom-coding-agent` — host configuration over `RuntimeSession`
  (`src/host/**`): coding config/hooks, base tools, built-in `builtin:*`
  metadata, packages with `/ext` and `loom ext`, MCP conventional paths,
  subagent host/worktrees, blob store, media middleware, resources,
  compaction/microcompaction, permissions, model/provider configuration, plus
  thin TUI (default on a TTY, in-process app server), line REPL, headless
  `--print`, and `--app-server` frontends.
- `crates/loom-evals` — offline scenario runner built on `loom-testing`
  (`ScriptedProvider`) with built-in test tools, TOML scenario expectations,
  and the `loom-eval` binary; `evals/` holds shipped scenarios.
- Personal assistants (`loom-pa`, PA contracts) are not part of this workspace;
  see [Minimal core redesign](2026-12-16-minimal-core-redesign.md).

### Core contracts

- **Request-time system prompt**: `PromptSection`/`SystemPrompt` live in core;
  the loop assembles sections per model turn from the configured prompt,
  `Hook::on_system_prompt`, and the system-prompt middleware chain (whose
  `system_prompt` middleware returns a `Result` and fails closed), renders them
  into `ModelRequest.system`, and never stores a `Role::System` transcript
  message in v2. Sessions record change-driven `PromptSnapshot` entries with
  the rendered prompt, sections, active tool names, changed section ids, and a
  tool-list change flag.
- **Context pipeline**: `Hook::transform_context(&mut ContextTransform)` mutates
  the working transcript/system prompt/tools/params, then a request-only copy
  passes `Hook::convert_to_llm(&mut Vec<Message>)`,
  `Hook::before_provider_request(&mut ModelRequest) -> HookDecision` (`Ask`
  fails closed), the model stream, and `Hook::after_provider_response(&mut
  Message)`. Request-only conversions never leak into session history.
- **Hooks and middleware**: `HookEvent` is a fixed serde-tagged enum plus a
  notification-only `HookEvent::Custom { name, payload }`; `Hook` keeps
  intercept/transform methods and adds `on_system_prompt`, `transform_context`,
  `convert_to_llm`, `before_provider_request`, `after_provider_response`,
  `before_tool_call(&mut ToolCallContext)`, `after_tool_call(&ToolCallContext,
  &mut ToolResult)` (rewrites results only after a tool body returns), and
  `on_event`. `HookDecision` is `Continue`/`Deny`/`Ask`. A second `Middleware`
  trait wraps onion-style call chains at `model_call`, `tool_call`,
  `compaction`, and `system_prompt`, composed in registration order (first
  added outermost) by `MiddlewareRegistry` with repeatable `ModelCallNext`
  continuations.
- **Content blocks**: `ContentBlock` has text, thinking, tool call, tool
  result, `Media { kind, media_type, source, name }`, `Hint`, and
  `Custom { kind, data }`; legacy `image` JSON deserializes into `Media` and
  media sources can be inline base64, URL, or `Artifact(ArtifactRef)`.
  `AgentInput` carries content blocks into `Agent::run`, steering and
  `Hook::transform_input`. See [Multimodal media contract](2026-12-16-multimodal-media-contract.md).
- **Structured errors, panic isolation and retry**: `LoomError` is a structured
  `{ kind, message, retryable, retry_after_ms, provider_code, phase, details }`
  value with `ErrorKind`/`ErrorPhase` (HTTP status travels under
  `details.http_status`); panics in tools become error results and panics in
  hooks/middleware/providers end the run with an `internal` error;
  `RetryMiddleware` is the single retry owner around the model call (providers
  make one attempt and classify; `Retry-After` parsing lives in
  `loom-providers::retry_after`). See
  [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md).
- **Stateless suspension**: pending interactions (`PendingInteraction` with
  tool-approval or user-input kinds) and `InteractionResolution`
  (`Approved`/`Denied`/`Answered`) are plain values persisted as session
  entries and reconstructed by projection; the core loop holds no resumable
  agent state. `UserInputBroker::request_user_input` is the async point for
  free-form questions (for example the coding-agent `ask_user` tool) and fails
  closed when no client can answer.
- **Permissions**: sync `PermissionPolicy::evaluate` and async
  `PermissionBroker::request_approval` over `PermissionRequest` with
  `Allow`/`Ask`/`Deny` decisions and builtin modes `default`, `accept-edits`,
  `bypass`, `dont-ask`. `loom-policy` `PermissionRule` matchers support tool
  name/`*`, `argument_contains`, `command` globs, and `path` globs; the
  coding-agent `[[permissions.rules]]` come only from the user config layer
  (see [Permission model](2026-12-16-permission-model.md)).
- **Tool preflight and execution**: before a batch executes, each call in
  source order is resolved, arguments are coerced/validated with `jsonschema`
  in `tool_validate.rs` (invalid/unsupported external `$ref`/panics become
  `invalid_request` result errors), `before_tool_call` may rewrite name or
  arguments (re-resolved/re-validated), and the fail-closed permission gate
  evaluates. Execution is parallel unless any tool declares `Sequential`, with
  results in source order; `StopReason::MaxTokens` tool calls become synthetic
  errors and never execute. `ToolContext` carries an optional update sender so
  tools stream `AgentEvent::ToolExecutionUpdate` progress; `ToolResult` carries
  an optional structured `error`; `streaming_json.rs` parses partial arguments.
- **Toolkit**: core `ToolGroup`/`Toolkit` expose default-active groups and
  activation on demand; `loom-runtime` owns the `tool_search` meta-tool and the
  coding agent re-exports it.
- **Output budget and artifacts**: `loom-artifacts` defines
  `OutputBudgetConfig`, `apply_output_budget`, `OutputBudgetMiddleware`,
  `Artifact`, and the `BlobStore` trait to truncate oversized tool results and
  spill the original as an `Artifact`; `ArtifactRef` stays in core.
- **Compaction middleware**: `CompactionTrigger` (`Threshold`/`Overflow`/`Manual`),
  `CompactionOutcome`, and compaction events stay in core;
  `loom-compaction` owns `CompactionHandler`, `CompactionMiddleware`
  (proactive threshold check and overflow-recovery retry loop), and token
  estimators. `ErrorKind::ContextOverflow` plus the `is_context_overflow()`
  message heuristic classify overflow.
- **Structured output**: `ModelParams.response_schema` is an optional JSON
  schema; `loom_structured::run_structured<T>` adds a `final_answer` tool,
  parses a plain-text fallback (raw/fenced JSON or first `{` to last `}`), and
  retries only schema-validation failures up to three attempts. Provider
  support is native where available and falls back to the tool/text path
  otherwise. See [Harness completion](2026-12-16-harness-completion.md).
- **Sub-agent delegation**: `loom-subagent` ships `SubagentRuntime` with
  `SubagentLimits { max_concurrent: 4, max_turns: 20, max_depth: 1 }`, a
  cancellation-aware semaphore, `ChildAgentRunner`, `ChildSessionLauncher`,
  `SubagentOutcome`, host derivation/notification/settings helpers, and the
  subagent contract types; the runtime holds the concurrency permit across the
  child run and lifecycle events. Git worktree behavior stays in the
  coding-agent `delegate` tool.
- **Model params and handoff**: `ModelParams` carries `max_tokens`,
  `temperature`, `thinking`, `response_schema`, `top_p`, `stop`, `tool_choice`,
  and `extra` (merged last); `Message` carries optional `provider`/`model`
  metadata, and adapters drop foreign `Thinking` blocks on cross-provider/model
  handoff.
- **Observability**: core and provider libraries emit `tracing` debug spans
  (`agent.run`/`agent.turn`/`model.call`, `tool.call`, `provider.request`)
  and debug events only; they do not install subscribers or exporters, leaving
  that to host apps.
- **PA contracts removed**: `Workspace`, `MemoryBackend`, `Scheduler`, and the
  PA subagent session/mailbox contracts are not part of the harness; a
  personal-assistant project defines them externally.

### Session v2 and migration

JSONL stays the canonical append-only event log. Entries always serialize
schema version `v` (`CURRENT_SCHEMA_VERSION = 2`); legacy entries without `v`
default to version 1 and migrate at parse time. A root v1 `Message` with role
`System` becomes a legacy `PromptSnapshot` (`legacy-system`/`System` section,
empty tool list), mid-transcript System reminders become `[legacy system]`
user messages, entries from a newer schema are rejected, and all entries stamp
`v = 2`. New entry kinds are
`branch_summary`, `usage`, `prompt_snapshot`, `pending_interaction`,
`interaction_resolved`, and namespaced `custom`; `Compaction` gains
`tokens_before` and the inclusive `first_kept_entry_id` boundary alongside the
legacy exclusive `replaces_up_to`. Projection skips `System` messages
defensively, renders branch summaries as user messages, and applies the last
compaction on the path using the inclusive boundary when present. See
[Session v2 schema](2026-12-16-session-v2-schema.md).

### Compaction v2

Compaction is split: algorithms stay in `loom-session`, loop control lives in
`loom-compaction` `CompactionMiddleware`, and core keeps trigger/outcome event
contracts. The session side adds usage-driven decisions
(`needs_compaction_with_usage`: effective prompt tokens
(`Usage::prompt_tokens()`, input plus cache read/creation; the OpenAI adapter
normalizes its inclusive `prompt_tokens` to the exclusive convention) win over
the character estimate), full and partial planning, summarizer instructions,
deterministic in-memory micro-compaction of old tool results, branch-summary
helpers, and `first_kept_entry_id`. The coding agent supplies
`CodingCompactionHandler` (usage-driven, skips re-compaction before a fresh
compacted context has been attempted, force-compacts on overflow) and
`ProviderSummarizer` (structured checkpoint prompts, thinking omitted from
transcripts, token-budget split-turn planning with merged history/prefix
summaries, and bounded branch summaries). Tool context adds the enabled toolkit
groups, output
budget (`loom-artifacts`), content-addressed `FileBlobStore`
(`loom-artifacts::file`), and `loom-resources` skill loading; `[tools]
active_groups` selects the initially active builtin groups and MCP servers
contribute deferred `mcp:<server>` groups. The coding agent also applies
`microcompact_messages` with defaults (`keep_turns = 2`,
`max_tool_result_chars = 2000`) to the request projection only, preserving
media blocks inside truncated tool results, and token estimation counts media
via the per-kind constants in `loom-compaction` (providers keep their own
token-estimate constants). Branch summaries support `fork_with_summary`. See
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md).

### Providers

`loom-providers` ships a static capability catalog (`ModelCatalog::builtin`)
with `ModelInfo` separating declared and effective capabilities (context
window, max output, input/output modalities, tool call, reasoning, prompt
caching, optional pricing), config overrides clamped to effective values, and
cost estimation from usage. The catalog supports conditional refresh from a
catalog URL (ETag/Last-Modified with 304 handling) and merging counts; provider
auth supports API-key and OAuth modes with token refresh, and token counters
include a heuristic counter plus Anthropic `count_tokens` (single attempt).
`ModelCatalog::builtin` is augmented in the coding agent by configured
`[providers.<name>]` models (`anthropic`, `openai`, `openai-compatible`,
`openai-responses`) and `[models.<id>]` overrides; model params carry optional
`response_schema` and `thinking`, where thinking levels
`off`/`low`/`medium`/`high` map to disabled/1024/4096/8192 budget tokens and are
clamped below `max_tokens`, plus `top_p`, `stop`, `tool_choice`, and `extra`
(merged last); `Message` source metadata lets adapters drop foreign `Thinking`
blocks on handoff. Adapters are Anthropic Messages, OpenAI Chat
Completions, and OpenAI Responses (`OpenAiResponsesProvider`, provider name
`openai-responses`, base `https://api.openai.com/v1`); Anthropic accepts
`with_prompt_cache(bool)` which adds at most two ephemeral cache breakpoints
(system prompt and the last mapped content block of the last message), OpenAI
kinds do not consume the prompt-cache flag, and prompt-caching resolution is
provider `prompt_cache`, then top-level `prompt_cache`, then catalog
capability. `response_schema` maps to OpenAI `response_format` (Chat) or
`text.format` (Responses, strict mode off); Anthropic ignores it. Media
handling is a per-adapter matrix: validation checks media types
(png/jpeg/gif/webp), base64/URL shape, and per-provider byte limits including
nested tool results; capability gating rejects media whose modality a model
does not declare; Anthropic supports images and PDF documents with an
error-tool-result split, OpenAI supports images and hoists tool-result media to
a user message (Responses uses input-part arrays), and audio/video return
`UnsupportedMedia`. Adapters make one attempt per call and classify failures
into structured `LoomError`s (retryability, `retry_after_ms` parsed in
`retry_after.rs` from integer/fractional seconds or HTTP-date, HTTP status
under `details.http_status`, provider code, phase); retry policy lives in core
`RetryMiddleware`, and overflow responses are reclassified to
`ContextOverflow`. See
[Harness completion](2026-12-16-harness-completion.md).

### Resources and skills

`loom-resources` discovers user skills (`config_dir/skills/<name>/SKILL.md`
with frontmatter `name`/`description`) and prompt templates
(`config_dir/prompts/*.md`), and project skills/templates under
`.loom/skills` and `.loom/prompts` only when the project is trusted. Project
resources override user resources by name; load errors are collected rather
than fatal. Only skill metadata is injected into the system prompt; the
`Skill` tool loads the full body on demand. Prompt templates render `{{key}}`
placeholders (leaving unmatched placeholders intact) and positional
`$1`..`$9`/`${N}`/`${N:-default}` arguments through `render_args`.
Package-bundled skills/prompts load through `load_package_resources`
(`loom-resources`) and layer above disk resources; extension registrations
layer above both. The coding agent adds context instruction files (`AGENTS.md`
hierarchy plus `SYSTEM.md` and `APPEND_SYSTEM.md`, re-read per model call), runs
templates as `/<name> [args]`, and provides `/init` to create or update
`AGENTS.md`. See
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md).

### Lua extension v2

`loom-ext` defines the extension contract: `manifest.toml` (`name`, `version`,
optional `api_version` range, `entry`, optional `runtime` identifier,
`requires`, `sha256`, `description`, `skills`, `prompts`, themes, subagent
files, `resource_filters`, and `config_schema`), `EXTENSION_API_VERSION = 1`,
explicit capability tokens
(`session:write`, `event:subscribe`, `tool:register`, `command:register`,
`provider:register`, `hook:register`, `middleware:register`,
`resource:register`, `skill:register`, `template:register`, `ui:request`,
`turn:request`, `session:read`, `model:call`, `state:write`, `session:control`,
`cache:read`, `cache:write`, `tool:execute`, `ui:resource`),
compatibility requirements (`mode:*`, `skill:*`, `feature:*`, `tool:*`) via
`HostCapabilities`, immutable published generations with
`stale extension generation` guards, and `setup`/`session_start`/
`session_shutdown` lifecycle. `loom-ext::ui` also defines wire-shaped UI
document/response types and the async `ExtensionUiBroker` seam, and
`ExtensionContext` exposes capability- and generation-checked UI calls backed by
an optional host broker. `loom-script` runs each generation as an actor
(one OS thread owning the `!Send` Lua state) with JSON messages carrying the
generation id; scripts keep table-style registration, canonical hook names plus
legacy aliases, transform hooks (`transform_context`, `convert_to_llm`,
`before_provider_request`, `after_provider_response`, etc.), decision tables,
`append_entry` through an app-provided `EntrySink`, Lua context UI calls
(`show_ui`, `update_ui`, `close_ui`, `wait_ui`, `request_ui`) over a host UI
broker bridged through a scoped helper-thread runtime, fail-closed transform/
middleware errors, and swallowed notification/lifecycle errors. Preview runs
the same load path with inert sinks, never publishes, and dispatches no
lifecycle events; manifest `runtime` must be absent or `"lua"`; reload
fingerprints files, runs old `session_shutdown` while current, builds and
validates the new generation under the lock, swaps `current()` before releasing
it, then starts the new generation. Extension directories are user then
workspace plus package directories; loose top-level `*.lua` files are
user-trusted extensions. `loom-packages` adds installable packages
(local/git/archive/registry) with lockfiles and capability consent, and runtime
discovery is lockfile-driven with tamper diagnostics. See
[Lua extension v2](2026-12-16-lua-extension-v2.md),
[Minimal core redesign](2026-12-16-minimal-core-redesign.md), and the original
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md).

### MCP client

`loom-mcp` speaks JSON-RPC over stdio (newline-delimited) and streamable HTTP
(session-id propagation, SSE responses, injectable OAuth token stores and
fail-closed file store), owns the host-parameterized config loader, lists tools
with guarded cursor pagination, and exposes `McpToolAdapter`, `adapt_tools`,
and `select_tools`. Adapters execute sequentially because
remote tools may mutate server state, expose a configurable request timeout
(default 120 s) as the tool timeout, classify JSON-RPC/transport/HTTP errors,
map image/audio results to media blocks, and forward `notifications/progress`
as tool updates. `loom-runtime::mcp` owns session lifecycle and `/mcp`
commands and wires servers from explicit host paths; the coding agent's facade
supplies `<config dir>/mcp.json` plus trusted `<workspace>/.loom/mcp.json`, and
the runtime exposes sanitized, length-bounded
`mcp__<server>__<tool>` tools in deferred
`mcp:<server>` groups with a collision-safe `read_resource` tool, connects in
the background with a 10-second timeout, and stores endpoint-bound OAuth tokens
in `<config dir>/mcp-auth.json`; `/mcp` lists and edits servers. See
[MCP client](../feature/2026-12-16-mcp-client.md).

### Coding-agent integration

`loom-coding-agent` wires the v2 surfaces into the `loom` CLI through
`src/host/**` hooks over `loom_runtime::RuntimeSession`: base tools
(read/write/edit/bash/glob/grep) plus built-in capabilities exposed as
`builtin:*` metadata through `loom-ext` (plan mode, `ask_user`, `delegate`,
`tool_search`, skills, `mcp`, context-file hooks, compaction middleware) and
replaceable by same-name third-party registrations, tool groups (`files`,
`search`, `shell`, `planning`) with `[tools] active_groups`,
`CodingPermissionPolicy` over `PolicyEngine` with annotation-driven plan-mode
tightening, user-layer `[[permissions.rules]]` with REPL always-allow
persistence, config `permission_mode` defaulting to `bypass` when
omitted, `ChannelPermissionBroker`/`ChannelUserInputBroker` persisting
pending/resolved interaction entries and the REPL approval/user-input prompts,
`/mode`, `/plan`, `/model`, `/sessions`, `/fork`, `/compact`, `/thinking`,
`/cost`, `/mcp`, `/init`, and `/ext` commands served as protocol command
descriptors, `PlanPromptHook` refreshing the
persisted `.loom/plans/<session>.md` plan section each model call,
`ContextPromptHook` re-reading instruction files each model call, prompt
templates and `/init`, prompt snapshots recorded per turn,
`CodingCompactionHandler` middleware plus request-only microcompaction,
`FileBlobStore` under `.loom/blobs`, `MediaMiddleware` (artifact resolution +
capability gate) outermost in the model-call chain before `RetryMiddleware`,
built-in compaction middleware, `OutputBudgetMiddleware`, and extension
middlewares, `@path` attachments in the REPL, image-returning `Read` and
streaming `Bash` tools, dynamic thinking levels, prompt caching, cost reports
and snapshot usage summaries, layered `[retry]`/`[tools]`/`[media]`/
`[subagent]` settings, custom `[providers.<name>]`/`[models.<id>]` config,
resources/skills loading with `trust_project`, MCP config paths, subagent host
integration with fresh child sessions and optional git worktrees, the runtime
extension host with `SessionEntrySink`, package installs through `/ext` and
`loom ext` under `<config_dir>/packages` or trusted `.loom/packages`, headless
`--print`/`--output-format` (slash commands run through the session command
path), and `loom --app-server` serving the JSON-RPC protocol over stdio in the
same workspace. `trust_project`, `permission_mode`, `permissions`, `[ui]`
(`theme`), and `[packages].registry` are taken only from the user config layer;
the project `.loom/config.toml` layer cannot grant trust, weaken permission
mode, define permission rules, or set UI theme. `LOOM_CONFIG_DIR` overrides the
user resource directory (instruction files, skills, prompts, extensions,
packages, `mcp.json`, `mcp-auth.json`) while the user `config.toml` path stays
`~/.config/loom/config.toml`. The library keeps coding host wiring; `tui`,
`repl`, `headless`, `app_server`, `render`, and `main.rs` are thin frontends.
See [Permission model](2026-12-16-permission-model.md),
[Compaction and tool context](2026-12-16-compaction-and-tool-context.md),
[MCP client](../feature/2026-12-16-mcp-client.md),
[JSON-RPC app-server protocol](2026-12-16-app-server-protocol.md),
[TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md), and
[Minimal core redesign](2026-12-16-minimal-core-redesign.md).

### Personal-assistant scope

`loom-pa` and the PA contracts were removed from the workspace by the
[minimal core redesign](2026-12-16-minimal-core-redesign.md); the earlier PA
contract/reference rationale is consolidated there. Personal assistants are a
separate downstream project consuming the harness crates rather than a built-in
contract surface.

## Alternatives considered

**Prioritize the coding agent first and leave PA contracts for later.** The v2
baseline defined PA narrow contracts in core so both product classes could
build on one skeleton; the minimal core redesign later removed them because a
separate PA project can define its own contracts without pulling PA vocabulary
into the minimal core. The v2 choice was superseded on that point.

**Keep system prompt in the transcript with pi-style section diff events.**
Rejected: sessions bloated with prompt text; request-time section assembly with
persisted change snapshots solves bloat, replay, and prompt-cache invalidation
analysis at once.

**Put compaction in core or in the app.** Rejected: overflow recovery is loop
control flow and belongs in middleware, message summarization is a session
data transform and stays in `loom-session`; the redesign moved the middleware
and estimators into `loom-compaction` while core keeps trigger/outcome events.

**Single all-in-one event hook trait with interception at every point.**
Rejected in favor of two layers: event hooks for notification/interception and
middleware for onion-style wrapping.

**Plan mode as a framework mode.** Rejected: plan files and
`enter_plan_mode`/`exit_plan_mode` tool semantics are coding-product concerns;
the framework provides the mode-permission-tightening and suspend/resume
mechanics.

**New SQLite session format.** Rejected: JSONL remains append-only,
human-auditable, and supports fork/rewind without rewriting history.

**Long-lived serializable `AgentState` object.** Rejected: the session event
log is the single source of truth; pending interactions are entries and agents
can be rebuilt per request.

**MCP over all transports including legacy SSE, or stdio only.** Rejected:
stdio + streamable HTTP + OAuth covers local and remote mainstream cases
without compatibility baggage.

**Project-local resources loaded without trust.** Rejected: aligns with
pi/ZCode trust gating; project resources require trust before loading.

**Separate `loom-contracts` crate.** Rejected: contracts stay in `loom-core`
as in v1; heavy or opinionated implementations live in separate crates
(`loom-mcp`, `loom-policy`, `loom-resources`, and later `loom-compaction`,
`loom-artifacts`, `loom-structured`, `loom-subagent`, `loom-ext`,
`loom-packages`, `loom-script`).

## Verification

- `cargo test --workspace --all-features` covers all workspace crates,
  including feature-gated Lua integration tests, `loom-protocol` wire tests,
  `loom-app-server` in-memory pipe tests (handshake, control methods, commands,
  extension listings/reload, durable journal replay, user input, usage
  summaries), `loom-app-client` duplex client tests, `loom-tui` rendering and
  app-state tests, `loom-evals` scenario-runner tests, `loom-artifacts`/
  `loom-compaction`/`loom-structured`/`loom-subagent`/`loom-testing` crate
  tests, and coding-agent integration suites (`permission_rules`, `ask_user`,
  `context_files`, `packages`, `tool_search`, `headless`, `mcp_*`,
  `subagent_delegate`, `thinking_cost`, `custom_providers`, `tui_frontend`,
  `tui_e2e` PTY flows).
- `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and
  `cargo test --workspace --all-features` run in the CI `rust` job.
- `python3 tools/check_file_size.py` passes the 1000-line Rust file ratchet;
  `python3 -m unittest discover -s tools/tests -p 'test_*.py'` covers the gate
  tooling.
- `python3 tools/verify_agent_notes.py` verifies notes and archive seals.
- `cargo run -p loom-evals -- evals/` runs the shipped offline eval scenarios.
- All tests are offline: `ScriptedProvider` (now `loom-testing`), wiremock, and
  tempfile fixtures; no live API calls.

## Deferred

- Mid-run sub-agent mailbox messaging, team orchestration, and scheduling;
  shipped delegation is bounded `loom-subagent` runtime delegation (default
  `max_depth = 1`, configurable) with fresh child sessions, background
  notifications, and optional git worktrees.
- Durable workflows and task graphs.
- Hosted package marketplace and richer extension package management; local/
  git/archive/registry-index installs, lockfiles, and capability consent ship
  in `loom-packages`.
- Channels/IM gateways, cron service, and multi-tenancy (personal assistants
  are a separate project).
- WASM extension runtime.
- Audio/video provider encoding, automatic image resize, blob store and
  worktree garbage collection, provider URL fetching, and mid-stream model
  recovery.
- Multi-workspace app-server routing and server-initiated protocol requests;
  durable event journals ship as an opt-in bounded replay cache
  (`ServerConfig::with_journal_dir`).
- Virtual models, realtime modalities, provider OAuth browser flow, and
  automatic 401 refresh/retry in the model loop.
- Provider adapters beyond Anthropic and OpenAI Chat/Responses (for example
  Google and Bedrock).
- Sandboxed tool or process isolation for untrusted commands; permission rules
  and approval prompts remain policy and UX controls over host execution.
- RAG/knowledge-base retrieval is out of scope for the agent harness; document
  ingestion, indexing, and retrieval belong to host applications.

## Consequences

- Coding agents build directly on the harness, while personal assistants are a
  separate project that can consume the same minimal loop, contracts, session,
  providers, and extension points without sharing PA-specific vocabulary in
  `loom-core`.
- Moving the system prompt to request-time sections removes transcript bloat and
  makes prompt changes auditable through `PromptSnapshot` entries, at the cost
  of a projection/migration path and snapshot helpers in session storage.
- The hook + middleware split gives apps both simple interception and onion
  wrapping, but adds two composition surfaces the coding agent and Lua layer
  must keep ordered consistently.
- Permissions are fail-closed at the core point (an unresolved `Ask` is denied),
  while the coding agent keeps backward compatibility by defaulting an omitted
  `permission_mode` to `bypass`; callers wanting prompts must opt in.
- Maintaining both the legacy exclusive compaction boundary and the v2
  inclusive `first_kept_entry_id` keeps old sessions readable and makes the
  boundary semantics explicit for new code.
- v1 sessions migrate automatically to v2 entries; archived v1 notes stay frozen
  as design history while active notes describe the v2 baseline.
- Headless output, MCP wiring, subagent delegation, rules, prompt templates,
  controls, built-in extensions, packages, and evals extend the coding agent
  and app-server crates without moving I/O, protocol, or UI concerns into
  `loom-core`; libraries emit only `tracing` spans and leave subscriber/export
  setup to host applications.
- Splitting compaction, artifacts, structured output, subagent runtime, and
  testing into focused crates keeps core light but adds more crates to wire and
  test; extensions and packages gain explicit capabilities, generations, and
  consent at the cost of more manifest ceremony; the protocol grows to 26
  methods with command/extension discovery and `api_version`.
