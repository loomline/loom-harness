# Lua extension API

Lua extension packages run in `loom-script` on Lua 5.4 through MLua. Each
extension generation owns one actor thread and one Lua state.

**Trust warning:** in-process Lua extensions are trusted code. Capability
tokens gate host operations and record consent and attribution, but they are
not a sandbox or OS-level confinement; a script can run arbitrary Lua and
block its actor thread. Only install trusted extension code. The editor stub
[`stubs/loom.lua`](../stubs/loom.lua) (`---@meta`, LuaLS) loads cleanly in Lua
5.4, registers nothing at runtime, and mirrors the installed surface.

Runtime code lives in `crates/loom-script/src/isolated/lua_api.rs`,
`crates/loom-script/src/isolated/lua_resources.rs`, and sibling modules. This
page summarizes the surface and its contracts; the stub records exact field
shapes.

## Loading and generations

- Packages are directories with `manifest.toml` under the user or workspace
  extension directories (or `ExtensionOptions::package_dirs`). Loose top-level
  `*.lua` files are user-trusted single-file extensions.
- `manifest.toml` declares `name`, `version`, optional `api_version` (host API
  version is `1`), `entry` (default `main.lua` for code packages), optional
  `runtime` (defaults to `lua`; other runtimes skip Lua entry syntax
  validation), and `requires` capability tokens. Pure resource packages (no
  `entry` and no `runtime`, declaring only resources or subagents) are skipped
  by Lua extension discovery and `LuaPackageValidator` so they load through the
  package resource layer without requiring an extension script. Any unsupported
  requirement fails closed and records a load error instead of loading the
  package.
- Reload builds a complete new generation. Calls and registrations made by an
  older generation fail with `stale extension generation`; old handles stay
  usable only for their generation's in-flight work.
- `loom.register_*`, `loom.on`, and `loom.bus.subscribe` are load-time
  registrations. Calling them from a runtime callback fails because
  registrations are only accepted while scripts are loading.

## Global `loom`

| Function | Capability | Purpose |
| --- | --- | --- |
| `register_tool(spec)` | `tool:register` | Register a tool (`name`, `description`, `schema`/`parameters`, `execute(args, ctx)`); metadata fields: `execution_mode` (`parallel` default, mutating tools must declare `sequential`), `timeout_ms`, `read_only` (must match `annotations.read_only_hint` when both are specified), `scope` (`all`/`main`), `exposure` (`direct`/`deferred`/`hidden`/`model_only`), `namespace`, `default_active`, `annotations` (`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`, `file_edit_hint`, `shell_command_arg`, `path_arg`) |
| `register_command(spec)` | `command:register` | Slash-style command (`name` without `/`, `execute(args, ctx)`, optional `keybinding_hint` as a chord string or `{ chord, description? }`, optional `complete({command, prefix}, ctx)` returning strings or `{ id?, label, insert_text?, description?, disambiguator? }` tables) |
| `register_provider(spec)` | `provider:register` | Provider (`name`, `stream(request, emit)`); `emit` streams events immediately, array returns are accepted when `emit` was not called |
| `register_middleware(spec)` | `middleware:register` | Interception callbacks for `model_call`, `tool_call`, `compaction`, `system_prompt` (at least one); return `nil` to pass through or a replacement table |
| `register_skill(spec)` | `skill:register` or `resource:register` | Skill (`name`, `description`, `instructions`, plus optional `license`, `compatibility`, `metadata`, `allowed_tools`/`allowed-tools`, `disable_model_invocation`/`disable-model-invocation`, `disable_slash_command`/`disable-slash-command`, `virtual_resources`/`virtual-resources`); validated through `loom_resources::SkillBuilder` |
| `register_template(spec)` | `template:register` or `resource:register` | Prompt template (`name`, `description`, `template`) |
| `register_subagent(spec)` | `subagent:register` | Subagent definition (`name`, `description`, `prompt`, `model`, `tools`, `disallowed_tools`, `permission_mode`, `max_turns`, `timeout_ms`) |
| `register_tool_group(spec)` | `tool:register` | Declarative tool group (`name`, `description?`, `tools?`, `default_active?`) |
| `register_prompt_section(spec)` | `prompt:modify` | Declarative system prompt section (`id`, `title?`, `content`, `priority?`, `cacheable?`) |
| `register_mcp_server(name, config)` | `mcp:register` | Declarative MCP server entry (`name`, JSON-object `config`); requires explicit host grant and excludes credentials/env expansions |
| `register_rpc_method(spec_or_name, handler?, opts?)` | (optional `required_capability` at call time) | Expose namespaced extension RPC method `ext/<id>/<method>` (`name`/`method`, `required_capability?`, `handler`/`execute`) |
| `on(event, callback, opts?)` | `hook:register` (transforms), `event:subscribe` (notifications) | Register a hook or lifecycle handler with optional `{name?, stage?, once?, timeout_ms?}`, see below |
| `on_custom(point, callback, opts?)` | `hook:register` plus the point's `required_capability` | Subscribe to a host-registered custom gate, transform, or notify point with optional `{name?, stage?, once?, timeout_ms?}` |
| `append_entry{namespace?, data}` | `session:write` | Append an extension entry (`data` required) |
| `append_content(spec)` | `session:write` | Append an extension content entry (`custom_type`, `content`, optional `visibility`, `provenance`), see below |
| `set_state{key, value, status?}` | `state:write` | Append extension state (`status = {text, level}` with `level` in `info`, `warning`, `error`, `success`) |

