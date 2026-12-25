---@meta
-- LuaLS stub for the loom Lua extension API (Lua 5.4).
--
-- This file only declares types and empty functions for editor completion.
-- Loading it registers nothing and performs no host calls. The runtime
-- installation lives in crates/loom-script/src/isolated/lua_api.rs and
-- crates/loom-script/src/isolated/lua_resources.rs; see docs/lua-api.md.
--
-- Callbacks receive `(args, ctx)` or `(event, ctx)` depending on the hook or
-- registration point. `ctx.log(message)` / `ctx.log(level, message)` writes to
-- stderr prefixed `[extension]`; there is no global `loom.log`.

---@class LoomStateStatus
---@field text string
---@field level "info"|"warning"|"error"|"success"

---@class LoomToolAnnotations
---@field read_only_hint? boolean
---@field destructive_hint? boolean
---@field idempotent_hint? boolean
---@field open_world_hint? boolean
---@field file_edit_hint? boolean
---@field shell_command_arg? string
---@field path_arg? string

---@class LoomToolSpec
---@field name string
---@field description? string
---@field schema? table JSON Schema for the arguments object (alias: `parameters`)
---@field parameters? table
---@field execute fun(args: table, ctx: LoomContext): any
---@field execution_mode? "parallel"|"sequential" Defaults to "parallel"; mutating tools must declare "sequential"
---@field timeout_ms? integer Positive timeout in milliseconds
---@field read_only? boolean Must match `annotations.read_only_hint` when both are specified
---@field scope? "all"|"main" Defaults to "all"
---@field exposure? "direct"|"deferred"|"hidden"|"model_only" Defaults to "direct"
---@field namespace? string Optional ASCII namespace (<=64 chars)
---@field default_active? boolean Defaults to true unless exposure is "deferred" or "hidden"
---@field annotations? LoomToolAnnotations

---@class LoomCommandCompletionItem
---@field id? string Optional stable identifier
---@field label string Display label shown in completion list
---@field insert_text? string Text inserted on accept (defaults to `label`)
---@field description? string Optional short description
---@field disambiguator? string Optional secondary label

---@class LoomCommandSpec
---@field name string Command name without a leading `/`
---@field description? string
---@field argument_hint? string
---@field output_mode? "display"|"submit_to_model"|"silent"
---@field action? string
---@field hidden? boolean
---@field overrides_local? boolean
---@field has_completions? boolean
---@field keybinding_hint? string|{chord: string, description?: string}
---@field execute fun(args: string, ctx: LoomContext): any
---@field complete? fun(event: {command: string, prefix: string}, ctx: LoomContext): (string|LoomCommandCompletionItem)[]|nil

---@class LoomProviderSpec
---@field name string
---@field stream fun(request: table, emit: fun(event: table)): table[]|nil

---@class LoomMiddlewareSpec
---@field name? string
---@field model_call? fun(event: table, ctx: LoomContext): any
---@field tool_call? fun(event: table, ctx: LoomContext): any
---@field compaction? fun(event: table, ctx: LoomContext): any
---@field system_prompt? fun(event: table, ctx: LoomContext): any

---@class LoomSkillSpec
---@field name string Skill identifier (1..=64 lowercase ASCII letters, digits, hyphens)
---@field description string Concise summary (1..=1024 chars; normalized to single line in S0)
---@field instructions string Markdown skill body
---@field license? string Optional license identifier
---@field compatibility? string Optional compatibility note (1..=500 chars)
---@field metadata? table<string, string|number|boolean> Optional scalar metadata map (max 64 entries / 8 KiB)
---@field allowed_tools? string|string[] Advisory tool metadata (also accepts `allowed-tools`)
---@field disable_model_invocation? boolean Omit from S0 index and reject SkillTool calls (also accepts `disable-model-invocation`)
---@field disable_slash_command? boolean Omit from slash menu and reject slash calls (also accepts `disable-slash-command`)
---@field virtual_resources? table<string, string> Bounded static read-only bundle entries (max 64 entries / 64 KiB; also accepts `virtual-resources`)

---@class LoomTemplateSpec
---@field name string
---@field description? string
---@field template string

