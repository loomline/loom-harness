# Embedding the loom harness in Rust

`loom-embed` is a thin Rust composition facade over the harness crates. It
wires `loom-runtime` sessions and the `loom-app-server` host behind
`EmbeddingBuilder` without depending on the reference CLI crate
(`loom-coding-agent`) and without owning any contract. Hosts supply their own
config, hooks, tools, prompts, policy, and UI.

Hosts can drive loom in two independent ways:

- **Rust embedding facade**: `EmbeddingBuilder` produces an `EmbeddedSession`
  or a runnable app-server over HTTP-independent async byte streams.
- **App-server wire protocol**: `loom-protocol` (wire-only),
  `loom-app-server` (host runtime), and `loom-app-client` (typed client) remain
  the language-independent contract for non-Rust clients and alternate
  frontends. See [App-server protocol](protocol.md).

ACP adapters and the out-of-process JSON-RPC extension host are separate crates
(`loom-acp` and `loom-ext-rpc`); they are not part of `loom-embed`. The
reference CLI is built on the same harness crates and is not required by
embedders.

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

## Cargo features

Both `loom-runtime` and `loom-embed` expose granular feature flags:

- `default = ["extensions", "packages", "mcp", "app-server"]`
- `extensions`: enables `loom-ext-host` (`CompositeExtensionHost` and scoped
  host services).
- `packages`: enables `loom-packages` lockfile-driven package discovery and
  `PackageValidator`.
- `mcp`: enables `loom-mcp` client lifecycle and `with_mcp_*` builder methods.
- `collab`: enables `loom-runtime/collab` and `loom-collab`, unlocking
  `with_collab(board, milestones)` and capability-gated board/artifact ABI
  services (`board:read`, `board:write`, `artifacts:read`, `artifacts:write`,
  `session:handoff`). Single-agent hosts omit `collab` completely.
- `app-server`: enables `loom-app-server`, `RuntimeSessionBackend`,
  `AppServerFactoryBuilder`, UI broker bridging, and `serve_app_server`.
- `scripting` (`loom-embed` only): implies `["extensions", "packages",
  "dep:loom-script"]` and installs `loom_script::LuaRuntimeAdapter` and
  `LuaPackageValidator` as the defaults.

Use `--no-default-features` on either crate for a minimal core-only build
without extensions, packages, MCP, or the app-server host (`loom-embed`
depends on `loom-runtime` with `default-features = false` so feature selection
stays independent).

## Building a session

```rust
use std::sync::Arc;
use loom_embed::{EmbeddingBuilder, RuntimeConfig, RuntimeHooks, SessionEventSink};

let config = RuntimeConfig {
    model: Some("my-model".to_string()),
    provider: Some("openai".to_string()),
    ..RuntimeConfig::default()
};
let mut session = EmbeddingBuilder::new(&workspace)
    .with_config(config)
    .with_state_dir_name(".my-host")
    .with_config_dir(&config_dir)
    .with_provider(provider)
    .with_session_store(session_store)
    .with_blob_store(blob_store)
    .with_hooks(RuntimeHooks::default())
    .with_event_sink(Arc::new(MyEventSink))
    .build_session()?;

let reason = session.run_prompt("summarize the workspace").await?;
```

The host must choose the project state directory name explicitly with
`with_state_dir_name`; there is no facade or harness default such as `.loom`.
When the name is unset or blank, `session_paths`, `build_session`,
`resume_session`, `session_factory`, `server_config`, `try_server_config`, and
`serve_app_server` fail closed with an `ErrorKind::Config` error. The name is
passed through to `loom_runtime::SessionPaths` and `WorkspaceLayout`.

Config TOML loading is host-owned. The builder never reads application config
files or chooses a user config root: parse your own config layers and pass the
result through `with_config(RuntimeConfig)`. `with_config_dir` only supplies an
explicit user root for the workspace layout, resources, packages, MCP config,
and extensions; when unset, user-scope paths are disabled instead of guessing
`$HOME`. If the host wants conventional locations,
`SessionPaths::project_config_path` (`<state_dir>/config.toml`) and
`SessionPaths::user_config_path` (`<config_dir>/config.toml`) expose them, and `RuntimeConfig::merged_with`
merges an overlay field by field while trust, permission mode, and permission
rules always come from the base layer. `loom_runtime::{load_config_file,
load_config_layers, load_layered_toml}` provide host-parameterized TOML parsing
and layer loading (paths, default user layer, trust predicate, and merge closure
stay host-owned).