Registration calls require an `EntrySink`/host sink where noted by the host
context; missing sinks fail closed.

### Model catalog and auxiliary completions

- `loom.model.complete{spec}` submits an auxiliary model completion job and
  returns its id (`model:call` and a model job sink). The spec is `{purpose,
  system?, messages, max_tokens?, idempotency_key?}`; `purpose`,
  `idempotency_key` must be non-empty, `messages` non-empty, and `max_tokens`
  positive.
- `loom.models.list()` returns the model catalog snapshot available when the
  generation loaded as an array of catalog entry tables (empty when no catalog
  is configured); `loom.models.get(id)` returns the entry whose `id` matches
  the string argument or `nil`; `loom.models.providers()` returns sorted unique
  provider ids from the catalog. These are synchronous snapshots with no host
  call.
- `loom.jobs.submit(spec)` submits the same auxiliary model job spec (optional
  `kind`/`type` must be `model_complete`), `loom.jobs.status(job_id)` returns a
  job info table or `nil`, `loom.jobs.list()` returns job info tables, and
  `loom.jobs.cancel(job_id)` cancels when the host supports it.

### Events

Transform and decision hooks (`hook:register`):

- `transform_input`, `context` / `transform_context`, `convert_to_llm`:
  rewrite working or request context (`messages`, `system_prompt`, `tools`,
  `params`).
- `before_provider_request` / `before_model_call`,
  `after_provider_response` / `after_model_call`: inspect and rewrite model
  requests/responses.
- `before_tool_call`: event carries `type`, `call_id`, `tool_call_id`,
  `tool_name`, `arguments`, plus typed metadata (`origin?`, `namespace?`,
  `exposure`, `annotations`, `spec`). Return `{ deny = ... }` (or
  `action = "deny" | "ask"`), `{ arguments = ..., tool_name = ... }`, or a
  replacement arguments table.
- `after_tool_call`: same typed event fields plus `result` (`LoomToolResult`
  with optional `structured_output`). Return `nil`/`false` to continue,
  `{ block = reason }` to block the result, `{ replace = { content?, error?,
  structured_output?, is_error? } }` to patch strictly, `{ action = "modify",
  result = ... }` to replace the full result, or a patch table with `error`,
  `content`, `is_error`, and/or `structured_output`.
- `on_system_prompt`: mutate prompt sections.
- `tool_loadout`: event `{type, descriptors, active, user_visible, ceiling,
  hidden_declarations, description_overrides, groups}`. Each descriptor carries
  `name`, `description`, `namespace?`, `exposure`, `origin`, `groups`,
  `default_active`, `read_only`, and `annotations`; each group carries `name`,
  `description`, `tools`, and `default_active`. Return `nil`/`false` to pass
  or a table with any of `allow_only`, `disable`, `enable`,
  `hide_declarations`, `description_overrides`, `deny_namespaces`, and
  `activate_namespaces`; unknown action keys fail closed.
- `claim_input`: return `nil`/`false` or `{action = "unclaimed"}`, or `{action = "handled", message?}`.
- `on_turn_end`: return `nil`/`false` or a `TurnEndAction` table `{items?, control?}` (`"continue"` | `"force_continue"`).
- `before_settle`: return `nil`/`false` or a `TurnEndAction` table `{items?, control?}`.
- `compact_before`: return `nil`/`false` or a `Verdict` table `{action = "continue" | "deny" | "ask", reason?}`.
- `compact_summary`: return `nil`/`false`, a summary string, or `{summary = string}`.
- `on_event`: receive serialized `HookEvent` notification payloads across all `Notify` points (plus `turn.end`, and `prompt.assemble` when `prompt:modify` is granted).
- `model_select`, `thinking_select`, `provider_headers`, `resource_discovery`:
  provider/model selection and resource discovery, see hook contracts below.
