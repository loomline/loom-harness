# Lua extension API

Lua extension packages run in `loom-script` on Lua 5.4 through MLua. Each
extension generation owns one actor thread and one Lua state; scripts are
trusted code (there is no sandbox). The editor stub is
[`stubs/loom.lua`](../stubs/loom.lua) (`---@meta`, LuaLS); it loads cleanly in
Lua 5.4, registers nothing at runtime, and mirrors the installed surface.

Runtime code lives in `crates/loom-script/src/lua_api.rs` and its sibling
modules. This page summarizes the surface and its contracts; the stub records
exact field shapes.

## Loading and generations

- Packages are directories with `manifest.toml` under the user or workspace
  extension directories (or `ExtensionOptions::package_dirs`). Loose top-level
  `*.lua` files are user-trusted single-file extensions.
- `manifest.toml` declares `name`, `version`, optional `api_version` (host API
  version is `1`), `entry` (default `main.lua`), optional `runtime` (defaults
  to `lua`; other runtimes skip Lua entry syntax validation), and `requires`
  capability tokens. Any unsupported requirement fails closed and records a
  load error instead of loading the package.
- Reload builds a complete new generation. Calls and registrations made by an
  older generation fail with `stale extension generation`; old handles stay
  usable only for their generation's in-flight work.
- `loom.register_*` and `loom.on` are load-time registrations. Calling them
  from a runtime callback fails because registrations are only accepted while
  scripts are loading.

## Global `loom`

| Function | Capability | Purpose |
| --- | --- | --- |
| `register_tool(spec)` | `tool:register` | Register a tool (`name`, `description`, `schema`/`parameters`, `execute(args, ctx)`); metadata fields: `execution_mode` (`parallel` default, mutating tools must declare `sequential`), `timeout_ms`, `read_only`, `scope` (`all`/`main`), `exposure` (`direct`/`deferred`/`hidden`/`model_only`), `namespace`, `default_active`, `annotations` (`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`, `file_edit_hint`, `shell_command_arg`) |
| `register_command(spec)` | `command:register` | Slash-style command (`name` without `/`, `execute(args, ctx)`) |
| `register_provider(spec)` | `provider:register` | Provider (`name`, `stream(request, emit)`); `emit` streams events immediately, array returns are accepted when `emit` was not called |
| `register_middleware(spec)` | `middleware:register` | Interception callbacks for `model_call`, `tool_call`, `compaction`, `system_prompt` (at least one); return `nil` to pass through or a replacement table |
| `register_skill(spec)` | `skill:register` | Skill (`name`, `description`, `instructions`) |
| `register_template(spec)` | `template:register` | Prompt template (`name`, `description`, `template`) |
| `register_subagent(spec)` | `subagent:register` | Subagent definition (`name`, `description`, `prompt`, `model`, `tools`, `disallowed_tools`, `permission_mode`, `max_turns`, `timeout_ms`) |
| `on(event, callback)` | `hook:register` (transforms), `event:subscribe` (notifications) | Register a hook or lifecycle handler, see below |
| `append_entry{namespace?, data}` | `session:write` | Append an extension entry (`data` required) |
| `set_state{key, value, status?}` | `state:write` | Append extension state (`status = {text, level}` with `level` in `info`, `warning`, `error`, `success`) |

Registration calls require an `EntrySink`/host sink where noted by the host
context; missing sinks fail closed.

### Events

Transform and decision hooks (`hook:register`):

- `transform_input`, `context` / `transform_context`, `convert_to_llm`:
  rewrite working or request context (`messages`, `system_prompt`, `tools`,
  `params`).
- `before_provider_request` / `before_model_call`,
  `after_provider_response` / `after_model_call`: inspect and rewrite model
  requests/responses.
- `before_tool_call` (`{ deny = ... }` or replaced arguments/`tool_name`),
  `after_tool_call` (replacement `ToolResult`).
- `on_system_prompt`: mutate prompt sections.
- `request_context`, `tool_loadout`, `session_before_switch`,
  `session_before_fork`, `session_before_tree`: request/loadout and session
  mutation hooks.

