# Embedding the loom coding agent in Rust

Hosts can drive loom from Rust in two independent ways:

- **Rust embedding facade**: `loom-embed` composes the harness crates and the
  `loom-coding-agent` runtime behind `EmbeddingBuilder`, producing an
  `EmbeddedSession` or a runnable app-server. It re-exports composition helpers
  and shared contracts without taking ownership of them or hiding crate
  boundaries; `loom-core` stays pure and has no dependency on this crate.
- **App-server wire protocol**: `loom-protocol` (wire-only), `loom-app-server`
  (host runtime), and `loom-app-client` (typed client) remain the
  language-independent contract for non-Rust clients and alternate frontends.
  See [App-server protocol](protocol.md).

ACP adapters and the out-of-process JSON-RPC extension host are separate crates
(`loom-acp` and `loom-ext-rpc`); they are not part of `loom-embed`.
`loom-coding-agent` runtime APIs are usable without its frontend modules (TUI,
line REPL, headless, renderer), as the alternate application example shows.

## Trust boundary

Embedding a session does not create a security boundary for extensions.
In-process Lua extensions are trusted code that runs with the host process's
privileges; capability tokens gate host operations and record consent and
attribution, but they are not a sandbox or OS-level confinement. Only load
trusted extension code. `loom-ext-rpc` provides language and fault isolation in
a same-user subprocess rather than a security sandbox; ACP is an adapter
boundary, not a sandbox. Isolate untrusted code at the OS or container level in
the embedding host. See [Lua extension API](lua-api.md) and
[`loom-ext-rpc`](../crates/loom-ext-rpc/README.md).

## Building a session

```rust
use std::sync::Arc;
use loom_embed::{EmbeddingBuilder, SessionEventSink};

let mut session = EmbeddingBuilder::new(&workspace)
    .with_config_dir(&config_dir)
    .with_provider(provider)
    .with_session_store(session_store)
    .with_blob_store(blob_store)
    .with_event_sink(Arc::new(MyEventSink))
    .build_session()?;

let reason = session.run_prompt("summarize the workspace").await?;
```

`resume_session(session_id)` resumes through the same injectables.
`session()` / `into_session()` expose the underlying
`loom_coding_agent::CodingSession`; `session_store()`, `blob_store()`,
`clock()`, `resources()`, `model_catalog()`, `switch_model()`, and `services()`
expose the resolved runtime state. `Embedding::builder(workspace)` is an alias
for `EmbeddingBuilder::new(workspace)`.

## Injectables

Every service is optional; unset services resolve the coding-agent defaults.

| Builder method | Injectable contract | Default when unset |
| --- | --- | --- |
| `with_config(Config)` | Full layered config value | Loaded from workspace + user config |
| `with_config_dir(Path)` | User config/resource/package/MCP/extension root; also routes config loading | `LOOM_CONFIG_DIR` or `$HOME/.config/loom` |
| `with_provider(Arc<dyn ModelProvider>)` | Model provider | Coding-agent config/env provider selection |
| `with_model_catalog(ModelCatalog)` | Base model catalog | `ModelCatalog::builtin()` |
| `with_resource_loader(Arc<dyn ResourceLoader>)` | Base resource source | `DefaultResourceLoader` (disk discovery) |
| `with_session_store(Arc<dyn SessionStore>)` | Session persistence and app-server fallback store | `FileSessionStore` under `<workspace>/.loom/sessions` |
| `with_blob_store(Arc<dyn BlobStore>)` | Artifact/blob storage and app-server blob store | `FileBlobStore` under `<workspace>/.loom/blobs` |
| `with_summarizer(Arc<dyn Summarizer>)` | Compaction/branch summarizer | Provider-backed summarizer |
| `with_api_key_store(Arc<dyn ApiKeyStore>)` | Provider credentials and model/provider env lookup | `EnvApiKeyStore` reading process env |
| `with_mcp_oauth_store(Arc<dyn OAuthTokenStore>)` | MCP OAuth token storage | File-backed MCP token store |
| `with_clock(Arc<dyn Clock>)` | Wall-clock timestamps | `SystemClock` |
| `with_event_sink(Arc<dyn SessionEventSink>)` | Turn event observer | None (caller callback only) |
| `with_extension_host(ExtensionHostOption)` | Session extension host choice: `Default`, `Disabled`, or `Custom(Arc<dyn ExtensionHostFactory>)` | `Default` (Lua host with `scripting`, otherwise disabled) |
| `with_extension_host_factory(Arc<dyn ExtensionHostFactory>)` | Injects a custom extension host (`ExtensionHostOption::Custom`) | None |
| `without_extensions()` | Disables the extension host, extension tools/hooks/middleware, and bundled goal package | Extensions enabled by default (`[extensions] enabled = false` disables host-wide) |
| `with_ui_broker(Arc<dyn loom_ext::ExtensionUiBroker>)` | Extension UI broker for directly built sessions | None (extension UI calls fail closed) |
| `with_host_ui_broker(Arc<dyn loom_app_server::ExtensionUiBroker>)` | Host/protocol UI broker; wins over `with_ui_broker` | Adapts `with_ui_broker` through serde bridge |
| `with_journal_dir(Path)` | App-server event journal directory | In-memory journal |
| `with_server_info(name, version)` | `initialize` server info | `loom-app-server` defaults |
| `with_workspace_info(WorkspaceInfo)` | `initialize` workspace metadata | Workspace path and basename |
| `with_extension_ui_timeout(Duration)` | App-server UI wait timeout | `DEFAULT_EXTENSION_UI_TIMEOUT` |