---@class LoomRpcMethodSpec
---@field name? string Method name without `/` (alias: `method`)
---@field method? string Alias for `name`
---@field required_capability? string Optional capability enforced at call time
---@field handler? fun(params: any, ctx: LoomContext): any Handler function (alias: `execute`)
---@field execute? fun(params: any, ctx: LoomContext): any

---@class LoomHookOptions
---@field name? string Optional stable handler name
---@field stage? integer Optional ordering stage (default 0)
---@field once? boolean Optional one-shot flag (default false)
---@field timeout_ms? integer Optional positive per-handler timeout in ms

---@class LoomSubagentSpec
---@field name string
---@field description? string
---@field prompt? string
---@field model? string
---@field tools? string[]
---@field disallowed_tools? string[]
---@field permission_mode? string
---@field max_turns? integer
---@field timeout_ms? integer

---@class LoomToolGroupSpec
---@field name string
---@field description? string
---@field tools? string[]
---@field default_active? boolean

---@class LoomPromptSectionSpec
---@field id string
---@field title? string
---@field content string
---@field priority? integer
---@field cacheable? boolean

---@class LoomAppendEntrySpec
---@field namespace? string Defaults to "extension"
---@field data any Required JSON-serializable value

---@class LoomSetStateSpec
---@field key string Non-empty state key
---@field value any Required JSON-serializable value
---@field status? LoomStateStatus Optional display status

---@class LoomContentProvenance
---@field source? string Defaults to `extension:<id>`
---@field trust? "trusted"|"untrusted" Defaults to `"untrusted"`
---@field kind? string Defaults to `custom_type`

---@class LoomAppendContentSpec
---@field custom_type string Non-empty content entry type
---@field content string|table Plain text or non-empty content-block table
---@field visibility? "model_only"|"user_only"|"both" Defaults to `"both"`
---@field provenance? LoomContentProvenance Host stamps missing/blank attribution defaults

---@class LoomSessionBookmark
---@field entry_id string
---@field label? string

---@class LoomSessionMetadataSetSpec
---@field namespace string
---@field key string
---@field value any

---@class LoomSessionMetadataRemoveSpec
---@field namespace string
---@field key string

---@class LoomRequestContextItem
---@field kind? string Defaults to `"extension_context"`
---@field content string|table Plain text or content-block table

---@class LoomModelSelectionReply
---@field action? "continue"|"pass"|"replace"|"modify"|"reject"|"deny"
---@field provider? string Replacement provider (non-blank)
---@field model? string Replacement model id (non-blank)
---@field params? table Replacement model params (same shape as model requests)
---@field thinking? string|boolean|table Replacement thinking level/config (`false` disables)
---@field reason? string Rejection reason (default `"rejected by extension"`)
---@field reject? string|boolean Reject with a reason (or default reason when `true`)

---@class LoomProviderHeaderEntry
---@field name string Header name (alias: `key`)
---@field key? string Alias for `name`
---@field value string Header value

---@class LoomDiscoveredSkillSpec
---@field name string
---@field description string
---@field body string
---@field license? string
---@field compatibility? string
---@field metadata? table<string, string|number|boolean>
---@field allowed_tools? string|string[]
---@field disable_model_invocation? boolean
---@field disable_slash_command? boolean
---@field virtual_resources? table<string, string>

---@class LoomResourceDiscoveryReply
---@field skills? LoomDiscoveredSkillSpec[]
---@field prompts? {name: string, description?: string, body: string}[]
---@field themes? {name: string, description?: string, data: any}[]

---@class LoomAgentSettledDecision
---@field action "continue" Continue the settled agent
---@field input LoomRequestInputSpec Follow-up input (trigger defaults to `"agent_settled"`, delivery defaults to `"start_if_idle"`)

---@class LoomSessionMutationDecision
---@field veto? string Non-empty veto reason (alias: `deny`)
---@field deny? string Non-empty veto reason
---@field action? "veto" Explicit veto action; requires `reason`
---@field reason? string Veto reason when `action` is `"veto"`

