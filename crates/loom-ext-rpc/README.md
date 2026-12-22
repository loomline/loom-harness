# loom-ext-rpc

Optional out-of-process extension host speaking newline-delimited JSON-RPC 2.0
over a child process's stdio. It implements `loom_ext::abi::RuntimeAdapter` as
`RpcRuntimeAdapter`, letting non-Lua extensions reuse the manifest, capability
negotiation, config schema, tool metadata, cancellation, hook, middleware, bus,
and host-service contracts from `loom-ext::abi` and `loom-core` without
embedding the extension runtime in the host.

## Security boundary

A child process is **not** a security sandbox. It runs as the same user as the
host process, can read and write anything that user can, and can execute any
command named by the launch configuration. The process boundary only provides:

- language isolation: any runtime that can read and write one JSON object per
  line on stdio can implement an extension;
- fault isolation: a crashing or protocol-violating extension fails its calls
  or generation without crashing the host.

Declared manifest capability tokens are validated against explicit host
capabilities, optional user consent, and RPC-supported capabilities, then
forwarded in `initialize` for consent and provenance. They are not
operating-system confinement, and the host does not enforce them inside the
child. Same-user process separation must not be presented as privilege
separation.

## Host API

`RpcRuntimeAdapter` implements `loom_ext::abi::RuntimeAdapter` with
`runtime_kind() == "rpc"` (`RPC_RUNTIME_KIND`). Builders:

- `RpcRuntimeAdapter::new()`
- `with_default_scope(AbiExecutionScope)`
- `with_workspace(impl Into<PathBuf>)`

Each `ExtensionLoadSpec` supplies `manifest.runtime_config`, parsed into
`RpcLaunchSpec`:

- `command`: non-empty array whose first element is the executable;
- `args`: additional arguments appended after `command[1..]`;
- `env`: merged over the inherited environment;
- `cwd`: optional working directory (resolved relative to `spec.root_dir`);
- `limits`: `RpcLimitsConfig` (`max_message_bytes` default 1 MiB,
  `request_timeout_ms` default 30 s, `startup_timeout_ms` default 10 s,
  `shutdown_grace_ms` default 1 s, `max_stderr_line_bytes` default 64 KiB).

Before spawning, `validate_and_negotiate`:

- validates `spec.manifest` and checks `api_version == ABI_API_VERSION`;
- validates `manifest.config_schema` and `spec.config` via
  `loom_ext::abi::{validate_config_schema, validate_config}` (non-empty config
  without a schema fails closed);
- rejects unknown/invalid capability tokens, `UNSUPPORTED_RPC_CAPABILITIES`
  (`provider:register`), missing host capabilities, and unconsented required
  capabilities; `optional_requires` are included only when valid, supported,
  granted, and consented.

`preview()` spawns each extension with `preview: true` and a deny-all
`HostServiceRouter`, validates declarations, shuts down every child, and
returns `AdapterPreview`. `load_generation()` returns an
`RpcAdapterGeneration` implementing `AdapterGeneration` (tools, commands,
hooks, middlewares, custom slots, namespaced RPC methods, lifecycle/bus
delivery, and graceful process-group shutdown).

## Wire protocol

Transport is one JSON object per line on child stdin/stdout. Envelopes must
have `jsonrpc: "2.0"`; malformed JSON, invalid envelopes, and oversized
messages are fatal protocol errors that fail all pending calls and close the
connection. Unknown or evicted response ids are logged and ignored so late
responses do not tear down a healthy bidirectional connection.

Host to extension:

- Request `initialize` (`AbiInitializeParams`):
  `protocol_version`, `api_version`, `extension_id`, `generation`,
  `capabilities`, `config`, `workspace`, `scope`, `preview`.
  Reply (`AbiInitializeResult`): `tools`, `commands`, `events`, `hooks`,
  `middlewares`, `bus_topics`, `custom_slots`, `rpc_methods`, optional
  `protocol_version`, optional `api_version`.
  Tool descriptors validate name, object parameters schema, non-zero
  `timeout_ms`, namespace syntax, and `read_only` /
  `annotations.read_only_hint` consistency (deriving `read_only_hint` from
  `read_only` when `annotations` is omitted). Capability checks require
  `tool:register`, `command:register`, `hook:register`, `middleware:register`,
  and `event:subscribe` when those declarations are non-empty.
- Request `tool/call` (`AbiToolCallParams`):
  `{ call_id, name, args, deadline_ms?, scope }`, returning `ToolCallResult`
  (`{ content, is_error, error?, structured_output?, cancelled? }`).
- Request `command/call` (`AbiCommandCallParams`):
  `{ call_id, command, args, scope }`, returning `CommandCallResult`
  (`{ output? }`).
- Request `hook/call` (`HookCallParams`) for `SUPPORTED_RPC_HOOKS`.
- Request `middleware/model_call` (`MiddlewareModelCallParams`) for request and
  optional response wrapping.
- Request `rpc/call` for declared namespaced methods (`ext/<id>/<method>`).
- Notification `$/cancel` (`{ call_id }`) on a prioritized writer lane.
- Notification `lifecycle/notify` (`{ event, scope }`).
- Notification `bus/deliver` (`BusEnvelope`) for matching `bus_topics`.
- Notification `shutdown` (`{ reason: "host_shutdown" }`).

Extension to host:

- Request `service/invoke` (`ServiceInvokeParams`): routed through
  `HostServiceRouter` using the host's authoritative identity, generation, and
  scope (ignoring any plugin-supplied `extension_id`, `generation`, or `scope`).
- Notification or request `tool/progress` / `progress` (`ProgressParams`).
- Notifications or requests `log` and `notify` (logged at debug level).

## Lifecycle and teardown

- Each child is placed in its own OS process group (`setpgid(0, 0)` on Unix).
- `AdapterGeneration::shutdown(grace)` sends `shutdown`, closes stdin, waits
  up to `grace` for exit, then escalates to `SIGTERM` and `SIGKILL` against
  the process group so orphaned grandchildren holding inherited stdio FDs
  cannot hang teardown.
- Dropping `RpcAdapterGeneration` without awaiting `shutdown()` kills the
  process group as a synchronous backstop if the child has not exited.
- There is no automatic restart after a child exits.

## Verification

```sh
cargo test -p loom-ext-rpc --all-targets --all-features
cargo clippy -p loom-ext-rpc --all-targets --all-features -- -D warnings
```

`loom-rpc-fixture` (with `--v2`) drives the integration tests under `tests/`:
`abi_adapter.rs`, `handshake_and_tools.rs`, `config_and_events.rs`, and
`lifecycle.rs`.