Extension hosts implement `loom_ext::ExtensionHostFactory`; the default host is
the Lua host from `loom-script` when the `scripting` feature is enabled and
includes the bundled `loom-goal` package materialized under
`<config_dir>/bundled/loom-goal/<version>/` with symlink rejection, content
verification, atomic replacement, and failure reporting as extension errors.
`without_extensions()` or `with_extension_host(ExtensionHostOption::Disabled)`
keeps the session turn loop working with no extension host loaded;
`with_extension_host_factory` installs a host without changing harness crates
and receives explicit package directories only, not the bundled goal. Config
`[extensions] enabled = false` disables all extension loading, including the
bundled goal and injected hosts.

`with_config_dir` is the isolation switch: when set, config loading, resources,
packages, MCP config, extensions, and `/permissions` style config writes use
that directory instead of consulting `LOOM_CONFIG_DIR` or `$HOME`. Combining it
with an injected `ApiKeyStore`, stores, loader, and clock removes process
environment and real-home access from a hosted session. Omitting it preserves
the CLI defaults.

### Model catalog

`with_model_catalog` replaces the builtin catalog as the base. Config
`[providers.*]` models, `[models.*]` overrides, and virtual models are still
layered on top by the coding-agent config builder, and `switch_model` rebuilds
from the same base plus config updates. `model_list_summaries` and
`EmbeddedSession::model_catalog()` expose the effective catalog.

### Resources

`with_resource_loader` supplies the base `ResourceSet`. Package bundles,
extension resource discovery hooks, and configured filters still apply on top
during session creation, resume, extension reload/preview, package capability
validation, and subagent fingerprinting. `loom_resources::ResourceLoader` has
`load(&loom_layout::WorkspaceLayout, bool) -> ResourceSet`, receiving the
workspace layout and `project_trusted`; `DefaultResourceLoader` calls
`loom_resources::load_resources`.

### Events

`loom_coding_agent::SessionEventSink` (`loom_embed::EventSink` alias) has one
method, `on_event(&AgentEvent)`. A session built with `with_event_sink` invokes
the sink exactly once for every event emitted by `run_turn` and
`run_wake_turn`, after the turn's caller callback. App-server sessions created
by the builder's factory use the same sink. `EmbeddedSession::run_prompt` and
`run_prompt_with_events` are convenience wrappers over `CodingSession::run_turn`.

### Extension UI

Directly built sessions accept an extension-facing broker such as
`loom_testing::MockUiBroker` through `with_ui_broker`; `ExtUiBrokerAdapter`
bridges it to the host-facing `loom_app_server::ExtensionUiBroker` slot. Served
app-server sessions install the protocol broker so UI documents travel to the
connected client over `extension/ui/*`. `with_host_ui_broker` installs a custom
host broker on directly built sessions and takes precedence over
`with_ui_broker`.

## App-server host

`EmbeddingBuilder` also composes the protocol host using the same injectables:

- `server_config() -> ServerConfig` wires the injected blob store, session
  store (or default workspace file store), effective model list source,
  workspace info, journal dir, server info, and UI timeout. Config loading
  errors are deferred to requests; `try_server_config()` surfaces them eagerly.
- `session_factory() -> BackendFactory` delegates to
  `loom_coding_agent::app_server_factory_with_options` with the builder's
  provider override and `SessionOptions`, resolving config per request.
- `serve_app_server(reader, writer)` runs `loom_app_server::serve` over any
  async byte stream.

```rust
let builder = EmbeddingBuilder::new(&workspace)
    .with_config_dir(&config_dir)
    .with_session_store(store)
    .with_blob_store(blobs)
    .with_model_catalog(catalog)
    .with_server_info("my-host", "0.1.0");
builder.serve_app_server(reader, writer).await?;
```

The server runtime, protocol methods, snapshots, journals, and typed client
remain owned by `loom-app-server`, `loom-protocol`, and `loom-app-client`.

## Example alternate application

`crates/loom-embed/examples/alternate_app.rs` is a non-interactive assistant
that reads a prompt from arguments or stdin, creates a session through
`EmbeddingBuilder`, prints streamed text and tool events from an injected
`SessionEventSink`, and exits. It uses harness crates and the facade without
importing `loom-coding-agent::frontend` modules.

```sh
cargo run -p loom-embed --example alternate_app -- \
  --workspace ./workspace --config-dir ./config --offline "hello"
echo "hello from stdin" | cargo run -p loom-embed --example alternate_app -- \
  --workspace ./workspace --config-dir ./config --offline
cargo run -p loom-embed --example alternate_app -- \
  --workspace ./workspace --config-dir ./config "use the configured provider"
```

`--offline` installs a deterministic echo `ModelProvider`; without it the
coding-agent default provider selection resolves credentials and provider
settings from the config directory and environment.

## Tests and fixtures

`loom-embed` tests inject `loom_testing::{ScriptedProvider, MemorySessionStore,
MemoryBlobStore, MockUiBroker}` and `loom-app-client` over in-process duplex
pipes. See [Testing fixtures and conformance suites](testing-fixtures.md) for
the shared doubles.
