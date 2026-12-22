//! Embedded Lua extension layer for loom-harness.
//!
//! Scripts are trusted code (there is no sandbox). Each extension generation
//! runs in its own dedicated actor: one OS thread owning a `!Send` Lua state on
//! a current-thread tokio runtime with a `LocalSet`. Rust callers submit owned,
//! JSON-converted messages carrying the generation id and await replies over
//! channels, so callbacks from one generation serialize deterministically in
//! queue order while different hosts (and generations) run independently.
//!
//! Every loaded script shares a global `loom` table:
//!
//! ```lua
//! loom.register_tool{
//!   name = "echo",
//!   description = "Echo text",
//!   schema = { type = "object", properties = { text = { type = "string" } } },
//!   execute = function(args, ctx)
//!     ctx.emit_update({ progress = 50 })
//!     return args.text
//!   end,
//! }
//!
//! loom.register_command{
//!   name = "greet",
//!   description = "Greet someone",
//!   execute = function(args, ctx)
//!     return "hello " .. args
//!   end,
//! }
//!
//! loom.register_provider{
//!   name = "mock",
//!   stream = function(request, emit)
//!     emit{ type = "text_delta", index = 0, delta = "hi" }
//!     emit{
//!       type = "message",
//!       role = "assistant",
//!       content = { { type = "text", text = "hi" } },
//!     }
//!   end,
//! }
//!
//! loom.on("before_tool_call", function(event)
//!   if event.tool_name == "bash" and event.arguments.command:find("rm", 1, true) then
//!     return { deny = "rm is blocked" }
//!   end
//! end)
//!
//! loom.register_skill{
//!   name = "review",
//!   description = "Review changes",
//!   instructions = "Inspect the diff carefully.",
//! }
//!
//! loom.register_template{
//!   name = "summary",
//!   description = "Summarize a topic",
//!   template = "Summarize $1 in three bullets.",
//! }
//! ```
//!
//! # Loading, capabilities, and reload
//!
//! [`ExtensionHost`] discovers top-level `*.lua` files and packages (directories
//! containing `manifest.toml`) in [`extension_dirs`]: the layout's user config
//! extensions directory first, then its project state extensions directory,
//! sorted within each directory, skipping symbolic links. Manifest parsing, validation, API-version
//! range checks, and capability grants come from `loom-ext`; the host provides
//! API version [`EXTENSION_API_VERSION`] (`1`). A package's declared `requires`
//! entries must all be supported by the host or loading fails closed with
//! `missing requirement: <token>` recorded as a load error. Loose scripts are
//! user-trusted and synthesized with name = sanitized file stem, version
//! `0.0.0`, current API version, and every capability the host supports.
//!
//! Runtime registration, mutation, and UI access require operation tokens:
//! `tool:register`, `command:register`, `provider:register`, `hook:register`,
//! `middleware:register`, `skill:register`, `template:register`,
//! `subagent:register`, `event:subscribe`, `session:write` (for
//! `loom.append_entry`), and `ui:request` (for extension UI broker calls).
//!
//! [`ExtensionHost::reload_if_changed`] fingerprints every regular file under
//! the extension directories (scripts, manifests, and resources) and builds a
//! complete new generation — new Lua state, manifest validation, capability
//! grants, and script execution/registration — before publishing it. Reload
//! first dispatches `session_shutdown(reload)` on the old generation while it is
//! still current, then builds and publishes the new generation (load-time
//! registrations and `append_entry` target the new active generation), swaps
//! `current()` to the new set, and only then dispatches
//! `session_start(reload)` on the new generation without holding the host state
//! lock across lifecycle callbacks. Initial load dispatches
//! `session_start(initial)` after publishing. Manifest `runtime` other than
//! `lua` is rejected before its entry is read or executed. Preview builds the
//! same load path against side-effect-free sinks without publishing or
//! dispatching lifecycle events, so candidate definitions can be validated
//! before a live swap. Callers holding an older [`ExtensionSet`], tool, or hook
//! keep running against that generation's actor until unreferenced;
//! host-mutating calls and registrations from a stale generation fail with
//! `stale extension generation`.
//!
//! # Tool context and results
//!
//! `execute(args, ctx)` receives the JSON arguments as a Lua table and a context
//! table with `tool_call_id`, `tool_name`, `workspace`, `config_dir` (string or
//! nil), `is_cancelled()`, `emit_update(value)` (bridges
//! `ToolContext::updates`), `append_entry(namespace, data)` when an
//! [`EntrySink`] is installed, the extension UI functions described under
//! [Extension UI](#extension-ui), and `log(message)` / `log(level, message)`
//! (written to stderr prefixed `[extension] `). A string return becomes a text
//! result; a table `{ error = "..." }` becomes an error result; a table
//! `{ content = "...", is_error = true|false }` becomes a text or error result,
//! with non-string content rendered as text or JSON; a `content` array of
//! content blocks (including media blocks) is preserved as structured content,
//! and a table without those keys and any other scalar are JSON-serialized into
//! text; `nil` yields empty text.
//!
//! # Hooks
//!
//! `loom.on(event, fn)` accepts transform events (`transform_input`,
//! `transform_context`/`context`, `convert_to_llm`, `before_provider_request`/
//! `before_model_call`, `after_provider_response`/`after_model_call`,
//! `before_tool_call`, `after_tool_call`, `on_system_prompt`) and lifecycle or
//! custom notifications (`session_start`, `session_shutdown`, `agent_start`,
//! `agent_end`, `turn_start`, `turn_end`, `model_call_start`, `model_call_end`,
//! `tool_call_start`, `tool_call_end`, `system_prompt_assembled`, `custom`).
//! Callbacks receive an event table and run in registration order on the
//! current (possibly already rewritten) context. Transform and notification
//! callbacks receive the context table as a second argument (scripts that
//! ignore it keep working). Returning `nil`/`false` passes through.
//!
//! `context` exposes `messages`, `system_prompt = { sections, prompt }`, `tools`,
//! and `params`; it accepts a replacement message array or a decision table.
//! `convert_to_llm` receives `messages` and returns replacement model-visible
//! messages for the request only. `before_provider_request` receives `model`,
//! optional `system`, `messages`, `tools`, `params`; it accepts decision tables
//! (`continue`/`deny`/`ask`/`modify`) and legacy `deny`, `model`, `system`,
//! `params`, and `messages` mutations. `after_provider_response` receives the
//! terminal `message` and accepts a replacement message or decision table.
//! `before_tool_call` accepts `{ deny = ... }`, may replace `arguments` and/or
//! `tool_name`, or (with none of those keys) treats the whole returned table as
//! replacement arguments. `after_tool_call` accepts `{ error = "..." }`,
//! `{ content = "...", is_error = bool }`, or a full `ToolResult` JSON table.
//! `on_system_prompt` mutates `sections`.
//!
//! A Lua runtime error, malformed return, or malformed decision in any transform
//! hook is fail-closed: the wrapping hook returns a `LoomError` and records the
//! failure in [`ExtensionSet::take_runtime_errors`]. Notification/lifecycle
//! handlers swallow errors after recording them.
//!
//! # Middleware, commands, providers, and registration
//!
//! `loom.register_middleware{ name?, model_call, tool_call, compaction,
//! system_prompt }` registers interception-transform middleware backed by Lua
//! callbacks; callbacks receive typed tables and return `nil` to pass through or
//! a replacement table. Errors fail closed: model calls yield a single error
//! event without calling `next`, tool calls return an error result, and
//! compaction and system-prompt callbacks return an error.
//! Full onion `next` wrapping is not provided.
//!
//! Command `execute(args, ctx)` receives the raw argument string and a context
//! table with `workspace`, `config_dir`, `append_entry`, the extension UI
//! functions described under [Extension UI](#extension-ui), and `log`;
//! string/nil returns become output (`""` for nil), other values are
//! JSON-serialized. Provider `stream(request, emit)` receives the same request
//! table as model hooks. Calling `emit(event)` pushes each event immediately
//! into the Rust stream; legacy array returns are still accepted. If `emit` was
//! called at least once the returned array is ignored; otherwise the returned
//! array is emitted after the callback returns. `{ type = "error", error =
//! "message" }` is accepted as shorthand for a provider error event.
//! `loom.register_skill`, `loom.register_template`, and `loom.register_subagent`
//! expose skills, prompt templates, and subagent definitions through
//! [`ExtensionSet`]. `loom.register_subagent{ name, description?, prompt?,
//! model?, tools?, disallowed_tools?, permission_mode?, max_turns?,
//! timeout_ms? }` validates the definition before recording it.
//!
//! # Extension UI
//!
//! When the host supplies a `loom_ext::ExtensionUiBroker` through
//! [`ExtensionOptions::with_ui_broker`], tool, command, hook, event, and
//! middleware context tables expose:
//!
//! - `ctx.show_ui(document)` returns a handle table
//! - `ctx.update_ui(handle, document)` and `ctx.close_ui(handle, reason?)`
//! - `ctx.wait_ui(handle)` returns a response table
//! - `ctx.request_ui(document)` is the blocking `show_ui` + `wait_ui` helper
//!
//! Documents follow the `loom_ext::UiDocument` JSON schema as Lua tables
//! (`{ title = "...", body = { { type = "text", text = "..." }, ... } }`);
//! empty Lua tables work as empty lists in document list fields. Responses are
//! `{ action = "submitted" | "cancelled", values = { ... } }`. Calls require the
//! `ui:request` capability and a current generation; missing capability, missing
//! broker, stale generation, invalid document/handle, and broker errors raise
//! Lua runtime errors.
//!
//! The global `loom.ui` table exposes descriptor and resource contracts:
//!
//! - `loom.ui.descriptor(table)` sets a slot descriptor (the host stamps the
//!   owning extension) and `loom.ui.remove_descriptor(id)` removes one
//! - `loom.ui.render_descriptor(table)` sets a structured render descriptor and
//!   `loom.ui.remove_render_descriptor(kind, custom_type)` removes one
//! - `loom.ui.clear_descriptors()` clears all descriptors and render
//!   descriptors owned by the extension
//! - `loom.ui.declare_resource(table)` and `loom.ui.withdraw_resource(uri)`
//!   manage sandboxed `ui://` resources
//!
//! Descriptor calls require `ui:request` and a sink supplied through
//! [`ExtensionOptions::with_ui_descriptor_sink`]; resource calls require
//! `ui:resource` and a broker supporting resource declarations. Missing
//! capability, missing sink or broker, stale generation, invalid payloads, and
//! sink/broker errors raise Lua runtime errors.
//!
//! Lua callbacks run synchronously on the generation actor's current-thread
//! Tokio runtime, so blocking on that runtime from a callback would deadlock.
//! Each UI call instead runs the async context method on a scoped helper OS
//! thread with its own current-thread runtime and joins it. The actor thread
//! stays blocked for the broker call (expected for interactive UI): broker wait
//! timeouts bound the block, and the callback instruction timeout hook cannot
//! interrupt a callback blocked inside a UI call.
//!
//! # Errors
//!
//! Script errors never panic or crash the host. Load and registration errors are
//! stored in [`ExtensionSet::load_errors`] and per-extension metadata, and
//! runtime failures (hook, tool, middleware, command, provider, or notification
//! errors) accumulate until drained by [`ExtensionSet::take_runtime_errors`].

