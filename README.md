<p align="center">
  <img src="assets/loomline-logo.svg" alt="loomline" width="128" height="128">
</p>

# loom-harness

[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](LICENSE)

A library-first Rust agent harness framework. `loom-core` provides a pi-style
minimal agent loop and provider-agnostic message, tool, event, hook,
middleware, permission, interaction, and context contracts with no I/O.
Capabilities live in separate crates that depend on `loom-core`, never the
reverse: artifacts and output budgets, compaction, structured output,
subagents, the extension host and package manager, providers, session storage,
MCP, protocol, and the app-server host.

The reference CLI is `loom-coding-agent`, a dogfood coding agent with a REPL,
headless print mode, and `--app-server` mode. `loom-evals` runs offline scripted
scenarios against the loop.

## Repository layout

| Path | What it is |
| --- | --- |
| `crates/loom-core` | Minimal loop and contracts: messages, tools, tool preflight/validation, events, hooks, middleware, permissions, interactions, retry, streaming JSON, toolkit groups, cancellation, toolkit, error taxonomy. No filesystem, network, or storage I/O |
| `crates/loom-layout` | `WorkspaceLayout` pure workspace/config/state path derivation with explicit state directory name (no I/O or environment access) |
| `crates/loom-runtime` | Generic host foundations: explicit session paths/services/config, `RuntimeSession`, extension package/session orchestration with injected `ExtensionHostFactory`, `RuntimeSessionBackend` and `app_server_factory`; no `loom-script` or `loom-coding-agent` dependency |
| `crates/loom-artifacts` | `Artifact`, `BlobStore`, output-budget configuration/middleware, and content-addressed `FileBlobStore` (`<state_dir>/blobs/<sha256>`) |
| `crates/loom-compaction` | `CompactionHandler`, `CompactionMiddleware`, token estimators, and media token estimates |
| `crates/loom-structured` | `run_structured<T>` schema-validation loop (`final_answer` tool plus text fallback, 3 attempts) |
| `crates/loom-subagent` | Bounded `SubagentRuntime`, child session launcher/runner, and subagent contract types |
| `crates/loom-testing` | Offline fixtures: `ScriptedProvider`, `MemorySessionStore`, `MemoryBlobStore`, `MockUiBroker`, and conformance suites |
| `crates/loom-ext` | Extension manifests/jobs/bus/cache/lifecycle/UI descriptors, API version, capability grants, generation registry, host/API/event/context types, `ExtensionHostFactory`/`host_runtime`, generic `extension_session` wiring, `ExtensionValue` registrations |
| `crates/loom-packages` | Package sources (local, git, archive, registry index), lockfile, installer/manager, static inspect, optional `PackageValidator` delegation, capability consent |
| `crates/loom-script` | Lua extension runtime on `loom-ext` (per-generation actor VM), behind the `scripting` cargo feature |
| `crates/loom-ext-rpc` | Optional out-of-process JSON-RPC 2.0 extension host (language/fault isolation, not a sandbox) |
| `crates/loom-acp` | Separate ACP adapter over the app-server client |
| `crates/loom-embed` | Harness-only Rust embedding facade over `loom-runtime` and app-server with injectable services and alternate-app example; no `loom-coding-agent` dependency |
| `crates/loom-policy` | Permission rule engine (command/path globs, first-match), dangerous-command heuristic, `GuardedTool` |
| `crates/loom-protocol` | Wire-only JSON-RPC 2.0 app-server protocol: envelope, LF codec, 34 built-in methods plus custom method registry/capability filtering, error codes, params/results, `SessionEvent`, optional `SessionInfo` plan/metadata |
| `crates/loom-app-server` | App-server host library: method registry and capability negotiation/filtering, dispatch, runtime, snapshots, durable journal, event translation, broker bridge, attachments, command/extension handlers |
| `crates/loom-app-client` | App-server protocol client: typed methods, event stream, cursor, pending interactions, extension UI, attachments |
| `crates/loom-tui` | Generic terminal frontend over the app-server protocol: server-driven commands, pluggable tool renderers by name/namespace with generic fallback, editor, transcript, theme/markdown/diff renderers, modals, async runner; never depends on `loom-coding-agent` |
| `crates/loom-providers` | Anthropic, OpenAI Chat Completions, and OpenAI Responses adapters, SSE, auth/OAuth refresh, catalog refresh, token counters, media capability gating, pricing, `Retry-After` parsing |
| `crates/loom-session` | JSONL session schema v2 store and v1 migration, projection, compaction, media context budget, prompt snapshots, interactions, usage totals, microcompaction, branch summaries |
| `crates/loom-resources` | `SKILL.md` and prompt-template discovery with project trust, template rendering, `SkillTool`, package-bundled resources |
| `crates/loom-mcp` | MCP client: stdio and streamable HTTP transports, OAuth token-store trait, request timeouts, progress, tool adapters |
| `crates/loom-coding-agent` | Reference library and `loom` CLI: runtime/session/config, built-in extension layer, base tools (read/write/edit/bash/glob/grep), MCP wiring, packages, media/compaction/approval, REPL, headless print, `--app-server`, `loom ext` |
| `crates/loom-evals` | Offline scenario runner: scripted model responses, built-in test tools, TOML expectations, `loom-eval` binary |
| `crates/loom-secondary-host` | Offline secondary-host fixture crate: runtime sessions, host seams, fake extension host, goal extension load smoke, manifest boundaries; never depends on `loom-coding-agent` |
| `evals/` | Shipped eval scenarios (text response, tool call, tool error, max turns, exhausted responses) |
| `docs/protocol.md` | User-facing app-server protocol reference |
| `docs/protocol-schema.md` | Published protocol schema and snapshot/replay notes |
| `docs/lua-api.md` | Lua extension API reference |
| `docs/embedding.md` | Rust embedding facade and example alternate application |
| `docs/testing-fixtures.md` | Offline testing fixtures and conformance suite |
| `docs/architecture.md` | Architecture contract set and pitfalls |
| `.agents/notes/` | Durable architecture notes and decisions |
| `tools/` | Agent-note verification, file-size ratchet, and their self-tests |