---@class LoomModelCompleteSpec
---@field purpose string Non-empty job purpose
---@field system? string
---@field messages table[] Non-empty message array
---@field max_tokens? integer Positive integer
---@field idempotency_key? string Non-empty deduplication key
---@field kind? "model_complete" Accepted by `loom.jobs.submit`
---@field type? "model_complete" Accepted by `loom.jobs.submit`

---@class LoomJobInfo
---@field job_id string
---@field extension_id string
---@field generation integer
---@field session_id string
---@field branch? string
---@field purpose string
---@field idempotency_key? string
---@field status "started"|"completed"|"failed"|"cancelled"
---@field result? table Terminal assistant message
---@field error? table Loom error object

---@class LoomRequestInputSpec
---@field trigger? string Defaults to ""
---@field delivery "start_if_idle"|"steer"|"queue"
---@field visibility? "user"|"model_only" Defaults to "user"
---@field idempotency_key? string Defaults to ""
---@field input string|table Content blocks or plain text

---@class LoomScope
---@field session_id string
---@field agent_id string
---@field parent_session_id? string
---@field agent_kind "main"|"subagent"
---@field model? string
---@field trigger? string
---@field background_work LoomBackgroundWork
---@field host table<string, any> Generic host metadata (for example plan_mode, permission_mode)

---@class LoomBackgroundWork
---@field active integer
---@field queued integer

---@class LoomUiDocument
---@field title? string
---@field body table[] UiNode tables (`text`, `confirm`, `input`, `select`, `list`, ...)

---@class LoomUiHandle
---@field request_id string
---@field extension string
---@field generation integer

---@class LoomUiResponse
---@field action "submitted"|"cancelled"
---@field values table<string, any>

---@class LoomUiDescriptorSpec
---@field id string
---@field slot "status"|"widget"|"header"|"footer"|"toast"
---@field text string Plain-text fallback (required)
---@field title? string
---@field detail? string
---@field level? "info"|"warning"|"error"|"success"
---@field progress? {current: integer, total?: integer}
---@field custom_type? string
---@field ephemeral? boolean

---@class LoomUiRenderDescriptorSpec
---@field kind "message"|"entry"|"tool"
---@field custom_type string
---@field fallback_text string Plain-text fallback (required)
---@field title? string
---@field label? string
---@field accent? string
---@field structured_content? any

---@class LoomUiResourceSpec
---@field uri string Must use `ui://<extension>/<path>`
---@field extension? string Defaults to the active extension; must match the URI authority
---@field title? string
---@field fallback_text string Plain-text fallback (required)
---@field structured_content? any
---@field csp? {script_src?: string[], connect_src?: string[], style_src?: string[], img_src?: string[]}
---@field permissions? ("read_session"|"write_session"|"clipboard_read"|"clipboard_write"|"network")[]

---@class LoomToolResult
---@field content table[] Content blocks
---@field is_error boolean
---@field error? string
---@field structured_output? any

---@class LoomToolDescriptor
---@field name string
---@field description string
---@field namespace? string
---@field exposure "direct"|"deferred"|"hidden"|"model_only"
---@field origin string
---@field groups string[]
---@field default_active boolean
---@field read_only boolean
---@field annotations LoomToolAnnotations

---@class LoomToolGroup
---@field name string
---@field description string
---@field tools string[]
---@field default_active boolean

---@class LoomToolLoadoutEvent
---@field type "tool_loadout"
---@field descriptors LoomToolDescriptor[]
---@field active string[]
---@field user_visible string[]
---@field ceiling string[]
---@field groups LoomToolGroup[]

---@class LoomToolLoadoutActions
---@field allow_only? string[]
---@field disable? string[]
---@field enable? string[]
---@field deny_namespaces? string[]
---@field activate_namespaces? string[]

---@class LoomBeforeToolCallEvent
---@field type "before_tool_call"
---@field call_id string
---@field tool_call_id string
---@field tool_name string
---@field arguments table
---@field origin? string
---@field namespace? string
---@field exposure "direct"|"deferred"|"hidden"|"model_only"
---@field annotations LoomToolAnnotations
---@field spec table