Notifications (`event:subscribe`): `session_start`, `session_shutdown`,
`agent_start`, `agent_end`, `agent_settled` (awake/on-settled semantics),
`turn_start`, `turn_end`, `model_call_start`, `model_call_end`,
`tool_call_start`, `tool_call_end`, `system_prompt` /
`system_prompt_assembled`, `custom`, `extension_input_result`,
`model_complete`.

Callbacks receive `(event, ctx)`, run in registration order on the current
context, and returning `nil`/`false` passes through. `ctx.log(...)` writes to
stderr prefixed `[extension]`; there is no global `loom.log`.

## Context (`ctx`)

Callback contexts are host tables, not globals:

- Base fields: `workspace`, `config_dir` (optional), `config` (extension
  config or empty table), `log(...)`.
- Session data (`session:read`/`session:write` with an entry sink):
  `append_entry{namespace?, data}`, `read_entries{namespace?, after?}`,
  `session.messages()`.
- User input (`turn:request` and an input sink): `request_input{trigger?,
  delivery, visibility?, idempotency_key?, input}`. `delivery` is required
  (`start_if_idle`, `steer`, or `queue`); `visibility` defaults to `user`
  (`model_only` is also valid); `input` is a string or content-block table;
  the source is stamped `extension:<id>`.
- Tools (`tool:execute` and a nested tool executor): `execute_tool(name, args?,
  {parent?})` returns a `LoomToolResult` table. Nested calls run under the same
  host tool policy; there is no second scripting engine.
- Session control (`session:control` or related guarded sink):
  `is_idle()`, `wait_for_idle(timeout_ms?)`, `abort()`, `compact(instructions?)`,
  `fork(entry_id?)`, `switch_session(session_id)`, `navigate_tree(entry_id)`,
  `reload()`, `shutdown()`.
- Execution scope: `ctx.scope` and flattened fields `session_id`, `agent_id`,
  `parent_session_id`, `agent_kind` (`main`/`subagent`), `model`, `trigger`,
  `background_work{active, queued}`, and generic host metadata
  `ctx.scope.host` (also flattened as `ctx.host`). Hosts define their own keys;
  the coding agent currently provides `permission_mode` and `plan_mode` there.
- Tool-callback fields: `tool_call_id`, `tool_name`, `is_cancelled()`,
  `emit_update(value)` (returns `false` without a progress receiver).
- Job observation (`model:call`): `job_status(job_id)`,
  `list_jobs()`.

Tool callbacks return a string, `nil`, a scalar/table serialized as text, a
table `{ error = "..." }`, `{ content = "...", is_error = bool }`, or a content
block array (media blocks preserved). Provider events and transform returns
follow the structures documented in the stub.

## Data, model, and messaging helpers

- `loom.append_entry{namespace?, data}` / `ctx.request_input`: as above.
- `loom.model.complete{purpose, system?, messages, max_tokens?,
  idempotency_key?}` (`model:call` and a model job sink) submits an auxiliary
  model completion job and returns its id. `loom.jobs.submit` accepts the same
  spec, `status(job_id)` returns a job info table, `list()` lists jobs, and
  `cancel(job_id)` cancels when the host supports it.
- `loom.ephemeral.set/get/delete/clear`: generation-scoped in-memory values;
  `set`/`delete`/`clear` require `state:write`, `get` requires `session:read`;
  reload clears the previous generation's values.
- `loom.cache.set/get/delete/list`: host-backed package cache; `cache:write`
  for writes/deletes, `cache:read` for reads/lists, and a host `CacheSink`;
  values persist across generations until the host evicts them.
- `loom.bus.subscribe(topic, callback)` (load time, `event:subscribe`) and
  `loom.bus.publish(topic, payload)` (runtime, `event:publish` and a
  `BusSink`). Topics need at least two non-empty `/`-separated segments using
  ASCII letters, digits, `_`, `-`, `.`, `:`. Delivery is best-effort,
  non-durable, exact-topic; handler errors are recorded and swallowed.

## Extension UI

When the host supplies a `loom_ext::ExtensionUiBroker`:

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
  `hook:register`, `middleware:register`, `resource:register`,
  `skill:register`, `template:register`, `subagent:register`, `ui:request`,
  `ui:resource`.

See also [Protocol schema](protocol-schema.md) for the wire contracts the
app-server exposes around extensions, and [Testing fixtures](testing-fixtures.md)
for in-memory test doubles.