The workspace uses Rust edition 2024, resolver 3, and version `0.1.0`.

## Quick start

```sh
# Build and test the workspace (all features includes Lua scripting)
cargo build
cargo test --workspace --all-features

# Formatting and lints (same checks as CI)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Interactive coding agent (TUI on a terminal, line REPL otherwise; model provider + API key from config/env)
cargo run -p loom-coding-agent
cargo run -p loom-coding-agent -- --workspace /path/to/project

# Terminal UI with multiple local workspaces in listed order, and remote
# app-server connections launched through the shell over stdio
cargo run -p loom-coding-agent -- --workspace /path/one --workspace /path/two
cargo run -p loom-coding-agent -- --workspace /path/one --connect "ssh host loom --app-server"

# Resume an existing session (first connection when the TUI has several)
cargo run -p loom-coding-agent -- --resume <session-id>

# Headless: one turn, final assistant text on stdout
cargo run -p loom-coding-agent -- -p "Summarize the repository"
cargo run -p loom-coding-agent -- -p "List the failing tests" --output-format json
cargo run -p loom-coding-agent -- -p "/ext list"

# Headless against an existing session, overriding model or permission mode
cargo run -p loom-coding-agent -- -p "Continue" --session <id> --model claude-sonnet-4-5 --permission-mode accept-edits

# JSON-RPC app-server over stdio (see docs/protocol.md)
cargo run -p loom-coding-agent -- --app-server [--workspace DIR]

# Non-TUI modes accept at most one --workspace and no --connect

# Extension packages
cargo run -p loom-coding-agent -- ext list
cargo run -p loom-coding-agent -- ext install <source|name[@version]>
cargo run -p loom-coding-agent -- ext update --project

# Run offline eval scenarios
cargo run -p loom-evals -- evals/
```

Headless `--print`/`-p` runs one turn without interactive prompts. Approvals
fail closed (a tool call requiring approval is denied and returned as a tool
error) unless the permission policy does not ask, for example with
`--permission-mode bypass` or `--permission-mode accept-edits`. Exit code is 0
only when the turn ends with `completed`; a runtime or config error, or any
other end reason, exits 1; invalid CLI usage exits 2. `--output-format text`
(default) writes the final assistant text plus newline; `--output-format json`
writes one translated `session/event` JSON line per event to stdout, with
diagnostics on stderr. A prompt starting with `/` runs the session command
path without calling the model; JSON output is one
`{"type":"command_result","name","output"}` line.

