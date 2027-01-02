//! Pure `NativeExtension` implementation of coding-agent Plan Mode.
//!
//! All Plan Mode behavior lives here using only public `loom-ext` ABI seams:
//! - Tools: `enter_plan_mode`, `exit_plan_mode`, `write_plan`
//! - Hooks: `tool_loadout`, `before_tool_call`, `on_system_prompt`, `request_context`
//! - Input admission predicate: defers extension inputs while active
//! - Persistence: `SERVICE_SESSION_LOG` (`set_state` / `read_entries`)
//! - UI & commands & RPC: `SERVICE_UI` footer descriptor + `UiDocument` modal,
//!   `/plan` slash command, and `ext/plan/{status,toggle,view}` RPC methods

mod hooks;
mod tools;
mod ui;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_core::{HookPoint, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, CONTEXT_READ,
    ExtensionContribution, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, INPUT_ADMIT,
    InputAdmissionPredicate, InputRefusal, InputRequest, LifecycleEvent, PROMPT_MODIFY,
    SESSION_READ, STATE_WRITE, TOOL_INTERCEPT, TOOL_REGISTER, TransientRefusal, UI_REQUEST,
};
use loom_ext_host::NativeExtension;
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use serde_json::{Map, Value};

use crate::builtin_policy::BuiltinDisableSet;
use crate::permission::PlanModeState;

pub use hooks::{PLAN_REQUEST_CONTEXT_SOURCE, PlanBeforeToolCallHook, PlanRequestContextHook};
pub use tools::{
    ENTER_PLAN_MODE_TOOL, EXIT_PLAN_MODE_TOOL, EnterPlanModeTool, ExitPlanModeTool,
    WRITE_PLAN_TOOL, WritePlanTool,
};
pub use ui::{
    PLAN_EXTENSION_ID, PLAN_FOOTER_DESCRIPTOR_ID, PLAN_STATE_KEY, PlanAbiCommand, PlanRpcHandler,
    plan_ui_document,
};

/// Refusal code emitted by [`PlanInputAdmissionPredicate`] while plan mode is active.
pub const PLAN_MODE_ACTIVE_CODE: &str = "plan_mode_active";

/// Tool names owned by the Plan Mode extension.
pub const PLAN_TOOL_NAMES: &[&str] = &[ENTER_PLAN_MODE_TOOL, EXIT_PLAN_MODE_TOOL, WRITE_PLAN_TOOL];

/// Capabilities required by [`PlanExtension`].
pub const PLAN_REQUIRED_CAPABILITIES: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    HOOK_REGISTER,
    TOOL_INTERCEPT,
    PROMPT_MODIFY,
    CONTEXT_READ,
    INPUT_ADMIT,
    SESSION_READ,
    STATE_WRITE,
    UI_REQUEST,
];

