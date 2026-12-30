//! Strict child-session extension isolation helpers.
//!
//! Keeps child subagent extension calls, capabilities, jobs, and provider
//! header hooks strictly bound to the child's [`AbiExecutionScope`].

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{Hook, HookRegistry, LoomError, ProviderHeaderContext};
use loom_ext::abi::{AbiExecutionScope, EVENT_PUBLISH, ScopePolicy};
use loom_ext_host::ScopedJobService;

/// Capability token checked by `loom_ext_host::LazyBusService::invoke`.
const BUS_PUBLISH_CAPABILITY: &str = "bus:publish";

/// Namespace for child-session extension isolation helpers.
pub struct ChildExtensionIsolation;

impl ChildExtensionIsolation {
    /// Derives a child [`AbiExecutionScope`] from `parent`.
    ///
    /// Binds `workspace` to `child_workspace` when provided (so worktree
    /// subagents see the worktree rather than the parent checkout), falls back
    /// to `parent.workspace`, and always starts with empty `host_metadata` so
    /// parent host flags never leak into children.
    pub fn derive_child_scope(
        parent: &AbiExecutionScope,
        child_session_id: impl Into<String>,
        child_workspace: Option<PathBuf>,
    ) -> AbiExecutionScope {
        let mut scope = AbiExecutionScope::child(parent, child_session_id);
        if let Some(workspace) = child_workspace {
            scope = scope.with_workspace(workspace);
        }
        scope
    }

    /// Returns the fail-closed [`ScopePolicy`] for a child subagent scope.
    ///
    /// Starts from [`ScopePolicy::subagent_default`] (denying
    /// `session:control`, `turn:request`, `ui:request`, `ui:descriptor`, and
    /// `ui:resource`). When `allow_bus_relay` is `false`, also denies
    /// `event:publish` and `bus:publish` so child bus events stay isolated
    /// unless explicitly opted in.
    pub fn child_scope_policy(allow_bus_relay: bool) -> ScopePolicy {
        let policy = ScopePolicy::subagent_default();
        if allow_bus_relay {
            policy
        } else {
            policy.deny(EVENT_PUBLISH).deny(BUS_PUBLISH_CAPABILITY)
        }
    }
}

/// RAII guard that cancels extension jobs belonging to one child session.
///
/// Hosts should await [`Self::cancel_child_jobs`] when a child run finishes or
/// is cancelled. [`Drop`] acts as a synchronous non-blocking backstop so child
/// jobs are never orphaned if the run future is cancelled or dropped.
pub struct ChildJobGuard {
    child_session_id: String,
    jobs: Option<Arc<ScopedJobService>>,
    armed: AtomicBool,
}

impl ChildJobGuard {
    pub fn new(child_session_id: impl Into<String>, jobs: Option<Arc<ScopedJobService>>) -> Self {
        let armed = jobs.is_some();
        Self {
            child_session_id: child_session_id.into(),
            jobs,
            armed: AtomicBool::new(armed),
        }
    }

    pub fn child_session_id(&self) -> &str {
        &self.child_session_id
    }

    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// Disarms the guard without cancelling jobs.
    ///
    /// Used when a stale run completion must not cancel jobs belonging to a
    /// newer active run for the same child session id.
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
    }

    /// Cancels all active jobs scoped to this guard's child session id and
    /// disarms the drop backstop. Returns the number of jobs cancelled.
    pub async fn cancel_child_jobs(&self) -> usize {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return 0;
        }
        let Some(jobs) = &self.jobs else {
            return 0;
        };
        jobs.cancel_session(&self.child_session_id).await
    }

    pub(crate) fn cancel_child_jobs_sync(&self) -> usize {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return 0;
        }
        let Some(jobs) = &self.jobs else {
            return 0;
        };
        // ScopedJobService::cancel_session only acquires an in-memory RwLock
        // and flips CancellationTokens without awaiting I/O or timers.
        futures::executor::block_on(jobs.cancel_session(&self.child_session_id))
    }
}

impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(jobs) = &self.jobs {
            // ScopedJobService::cancel_session completes immediately on the
            // first poll without requiring a Tokio reactor handle.
            let _ = futures::executor::block_on(jobs.cancel_session(&self.child_session_id));
        }
    }
}

/// Async delegate resolving provider headers under an explicit execution scope.
pub type ScopedProviderHeadersFn = Arc<
    dyn Fn(
            AbiExecutionScope,
            ProviderHeaderContext,
        ) -> BoxFuture<'static, Result<Vec<(String, String)>, LoomError>>
        + Send
        + Sync,
>;

/// [`Hook`] that invokes `provider_headers` under a child's
/// [`AbiExecutionScope`] instead of the root scope.
pub struct ChildScopedHeaderHook {
    scope: AbiExecutionScope,
    delegate: ScopedProviderHeadersFn,
}

impl ChildScopedHeaderHook {
    pub fn new(scope: AbiExecutionScope, delegate: ScopedProviderHeadersFn) -> Self {
        Self { scope, delegate }
    }

    /// Builds a hook from an async closure receiving the child scope and
    /// provider request header context.
    pub fn from_fn<F, Fut>(scope: AbiExecutionScope, f: F) -> Self
    where
        F: Fn(AbiExecutionScope, ProviderHeaderContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<(String, String)>, LoomError>> + Send + 'static,
    {
        Self {
            scope,
            delegate: Arc::new(move |scope, ctx| Box::pin(f(scope, ctx))),
        }
    }

    /// Wraps a [`HookRegistry`] with a host-supplied scope-binding runner so
    /// child model requests resolve `provider_headers` under `scope`.
    pub fn with_registry<F, Fut>(
        scope: AbiExecutionScope,
        registry: HookRegistry,
        run_scoped: F,
    ) -> Self
    where
        F: Fn(AbiExecutionScope, HookRegistry, ProviderHeaderContext) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<Vec<(String, String)>, LoomError>> + Send + 'static,
    {
        let registry = Arc::new(registry);
        Self::from_fn(scope, move |scope, ctx| {
            run_scoped(scope, (*registry).clone(), ctx)
        })
    }

    pub fn scope(&self) -> &AbiExecutionScope {
        &self.scope
    }
}

#[async_trait]
impl Hook for ChildScopedHeaderHook {
    async fn provider_headers(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        (self.delegate)(self.scope.clone(), context.clone()).await
    }
}