In the REPL, approvals prompt `y/N/a` (`a`/`always` persists an always-allow
rule to the user config), `ask_user` prompts for free-form input, Ctrl-C
cancels the running turn, and EOF denies pending prompts. Slash commands:
`/model [id]`, `/new`, `/sessions`, `/fork <entry-id>`, `/compact`, `/mode
[name]`, `/thinking [level]`, `/cost`, `/plan`, `/mcp [list]`, `/mcp
add|remove|enable|disable|reload ...`, `/ext list|search|install|remove|update
...`, `/init`, `/<name> [args]` (prompt template or skill), `/quit`.

## Configuration

Configuration is layered TOML. The user layer at
`~/.config/loom/config.toml` is overlaid field by field by the project layer at
`<workspace>/.loom/config.toml` (nested maps such as `[providers.*]` and
`[models.*]` merge per entry). `trust_project`, `permission_mode`,
`permissions`, and `packages.registry` are read only from the user layer;
project config cannot grant trust, define permission rules, or set the
registry. Secrets come from environment variables, not config files.

Top-level keys:

| Key | Purpose |
| --- | --- |
| `model`, `provider`, `base_url` | Default model, provider name, and API base URL (env overrides: `LOOM_MODEL`, `LOOM_PROVIDER`, `LOOM_BASE_URL`) |
| `[params]` | `max_tokens`, `temperature`, `thinking` (`{enabled, budget_tokens}`), `response_schema`, `top_p`, `stop`, `tool_choice` (`{type = "auto"|"none"|"required"|"tool", name?}`), `extra` (raw provider fields merged last) |
| `thinking` | Named thinking level `off`, `low`, `medium`, or `high`; overrides `params.thinking` and can be changed with `/thinking` |
| `prompt_cache` | Opt into provider prompt caching when the catalog does not declare it |
| `[models.<id>]` | Per-model overrides: `provider`, `context_window`, `max_output_tokens` |
| `[providers.<name>]` | Named provider backends: `kind` (`anthropic`, `openai`, `openai-compatible`, `openai-responses`), `base_url`, `api_key_env`, `prompt_cache`, and `models` entries (`id`, `context_window`, `max_output_tokens`, `supports_images`, `prompt_caching`, `reasoning`, `supports_tool_call`, `pricing`) |
| `[permissions]` | Ordered `[[permissions.rules]]` entries: `action` (`allow`/`ask`/`deny`), `tool`, optional `command`, `path`, `argument_contains`, `reason` (user layer only) |
| `[retry]` | `max_retries`, `initial_backoff_ms`, `max_backoff_ms`, `jitter` |
| `[tools]` | `default_timeout_ms`, per-tool `timeouts`, `active_groups` (subset of `files`, `search`, `shell`, `planning`; unknown names are a config error) |
| `[media]` | `max_context_images` (default 5), `read_max_image_bytes` (default 5 MiB) |
| `[subagent]` | `max_concurrent` (default 4), `max_turns` (default 20) |
| `[compaction]` | `reserve_ratio` (default 0.2), `keep_turns` (default 2) |
| `[packages]` | `registry` — HTTP(S) registry index URL or `file://`/`local:`/plain path index (user layer only) |
| `[ui]` | Terminal UI preferences: `theme` (`auto`/`dark`/`light`) and `mode` (`fullscreen`/`inline`/`auto`) (user layer only) |
| `[ui.notifications]` | Terminal notifications: `mode` (`auto`/`off`), `condition` (`unfocused`/`always`), `method` (`auto`/`osc777`/`osc9`/`bel`), `passthrough` (`auto`/`on`/`off`) (user layer only) |
| `permission_mode` | Builtin mode `default`, `accept-edits`, `bypass`, or `dont-ask`; omitted resolves to `bypass` |
| `trust_project` | Enables project resources, project MCP servers, and project packages (user layer only) |
| `max_turns` | Caps model/tool turns per agent run (unbounded when omitted) |
| `output_budget_chars` | Tool output budget before full output is stored as an artifact |

Provider API keys are read from environment variables: `ANTHROPIC_API_KEY`
for `anthropic` and `OPENAI_API_KEY` for `openai`, `openai-compatible`, and
`openai-responses`, or the variable named by `api_key_env`. The built-in model
catalog includes Anthropic Claude and OpenAI GPT models with context windows,
modalities, capabilities, and pricing; switching models in the REPL appends a
model-change entry to the session. The provider library also exposes
programmatic API-key/OAuth auth (`ProviderAuth`, `CredentialStore`, OAuth token
refresh), conditional catalog refresh (`ModelCatalog::refresh_from_url` with
ETag/Last-Modified), and token counting (`TokenCounter`,
`HeuristicTokenCounter`, Anthropic `count_tokens`).