- `request_context`: inject request-only context items.
- `session_before_switch`, `session_before_fork`, `session_before_tree`:
  vetoable session mutation hooks.

Notifications (`event:subscribe`): `session_start`, `session_shutdown`,
`agent_start`, `agent_end`, `agent_settled` (awake/on-settled semantics with
continuation replies), `turn_start`, `turn_end`, `model_call_start`,
`model_call_end`, `tool_call_start`, `tool_call_end`, `system_prompt` /
`system_prompt_assembled`, `custom`, `extension_input_result`,
`model_complete`, `subagent_spawned`, `subagent_progress`, `subagent_ended`,
`board_posted`, `timer_fired`, `task_spawned`, `task_progress`, `task_ended`.

Callbacks receive `(event, ctx)`, run in registration order on the current
context, and returning `nil`/`false` passes through. `ctx.log(...)` writes to
stderr prefixed `[extension]`; there is no global `loom.log`. Notification
event tables carry `type` (the snake-case event name) and that event's fields
from `loom_ext::ExtensionEvent`; execution-scoped events also flatten the scope
fields.

### Hook contracts and reply shapes

Malformed transform/decision hook returns fail closed (a `LoomError` or
non-retryable setup error); returning `nil`/`false` continues unless noted.

- `model_select` and `thinking_select`: event `{type, event, provider, model,
  params, thinking, trigger}`. Return `nil`/`false`, `"continue"`/`"pass"`,
  or `{action = "continue" | "pass"}` to pass. A replacement table may set any
  of `provider`/`model` (non-empty trimmed strings), `params` (model params
  table), and `thinking` (level string, boolean, or thinking config table), or
  use `{action = "replace" | "modify", ...}`. Reject with `{action = "reject" |
  "deny", reason?}` or `{reject = reason | true, reason?}`; rejection is a
  non-retryable invalid-request setup error.
- `provider_headers`: event `{type, event, provider, model}`. Return a table
  mapping header name to string value or an array of `{name | key, value}`
  string entries; contributions accumulate across hooks. Invalid headers fail
  closed with a non-retryable setup error.
- `resource_discovery`: event `{type, event, workspace, config_dir,
  project_trusted}`. Hook registration requires `hook:register`. Return a table
  with optional arrays `skills` (entries `{name, description, body, license?,
  compatibility?, metadata?, allowed_tools?, disable_model_invocation?,
  disable_slash_command?, virtual_resources?}` — kebab-case aliases
  `allowed-tools`, `disable-model-invocation`, `disable-slash-command`, and
  `virtual-resources` are also accepted), `prompts` (entries `{name,
  description?, body}`; `name`/`body` strings), and `themes` (entries `{name,
  description?, data}`; `data` required). Emitted items are gated per resource
  kind against the extension's granted capabilities (`skill:register`,
  `template:register`, `theme:register`, or umbrella `resource:register`),
  validated through `loom_resources::SkillBuilder` for skills, and ignored for
  skills when `skills_enabled = false`. Untrusted project extensions cannot
  contribute resources or run discovery hooks. Malformed hook responses fail
  closed; invalid individual skill entries record parse diagnostics.
- `request_context`: event `{type, messages, system_prompt = {sections,
  prompt}, tools, params}`. Return `nil`/`false`, an empty table, an array of
  context items, `{items = [...]}` (or `{items = {}}`), or a single item table
  containing `content`. Each item has optional `kind` (default
  `extension_context`) and required `content` (string or non-empty content
  blocks). Items are appended request-only with host-stamped provenance
  (`source = "extension:<id>"`, `trust = untrusted`); malformed replies fail
  closed.
- `session_before_switch`, `session_before_fork`, `session_before_tree`: event
  carries `type` and the mutation fields (`target_entry_id` for switch/tree,
  `from_entry_id` for fork). Return `nil`/`false` to continue or
  `{veto = reason}`, `{deny = reason}`, or `{action = "veto", reason = ...}`
  with a non-empty reason to veto. Malformed replies fail closed.
