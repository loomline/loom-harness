# Agent Note: MCP client

Status: implemented

## Problem

Downstream agents need tools served by external Model Context Protocol servers
without putting transport, HTTP, and OAuth concerns into `loom-core`. v1
deferred MCP registration entirely. The v2 architecture adds a standalone MCP
client crate covering the mainstream local and remote transports. This note is
a subsystem record of the
[loom-harness v2 architecture](../architecture/2026-12-16-loom-harness-v2.md).

## Decision

`crates/loom-mcp` ships an independent MCP client (no dependency from
`loom-core`, `loom-session`, or `loom-coding-agent`).

### Configuration loader

`loom-mcp::config` owns the host-parameterized JSON server loader:
`load_mcp_file` parses and validates one file, and `load_mcp_config(user_path,
project_path, project_trusted)` merges explicit host-chosen paths; it never
derives `<config_dir>` or workspace `.loom` paths itself. A missing file yields
no entries, malformed files, invalid entries, and sanitized namespace
collisions fail closed, and project entries are neither parsed nor validated
unless `project_trusted` is true.

### Transports and protocol

- Protocol version is `"2025-06-18"`. `McpClient::from_transport` performs the
  `initialize` handshake with client info name `loom-mcp` and the crate
  version, empty capabilities, sends `notifications/initialized`, and parses
  server info (`name` defaults to `"unknown"`, optional `version`).
- `StdioTransport` spawns a child process via tokio with piped stdin/stdout,
  stderr to null, and kill-on-drop. Messages are newline-delimited JSON-RPC;
  requests are serialized with a mutex and ignore notifications or responses
  with other ids.
- `HttpTransport` POSTs JSON-RPC with `Content-Type: application/json`,
  `Accept: application/json, text/event-stream`, and
  `MCP-Protocol-Version: 2025-06-18`. It captures the
  `mcp-session-id` response header and propagates it on subsequent requests,
  supports custom headers, applies OAuth bearer authorization, truncates
  non-success HTTP error bodies to 500 characters, preserves a 401
  `WWW-Authenticate` header under `details.www_authenticate`, and uses a
  120-second request timeout. Reinitialization performs the handshake with
  isolated headers without clearing the shared session/protocol state and
  commits the new session only after success. If the response content type
  contains `text/event-stream`,
  it parses `data:` lines until the blank-line delimiter, skips comments and
  non-matching ids, and returns the matching response; otherwise it parses the
  JSON body. Null-id error responses are delivered as tool errors (stdio fails
  all pending requests; SSE matches the request stream).
- JSON-RPC errors surface as `mcp error {code}: {message}` with optional data
  truncated to 200 characters and classify as a non-retryable tool-kind
  `LoomError` (`ErrorKind::ToolError`, `provider_code` = server code, details
  with code/data). Transport and HTTP failures classify structurally: HTTP
  401/403 auth, 404 not found, 408/429 timeout/rate limit (with
  `retry_after_ms`), other 4xx invalid request, 5xx upstream retryable (HTTP
  status is carried under `details.http_status`); stdio
  pipe/read failures are network retryable, malformed framing is internal.
- Every request is wrapped in a configurable timeout (default
  `DEFAULT_REQUEST_TIMEOUT_MS = 120_000`, `with_request_timeout` on the client
  and `StdioConfig`/`HttpConfig`); a timeout is a retryable timeout-kind
  `LoomError`. `McpToolAdapter::timeout()` exposes the configured duration to
  the agent loop.
- Progress: `Transport::request_with_progress(method, params, Option<ProgressSink>)`
  forwards matching `notifications/progress` messages; `McpToolAdapter`
  attaches a progress token when the `ToolContext` has an update sender and
  emits `{"kind": "progress", "data": params}` updates as
  `AgentEvent::ToolExecutionUpdate`.
- `HttpConfig { url, oauth, headers }` supports `with_oauth` and
  `with_header`; `StdioConfig { command, args, env }` supports `env`.

### OAuth token store