`LOOM_CONFIG_DIR` overrides the user resource directory (default
`~/.config/loom`); it locates `AGENTS.md`/`SYSTEM.md`/`APPEND_SYSTEM.md`
fallbacks, `mcp.json`, skills, prompt templates, extensions, installed
packages, the package lockfile, and the MCP OAuth token file. The user
`config.toml` path is always `~/.config/loom/config.toml`.

### MCP servers

MCP servers are configured in JSON, not TOML:

- User: `<user config dir>/mcp.json` (always loaded).
- Project: `<workspace>/.loom/mcp.json` (loaded only when `trust_project` is
  true; same-name entries replace user entries).

The file shape is `{"mcpServers": {"<name>": {...}}}`. Each server entry sets
exactly one of `command` (stdio; optional `args`, `env`) or `url` (streamable
HTTP; optional `headers`), plus an optional `disabled` flag. Tools are exposed
as `mcp__<server>__<tool>` and each server gets a deferred tool group
`mcp:<server>` that `tool_search` activates; servers exposing resources also
get `mcp__<server>__read_resource`. `/mcp` shows connection status and
`/mcp add|remove|enable|disable|reload` edits the user `mcp.json`. OAuth tokens
for HTTP servers are stored in `<user config dir>/mcp-auth.json`.

### Instruction files, skills, and prompt templates

- `AGENTS.md` files are discovered in the user config directory and then in
  workspace ancestors from outermost to innermost; their rendered blocks are
  combined under a 32 KiB cap and injected as the `context` prompt section.
- `SYSTEM.md` (nearest regular file searching workspace ancestors, then the
  user config directory) replaces the default role/guidelines sections of the
  system prompt.
- `APPEND_SYSTEM.md` (same lookup) is appended as `system_append`.
- Instruction files are re-read on every model call so edits apply to a running
  session; symlinks and non-regular files are ignored.
- Skills live in `<user config dir>/skills/<name>/SKILL.md` and prompt templates
  in `<user config dir>/prompts/*.md`. Project copies under
  `<workspace>/.loom/skills` and `<workspace>/.loom/prompts` load only when
  `trust_project` is enabled and override user entries by name. Installed
  packages may bundle skills and prompts declared in their manifest, and
  extensions may register them; precedence is disk < package-bundled <
  extension-registered. A template runs from the REPL as `/<name> [args]` with
  positional `$1`/`${1:-default}` substitution; `/init` asks the model to
  create or update the workspace `AGENTS.md`.

### Extensions and packages

Runtime extensions are Lua scripts behind the `scripting` cargo feature
(`loom-script` + `loom-ext`). Each generation runs its own actor VM; reload
fingerprints regular files, shuts down the old generation, publishes the new
one, and marks callbacks from stale generations as errors. Scripts are trusted
code that runs with user privileges; capability tokens gate host operations and
record consent and attribution, but they are not a sandbox or OS-level
confinement. Only install trusted extension code. Manifest packages declare
their capabilities:

- Manifest fields: `name`, `version`, optional `api_version` range (`1`),
  `entry` (default `main.lua`), optional `runtime` (default `lua`), `requires`,
  `sha256`, `description`, `skills`, `prompts`.
- Capability tokens: `session:read`, `session:write`, `state:write`,
  `turn:request`, `model:call`, `event:subscribe`, `event:publish`,
  `session:control`, `tool:register`, `tool:execute`, `command:register`,
  `provider:register`, `hook:register`, `middleware:register`,
  `resource:register`, `skill:register`, `template:register`,
  `subagent:register`, `cache:read`, `cache:write`, `ui:request`,
  `ui:resource`, plus host compatibility tokens (`mode:*`, `skill:*`,
  `feature:*`, `tool:*`).
- Extension directories: `<config dir>/extensions` then
  `<workspace>/.loom/extensions` (sorted, symlinks rejected) plus installed
  package directories. Loose top-level `*.lua` files are user-trusted with all
  host capabilities.
- The Lua `loom` table registers tools, commands, providers, skills, templates,
  and middleware, and `loom.on` subscribes to hooks and notifications;
  extension hooks cover input, tool, context, system-prompt, model selection,
  provider headers, resource discovery, request context, and provider
  request/response transforms plus session-mutation vetoes and lifecycle
  notifications. Transform and middleware errors fail closed; notification and
  lifecycle errors are recorded and swallowed.