mod actor;
mod bridge;
mod bus;
mod command;
mod convert;
mod decision;
mod event_payload;
mod generation;
mod hook;
mod host;
pub mod isolated;
mod jobs_api;
mod json_api;
mod lifetimes;
mod lua_api;
mod manifest;
mod middleware;
mod nested_tool;
mod preview;
mod provider;
mod reentrant;
mod registrations;
mod runtime;
mod runtime_host;
mod session_api;
mod session_mutation;
mod set;
mod settled;
mod syntax;
mod thread_bridge;
mod tool;
mod tool_meta;
mod ui;

use serde::Serialize;

pub use host::{
    DEFAULT_CALLBACK_TIMEOUT, ExtensionCapabilities, ExtensionHost, ExtensionOptions,
    extension_dirs,
};
pub use isolated::{
    LuaAdapterGeneration, LuaDiscoveryResult, LuaRuntimeAdapter, discover_lua_specs,
    discover_lua_specs_in_dirs,
};
pub use loom_ext::{
    CommandHandler, CommandInfo, EntrySink, EventKind, ExtensionManifest, Generation,
    HostCapabilities, RegisteredCommand, RegisteredSkill, RegisteredTemplate,
    SessionShutdownReason, SessionStartReason,
};
pub use loom_subagent::SubagentDefinition;
pub use runtime_host::LoomScriptHostFactory;
pub use set::{ExtensionSet, ScopedExtensionSet};
pub use syntax::{LuaPackageValidator, validate_lua_file, validate_lua_syntax};

/// Extension API version implemented by this runtime (matches
/// `loom_ext::EXTENSION_API_VERSION`).
pub const EXTENSION_API_VERSION: u32 = loom_ext::EXTENSION_API_VERSION;

/// A contained script error, attributed to a script file or extension callback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionError {
    /// Script path for load errors, or a callback label such as `hook:before_tool_call`.
    pub source: String,
    /// Human-readable error details.
    pub message: String,
}

impl std::fmt::Display for ExtensionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.source, self.message)
    }
}

impl std::error::Error for ExtensionError {}

/// Metadata for a Lua-registered slash-style command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCommandInfo {
    pub name: String,
    pub description: String,
}

/// Loaded extension metadata exposed for `extension/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionInfo {
    /// Unique extension identifier (manifest name, or sanitized file stem for
    /// loose scripts).
    pub id: String,
    pub name: String,
    pub version: String,
    /// Script entry path or manifest path for load errors.
    pub source: String,
    pub api_version: Option<String>,
    /// Effective capability grant tokens.
    pub capabilities: Vec<String>,
    /// Errors recorded while loading this extension.
    pub errors: Vec<ExtensionError>,
}