- `agent_settled`: runs with the settled event (`type = "agent_settled"`,
  `scope`, optional `branch`, `reason`, `error`, plus flattened scope fields).
  Return `nil`/`false` to stay settled or `{action = "continue", input = spec}`
  to wake the agent; `input` is a runtime-input spec whose `trigger` defaults to
  `agent_settled` and whose `delivery` defaults to `start_if_idle`. Any other
  shape fails closed.

## Context (`ctx`)

Callback contexts are host tables, not globals:

- Base fields: `workspace`, `config_dir` (optional), `config` (extension
  config or empty table), `log(...)`.
- Session data (`session:read`/`session:write` with an entry sink):
  `append_entry{namespace?, data}`, `append_content(spec)`,
  `read_entries{namespace?, after?}`, `session.messages()`.
- Extension content: `append_content{custom_type, content, visibility?,
  provenance?}` appends a session content entry and returns its entry id.
  `custom_type` is non-empty; `content` is a string or non-empty content-block
  table; `visibility` is `model_only`, `user_only`, or `both` (default `both`);
  `provenance` may set non-blank `source` (default `extension:<id>`), `trust`
  (`trusted`/`untrusted`, default `untrusted`), and non-blank `kind` (default
  `custom_type`). Requires `session:write` and an entry sink.
- Session metadata (session read/write guards plus a session sink):
  `session_name()` returns a string or `nil`; `set_session_name(name)` and
  `clear_session_name()` return the appended entry id; `labels()` returns
  recorded label strings; `add_label(label)` and `remove_label(label)` return
  entry ids; `bookmarks()` returns `{entry_id, label?}` tables;
  `set_bookmark(entry_id, label?)` and `remove_bookmark(entry_id)` return entry
  ids; `session_metadata(namespace)` returns a key/value table;
  `set_session_metadata` accepts `{namespace, key, value}` or
  `(namespace, key, value)` and returns an entry id; `append_session_metadata`
  is its alias; `remove_session_metadata` accepts `{namespace, key}` or
  `(namespace, key)` and returns an entry id.
- User input (`turn:request` and an input sink): `request_input{trigger?,
  delivery, visibility?, idempotency_key?, input}`. `delivery` is required
  (`start_if_idle`, `steer`, or `queue`); `visibility` defaults to `user`
  (`model_only` is also valid); `input` is a string or content-block table;
  the source is stamped `extension:<id>`.
- Tools (`tool:execute` and a nested tool executor): `execute_tool(name, args?,
  options?)` (`args` defaults to `{}` when omitted or `nil`; `options` accepts
  `{parent?}`) returns a `LoomToolResult` table. Child cancellation fires when
  the outer callback deadline times out. Nested calls run under the same host
  tool policy; there is no second scripting engine.
- Session control (`session:control` or related guarded sink):
  `is_idle()`, `wait_for_idle(timeout_ms?)`, `abort()`, `compact(instructions?)`,
  `fork(entry_id?)`, `switch_session(session_id)`, `navigate_tree(entry_id)`,
  `reload()`, `shutdown()`.
- Extension UI (host UI broker): `show_ui(document)`, `update_ui(handle,
  document)`, `close_ui(handle, reason?)`, `wait_ui(handle)`, and
  `request_ui(document)`, see below.
- Execution scope: `ctx.scope` and flattened fields `session_id`, `agent_id`,
  `parent_session_id`, `agent_kind` (`main`/`subagent`), `model`, `trigger`,
  `background_work{active, queued}`, and generic host metadata
  `ctx.scope.host` (also flattened as `ctx.host`). Hosts define their own keys;
  the coding agent currently provides `permission_mode` and `plan_mode` there.
- Tool-callback fields: `tool_call_id`, `tool_name`, `resume` (populated on
  re-entry after a durable suspension resolves with `suspension_id`, `attempt`,
  `resolutions`, and optional `checkpoint`), `is_cancelled()`,
  `emit_update(value)` (returns `false` without a progress receiver).
  Tools may request durable suspension by returning `{ suspend = { kind = "confirmation" | "credential" | "user_input", reason/prompt = ..., checkpoint = ... } }`.
- Job observation (`model:call`): `job_status(job_id)`,
  `list_jobs()`.

Tool callbacks return a string, `nil`, a scalar/table serialized as text, a
table `{ error = "..." }`, `{ content = "...", is_error = bool }`, or a content
block array (media blocks preserved). Provider events and transform returns
follow the structures documented in the stub.

## Data, model, and messaging helpers

- `loom.append_entry{namespace?, data}`, `loom.append_content(spec)`, and
  `ctx.request_input` work as described above.