When no provider/API-key store is injected, credential and model/provider
environment lookup uses `loom-runtime`'s default `EnvApiKeyStore`, which reads
the process environment. Inject `MemoryApiKeyStore` or another `ApiKeyStore`
through `with_api_key_store` when the embedder must avoid process environment
state.

`EmbeddingBuilder::in_memory()` (alias: `Embedding::in_memory()`) constructs a
workspace-less pure in-memory builder that needs neither a workspace root nor
`state_dir_name`. Both `with_session_store` and `with_blob_store` must be
supplied (for example `MemorySessionStore` and `MemoryBlobStore`), resource
discovery defaults to an empty no-op loader, and extensions default to
disabled (calling `with_composite_host` or `with_extension_host` re-enables
them explicitly). `is_in_memory()` reports the builder mode.

`resume_session(session_id)` resumes through the same injectables.
`session()` / `session_mut()` / `into_session()` expose the underlying
`loom_runtime::RuntimeSession`; `session_store()`, `blob_store()`, `clock()`,
`resources()`, `model_catalog()`, `model_infos()`, `switch_model()`, and
`services()` expose resolved runtime state. `Embedding::builder(workspace)` is
an alias for `EmbeddingBuilder::new(workspace)`. `session_mut()` is raw runtime
access and bypasses the embedded run wrappers that drive settled dispatch and
extension control requests.

The default hooks are `RuntimeHooks::default()`: no application prompt text,
tools, policy, or permission rules are embedded. Supply host seams through
`with_hooks` or inject `with_provider`.

## Injectables

Every service is optional except the explicit state directory name; unset
services resolve through `loom-runtime` defaults against the explicit paths.