---@class LoomAfterToolCallEvent
---@field type "after_tool_call"
---@field call_id string
---@field tool_call_id string
---@field tool_name string
---@field arguments table
---@field origin? string
---@field namespace? string
---@field exposure "direct"|"deferred"|"hidden"|"model_only"
---@field annotations LoomToolAnnotations
---@field spec table
---@field result LoomToolResult

---@class LoomAfterToolCallReplace
---@field content? string|table[]
---@field error? string
---@field structured_output? any
---@field is_error? boolean

---@class LoomAfterToolCallReply
---@field block? string
---@field replace? LoomAfterToolCallReplace
---@field content? string|table[]
---@field error? string
---@field structured_output? any
---@field is_error? boolean
---@field action? "continue"|"modify"
---@field result? LoomToolResult

---@alias LoomIsolatedLifecycleEventName
---| "session_start"
---| "session_shutdown"
---| "session_forked"
---| "session_tree_navigated"
---| "agent_settled"

---@class LoomContext
---@field workspace string
---@field config_dir? string
---@field config any Extension config value, or an empty table when unset
---@field log fun(...: any): nil Writes `[extension] ...` to stderr
---@field append_entry? fun(spec: LoomAppendEntrySpec): string Requires `session:write` and an EntrySink
---@field append_content fun(spec: LoomAppendContentSpec): string Requires `session:write` and an EntrySink
---@field read_entries fun(options?: {namespace?: string, after?: string}): table[] Requires `session:read` and an EntrySink
---@field session {messages: fun(): table[]} Requires `session:read` and an EntrySink
---@field request_input fun(spec: LoomRequestInputSpec): string Requires `turn:request` and an input sink; stamps source `extension:<id>`
---@field show_ui fun(document: LoomUiDocument): LoomUiHandle Requires `ui:request` and a UI broker
---@field update_ui fun(handle: LoomUiHandle, document: LoomUiDocument): nil
---@field close_ui fun(handle: LoomUiHandle, reason?: string): nil
---@field wait_ui fun(handle: LoomUiHandle): LoomUiResponse
---@field request_ui fun(document: LoomUiDocument): LoomUiResponse
---@field execute_tool fun(name: string, args?: table, options?: {parent?: string}): LoomToolResult Requires `tool:execute` and a nested tool executor; `args` defaults to `{}` when omitted or nil and child cancellation fires on callback timeout
---@field invoke? fun(service: string, method: string, params?: table): any Isolated per-extension VM ABI only: routes a call through HostServiceRouter (`params` defaults to `{}`)
---@field is_idle fun(): boolean Requires `session:control`
---@field wait_for_idle fun(timeout_ms?: integer): boolean
---@field abort fun(): boolean
---@field compact fun(instructions?: string): boolean
---@field fork fun(entry_id?: string): boolean
---@field switch_session fun(session_id: string): boolean
---@field navigate_tree fun(entry_id: string): boolean
---@field reload fun(): boolean
---@field shutdown fun(): boolean
---@field job_status fun(job_id: string): LoomJobInfo|nil Requires `model:call`
---@field list_jobs fun(): LoomJobInfo[]
---@field session_name fun(): string|nil Requires `session:read` and a session sink
---@field set_session_name fun(name: string): string Requires `session:write` and a session sink
---@field clear_session_name fun(): string Requires `session:write` and a session sink
---@field labels fun(): string[] Requires `session:read` and a session sink
---@field add_label fun(label: string): string Requires `session:write` and a session sink
---@field remove_label fun(label: string): string Requires `session:write` and a session sink
---@field bookmarks fun(): LoomSessionBookmark[] Requires `session:read` and a session sink
---@field set_bookmark fun(entry_id: string, label?: string): string Requires `session:write` and a session sink
---@field remove_bookmark fun(entry_id: string): string Requires `session:write` and a session sink
---@field session_metadata fun(namespace: string): table<string, any> Requires `session:read` and a session sink
---@field set_session_metadata fun(namespace_or_spec: string|LoomSessionMetadataSetSpec, key?: string, value?: any): string Accepts `{namespace, key, value}` or `(namespace, key, value)`; requires `session:write`
---@field append_session_metadata fun(namespace_or_spec: string|LoomSessionMetadataSetSpec, key?: string, value?: any): string Alias of `set_session_metadata`
---@field remove_session_metadata fun(namespace_or_spec: string|LoomSessionMetadataRemoveSpec, key?: string): string Accepts `{namespace, key}` or `(namespace, key)`; requires `session:write`
---@field scope? LoomScope Flattened scope fields also appear directly on ctx when scoped
---@field session_id? string Flattened from scope
---@field agent_id? string Flattened from scope
---@field parent_session_id? string Flattened from scope
---@field agent_kind? "main"|"subagent" Flattened from scope
---@field model? string Flattened from scope
---@field trigger? string Flattened from scope
---@field background_work? LoomBackgroundWork Flattened from scope
---@field host? table<string, any> Generic host metadata flattened from scope
---@field tool_call_id? string Tool callbacks only
---@field tool_name? string Tool callbacks only
---@field resume? table Tool callbacks only; populated on re-entry after a durable suspension resolves (`{ suspension_id, attempt, resolutions, checkpoint? }`)
---@field is_cancelled? fun(): boolean Tool callbacks only
---@field emit_update? fun(value: any): boolean Tool callbacks only; false when no progress receiver is attached

