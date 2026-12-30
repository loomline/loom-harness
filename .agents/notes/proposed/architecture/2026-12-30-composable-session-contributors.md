# Agent Note: Composable session contributors

Status: proposed

## Problem

External capabilities built on `loom-harness` (execution sandboxes, DLP/compliance packs, remote-execution backends, audit/recording middleware) need to serve **all** derivative applications — Rust embedded apps (`loom-embed`), multi-session daemons (`loom-node`, `loom-app-server`, `loom-acp`), personal/voice assistants, and the reference CLI (`loom-coding-agent`) — without modifying `loom-core` or baking domain assumptions into harness crates.

Today, four structural gaps block clean, composable integration across derivative apps:

1. **Singleton overwrite slots in `loom-runtime::RuntimeHooks`**: `permission_overlay`, `host_ui_descriptors`, and `shutdown_hook` are single `Option<...>` slots. Attaching an external capability overwrites host-owned hooks (such as `ChildWorktreePermissionOverlay` or a host's tenant policy/footer/cleanup).
2. **Replace-only `ApprovalRecorder`**: `RuntimeSessionBackend::with_approval_recorder` and `EmbeddingBuilder::with_approval_recorder` replace the recorder instead of wrapping it, so an external capability cannot restrict `always_allow_unavailable_reason` without discarding the host's rule persistence.
3. **Sync-only session setup and teardown**: `RuntimeSession::new` / `resume`, `BackendFactory`, and `ShutdownHook` are synchronous, whereas external capabilities (container boot, local proxy bind, remote channel handshake) require async initialization with fail-closed startup errors and bounded async teardown on session close.
4. **No unified per-session attachment or subagent inheritance**: Derivative apps must hand-wire 7–8 separate callbacks per host, and subagents/child sessions do not automatically inherit external contributors — creating an isolation bypass risk when a parent session spawns a child.

## Proposal

### Layer Placement

- **Layer 1 (`loom-core`)**: Unchanged. No sandbox, tool-backend, or host-attachment concepts enter `loom-core`.
- **Layer 3a (`loom-runtime`, tool-agnostic)**: Remains free of `loom-tools`. Owns composable `RuntimeHooks`, `ApprovalRecorderWrapper`, `AsyncShutdownHook`, and a tool-agnostic `SessionContributor` contract plus async session/backend construction.
- **Layer 3b (`loom-embed`, optional `tools`/`tasks` features)**: Adds execution-backend decorator composition (`&mut BaseToolsConfig` and `TaskBackend` wrapper) alongside `SessionContributor` on `EmbeddingBuilder` for all embedded, daemon, and `app-server` derivative apps.
- **Layer 4 (`loom-coding-agent`, reference CLI)**: Consumes the same contributor/decorator seams via `SessionOptions` / `CodingHostOptions`, `app_server_components_with`, `LocalWorkspace`, and `frontend::cli::run_with(...)` across TUI, REPL, headless, and `--app-server`.

### 1. Composable `RuntimeHooks` & `ApprovalRecorderWrapper` (`loom-runtime`)

- **Ordered `PermissionOverlay` pipeline with Deny short-circuiting**:
  - Add `add_permission_overlay(Arc<dyn PermissionOverlay>)` (retaining existing setter compatibility).
  - Built-in host overlays execute first (preserving host-owned exemptions such as `ChildWorktreePermissionOverlay`), followed by external contributor overlays in registration order.
  - Once any overlay returns a denial (`Deny`, `UserRejected`, `TimedOut`), evaluation short-circuits immediately; later overlays cannot weaken a denial into `Allow` or `Ask`.
- **Additive UI descriptors, commands, and hooks**:
  - `add_host_ui_descriptors(HostUiDescriptorsProvider)` merges descriptors from all registered providers.
  - `add_command_specs(Vec<CommandSpec>)` appends commands without clobbering built-ins.
  - `add_shutdown_hook(Arc<dyn ShutdownHook>)` and `add_async_shutdown_hook(Arc<dyn AsyncShutdownHook>)` run in reverse registration order.
- **Decorated `ApprovalRecorder` (`app-server` feature)**:
  - Introduce `ApprovalRecorderWrapper = Arc<dyn Fn(Arc<dyn ApprovalRecorder>) -> Arc<dyn ApprovalRecorder> + Send + Sync>`.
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

- **Async session creation**: Add `RuntimeSession::new_async` / `resume_async` and an async `BackendFactory` path in `loom-app-server` / `loom-runtime` so `SessionContributor::attach` runs before a session is returned and fails closed on startup errors. Existing sync constructors remain intact for callers with no async contributors.
- **Bounded async teardown + `Drop` fallback**: `RuntimeSession::shutdown().await`, `EmbeddedSession::close().await`, and `app-server` session close run `async_shutdown_hooks` in reverse registration order under a bounded timeout, followed by sync `shutdown_hooks`. A `Drop` fallback triggers best-effort teardown/cancellation if a caller drops without awaiting `shutdown().await`.
- **Subagent / child session inheritance**: When a parent session spawns a subagent or child session, the same contributors are attached by default with `parent_session_id: Some(parent_id)` and the child's `workspace` (e.g., child worktree). The contributor decides whether to share parent state or create stricter child isolation, failing closed on error; hosts may explicitly override for trusted system subagents.

### 3. Execution Backend Decorators (`loom-embed` & Host Layers)

Keeping `loom-runtime` free of `loom-tools`, tool-bearing facades (`loom-embed` behind `tools`/`tasks` features, and `loom-coding-agent`) expose a decorator-style execution contributor:

- Allows mutating/wrapping `&mut BaseToolsConfig` (replacing or wrapping `FsBackend`, `ShellBackend`, `SearchBackend`) and wrapping `TaskBackend` (`Arc<dyn TaskBackend> -> Arc<dyn TaskBackend>`).
- Enables stacking multiple capabilities (e.g., sandbox backend wrapped by an audit/rate-limit/recording decorator) without silent overwrite.
- `EmbeddingBuilder` exposes `with_session_contributor(...)` and `with_execution_contributor(...)` across both `build_session_async()` and `build_app_server()`.

### 4. Reference CLI Reuse (`loom-coding-agent`)

- `SessionOptions` / `CodingHostOptions` accept `Vec<Arc<dyn SessionContributor>>` and execution-backend contributors, applying them alongside built-in coding hooks, `ChildWorktreePermissionOverlay`, and `CodingApprovalRecorder`.
- `frontend::cli::run_with(...)`, `app_server_components_with(...)`, and `LocalWorkspace` propagate contributors through TUI, REPL, headless, and `--app-server` without introducing any sandbox or domain-specific types into `loom-coding-agent`.

## Alternatives considered

1. **Expose injection only on `loom-coding-agent` (`CodingHostOptions` / `cli::run_with`)**: Rejected because `loom-coding-agent` is only one reference host; external derivative apps built on `loom-embed` or `loom-runtime` (`loom-node`, ACP/IDE hosts, personal/voice assistants) would still lack composable hooks, async attach/teardown, and subagent inheritance.
2. **Add `loom-tools` as an optional feature of `loom-runtime`**: Rejected to keep `loom-runtime` strictly tool-agnostic; `loom-embed` already owns the optional `tools` feature boundary.
3. **Keep `attach` synchronous with lazy first-use async init**: Rejected because fail-closed capabilities (containers, local proxies, remote execution channels) must reject broken environments at session creation rather than failing mid-turn.
4. **Simple overwrite or conflict-error for execution backends**: Rejected in favor of decorator/wrapper composition so sandboxing, telemetry, auditing, and rate-limiting can stack cleanly.

## Acceptance criteria

- `loom-core` has zero changes; `python tools/check_boundaries.py` passes with zero sandbox or coding-agent leaks into harness crates.
- Harness-only tests in `loom-runtime`, `loom-embed`, and `loom-secondary-host` (without `loom-coding-agent`) prove:
  - Ordered `PermissionOverlay` chaining preserves host exemptions and short-circuits on `Deny`.
  - `ApprovalRecorderWrapper` wraps `RuntimeApprovalRecorder` and enforces `always_allow_unavailable_reason`.
  - Async `SessionContributor::attach` fails closed on error before session return; `AsyncShutdownHook` runs in reverse order on close with `Drop` fallback.
  - Subagent / child session creation invokes contributors with `parent_session_id` and fails closed on attach failure.
  - Multiple execution-backend decorators stack cleanly on `EmbeddingBuilder` (`BaseToolsConfig` + `TaskBackend`).
- `loom-coding-agent` tests prove `cli::run_with` / `app_server_components_with` / `LocalWorkspace` propagate contributors through TUI, REPL, headless, and `--app-server` without breaking `ChildWorktreePermissionOverlay` or `CodingApprovalRecorder`.

## Risks

- **Async `BackendFactory` ripple**: Introducing an async backend creation path in `loom-app-server` touches session open/resume handlers; mitigate by keeping a sync adapter (`BackendFactory::sync(...)`) so existing callers require minimal churn.
- **Shutdown timeout vs leaked resources**: A slow external `AsyncShutdownHook` (e.g., hung Docker daemon) could delay exit if unbounded; enforce a bounded per-hook timeout and log diagnostic warnings on timeout while continuing to run remaining hooks.
- **Subagent worktree lifecycle**: Child sessions that fail `attach` must clean up any partially initialized contributor state in reverse order before returning the error.