| Builder method | Injectable contract | Default when unset |
| --- | --- | --- |
| `with_config(RuntimeConfig)` | Full runtime config value | `RuntimeConfig::default()` (requires a configured model) |
| `with_state_dir_name(name)` | Project state directory name under the workspace | Required; no default (path and session APIs return `ErrorKind::Config` when unset or blank) |
| `with_config_dir(Path)` | Explicit user config/resource/package/MCP/extension root used by the workspace layout | None; user-scope paths are disabled instead of guessing `$HOME` |
| `with_hooks(RuntimeHooks)` | Grouped host seams (`tools`, `prompt`, `permissions`, `context`, `lifecycle`, `ui`): tools/groups/base-tools provider, tool policy, prompt parts/assembler, context-file policy, hooks/middleware, permission overlay/broker, command handlers, compaction opt-in/handler, resource filters/policy, env keys, background-input hook, model/config validator, extension load policy, rebuild/session-switch/shutdown hooks, capability tools, summarizer budget | `RuntimeHooks::default()` (empty host seams; automatic session compaction is off) |
| `with_provider(Arc<dyn ModelProvider>)` | Model provider override | Built from `RuntimeConfig` providers and the injected API key store |
| `with_provider_factory(Arc<ProviderFactory>)` | Wire-adapter factory used for provider construction, validation, and default builtin catalog | `ProviderFactory::builtin()` |
| `with_model_catalog(ModelCatalog)` | Base model catalog before `RuntimeConfig` provider models, `models` overrides, and virtual models | `provider_factory.builtin_catalog()` (`ModelCatalog::builtin()` when no custom factory is set) |
| `with_resource_loader(Arc<dyn ResourceLoader>)` | Base resource source | `DefaultResourceLoader` (disk discovery) |
| `with_session_store(Arc<dyn SessionStore>)` | Session persistence and app-server fallback store | `FileSessionStore` under `<workspace>/<state_dir>/sessions` |
| `with_blob_store(Arc<dyn BlobStore>)` | Artifact/blob storage and app-server blob store | `FileBlobStore` under `<workspace>/<state_dir>/blobs` |
| `with_summarizer(Arc<dyn Summarizer>)` | Compaction/branch summarizer | Provider-backed summarizer |
| `with_api_key_store(Arc<dyn ApiKeyStore>)` | Provider credentials and model/provider env lookup | `EnvApiKeyStore` reading the process environment; inject `MemoryApiKeyStore` or another store for isolation |
| `with_mcp_oauth_store(Arc<dyn OAuthTokenStore>)` | MCP OAuth token storage (`mcp` feature) | None |
| `with_mcp_config(McpConfig)` | Host-constructed MCP configuration (`mcp` feature) | None |
| `with_mcp_settings(McpSettings)` | Parsed MCP settings without disk reads (`mcp` feature) | None |
| `with_mcp_config_paths(user, project, trusted)` | Explicit MCP config file paths (`mcp` feature); project path requires `project_trusted` | None |
| `with_clock(Arc<dyn Clock>)` | Wall-clock timestamps | `SystemClock` |
| `with_event_sink(Arc<dyn SessionEventSink>)` | Turn event observer | None (caller callback only) |
| `with_extension_host(ExtensionHostOption)` | Session extension host choice: `Default`, `Disabled`, or `Custom(Box<ExtensionHostSpec>)` | `Default` (isolated Lua adapter with `scripting`, otherwise no default adapter) |
| `with_extension_host_spec(ExtensionHostSpec)` | Injects a custom `loom_runtime::ExtensionHostSpec` (`ExtensionHostOption::Custom`) | None |
| `with_extension_controller(Arc<RuntimeExtensionController>)` | Attaches a prebuilt `loom_runtime::RuntimeExtensionController` (`extensions` feature) | None |
| `with_composite_host(Arc<CompositeExtensionHost>)` | Attaches a microkernel `CompositeExtensionHost` (`extensions` feature); switches `Disabled` back to `Default` | None |
| `with_subagent_runtime(Arc<SubagentRuntime>)` | Injects a host-constructed `loom_subagent::SubagentRuntime` for bounded delegation and permit-yielding nested runs | None (single-agent session with no delegation runtime) |
| `with_collab(Arc<SharedBoardService>, Option<Arc<MilestoneArtifactStore>>)` | Attaches shared board and optional milestone artifact stores (`extensions` + `collab` features) wired into `ScopedServiceRouter` | None (single-agent hosts omit `collab` feature and builder call) |
| `with_extension_features(iter)` / `with_extension_feature(name)` | Host-provided feature names advertised as `feature:<name>` tokens (`scripting` is added automatically when the default Lua factory is used) | Empty |
| `with_custom_permission_modes(iter)` | Host-specific permission mode names accepted alongside `PermissionMode::BUILTIN_MODES` and advertised in `BackendCapabilities` | Empty |
| `with_package_validator(Arc<dyn PackageValidator>)` | Package entry validator override (`packages` feature) | `LuaPackageValidator` with `scripting`, otherwise none |
| `without_extensions()` | Disables the extension host and clears any attached `CompositeExtensionHost` | Extensions follow `ExtensionHostOption::Default`; `RuntimeConfig.extensions_enabled = Some(false)` disables host-wide |
| `with_ui_broker(Arc<dyn loom_ext::abi::UiBrokerBackend>)` | Extension UI broker for directly built sessions (`app-server` feature) | None (extension UI calls fail closed) |
| `with_host_ui_broker(Arc<dyn loom_app_server::ExtensionUiBroker>)` | Host/protocol UI broker (`app-server` feature); wins over `with_ui_broker` | Adapts `with_ui_broker` through a serde bridge |
| `with_journal_dir(Path)` | App-server event journal directory (`app-server` feature) | In-memory journal |
| `with_server_info(name, version)` | `initialize` server info (`app-server` feature) | `loom-app-server` defaults |
| `with_workspace_info(WorkspaceInfo)` | `initialize` workspace metadata | Workspace path and basename |
| `with_extension_ui_timeout(Duration)` | App-server UI wait timeout (`app-server` feature) | `DEFAULT_EXTENSION_UI_TIMEOUT` |
| `with_server_capabilities(BackendCapabilities)` | Overrides `BackendCapabilities` advertised by `initialize` and method gating (`app-server` feature) | Derived from extension state and custom permission modes |
| `with_server_config_hook(ServerConfigHook)` | Post-build hook (`Arc<dyn Fn(ServerConfig) -> ServerConfig + Send + Sync>`) to customize `ServerConfig`, register custom RPC methods, or extend ignored search names (`app-server` feature) | None |