/// Shared state handle bridging [`PlanExtension`] contributions and host services.
#[derive(Clone)]
pub struct PlanExtShared {
    plan: PlanModeState,
    workspace: PathBuf,
    router: Arc<RwLock<Option<Arc<dyn HostServiceRouter>>>>,
    generation: Arc<AtomicU64>,
    session_id: Arc<RwLock<String>>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PlanExtShared {
    pub fn new(plan: PlanModeState) -> Self {
        let workspace = plan.workspace().to_path_buf();
        Self {
            plan,
            workspace,
            router: Arc::new(RwLock::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
            session_id: Arc::new(RwLock::new(String::new())),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Clone sharing live plan/session/sync state while binding an isolated
    /// candidate `(generation, router)` so staged reloads never mutate the
    /// active generation's router before commit.
    pub(super) fn with_bound_router(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Self {
        Self {
            plan: self.plan.clone(),
            workspace: self.workspace.clone(),
            router: Arc::new(RwLock::new(Some(router))),
            generation: Arc::new(AtomicU64::new(generation)),
            session_id: Arc::clone(&self.session_id),
            sync_lock: Arc::clone(&self.sync_lock),
        }
    }

    pub fn plan(&self) -> &PlanModeState {
        &self.plan
    }

    pub fn workspace(&self) -> &PathBuf {
        &self.workspace
    }

    pub fn bind_router(&self, generation: u64, router: Arc<dyn HostServiceRouter>) {
        self.generation.store(generation, Ordering::SeqCst);
        *self
            .router
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(router);
    }

    pub fn router(&self) -> Option<(u64, Arc<dyn HostServiceRouter>)> {
        let router = self
            .router
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()?;
        Some((self.generation.load(Ordering::SeqCst), router))
    }

    pub fn set_session_id(&self, session_id: impl Into<String>) {
        *self
            .session_id
            .write()
            .unwrap_or_else(|error| error.into_inner()) = session_id.into();
    }

    pub fn current_scope(&self) -> AbiExecutionScope {
        let session_id = self
            .session_id
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        AbiExecutionScope::root(session_id).with_workspace(self.workspace.clone())
    }

    /// Update active state, persist via `SERVICE_SESSION_LOG`, and sync footer
    /// descriptor via `SERVICE_UI`, serialized so concurrent toggles cannot
    /// interleave out of order.
    pub async fn set_active_and_sync(&self, active: bool, scope: &AbiExecutionScope) {
        self.set_active_and_sync_with_lease(active, scope, None)
            .await;
    }

    /// Like [`Self::set_active_and_sync`], propagating an explicit caller
    /// [`loom_ext::abi::CallLease`] onto nested host service calls.
    pub async fn set_active_and_sync_with_lease(
        &self,
        active: bool,
        scope: &AbiExecutionScope,
        lease: Option<&loom_ext::abi::CallLease>,
    ) {
        let _guard = self.sync_lock.lock().await;
        self.plan.set_active(active);
        if !scope.session_id.is_empty() {
            self.set_session_id(scope.session_id.clone());
        }
        self.persist_and_sync_ui_unlocked(active, scope, lease)
            .await;
    }

    /// Persist `active` to `SERVICE_SESSION_LOG` and sync the footer descriptor
    /// for `scope` without mutating the live `PlanModeState` flag, serialized
    /// on `sync_lock` so rapid `set_plan_mode` calls cannot interleave.
    pub async fn persist_and_sync_ui(&self, active: bool, scope: &AbiExecutionScope) {
        let _guard = self.sync_lock.lock().await;
        self.persist_and_sync_ui_unlocked(active, scope, None).await;
    }

    async fn persist_and_sync_ui_unlocked(
        &self,
        active: bool,
        scope: &AbiExecutionScope,
        lease: Option<&loom_ext::abi::CallLease>,
    ) {
        let Some((generation, router)) = self.router() else {
            return;
        };
        let effective_scope = if scope.session_id.is_empty() {
            self.current_scope()
        } else {
            scope.clone()
        };
        if effective_scope.session_id.is_empty() {
            return;
        }
        ui::persist_plan_state(
            &router,
            generation,
            &effective_scope,
            active,
            &self.plan.plan_path(),
            lease,
        )
        .await;
        ui::sync_footer_descriptor(&router, generation, &effective_scope, active, lease).await;
    }

    /// Restore plan state from `SERVICE_SESSION_LOG` for the active branch.
    /// When no persisted `plan/state` entry exists, resets active mode to
    /// `false` and restores the session's default plan file path so active
    /// plan state never leaks across sessions or branches.
    pub async fn restore_from_log(
        &self,
        generation: u64,
        router: &Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
    ) {
        let _guard = self.sync_lock.lock().await;
        if !scope.session_id.is_empty() {
            self.set_session_id(scope.session_id.clone());
        }
        if let Some((active, plan_file)) =
            ui::read_persisted_plan_state(router, generation, scope).await
        {
            if let Some(plan_file) = plan_file {
                self.plan.set_plan_file_if_confined(&plan_file);
            }
            self.plan.set_active(active);
        } else {
            if !scope.session_id.is_empty() {
                self.plan.reset_for_session(&scope.session_id);
            } else {
                self.plan.reset_to_default_path();
                self.plan.set_active(false);
            }
        }
        ui::sync_footer_descriptor(router, generation, scope, self.plan.is_active(), None).await;
    }
}

/// Input admission predicate contributed by [`PlanExtension`] that defers
/// extension-initiated input while plan mode is active.
#[derive(Clone)]
pub struct PlanInputAdmissionPredicate {
    plan: PlanModeState,
}

impl PlanInputAdmissionPredicate {
    pub fn new(plan: PlanModeState) -> Self {
        Self { plan }
    }
}

impl InputAdmissionPredicate for PlanInputAdmissionPredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        _request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if self.plan.is_active() {
            return Err(InputRefusal::Transient(TransientRefusal::Host {
                code: PLAN_MODE_ACTIVE_CODE.to_string(),
                message: "extension input is deferred while plan mode is active".to_string(),
            }));
        }
        Ok(())
    }
}

/// Pure native extension implementing coding-agent Plan Mode.
pub struct PlanExtension {
    shared: PlanExtShared,
    disabled: BuiltinDisableSet,
}

impl PlanExtension {
    pub fn new(plan: PlanModeState, disabled: BuiltinDisableSet) -> Self {
        Self {
            shared: PlanExtShared::new(plan),
            disabled,
        }
    }

    pub fn shared(&self) -> &PlanExtShared {
        &self.shared
    }

    pub fn manifest_static() -> AbiManifest {
        AbiManifest {
            id: PLAN_EXTENSION_ID.to_string(),
            name: PLAN_EXTENSION_ID.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(NATIVE_RUNTIME_KIND.to_string()),
            runtime_config: Value::Object(Map::new()),
            entry: None,
            description: Some(
                "Read-only planning mode extension (tools, hooks, command, UI, RPC, admission predicate)"
                    .to_string(),
            ),
            requires: PLAN_REQUIRED_CAPABILITIES
                .iter()
                .map(|cap| (*cap).to_string())
                .collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        }
    }
}

#[async_trait]
impl NativeExtension for PlanExtension {
    fn id(&self) -> &str {
        PLAN_EXTENSION_ID
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::Builtin
    }

    fn manifest(&self) -> AbiManifest {
        Self::manifest_static()
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(0, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        // Bind the candidate router only on the per-generation handle passed to
        // staged contributions; live `self.shared` updates only after commit in
        // `on_lifecycle(LifecycleEvent::SessionStart { .. })`.
        let staged_shared = self.shared.with_bound_router(generation, router);

        let mut contribution =
            ExtensionContribution::new(PLAN_EXTENSION_ID, ExtensionOrigin::Builtin);

        if !self.disabled.is_tool(ENTER_PLAN_MODE_TOOL) {
            contribution
                .tools
                .push(loom_ext::abi::ToolContribution::new(
                    ExtensionOrigin::Builtin,
                    Arc::new(EnterPlanModeTool::new(staged_shared.clone())),
                ));
        }
        if !self.disabled.is_tool(EXIT_PLAN_MODE_TOOL) {
            contribution
                .tools
                .push(loom_ext::abi::ToolContribution::new(
                    ExtensionOrigin::Builtin,
                    Arc::new(ExitPlanModeTool::new(staged_shared.clone())),
                ));
        }
        if !self.disabled.is_tool(WRITE_PLAN_TOOL) {
            contribution
                .tools
                .push(loom_ext::abi::ToolContribution::new(
                    ExtensionOrigin::Builtin,
                    Arc::new(WritePlanTool::new(staged_shared.clone())),
                ));
        }

        // Pre-call gate keeps S0 tool schemas byte-stable across mode toggles
        // by returning ToolGate::Unavailable for mutating calls while active.
        contribution
            .hooks
            .push(loom_ext::abi::HookContribution::for_point(
                HookPoint::ToolBefore,
                Arc::new(PlanBeforeToolCallHook::new(self.shared.plan().clone())),
            ));
        if !self.disabled.is_hook("plan") {
            contribution
                .hooks
                .push(loom_ext::abi::HookContribution::for_point(
                    HookPoint::ContextInject,
                    Arc::new(PlanRequestContextHook::new(self.shared.plan().clone())),
                ));
        }

        // Input admission predicate defers background/extension inputs while active.
        contribution
            .input_admission_predicates
            .push(Arc::new(PlanInputAdmissionPredicate::new(
                self.shared.plan().clone(),
            )));

        // Slash command `/plan [status|on|off|view]`.
        if !self.disabled.is_command("plan") {
            contribution
                .commands
                .push(Arc::new(PlanAbiCommand::new(staged_shared.clone())));
        }

        // Namespaced RPC methods: `ext/plan/status`, `ext/plan/toggle`, `ext/plan/view`.
        for method in ["status", "toggle", "view"] {
            contribution
                .rpc_methods
                .push(loom_ext::abi::RpcMethodContribution::new(
                    PLAN_EXTENSION_ID,
                    method,
                    None,
                    Arc::new(PlanRpcHandler::new(staged_shared.clone(), method)),
                ));
        }

        Ok(contribution)
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        match event {
            LifecycleEvent::SessionStart { session_id, .. } => {
                // Do not cache the short-lived per-dispatch `FixedLeaseNativeRouter`
                // from `on_lifecycle(SessionStart)` on `self.shared`; callers
                // invoke `ext/plan/toggle` or scoped commands/tools so nested
                // host service calls always carry a live guarded lease.
                self.shared.generation.store(generation, Ordering::SeqCst);
                let mut effective_scope = scope;
                if let Some(sid) = session_id
                    && !sid.is_empty()
                {
                    effective_scope.session_id = sid;
                }
                self.shared
                    .restore_from_log(generation, &router, &effective_scope)
                    .await;
            }
            LifecycleEvent::SessionTreeNavigated { .. } => {
                self.shared
                    .restore_from_log(generation, &router, &scope)
                    .await;
            }
            LifecycleEvent::SessionShutdown { .. } => {}
            _ => {}
        }
        Ok(())
    }
}

/// True when `name` is one of the tools registered by [`PlanExtension`].
pub fn is_plan_tool(name: &str) -> bool {
    PLAN_TOOL_NAMES.contains(&name)
}

/// Build the set of plan tool names for quick lookup.
pub fn plan_tool_set() -> BTreeSet<&'static str> {
    PLAN_TOOL_NAMES.iter().copied().collect()
}
