# Agent Note: Composable session contributors

Status: implemented

## Problem

External capabilities built on `loom-harness` (execution sandboxes, DLP/compliance packs, remote-execution backends, audit/recording middleware) need to serve **all** derivative applications — Rust embedded apps (`loom-embed`), multi-session daemons (`loom-node`, `loom-app-server`, `loom-acp`), personal/voice assistants, and the reference CLI (`loom-coding-agent`) — without modifying `loom-core` or baking domain assumptions into harness crates.

Previously, four structural gaps blocked clean, composable integration across derivative apps:

1. **Singleton overwrite slots in `loom-runtime::RuntimeHooks`**: `permission_overlay`, `host_ui_descriptors`, and `shutdown_hook` were single `Option<...>` slots. Attaching an external capability overwrote host-owned hooks (such as `ChildWorktreePermissionOverlay` or a host's tenant policy/footer/cleanup).
2. **Replace-only `ApprovalRecorder`**: `RuntimeSessionBackend::with_approval_recorder` and `EmbeddingBuilder::with_approval_recorder` replaced the recorder instead of wrapping it, so an external capability could not restrict `always_allow_unavailable_reason` without discarding the host's rule persistence.
3. **Sync-only session setup and teardown**: `RuntimeSession::new` / `resume`, `BackendFactory`, and `ShutdownHook` were synchronous, whereas external capabilities (container boot, local proxy bind, remote channel handshake) require async initialization with fail-closed startup errors and bounded async teardown on session close.
4. **No unified per-session attachment or subagent inheritance**: Derivative apps had to hand-wire 7–8 separate callbacks per host, and subagents/child sessions did not automatically inherit external contributors — creating an isolation bypass risk when a parent session spawns a child.

## Decision

### Layer Placement

- **Layer 1 (`loom-core`)**: Unchanged. No sandbox, tool-backend, or host-attachment concepts enter `loom-core`.
- **Layer 3a (`loom-runtime`, tool-agnostic)**: Remains free of `loom-tools`. Owns composable `RuntimeHooks`, `ApprovalRecorderWrapper`, `AsyncShutdownHook`, and the tool-agnostic `SessionContributor` contract plus async session/backend construction.
- **Layer 3b (`loom-embed`, optional `tools`/`tasks` features)**: Adds execution-backend decorator composition (`&mut BaseToolsConfig` and `TaskBackend` wrapper) alongside `SessionContributor` on `EmbeddingBuilder` for embedded, daemon, and `app-server` derivative apps.
- **Layer 4 (`loom-coding-agent`, reference CLI)**: Consumes the same contributor/decorator seams via `SessionOptions` / `CodingHostOptions`, `app_server_components_with_contributors`, `LocalWorkspace`, and `frontend::cli::run_with(...)` across TUI, REPL, headless, and `--app-server`.

### 1. Composable `RuntimeHooks` & `ApprovalRecorderWrapper` (`loom-runtime`)

- **Ordered `PermissionOverlay` pipeline with Deny short-circuiting**:
  - `add_permission_overlay(Arc<dyn PermissionOverlay>)` appends overlays (retaining existing setter compatibility).
  - Built-in host overlays execute first (preserving host-owned exemptions such as `ChildWorktreePermissionOverlay`), followed by external contributor overlays in registration order.
  - Once any overlay returns a denial (`Deny`, `UserRejected`, `TimedOut`), evaluation short-circuits immediately; later overlays cannot weaken a denial into `Allow` or `Ask`.
- **Additive UI descriptors, commands, and hooks**:
  - `add_host_ui_descriptors(HostUiDescriptorsProvider)` merges descriptors from all registered providers.
  - `add_command_specs(Vec<CommandSpec>)` appends commands without clobbering built-ins.
  - `add_shutdown_hook(Arc<dyn ShutdownHook>)` and `add_async_shutdown_hook(Arc<dyn AsyncShutdownHook>)` run in reverse registration order.
- **Decorated `ApprovalRecorder` (`app-server` feature)**:
  - `ApprovalRecorderWrapper = Arc<dyn Fn(Arc<dyn ApprovalRecorder>) -> Arc<dyn ApprovalRecorder> + Send + Sync>`.
  - `RuntimeSessionBackend` and `app_server_factory` apply registered wrappers around the base/host `ApprovalRecorder` in order.

### 2. Async `SessionContributor` & Bounded `AsyncShutdownHook` (`loom-runtime`)

```rust
pub struct SessionAttachContext<'a> {
    pub workspace: &'a Path,
    pub state_dir: &'a Path,
    pub session_id: &'a str,
    pub parent_session_id: Option<&'a str>,
    pub interactive: bool,
    pub user_input_slot: UserInputSlot,
}

pub struct SessionContribution {
    pub permission_overlays: Vec<Arc<dyn PermissionOverlay>>,
    #[cfg(feature = "app-server")]
    pub approval_recorder_wrappers: Vec<ApprovalRecorderWrapper>,
    pub commands: Vec<CommandSpec>,
    pub ui_descriptors: Vec<HostUiDescriptorsProvider>,
    pub shutdown_hooks: Vec<Arc<dyn ShutdownHook>>,
    pub async_shutdown_hooks: Vec<Arc<dyn AsyncShutdownHook>>,
}

#[async_trait]
pub trait SessionContributor: Send + Sync {
    async fn attach(&self, ctx: &SessionAttachContext<'_>) -> Result<SessionContribution, LoomError>;
}

#[async_trait]
pub trait AsyncShutdownHook: Send + Sync {
    async fn shutdown(&self);
}
```

- **Async session creation**: `RuntimeSession::new_async` / `resume_async` and `AsyncBackendFactory` in `loom-app-server` / `loom-runtime` run `SessionContributor::attach` before a session is returned and fail closed on startup errors. Existing sync constructors remain intact, and `loom_app_server::sync_backend_factory` adapts a synchronous `BackendFactory` into an `AsyncBackendFactory`.
- **Bounded async teardown + `Drop` fallback**: `RuntimeSession::shutdown_async`, `EmbeddedSession::shutdown_async` / `close`, and `app-server` session close run `async_shutdown_hooks` in reverse registration order under a bounded per-hook timeout, followed by sync `shutdown_hooks`. A `Drop` fallback triggers best-effort teardown/cancellation if a caller drops without awaiting `RuntimeSession::shutdown_async`.
- **Subagent / child session inheritance**: When a parent session spawns a subagent or child session, the same contributors are attached by default with `parent_session_id: Some(parent_id)` and the child's `workspace`. The contributor decides whether to share parent state or create stricter child isolation, failing closed on error; partially initialized contributor state is cleaned up in reverse order on attach failure.

### 3. Execution Backend Decorators (`loom-embed` & Host Layers)

Keeping `loom-runtime` free of `loom-tools`, tool-bearing facades (`loom-embed` behind `tools`/`tasks` features, and `loom-coding-agent`) expose decorator-style execution contributors:

- Mutate or wrap `&mut BaseToolsConfig` (`FsBackend`, `ShellBackend`, `SearchBackend`) and wrap `TaskBackend` (`Arc<dyn TaskBackend> -> Arc<dyn TaskBackend>`).
- Multiple capabilities stack cleanly without silent overwrite.
- `EmbeddingBuilder` exposes `with_session_contributor(...)` and `with_execution_contributor(...)`, paired with `build_session_async()`, `resume_session_async()`, `session_factory_async()`, and `build_app_server_async()` (returning `(ServerConfig, AsyncBackendFactory)`).

### 4. Reference CLI Reuse (`loom-coding-agent`)

- `SessionOptions` / `CodingHostOptions` accept `Vec<Arc<dyn SessionContributor>>` and execution-backend contributors, applying them alongside built-in coding hooks, `ChildWorktreePermissionOverlay`, and `CodingApprovalRecorder`.
- `frontend::cli::run_with(...)`, `app_server_components_with_contributors`, and `LocalWorkspace` propagate contributors through TUI, REPL, headless, and `--app-server` without introducing sandbox or domain-specific types into `loom-coding-agent`.

## Alternatives considered

1. **Expose injection only on `loom-coding-agent` (`CodingHostOptions` / `cli::run_with`)**: Rejected because `loom-coding-agent` is only one reference host; external derivative apps built on `loom-embed` or `loom-runtime` (`loom-node`, ACP/IDE hosts, personal/voice assistants) would still lack composable hooks, async attach/teardown, and subagent inheritance.
2. **Add `loom-tools` as an optional feature of `loom-runtime`**: Rejected to keep `loom-runtime` strictly tool-agnostic; `loom-embed` already owns the optional `tools` feature boundary.
3. **Keep `attach` synchronous with lazy first-use async init**: Rejected because fail-closed capabilities (containers, local proxies, remote execution channels) must reject broken environments at session creation rather than failing mid-turn.
4. **Simple overwrite or conflict-error for execution backends**: Rejected in favor of decorator/wrapper composition so sandboxing, telemetry, auditing, and rate-limiting can stack cleanly.

## Consequences

- **Uniform external capability composition across hosts**: Both `loom-embed` / `loom-app-server` apps and `loom-coding-agent` reuse the same `SessionContributor`, `ApprovalRecorderWrapper`, `AsyncShutdownHook`, and execution-backend decorator contracts with zero changes to `loom-core`.
- **Clean sync/async coexistence**: `loom_app_server::sync_backend_factory` wraps existing sync factories as `AsyncBackendFactory` without breaking sync callers, while `build_app_server_async` / `session_factory_async` and `app_server_components_with_contributors` enforce async contributor initialization for hosts that register async contributors.
- **Bounded teardown with idempotency**: `RuntimeSession::shutdown_async` enforces bounded per-hook timeouts so a hung external hook cannot stall process exit, and shares an idempotency guard with `Drop` fallback.
- **Fail-closed subagent inheritance**: Child sessions failing `attach` roll back partially initialized contributor state in reverse order before returning the error, preventing isolation bypasses and resource leaks.

## Verification

- `crates/loom-runtime/tests/composable_contributors.rs` verifies ordered `PermissionOverlay` chaining with `Deny` short-circuiting, `ApprovalRecorderWrapper`, reverse-order bounded `RuntimeSession::shutdown_async` idempotency with `Drop`, and fail-closed subagent inheritance.
- `crates/loom-embed/tests/execution_contributors.rs` verifies stacking execution-backend decorators (`BaseToolsConfig` + `TaskBackend`) and `build_app_server_async` / `session_factory_async` without `loom-coding-agent`.
- `crates/loom-coding-agent/tests/session_contributors.rs` verifies `app_server_components_with_contributors`, `ChildWorktreePermissionOverlay`, `CodingApprovalRecorder`, and subagent attach failure cleanup across CLI/app-server paths.