### Compaction

Automatic session compaction is opt-in: `RuntimeHooks::context.session_compaction`
defaults to `false`, so `run_turn` does not install or run the generic
session-backed compaction middleware unless the host enables it. Enable
automatic threshold compaction with
`RuntimeHooks::new().with_session_compaction(true)`, or install a custom
handler with `with_compaction_handler(Arc<dyn CompactionHandler>)` (a custom
handler also turns runtime turn compaction on and takes precedence). Compaction
thresholds and retention can be set in `RuntimeConfig.compaction` and default
from the resolved model's context window. Manual compaction through
`RuntimeSession::compact` / `compact_with_cancel` /
`compact_with_options_and_cancel` is available regardless of the automatic
opt-in. Summarization uses `with_summarizer` when injected, otherwise
`loom_runtime::ProviderSummarizer` over the session provider.

### Single-agent opt-out, subagents, and collaboration

`loom-embed` never forces multi-agent orchestration onto a single-agent host:

- Omit `with_subagent_runtime(...)` to run without a `SubagentRuntime` or any
  delegation tools. Pass a custom runtime to replace defaults, limits, or
  launcher/runner hooks.
- Omit the `collab` Cargo feature (or skip `with_collab(...)`) to leave
  `loom-collab` out of the build and runtime service router. When `collab` and
  `extensions` are both enabled, `with_collab(board, milestones)` registers
  `board` and optional `artifacts` services behind `ScopedServiceRouter` and
  exposes `loom_embed::loom_collab`.
- App-server capabilities reflect what is attached: hosts without collaboration
  stores do not advertise board/artifact RPC support.

### Extension hosts

Extension hosts are composed from `loom_ext::abi::RuntimeAdapter`
implementations inside `loom_ext_host::CompositeExtensionHost` via
`loom_runtime::ExtensionHostSpec`. The facade's `ExtensionHostOption::Default`
installs `loom_script::LuaRuntimeAdapter` and `LuaExtensionSource` when the
`scripting` feature is enabled; without `scripting`, extensions stay enabled
for preloaded or composite hosts without injecting a default adapter. The
runtime builds a `RuntimeExtensionController` wiring standard ABI host
services (`DefaultInputAdmissionService`, `ScopedJobService`,
`ScopedUiService`, `RuntimeSessionLogService`, `RuntimeSessionControlService`,
`RuntimeNestedToolService`, `LazyBusService`, and `FsCacheService` /
`MemoryCacheService`) behind `ScopedServiceRouter`, and merges package and
extension resources. No bundled package or application extension layer is
installed by the facade; embedders place packages or extensions in the
workspace state directory or config directory explicitly.

Package discovery is lockfile-driven per scope: user `<config_dir>/packages`
and, only with project trust, project `<state_dir>/packages`; malformed
lockfiles fail closed for the scope and unlocked or tampered directories are
skipped with diagnostics. Package validation runs through
`SessionOptions.package_validator`: with the `scripting` feature the facade
supplies `loom_script::LuaPackageValidator` by default, and
`with_package_validator` replaces it with any host-supplied
`loom_packages::PackageValidator` (without `scripting` the default is none).
The runtime still enforces structural checks and refuses unknown runtimes
before consulting the validator.

`without_extensions()` or `with_extension_host(ExtensionHostOption::Disabled)`
disables extensions on `SessionOptions` and keeps turns working with no
extension host loaded. `RuntimeConfig.extensions_enabled = Some(false)`
disables all extension loading, including injected and preloaded hosts;
disabled sessions construct and call no host or provider. Preloaded hosts
supplied through `SessionOptions::with_extension_host` /
`SessionOptions::with_extension_host_spec` follow the same disable switch,
package discovery, reload/resource merge, and session switch/ephemeral reset
paths as factory hosts. Persistent grant store, custom permission modes,
context report observer, response observer, extension features, and the
user-input slot live exclusively on `SessionOptions` (no duplication with
`RuntimeHooks` sub-groups).

### Model catalog and provider factory