---@alias LoomEventName
---| "session_start"
---| "session_shutdown"
---| "agent_start"
---| "agent_end"
---| "agent_settled"
---| "turn_start"
---| "turn_end"
---| "model_call_start"
---| "model_call_end"
---| "tool_call_start"
---| "tool_call_end"
---| "system_prompt"
---| "system_prompt_assembled"
---| "custom"
---| "extension_input_result"
---| "model_complete"
---| "subagent_spawned"
---| "subagent_progress"
---| "subagent_ended"
---| "board_posted"
---| "timer_fired"
---| "task_spawned"
---| "task_progress"
---| "task_ended"
---| "transform_input"
---| "claim_input"
---| "context"
---| "transform_context"
---| "convert_to_llm"
---| "before_provider_request"
---| "before_model_call"
---| "after_provider_response"
---| "after_model_call"
---| "before_tool_call"
---| "after_tool_call"
---| "on_turn_end"
---| "before_settle"
---| "compact_before"
---| "compact_summary"
---| "on_system_prompt"
---| "request_context"
---| "tool_loadout"
---| "model_select"
---| "thinking_select"
---| "provider_headers"
---| "on_event"
---| "resource_discovery"
---| "session_before_switch"
---| "session_before_fork"
---| "session_before_tree"

---@class Loom
---@field register_tool fun(spec: LoomToolSpec): nil Requires `tool:register`
---@field register_command fun(spec: LoomCommandSpec): nil Requires `command:register`
---@field register_provider fun(spec: LoomProviderSpec): nil Requires `provider:register`
---@field register_middleware fun(spec: LoomMiddlewareSpec): nil Requires `middleware:register`
---@field register_skill fun(spec: LoomSkillSpec): nil Requires `skill:register` or `resource:register`
---@field register_template fun(spec: LoomTemplateSpec): nil Requires `template:register` or `resource:register`
---@field register_subagent fun(spec: LoomSubagentSpec): nil Requires `subagent:register`
---@field register_rpc_method fun(spec_or_name: LoomRpcMethodSpec|string, handler?: fun(params: any, ctx: LoomContext): any, opts?: {required_capability?: string}): nil Exposes `ext/<id>/<method>`
---@field register_slot? fun(slot_name: string, value: any): nil Isolated per-extension VM ABI only: registers a host-defined custom slot payload at load time
---@field on fun(event: LoomEventName, callback: fun(event: table, ctx: LoomContext): any, opts?: LoomHookOptions): nil Transform events require `hook:register`; notifications require `event:subscribe`
---@field append_entry fun(spec: LoomAppendEntrySpec): string
---@field append_content fun(spec: LoomAppendContentSpec): string Requires `session:write` and an EntrySink
---@field set_state fun(spec: LoomSetStateSpec): string Requires `state:write` and an EntrySink
---@field model {complete: fun(spec: LoomModelCompleteSpec): string} Requires `model:call` and a model job sink
---@field models {list: fun(): table[], get: fun(id: string): table|nil, providers: fun(): string[]} Model catalog snapshot; entries are catalog tables keyed by `id`/`provider`
---@field jobs {submit: fun(spec: LoomModelCompleteSpec): string, status: fun(job_id: string): LoomJobInfo|nil, list: fun(): LoomJobInfo[], cancel: fun(job_id: string): boolean}
---@field json {encode: fun(value: any): string, decode: fun(text: string): any} JSON encode/decode helpers backed by serde_json
---@field bus {subscribe: fun(topic: string, callback: fun(event: table, ctx: LoomContext): nil): boolean, publish: fun(topic: string, payload: any): boolean} Requires `event:subscribe` / `event:publish`; topics need >= 2 `/` segments
---@field ephemeral {set: fun(key: string, value: any): boolean, get: fun(key: string): any, delete: fun(key: string): boolean, clear: fun(): boolean} Generation-scoped, cleared on reload
---@field cache {set: fun(key: string, value: any): boolean, get: fun(key: string): any, delete: fun(key: string): boolean, list: fun(): string[]} Requires `cache:write` / `cache:read`
---@field ui {descriptor: fun(spec: LoomUiDescriptorSpec): boolean, remove_descriptor: fun(id: string): boolean, render_descriptor: fun(spec: LoomUiRenderDescriptorSpec): boolean, remove_render_descriptor: fun(kind: string, custom_type: string): boolean, clear_descriptors: fun(): boolean, declare_resource: fun(spec: LoomUiResourceSpec): boolean, withdraw_resource: fun(uri: string): boolean} Requires `ui:request` (or `ui:resource` for resources)
---@field parallel? fun(specs: LoomWorkflowTaskSpec[], opts?: LoomParallelOptions): LoomParallelResult Ephemeral workflow VM only (`LuaWorkflowRunner`)
---@field pipeline? fun(stages: (LoomWorkflowTaskSpec|LoomParallelStageSpec|fun(prev: any, ctx: LoomPipelineStageContext): any)[], opts?: LoomPipelineOptions): LoomPipelineResult Ephemeral workflow VM only (`LuaWorkflowRunner`)