`OAuthTokenStore` is an async trait (`load`, `save`, `clear`, optional checked
endpoint-bound variants) keyed by server name; the crate ships
`MemoryOAuthTokenStore` and `JsonFileOAuthTokenStore`, and hosts can inject
their own store through `McpConfig`/client construction. `JsonFileOAuthTokenStore`
persists tokens with endpoint bindings and treats only a missing file as no
token; corrupt or unreadable token files fail closed as config errors instead
of looking like an absent token. `OAuthToken` carries access/refresh tokens,
optional expiry, and token type; `OAuthConfig` builds the `Authorization`
header (default scheme `Bearer`, or the token's `token_type`). The browser
authorization flow is deferred.

### Tools and adapters

- `McpClient::list_tools()` calls `tools/list` with cursor pagination and
  guards against repeated or empty cursors. `call_tool(name, arguments)` calls
  `tools/call`, returning `McpCallResult { content: Vec<ContentBlock>,
  is_error }`: text items map to `Text`, image items to `Image` (requiring
  data and MIME type), other items become compact JSON text, and missing or
  null content is an empty list.
- `McpTool { name, description: Option<String>, input_schema }` deserializes
  MCP `inputSchema` (default empty object).
- `McpToolAdapter` implements `Tool` over a client and tool: it exposes a
  configurable name (with optional literal `with_name_prefix`) while calling
  the remote name, maps client errors to `ToolResult::error("mcp tool error:
  ...")`, and declares `ExecutionMode::Sequential` because remote tools may
  mutate server state.
- `adapt_tools(client, tools)` builds adapters; `select_tools(tools, allow)`
  filters by optional allowed names preserving server order.

### Runtime wiring and coding-agent facade

MCP configuration parsing/loading lives in `loom-mcp::config`; connection
management, `/mcp` editing commands, and session lifecycle live in
`loom-runtime::mcp` (`mod.rs`, `config.rs`, `manager.rs`, `connect.rs`,
`commands.rs`); `loom-runtime` sessions accept an optional `McpConfig` (explicit
host paths or injected settings) and OAuth store through `SessionServices`.
`crates/loom-coding-agent/src/mcp/mod.rs` is a thin facade that keeps
coding-agent path helpers and constructor signatures, re-exports config/status
types, and supplies user `<config_dir>/mcp.json` plus trusted project
`<workspace>/.loom/mcp.json` paths with a default config-dir
`FileOAuthTokenStore` wrapper over `JsonFileOAuthTokenStore`:

- Configuration is JSON under `{"mcpServers": { "<name>": { ... } }}`; each entry
  sets exactly one of `command` (stdio; optional `args`, `env`) or `url`
  (streamable HTTP; optional `headers`), plus optional `disabled`. The coding
  agent's user file `<config dir>/mcp.json` always loads; the project file
  `<workspace>/.loom/mcp.json` loads only when `trust_project` is enabled, with
  project entries replacing user entries of the same name. Malformed files,
  missing/duplicate transport fields, and non-object shapes are config errors.
- `McpManager` starts enabled servers concurrently in the background when a
  Tokio runtime is running with a 10-second connect timeout
  (`MCP_CONNECT_TIMEOUT`), otherwise connections run lazily; `ensure_ready` is
  awaited at the start of each turn and connects/refreshes pending servers.
  Each connection attempt is panic-guarded; failures become per-server status
  with the error, and a failed server does not prevent others from connecting.
- Connected tool adapters are exposed as sanitized, 64-character-bounded
  `mcp__<server>__<tool>` names (shortened names get an 8-hex sha256 suffix and
  sanitized collisions are deterministically disambiguated; server namespace
  collisions are config errors); every server also contributes a deferred tool
  group `mcp:<server>` (`default_active = false`) that `tool_search` activates.
  Tool updates progress through the existing `McpToolAdapter` path. Text-like
  resource blobs are base64-decoded to text.
- Servers that list resources get a synthetic sequential tool
  `mcp__<server>__read_resource { uri }` whose description previews up to 20
  resources (URI 200 chars, name 100, description 160) under a 4000-character
  cap; a server rejecting `resources/list` simply has no resource tool.
- `FileOAuthTokenStore` wraps `JsonFileOAuthTokenStore` at
  `<config dir>/mcp-auth.json` and is passed to every HTTP server config, so
  tokens persist across processes; `save` preserves an existing endpoint
  binding while legacy unbound entries stay hidden from endpoint lookups, and
  corrupt or unreadable token files fail closed as config errors. Browser OAuth
  remains out of scope.
- `/mcp` commands: `/mcp [list]` shows per-server connection state (disabled,
  connecting, connected with tool/resource counts and optional last error,
  failed with error); `/mcp add <name> <json>` adds or replaces a user server;
  `/mcp remove <name>` removes a user entry (reporting when it exists only in
  project config); `/mcp disable|enable <name>` toggles `disabled` in the user
  file (copying a project entry as fallback when needed); `/mcp reload` reloads
  both layers. User-file edits re-serialize `mcp.json` through a temp file and
  rename, and session tool lists/groups are rebuilt when server state changes.
  The [minimal core redesign](../architecture/2026-12-16-minimal-core-redesign.md)
  registers the `mcp` built-in metadata in the coding agent, while
  `loom-runtime`'s `RuntimeSession` owns the MCP lifecycle and `/mcp` command
  handler.

### Not included

No legacy SSE transport, no connection-pool tuning, and no MCP marketplace.
The `loom-mcp` crate itself stays app-agnostic; configuration parsing/loading
and OAuth stores live in `loom-mcp`, while MCP session lifecycle and `/mcp`
commands live in `loom-runtime::mcp`, with the coding agent keeping a thin
facade and built-in metadata. The crate has its own HTTP/tokio dependencies so
`loom-core` stays light.

## Verification

- `crates/loom-mcp/tests/client_mock.rs` covers initialize, tool listing
  pagination, calls, and error mapping against a mock transport.
- `config.rs` covers explicit-path loading, trust gating, merge rules, and
  fail-closed parse/validation errors; `oauth_store.rs` covers endpoint-bound
  persistence and fail-closed corrupt token files.
- `http_transport.rs` (wiremock) covers session-id propagation, SSE response
  parsing, OAuth headers, and HTTP error handling.
- `stdio_transport.rs` covers newline-delimited JSON-RPC over a child process.
- `tool_adapter.rs` covers naming, schema mapping, result conversion, tool
  filtering, and sequential execution metadata. All tests are offline.
- Runtime: `crates/loom-runtime/tests/mcp_config.rs`, `mcp_manager.rs`,
  `mcp_commands.rs`, `mcp_oauth.rs`, and `mcp_session.rs` cover user/project
  config loading, trust and override rules, `/mcp` editing commands, connection
  lifecycle, deferred groups, resource tools, and session rebuild behavior.
  Coding-agent integration tests in
  `crates/loom-coding-agent/tests/mcp_config.rs`, `mcp_manager.rs`, and
  `mcp_session.rs` cover the facade. All tests are offline.

## Alternatives considered

**Support legacy HTTP+SSE MCP transports as well.** Rejected: streamable HTTP
plus stdio covers current local and remote mainstream cases without
compatibility baggage; legacy SSE stays out.

**Only stdio transport.** Rejected: remote MCP servers and hosted tool
providers need streamable HTTP with session ids and OAuth; supporting both
from the start avoids a second client design later.

**Put MCP types and transport in `loom-core`.** Rejected: MCP brings HTTP,
process, and auth dependencies; keeping it in a separate crate preserves the
I/O-free core and lets apps opt in.

**Choose a credential storage backend inside the crate.** Rejected: secret
persistence is app-specific; the trait lets hosts plug keychains, files, or
in-memory stores while the client only builds the header. The crate ships
`MemoryOAuthTokenStore` and `JsonFileOAuthTokenStore` as reusable
implementations, and the coding-agent/runtime `FileOAuthTokenStore` wraps the
file store at `<config dir>/mcp-auth.json`.

**Let the project `.loom/mcp.json` load without trust.** Rejected: MCP server
entries can spawn local commands or contact arbitrary URLs; project servers
therefore load only when the user-layer `trust_project` flag is enabled, while
same-name project entries override user entries once trusted.

## Consequences

- Apps get a reusable MCP client and tool adapters without changing core
  contracts; remote tools enter an agent through the same object-safe `Tool`
  surface as built-ins.
- Adapters are sequential by default, trading parallel tool throughput for
  safety against remote state mutation; callers can classify individual tools
  later if needed.
- The client does not manage server lifecycle beyond stdio child kill-on-drop
  or refresh OAuth tokens automatically; those remain host responsibilities.
  `loom-runtime`'s `McpManager` owns background connection, notification-driven
  refreshes, and `/mcp` reloads, while browser OAuth remains out of scope.
- Coding-agent MCP servers stay deferred tool groups until `tool_search`
  activates them, keeping large server tool lists out of the prompt by default.
- Token persistence, browser OAuth, connection pooling, and any MCP marketplace
  UX stay deferred.
