# loom-ext-rpc

Optional out-of-process extension host speaking newline-delimited JSON-RPC 2.0
over a child process's stdio. It lets non-Lua extensions reuse the manifest,
capability, config schema, tool metadata, cancellation, and event contracts
from `loom-ext` and `loom-core` without embedding the extension runtime in the
host.

## Security boundary

A child process is **not** a security sandbox. It runs as the same user as the
host process, can read and write anything that user can, and can execute any
command named by the launch configuration. The process boundary only provides:

- language isolation: any runtime that can read and write one JSON object per
  line on stdio can implement an extension;
- fault isolation: a crashing or protocol-violating extension fails its calls
  or generation without crashing the host.

The manifest's declared capability tokens are validated against
`HostCapabilities`, granted through `loom-ext`, and forwarded in `initialize`
for consent and provenance. They are not operating-system confinement, and the
host does not enforce them inside the child. Same-user process separation must
not be presented as privilege separation.

## Host API

`RpcExtensionOptions` carries:

- `manifest`: validated with `ExtensionManifest::validate`,
  `check_api_version(EXTENSION_API_VERSION)`, and
  `check_host_compatibility(HOST_VERSION)`;
- `process`: `RpcProcessConfig { command, args, env, cwd }`, where `env` is
  merged over the inherited environment;
- `extension_id`: optional; must match the id registered in `ExtensionApi`;
- `host_capabilities`: optional explicit `HostCapabilities` used to grant
  manifest requirements with `CapabilityGrant::from_manifest`. When absent,
  `load_rpc_generation` negotiates against `host.host_capabilities()` and
  direct `register_rpc_extension` falls back to standard host capabilities.
  Each granted token must also be present on the `ExtensionApi`;
- `extension_config` and optional `config_schema`: validated with
  `validate_config_schema` and `validate_config` before spawning. Non-empty
  config without a schema fails closed because unknown keys are rejected;
- `workspace`, `scope`, `session_id`: forwarded in `initialize`; workspace
  defaults to the process cwd or the host current directory;
- `request_timeout` (default 30 s) and `startup_timeout` (default 10 s).

Entry points:

- `register_rpc_extension(&mut ExtensionApi, options)` validates options,
  spawns the child, performs the `initialize` handshake, and registers
  advertised tools, commands, and event handlers through capability-checked
  `ExtensionApi` methods. On any failure it shuts down and reaps the child and
  returns a structured `LoomError`.
- `load_rpc_generation(&ExtensionHost, options)` starts a new generation,
  registers one RPC extension (id defaults to the manifest name), and
  publishes it.
- `RpcExtension` holds the process, extension id, generation, parsed
  `InitializeResult`, and registration handles. Dropping it closes stdin, waits
  the shutdown grace, then kills and reaps the child. `shutdown()` is explicit
  and idempotent; `process()` exposes a shared `RpcProcess` handle.
- `RpcProcess::spawn(config, limits)` is the lower-level transport handle for
  custom hosts (`request`, `notify`, `shutdown`, `pid`, `exit_status`).
  `RpcLimits` sets `max_message_bytes` (default 1 MiB) and `shutdown_grace`
  (default 1 s, measured after stdin is closed).

All adapter callbacks check `ExtensionContext::ensure_current`; callbacks from
a replaced generation fail with `stale extension generation`.

## Wire protocol

Transport is one JSON object per line on child stdin/stdout. The host uses its
own minimal JSON-RPC 2.0 envelope parser and does not depend on
`loom-protocol`. Envelopes must have `jsonrpc: "2.0"`; malformed JSON, invalid
envelopes, wrong response ids, and oversized messages are fatal protocol
errors that fail all pending calls and close the connection. Request ids may be
numbers or strings; numeric string ids match the equivalent number for
responses.

Host to extension:

- Request `initialize` with params:
  `protocol_version: 1`, `api_version`, `extension_id`, `generation` (u64),
  `capabilities` (the manifest's granted tokens), `config`, `workspace`,
  optional `session_id`, optional `scope`. The extension replies with
  `{ tools, commands, hooks, events, protocol_version?, api_version? }`.
  Non-empty `hooks` and unknown event kinds are rejected; tool and command
  descriptors are validated. When a tool `read_only` is set without explicit
  `annotations`, the host derives `annotations.read_only_hint` from
  `read_only`. Absent version fields accept the requested versions; a present
  version must match the host's `RPC_PROTOCOL_VERSION` /
  `EXTENSION_API_VERSION`.
- Request `tool/call` with
  `{ call_id, tool_name, arguments, deadline_ms? }` and result:
  `{ content: string | ContentBlock[] | null, is_error, error?,
  structured_output?, cancelled? }`. `cancelled: true` or a JSON-RPC error
  mapped to cancellation yields a cancelled `ToolResult`.
- Request `command/call` with `{ command, args, call_id? }` and result
  `{ output? }`. Commands use `ExtensionContext::cancel_token()` (falling back
  to an active tool call's token) and send `$/cancel` with the command call id
  when the caller cancels or times out.
- Notification `$/cancel` with `{ call_id }`.
- Notification `event` with `{ kind, event }`, where `event` is a tagged
  `loom_ext::ExtensionEvent` and `kind` is its snake-case event name.

Extension to host:

- Notification (or request answered with `null`) `progress` with
  `{ call_id, update }`; updates route to the matching tool call's
  `ToolUpdateSender` while it is registered.
- Notifications or requests `log` and `notify`; they are accepted and logged
  at debug level.
- Unknown requests receive a JSON-RPC error with code `-32601` and the
  original id; unknown notifications are ignored.

Error mapping:

- child JSON-RPC error code `-32800`, message `cancelled`/`canceled`, or data
  `{ cancelled: true }` becomes `ErrorKind::Cancelled`;
- other JSON-RPC error responses become `ErrorKind::Upstream` with
  `ErrorPhase::Protocol`;
- request timeouts become `ErrorKind::Timeout` and send the supplied cancel
  notification before returning;
- host cancellation returns promptly as `ErrorKind::Cancelled`, sends
  `$/cancel`, and ignores a late response for the abandoned request id;
  dropping a pending request future removes its pending entry, upgrades it to
  an abandoned id, and sends any supplied cancel notification. The abandoned
  id set is bounded and evicts the oldest ids;
- malformed frames, invalid envelopes, wrong ids, and oversized messages are
  `ErrorKind::Upstream` with `ErrorPhase::Protocol` and fail the connection
  closed;
- child exit or a broken pipe is `ErrorKind::Upstream` with
  `ErrorPhase::Transport` and the message starts with `extension process
  exited`; pending and subsequent calls fail closed with no restart;
- invalid child tool results or content become `ErrorKind::ToolError`;
- manifest, spawn, capability-requirement, and config failures use
  `ErrorKind::Config`; missing capability permission failures use
  `ErrorKind::Permission`.

## Fixture binary

`loom-rpc-fixture` is a test binary using only `std` and `serde_json`. It
advertises tools `echo`, `sleep`, `fail`, `crash`, and commands `ping`, `info`,
`capabilities`, `events`, `cancels`, plus event subscriptions. Options (CLI
flags or `LOOM_RPC_FIXTURE_*` environment variables):

- `--init-mode normal|fail|exit|hang|malformed|wrong-id|invalid-result|unknown-event|hooks|invalid-tool|read-only-tool|command-sleep|protocol-mismatch|api-mismatch`
- `--tool-mode normal|malformed|wrong-id|hang|exit`
- `--ignore-shutdown`: ignores stdin EOF so shutdown grace and kill are tested
- `--stdin-stall-ms N`: sleeps N ms before reading stdin
- `--shutdown-delay-ms N`: sleeps N ms after stdin EOF before exiting
- `--pid-file PATH`: writes the child pid before handling input

Integration tests under `tests/` drive this binary through
`CARGO_BIN_EXE_loom-rpc-fixture` and cover handshake registration metadata,
success/error/structured/progress results, concurrent calls and progress
routing, cancellation, timeouts, crashes and reaping, malformed protocol
responses, startup failures, config and capability denial, events, stale
generations, and Drop cleanup. In-memory duplex tests in
`src/connection_tests.rs` cover the connection layer independently of process
spawning.

```sh
cargo test -p loom-ext-rpc --all-targets --all-features
cargo clippy -p loom-ext-rpc --all-targets --all-features -- -D warnings
```

## Current limits

- Hook descriptors are reserved and rejected; tools, commands, and event
  handlers are supported.
- There is no automatic restart after a child exits.
- The transport is stdio only; sockets or remote transports are out of scope.
- Capability tokens are consent/provenance metadata, not OS enforcement.