---@class LoomWorkflowTaskSpec
---@field id? string
---@field subagent string
---@field prompt string
---@field context_refs? string[]
---@field constraints? string[]
---@field completion_criteria? string[]
---@field return_contract? string
---@field return_budget? integer
---@field timeout_ms? integer
---@field metadata? table<string, any>

---@class LoomParallelOptions
---@field fail_fast? boolean Defaults to false
---@field timeout_ms? integer

---@class LoomParallelStageSpec
---@field parallel LoomWorkflowTaskSpec[]
---@field fail_fast? boolean Defaults to false
---@field timeout_ms? integer

---@class LoomWorkflowItemOutcome
---@field id? string
---@field index integer 1-based input index
---@field subagent string
---@field ok boolean
---@field child_session_id? string
---@field output? string
---@field envelope? table
---@field error? table

---@class LoomParallelResult
---@field all_succeeded boolean
---@field cancelled boolean
---@field items LoomWorkflowItemOutcome[]

---@class LoomPipelineStageContext
---@field input any
---@field stage_index integer 1-based stage index
---@field stages LoomParallelResult[]

---@class LoomPipelineOptions
---@field fail_fast? boolean Defaults to true
---@field timeout_ms? integer

---@class LoomPipelineResult
---@field completed boolean
---@field cancelled boolean
---@field stages LoomParallelResult[]
---@field output any

---@class LoomWorkflow
---@field name string
---@field description string
---@field input any
---@field json {encode: fun(value: any): string, decode: fun(text: string): any}
---@field parallel fun(specs: LoomWorkflowTaskSpec[], opts?: LoomParallelOptions): LoomParallelResult
---@field pipeline fun(stages: (LoomWorkflowTaskSpec|LoomParallelStageSpec|fun(prev: any, ctx: LoomPipelineStageContext): any)[], opts?: LoomPipelineOptions): LoomPipelineResult