- `loom.json.encode(value)` serializes a Lua value to a JSON string and
  `loom.json.decode(text)` parses a JSON string into Lua values (backed by
  `serde_json`).
- `loom.model.complete`, `loom.models.list`, `loom.models.get`,
  `loom.models.providers`, `loom.jobs.submit`, `loom.jobs.status`,
  `loom.jobs.list`, and `loom.jobs.cancel` are described under global helpers.
- `loom.ephemeral.set(key, value)` and `loom.ephemeral.delete(key)` return a
  boolean, `loom.ephemeral.get(key)` returns the value or `nil`, and
  `loom.ephemeral.clear()` returns `true`; values are generation-scoped
  in-memory state cleared on reload. `set`/`delete`/`clear` require
  `state:write`, `get` requires `session:read`.
- `loom.cache.set(key, value)` and `loom.cache.delete(key)` return a boolean,
  `loom.cache.get(key)` returns the value or `nil`, and `loom.cache.list()`
  returns string keys; values persist in a host-backed package cache until the
  host evicts them. Writes/deletes require `cache:write`, reads/lists require
  `cache:read`, and the host must supply a `CacheSink`.
- `loom.bus.subscribe(topic, callback)` is load-time (`event:subscribe`) and
  `loom.bus.publish(topic, payload)` is runtime (`event:publish` plus a
  `BusSink`); both return a boolean. Topics need at least two non-empty
  `/`-separated segments using ASCII letters, digits, `_`, `-`, `.`, `:`.
  Delivery is best-effort, non-durable, exact-topic; handler errors are
  recorded and swallowed.

## Extension UI

When the host supplies a `loom_ext::abi::UiBrokerBackend`:

- `ctx.show_ui(document)` returns a handle `{request_id, extension,
  generation}`; `ctx.update_ui(handle, document)`, `ctx.close_ui(handle,
  reason?)`, `ctx.wait_ui(handle)`, and `ctx.request_ui(document)` (blocking
  show + wait).
- Documents follow `loom_ext::UiDocument`: optional `title` and a `body` array
  of node tables (`text`, `confirm`, `input`, `select`, `list`, `form`,
  `row`, ...). Responses are `{action = "submitted" | "cancelled", values =
  {...}}`. Empty Lua tables are normalized to empty arrays in document list
  positions.
- Calls require `ui:request`, a current generation, and a broker; missing
  capability/broker, stale generation, invalid document/handle, and broker
  errors raise Lua runtime errors. UI calls block the extension actor for the
  broker call; broker timeouts bound the block.

The global `loom.ui` table manages connection-scoped descriptors and
resources, requiring a descriptor sink or resource-capable broker:

- `loom.ui.descriptor(spec)` / `loom.ui.remove_descriptor(id)` set or remove a
  slot descriptor (`id`, `slot` in `status`/`widget`/`header`/`footer`/`toast`,
  required plain-text `text`, optional `title`, `detail`, `level`, `progress`,
  `custom_type`, `ephemeral`); requires `ui:request`.
- `loom.ui.render_descriptor(spec)` /
  `loom.ui.remove_render_descriptor(kind, custom_type)` manage render
  descriptors (`kind` in `message`/`entry`/`tool`, `custom_type`, required
  `fallback_text`); requires `ui:request`.
- `loom.ui.clear_descriptors()` clears descriptors and render descriptors owned
  by the extension.
- `loom.ui.declare_resource(spec)` / `loom.ui.withdraw_resource(uri)` manage
  `ui://<extension>/<path>` resources (`fallback_text` required, optional
  `title`, `structured_content`, `csp`, `permissions` in `read_session`,
  `write_session`, `clipboard_read`, `clipboard_write`, `network`); requires
  `ui:resource` and a resource-capable broker.

## Isolated per-extension VM ABI (`LuaRuntimeAdapter`)

When Lua extensions run under the microkernel `LuaRuntimeAdapter` (one dedicated
OS thread and `mlua::Lua` VM per extension with zero shared globals, routed
through `loom_ext::abi::HostServiceRouter`), the surface adds:

- `loom.register_slot(slot_name, value)`: load-time registration of a
  host-defined custom slot payload (`slot_name` non-empty string, `value`
  JSON-serializable).
- `ctx.invoke(service, method, params?)`: routes a structured host-service call
  through `HostServiceRouter` (`params` defaults to `{}` when omitted or `nil`).