`with_provider_factory` supplies a custom `ProviderFactory` registered with
`WireAdapter` implementations keyed by canonical `WireApi` values. The factory
is forwarded to `SessionOptions::with_provider_factory`, used to validate
configured providers via `validate_providers_with_factory`, and supplies the
default base catalog via `ProviderFactory::builtin_catalog()` when
`with_model_catalog` is unset. `loom_embed` re-exports `ProviderFactory`,
`WireAdapter`, `ProviderConfig`, `ProviderSpec`, `ProviderAuthSpec`,
`ProviderBuildRequest`, and `validate_providers_with_factory` so embedders can
register, replace, or disable wire adapters without depending on
`loom-coding-agent`.

`with_model_catalog` replaces the builtin catalog as the base. `RuntimeConfig`
provider models, `models` overrides, and virtual models are layered on top
by `loom_runtime::try_build_catalog_with_base`, and `switch_model` rebuilds
from the same base plus config updates. `model_list_summaries` and
`EmbeddedSession::model_catalog()` expose the effective catalog.

### Resources

`with_resource_loader` supplies the base `ResourceSet`. Package bundles and
extension resource discovery hooks still apply on top during session creation,
resume, extension reload, and package capability validation.
`loom_resources::ResourceLoader` has
`load(&loom_layout::WorkspaceLayout, bool) -> ResourceSet`, receiving the
workspace layout and `project_trusted`; `DefaultResourceLoader` calls
`loom_resources::load_resources`.

### Events

`loom_runtime::SessionEventSink` (`loom_embed::EventSink` alias) has one
method, `on_event(&AgentEvent)`. A session built with `with_event_sink` invokes
the sink exactly once for every event emitted by `run_turn`, after the turn's
caller callback. App-server sessions created by the builder's factory use the
same sink. `EmbeddedSession::run_prompt` and
`EmbeddedSession::run_turn(TurnRequest)` (with `.with_cancel(...)` and
`.with_on_event(...)`) are wrappers over `RuntimeSession::run_turn`.

### Settled dispatch and extension control

After each turn returns, every `EmbeddedSession` run wrapper delegates to
`run_turn_with_settled`, which calls `RuntimeSession::notify_settled` (gated
by `is_session_idle()`), drains queued wake inputs, and drives up to 16 wake
continuation turns through `run_wake_turn`, re-running `notify_settled` and
re-draining wake inputs after each continuation (stopping early on
cancellation). Result mapping matches the served app-server path: a successful
turn passes `Some(reason)` and no error; an `Err(error)` turn passes
`Some(AgentEndReason::Error)` and `Some(error)`. Settled handler and control
errors are logged and do not replace the primary turn result. Callers driving
wake turns manually can also use `EmbeddedSession::take_wake_inputs()` and
`EmbeddedSession::run_wake_turn(...)`. Control requests are drained only
between turns, not during a running turn.

Served app-server sessions use the `loom-app-server` idle path instead:
`notify_settled` and control draining run only when the session is truly idle
(no active turn, no follow-up input, not compacting, not closed), and wake
inputs admitted by settled handlers can start a follow-up run. Direct embedding
hosts that use `session_mut()` or `RuntimeSession` methods directly must drive
settled dispatch and control requests themselves.

### Extension UI

Directly built sessions accept an extension-facing broker such as
`loom_testing::MockUiBroker` through `with_ui_broker`; `ExtUiBrokerAdapter`
bridges it to the host-facing `loom_app_server::ExtensionUiBroker` slot. Served
app-server sessions install the protocol broker so UI documents travel to the
connected client over `extension/ui/*`. `with_host_ui_broker` installs a custom
host broker on directly built sessions and takes precedence over
`with_ui_broker`. Directly built sessions without a broker fail extension UI
calls closed with a `Config` error.

## App-server host

`EmbeddingBuilder` also composes the protocol host using the same injectables:

- `server_config() -> Result<ServerConfig, LoomError>` wires the injected blob
  store, session store (or default workspace file store), effective model list
  source, derived `BackendCapabilities` (or the override from
  `with_server_capabilities`), workspace info, journal dir, server info, UI
  timeout, and optional `ServerConfigHook`. When extensions are disabled via
  `without_extensions()`, `RuntimeConfig::extensions_host_enabled() == false`,
  or the `extensions` feature being off, the derived capabilities clear
  `extensions`, `ui_descriptors`, `ui_rich_documents`, and `ui_resources`.
  Custom permission modes from both the builder and `RuntimeHooks` are included
  (Plan Mode is a coding-agent extension outside harness crates). It fails
  closed with `ErrorKind::Config` when no state dir name was supplied on
  workspace-backed builders; catalog errors yield an empty model list.
  `try_server_config()` has the same checks and surfaces catalog errors eagerly.
- `session_factory() -> Result<BackendFactory, LoomError>` fails closed on a
  missing state dir name and otherwise builds the factory through
  `loom_runtime::AppServerFactoryBuilder::new(paths, config)` with the
  builder's `SessionOptions`, `RuntimeHooks`, and optional provider override. Requests resolve the model from the catalog and injected
  API key store, resume persisted sessions (including a persisted
  `ModelChange`), and map missing sessions to `ErrorKind::NotFound`.
- `serve_app_server(reader, writer)` runs `loom_app_server::serve` over any
  async byte stream; it fails closed with a config error before serving when
  the state dir name or server config is invalid. Served sessions drain
  extension control requests and dispatch settled handlers through the
  app-server true-idle path described above.

```rust
let builder = EmbeddingBuilder::new(&workspace)
    .with_config(config)
    .with_state_dir_name(".my-host")
    .with_config_dir(&config_dir)
    .with_session_store(store)
    .with_blob_store(blobs)
    .with_model_catalog(catalog)
    .with_server_info("my-host", "0.1.0");
builder.serve_app_server(reader, writer).await?;
```

The server runtime, protocol methods, snapshots, journals, and typed client
remain owned by `loom-app-server`, `loom-protocol`, and `loom-app-client`.
`loom_runtime::RuntimeSessionBackend` implements the generic
`loom_app_server::SessionBackend` contract; hosts wanting custom backend
behavior can wrap or replace it. `RuntimeSessionBackend::new` defaults
`ApprovalRecorder` to `Some(Arc::new(RuntimeApprovalRecorder::new()))`;
`RuntimeSessionBackend::with_approval_recorder` replaces it with a custom
recorder (and a custom `SessionBackend` wrapper can override
`approval_recorder()` to return `None` if recording must be disabled).

## Example alternate application

`crates/loom-embed/examples/alternate_app.rs` is a non-interactive assistant
built only on harness crates and the facade. It supplies its own
`RuntimeConfig`, `RuntimeHooks` with a `host_info` tool and role prompt,
explicit state directory name (`--state-dir` is required; the example has no
default), and event sink, then prints streamed text and tool events and exits.

```sh
cargo run -p loom-embed --example alternate_app -- \
  --workspace ./workspace --config-dir ./config --state-dir .my-host --offline "hello"
echo "hello from stdin" | cargo run -p loom-embed --example alternate_app -- \
  --workspace ./workspace --config-dir ./config --state-dir .my-host --offline
cargo run -p loom-embed --example alternate_app -- \
  --workspace ./workspace --config-dir ./config --state-dir .my-host \
  --model gpt-4o "use the configured provider"
```

`--offline` installs a deterministic echo `ModelProvider`; without it the
configured model resolves a provider through `loom-runtime` and the injected
or default API key store.

## Tests and fixtures

`loom-embed` tests inject `loom_testing::{ScriptedProvider, MemorySessionStore,
MemoryBlobStore, MockUiBroker}`, `MemoryApiKeyStore`, and `loom-app-client` over
in-process duplex pipes, and use an explicit state directory name plus a
custom `ExtensionHost` to cover settled dispatch and extension control
draining. A dependency boundary test asserts `loom-embed` does not depend on
`loom-coding-agent` and `loom-runtime` does not depend on `loom-script` or
`loom-coding-agent`. The `loom-secondary-host` fixture crate exercises the same
harness-only composition directly on `loom-runtime`, `loom-ext`, and
`loom-testing` (including an explicit state directory name, real
`RuntimeSession` paths, and a goal extension loading smoke). See
[Testing fixtures and conformance suites](testing-fixtures.md) for the shared
doubles.
