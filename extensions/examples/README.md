# Example extension packages

These are non-workspace extension package directories for `loom-script`. Each
directory contains a declarative `manifest.toml` and a Lua 5.4 `main.lua`.
They are not Cargo workspace members.

- `loom-hello` shows a command, a tool with declarative metadata, durable
  extension state (`loom.set_state`), a status UI descriptor, and best-effort
  event bus publish/subscribe. It expects the host to supply an `EntrySink`, a
  `UiDescriptorSink`, and a `BusSink`.
- `loom-codemode` shows composite workflows that call host tools through
  `ctx.execute_tool`. It expects the host to supply a `NestedToolExecutor`;
  nested calls use the host's normal tool policy, permissions, ordering, depth
  and cancellation limits. The package is ordinary Lua orchestration only;
  core embeds no second scripting engine.

Load them as explicit package directories with
`ExtensionOptions::with_package_dirs`, or copy a package directory into a
trusted workspace `.loom/extensions/` directory. See
[`docs/lua-api.md`](../../docs/lua-api.md) for the Lua API reference and
[`docs/testing-fixtures.md`](../../docs/testing-fixtures.md) for test doubles.