---@type Loom
loom = {}

function loom.register_tool(spec) end
function loom.register_command(spec) end
function loom.register_provider(spec) end
function loom.register_middleware(spec) end
function loom.register_skill(spec) end
function loom.register_template(spec) end
function loom.register_subagent(spec) end
function loom.register_tool_group(spec) end
function loom.register_prompt_section(spec) end
function loom.register_mcp_server(name, config) end
function loom.register_rpc_method(spec_or_name, handler, opts) end
function loom.on(event, callback, opts) end
---Subscribe to a host-registered custom gate, transform, or notify point.
---@param point string
---@param callback fun(payload: any): any
---@param opts? LoomHookOptions
function loom.on_custom(point, callback, opts) end
function loom.append_entry(spec) end
function loom.append_content(spec) end
function loom.set_state(spec) end

loom.model = {}
function loom.model.complete(spec) end

loom.models = {}
function loom.models.list() end
function loom.models.get(id) end
function loom.models.providers() end

loom.jobs = {}
function loom.jobs.submit(spec) end
function loom.jobs.status(job_id) end
function loom.jobs.list() end
function loom.jobs.cancel(job_id) end

loom.json = {}
function loom.json.encode(value) end
function loom.json.decode(text) end

loom.bus = {}
function loom.bus.subscribe(topic, callback) end
function loom.bus.publish(topic, payload) end

loom.ephemeral = {}
function loom.ephemeral.set(key, value) end
function loom.ephemeral.get(key) end
function loom.ephemeral.delete(key) end
function loom.ephemeral.clear() end

loom.cache = {}
function loom.cache.set(key, value) end
function loom.cache.get(key) end
function loom.cache.delete(key) end
function loom.cache.list() end

loom.ui = {}
function loom.ui.descriptor(spec) end
function loom.ui.remove_descriptor(id) end
function loom.ui.render_descriptor(spec) end
function loom.ui.remove_render_descriptor(kind, custom_type) end
function loom.ui.clear_descriptors() end
function loom.ui.declare_resource(spec) end
function loom.ui.withdraw_resource(uri) end

---@type LoomWorkflow
workflow = {}
function workflow.parallel(specs, opts) end
function workflow.pipeline(stages, opts) end

-- Context methods and fields documented on LoomContext above. Callback contexts
-- are host tables passed to tools, commands, hooks, middleware, and lifecycle
-- handlers; they are not global values. Provider `stream` callbacks receive
-- `(request, emit)` with no `ctx`.
--   ctx.workspace, ctx.config_dir, ctx.config, ctx.log(...)
--   ctx.append_entry(spec), ctx.append_content(spec), ctx.read_entries(options),
--   ctx.session.messages(), ctx.request_input(spec)
--   ctx.session_name(), ctx.set_session_name(name), ctx.clear_session_name(),
--   ctx.labels(), ctx.add_label(label), ctx.remove_label(label),
--   ctx.bookmarks(), ctx.set_bookmark(entry_id, label?), ctx.remove_bookmark(entry_id),
--   ctx.session_metadata(namespace), ctx.set_session_metadata(...),
--   ctx.append_session_metadata(...), ctx.remove_session_metadata(...)
--   ctx.show_ui(document), ctx.update_ui(handle, document),
--   ctx.close_ui(handle, reason), ctx.wait_ui(handle), ctx.request_ui(document)
--   ctx.execute_tool(name, args, options)
--   ctx.scope and flattened scope fields: session_id, agent_id,
--   parent_session_id, agent_kind, model, trigger, background_work, and
--   host (generic host metadata such as plan_mode and permission_mode)
--   ctx.is_idle(), ctx.wait_for_idle(timeout_ms), ctx.abort(),
--   ctx.compact(instructions), ctx.fork(entry_id),
--   ctx.switch_session(session_id), ctx.navigate_tree(entry_id), ctx.reload(),
--   ctx.shutdown(), ctx.job_status(job_id), ctx.list_jobs()
--   tool callbacks also receive tool_call_id, tool_name, resume?, is_cancelled(),
--   emit_update(value)