- Additional lifecycle events on `loom.on`: `session_forked` (payload
  `{type = "session_forked", new_session_id}`) and `session_tree_navigated`
  (payload `{type = "session_tree_navigated", leaf_id}`), alongside
  `session_start`, `session_shutdown`, and `agent_settled`.
- Tool registration enforces `read_only` / `annotations.read_only_hint`
  consistency: specifying conflicting values fails at registration time in both
  the legacy and isolated Lua runtimes.

## Workflows (ephemeral `LuaWorkflowRunner`)

Workflows run outside `LuaRuntimeAdapter`'s long-lived extension VM via
`loom_script::LuaWorkflowRunner`. Each invocation compiles its script inside a
fresh sandboxed Lua 5.4 VM (safe stdlib only: `coroutine`, `table`, `string`,
`utf8`, `math`; `io`, `os`, `package`, `debug`, `loadfile`, and `dofile` are
removed), dispatches concurrent subagent fan-outs onto the host Tokio runtime
through `loom_subagent::WorkflowExecutor`, enforces cancellation and an optional
workflow-scoped timeout (no 30-second extension callback cap), and drops the VM
immediately when finished.

- **Lazy discovery (`discover_workflows`)**: scans host-supplied
  `package_entries`, `global_dirs`, and `workspace_dirs` without executing any
  Lua code. Reads `workflows.json` manifests (array or `{ workflows = [...] }`,
  rejecting `*`/`?` wildcards and escaping symlinks) and leading `-- @name`,
  `-- @description`, and `-- @timeout_ms` header comments on loose `*.lua`
  files. Precedence is `Workspace` > `Global` > `Package`; workspace workflows
  require `trust_project = true` (untrusted entries emit `Ignored` diagnostics).
- **`workflow` global**: exposes `workflow.name`, `workflow.description`,
  `workflow.input` (the request's JSON input converted to Lua), `workflow.json`,
  `workflow.parallel`, and `workflow.pipeline`. `loom.json.encode`,
  `loom.json.decode`, `loom.parallel`, and `loom.pipeline` are installed on the
  global `loom` table inside workflow VMs.
- **`loom.parallel(specs, opts?)`**: runs an array of task tables
  (`{ id?, subagent, prompt, context_refs?, constraints?, completion_criteria?,
  return_contract?, return_budget?, timeout_ms?, metadata? }`) concurrently.
  `opts` supports `fail_fast` (default `false`) and `timeout_ms`. Returns
  `{ all_succeeded, cancelled, items }`, preserving input order with 1-based
  `index`, `subagent`, `ok`, optional `id`, `child_session_id`, `output`,
  `envelope`, and `error`.
- **`loom.pipeline(stages, opts?)`**: runs an array of stages sequentially. Each
  stage may be a task table (`{ subagent, prompt, ... }`), a parallel stage
  table (`{ parallel = { ... }, fail_fast?, timeout_ms? }`), or a synchronous
  Lua function `function(prev, ctx)` receiving the previous stage result and
  `ctx = { input, stage_index, stages }`. A stage function may return a task
  table, a parallel table, a plain transformed value, or `nil` to skip the stage
  and keep `prev`. `opts` supports `fail_fast` (default `true`) and
  `timeout_ms`. Returns `{ completed, cancelled, stages, output }`.

## Errors and capabilities

- Script errors never panic the host. Load and registration errors are stored
  in `ExtensionSet::load_errors` and per-extension metadata; runtime failures
  accumulate in `ExtensionSet::take_runtime_errors`.
- Transform hooks, middleware, and tool/command/provider callbacks fail
  closed: a Lua runtime error or malformed return surfaces as a `LoomError`
  (or error result/event) and is recorded. Notification and lifecycle handlers
  record the error and swallow it so the host run continues.
- Capability tokens check each operation: `session:write`, `session:read`,
  `state:write`, `turn:request`, `model:call`, `event:subscribe`,
  `event:publish`, `session:control`, `cache:read`, `cache:write`,
  `tool:register`, `tool:execute`, `command:register`, `provider:register`,
  `hook:register`, `middleware:register`, `resource:register` (umbrella for
  skill, template, and theme registration), `skill:register`,
  `template:register`, `theme:register`, `subagent:register`, `ui:request`,
  `ui:resource`. Capability tokens are authorization and consent records, not
  a sandbox or confinement boundary; in-process Lua code remains trusted code.

See also [Protocol schema](protocol-schema.md) for the wire contracts the
app-server exposes around extensions, and [Testing fixtures](testing-fixtures.md)
for in-memory test doubles.