- Extension custom UI: Lua tool, command, hook, event, and middleware contexts
  expose `show_ui`, `update_ui`, `close_ui`, `wait_ui`, and `request_ui` when
  the host installs a UI broker (the coding agent's app-server path uses the
  protocol extension UI broker); calls require `ui:request`, and sessions
  without a broker fail immediately.
- The coding agent's built-in capabilities (plan mode, delegation,
  `tool_search`, MCP wiring, compaction middleware) are exposed as built-in
  extensions (`builtin:*`); a same-name Lua/package registration replaces a
  replaceable built-in tool, command, hook, or provider, while non-replaceable
  entries (for example `respond_to_coordinator` and built-in UI) reject
  external replacement. The base agent tools are read/write/edit/bash/glob/grep.

Packages are installed copies of extensions (with optional bundled skills and
prompts):

- User packages live in `<config dir>/packages/<name>/<version>`, project
  packages in `<workspace>/.loom/packages/<name>/<version>` (usable only with
  `trust_project`). Each scope has a deterministic `packages.lock`.
- Sources are local directories, git repositories, sha256-verified `.tar.gz`
  archives, or a static JSON registry index (`[packages].registry`).
- Fresh installs auto-grant declared capabilities after host validation;
  updates or reinstalls that add capabilities fail closed unless you approve
  exactly the added tokens (`/ext` prompts interactively; the CLI requires
  `--approve-added-capabilities <tok,...>` with the exact list). Package
  management never changes permission rules. Consent, static validation, and
  provenance metadata record trust decisions; they are not a sandbox or
  confinement boundary, and packages execute trusted code when loaded.
- REPL: `/ext list|search|install|remove|update ... [--project]`. CLI:
  `loom ext list|search|install|remove|update ... [--project] [--workspace
  DIR] [--approve-added-capabilities <tok,...>]`.

### Workspace state

The coding agent stores state under the workspace: sessions in
`.loom/sessions/<id>.jsonl` (JSONL schema v2) and the opt-in durable journal in
`.loom/sessions/journal/`, content-addressed blobs for attachments and tool
artifacts in `.loom/blobs/<sha256>`, plan files in `.loom/plans/`, optional
subagent git worktrees in `.loom/worktrees/`, and project packages/lockfile in
`.loom/packages/` and `.loom/packages.lock`.

## Protocol and architecture docs

- [App-server protocol reference](docs/protocol.md) — transport, framing,
  handshake, the 34 built-in request methods plus custom method
  registration/capability negotiation, events, interactions, attachments,
  durable journal, and limits.
- [Protocol schema](docs/protocol-schema.md), [Lua extension API](docs/lua-api.md),
  [Rust embedding](docs/embedding.md), [testing fixtures](docs/testing-fixtures.md),
  and [architecture](docs/architecture.md).
- [Minimal core redesign](.agents/notes/implemented/architecture/2026-12-16-minimal-core-redesign.md)
  — core boundary, capability crate split, Lua actor runtime, packages and
  consent, context pipeline, tool preflight, and protocol extensions.
- [loom-harness v2 architecture](.agents/notes/implemented/architecture/2026-12-16-loom-harness-v2.md)
  — foundational contracts and crate responsibilities.
- Subsystem notes:
  [Session v2 schema](.agents/notes/implemented/architecture/2026-12-16-session-v2-schema.md),
  [Compaction and tool context](.agents/notes/implemented/architecture/2026-12-16-compaction-and-tool-context.md),
  [Permission model](.agents/notes/implemented/architecture/2026-12-16-permission-model.md),
  [JSON-RPC app-server protocol](.agents/notes/implemented/architecture/2026-12-16-app-server-protocol.md),
  [Error taxonomy and retry](.agents/notes/implemented/architecture/2026-12-16-error-taxonomy-and-retry.md),
  [Multimodal media contract](.agents/notes/implemented/architecture/2026-12-16-multimodal-media-contract.md),
  [MCP client](.agents/notes/implemented/feature/2026-12-16-mcp-client.md),
  [Lua extension v2](.agents/notes/implemented/architecture/2026-12-16-lua-extension-v2.md),
  and the
  [harness completion note](.agents/notes/implemented/architecture/2026-12-16-harness-completion.md)
  covering permission rules, user input, context files, MCP wiring, model
  configuration, structured output, subagent delegation, headless mode, eval
  scenarios, and tracing.
