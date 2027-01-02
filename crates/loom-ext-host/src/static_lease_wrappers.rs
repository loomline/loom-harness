//! Task-local lease scoping wrappers returned by
//! [`StaticAdapterGeneration::scoped_contributions`](crate::StaticAdapterGeneration).
//!
//! Each wrapper binds a call's immutable lease snapshot onto a task-local slot
//! for the duration of that call so concurrent scopes and custom-point
//! dispatches never mutate or clobber a generation's live `active_lease`.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ContextItem, ContextTransform, Hook, HookEvent, InputClaimed,
    LoomError, Message, Middleware, MiddlewareContext, MiddlewarePoint, ModelProvider,
    ModelRequest, ModelSelectionAction, ModelSelectionContext, ModelStream, Next, PromptSection,
    ProviderHeaderContext, ReadonlyContext, RequestContext, StreamMode, SystemPrompt, Tool,
    ToolCallContext, ToolCallPayload, ToolContext, ToolGate, ToolLoadout, ToolResult,
    ToolResultAction, TurnEndAction, Verdict,
};
use loom_ext::abi::{
    AbiCommand, AbiCompactionHandler, AbiCompactionRequest, AbiCompactionResult,
    AbiCustomPointHandler, AbiExecutionScope, AbiResourceDiscoveryHook, AbiSessionMutationHandler,
    CallLease, CommandCompletionItem, CommandContext, CommandOutcome, CustomPointContribution,
    ExtensionContribution, ExtensionContributionSet, HookContribution, NamedMiddleware,
    ProviderContribution, RichCommandSpec, RpcMethodContribution, ServiceCall, ServiceError,
    ServiceHandler, SessionMutation, SessionMutationDecision, ToolContribution,
};
use serde_json::Value;

type LeaseMap = Arc<BTreeMap<String, CallLease>>;

tokio::task_local! {
    static SCOPED_NATIVE_LEASES: (u64, LeaseMap);
}

/// Returns the task-local lease override for `(generation, extension_id)`.
///
/// - `None`: no task-local scope is active for `generation`; callers may fall
///   back to the generation's long-lived `active_lease`.
/// - `Some(Some(lease))`: use this scoped lease instead of `active_lease`.
/// - `Some(None)`: a scoped call is active for `generation` and explicitly
///   omitted `extension_id`; do not escalate to `active_lease`.
pub(crate) fn current_scoped_native_lease(
    generation: u64,
    extension_id: &str,
) -> Option<Option<CallLease>> {
    SCOPED_NATIVE_LEASES
        .try_with(|(active_gen, map)| {
            if *active_gen == generation {
                Some(map.get(extension_id).cloned())
            } else {
                None
            }
        })
        .ok()
        .flatten()
}

pub(crate) async fn with_scoped_native_leases<F, T>(generation: u64, leases: &LeaseMap, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    SCOPED_NATIVE_LEASES
        .scope((generation, Arc::clone(leases)), fut)
        .await
}

fn scope_stream(mut inner: ModelStream, generation: u64, leases: LeaseMap) -> ModelStream {
    Box::pin(futures::stream::poll_fn(move |cx| {
        SCOPED_NATIVE_LEASES.sync_scope((generation, Arc::clone(&leases)), || {
            inner.as_mut().poll_next(cx)
        })
    }))
}

macro_rules! lease_wrapper_struct {
    ($name:ident, $trait:path) => {
        struct $name {
            inner: Arc<dyn $trait>,
            generation: u64,
            leases: LeaseMap,
        }

        impl $name {
            fn wrap(
                inner: &Arc<dyn $trait>,
                generation: u64,
                leases: &LeaseMap,
            ) -> Arc<dyn $trait> {
                Arc::new(Self {
                    inner: Arc::clone(inner),
                    generation,
                    leases: Arc::clone(leases),
                })
            }
        }
    };
}

macro_rules! impl_lease_scoped {
    (
        $wrapper:ident for $trait:path {
            $(sync {
                $(fn $sname:ident(&self $(, $sarg:ident : $sty:ty)* $(,)?) -> $sret:ty;)*
            })?
            $(async {
                $(async fn $aname:ident(&self $(, $aarg:ident : $aty:ty)* $(,)?) -> $aret:ty;)*
            })?
            $(extra { $($extra:item)* })?
        }
    ) => {
        lease_wrapper_struct!($wrapper, $trait);

        #[async_trait]
        impl $trait for $wrapper {
            $($(
                fn $sname(&self $(, $sarg : $sty)*) -> $sret {
                    self.inner.$sname($($sarg),*)
                }
            )*)?
            $($(
                async fn $aname(&self $(, $aarg : $aty)*) -> $aret {
                    with_scoped_native_leases(
                        self.generation,
                        &self.leases,
                        self.inner.$aname($($aarg),*),
                    )
                    .await
                }
            )*)?
            $($($extra)*)?
        }
    };
}

/// Returns a cloned contribution set whose executable entries bind `leases`
/// via [`SCOPED_NATIVE_LEASES`] without mutating any shared generation lease.
pub(crate) fn wrap_contributions_with_leases(
    contributions: &ExtensionContributionSet,
    generation: u64,
    leases: &BTreeMap<String, CallLease>,
) -> ExtensionContributionSet {
    let leases = Arc::new(leases.clone());
    let mut wrapped = ExtensionContributionSet::new();
    for entry in &contributions.entries {
        wrapped.push(wrap_entry(entry, generation, &leases));
    }
    wrapped
}

fn wrap_entry(
    entry: &ExtensionContribution,
    generation: u64,
    leases: &LeaseMap,
) -> ExtensionContribution {
    let mut next = entry.clone();
    next.tools = entry
        .tools
        .iter()
        .map(|c| {
            ToolContribution::new(
                c.origin.clone(),
                LeaseScopedTool::wrap(&c.tool, generation, leases),
            )
        })
        .collect();
    next.hooks = entry
        .hooks
        .iter()
        .map(|c| HookContribution {
            hook: LeaseScopedHook::wrap(&c.hook, generation, leases),
            registration: c.registration.clone(),
            points: c.points.clone(),
        })
        .collect();
    next.commands = entry
        .commands
        .iter()
        .map(|cmd| LeaseScopedCommand::wrap(cmd, generation, leases))
        .collect();
    next.middlewares = entry
        .middlewares
        .iter()
        .map(|mw| {
            NamedMiddleware::for_points(
                mw.id.clone(),
                mw.points.iter().copied(),
                LeaseScopedMiddleware::wrap(&mw.middleware, generation, leases),
            )
        })
        .collect();
    next.custom_points = entry
        .custom_points
        .iter()
        .map(|c| {
            CustomPointContribution::new(
                c.point.clone(),
                c.registration.clone(),
                LeaseScopedCustomPointHandler::wrap(&c.handler, generation, leases),
            )
        })
        .collect();
    next.rpc_methods = entry
        .rpc_methods
        .iter()
        .map(|c| {
            RpcMethodContribution::new(
                c.extension_id.clone(),
                c.method.clone(),
                c.required_capability.clone(),
                LeaseScopedServiceHandler::wrap(&c.handler, generation, leases),
            )
        })
        .collect();
    next.providers = entry
        .providers
        .iter()
        .map(|c| {
            ProviderContribution::new(
                c.name.clone(),
                LeaseScopedModelProvider::wrap(&c.provider, generation, leases),
            )
            .with_catalog_models(c.catalog_models.clone())
        })
        .collect();
    next.session_mutations = entry
        .session_mutations
        .iter()
        .map(|(ext_id, handler)| {
            (
                ext_id.clone(),
                LeaseScopedSessionMutationHandler::wrap(handler, generation, leases),
            )
        })
        .collect();
    next.resource_discovery_hooks = entry
        .resource_discovery_hooks
        .iter()
        .map(|hook| LeaseScopedResourceDiscoveryHook::wrap(hook, generation, leases))
        .collect();
    next.compaction_handler = entry
        .compaction_handler
        .as_ref()
        .map(|handler| LeaseScopedCompactionHandler::wrap(handler, generation, leases));
    next
}

lease_wrapper_struct!(LeaseScopedTool, Tool);

#[async_trait]
impl Tool for LeaseScopedTool {
    loom_core::delegate_tool_methods!(self.inner);

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        with_scoped_native_leases(self.generation, &self.leases, self.inner.execute(args, ctx))
            .await
    }
}

impl_lease_scoped!(LeaseScopedHook for Hook {
    sync {
        fn has_model_selection_hook(&self, thinking: bool) -> bool;
    }
    async {
        async fn transform_input(&self, ctx: &ReadonlyContext, input: &mut AgentInput) -> Result<(), LoomError>;
        async fn claim_input(&self, ctx: &ReadonlyContext, input: &AgentInput) -> Result<Option<InputClaimed>, LoomError>;
        async fn transform_context(&self, ctx: &ReadonlyContext, context: &mut ContextTransform<'_>) -> Result<(), LoomError>;
        async fn request_context(&self, ctx: &ReadonlyContext, context: &RequestContext<'_>) -> Result<Vec<ContextItem>, LoomError>;
        async fn convert_to_llm(&self, ctx: &ReadonlyContext, messages: &mut Vec<Message>) -> Result<(), LoomError>;
        async fn before_provider_request(&self, ctx: &ReadonlyContext, request: &mut ModelRequest) -> Result<Verdict, LoomError>;
        async fn after_provider_response(&self, ctx: &ReadonlyContext, message: &mut Message) -> Result<(), LoomError>;
        async fn before_tool_call(&self, ctx: &ReadonlyContext, call: &mut ToolCallPayload) -> Result<ToolGate, LoomError>;
        async fn after_tool_call(&self, ctx: &ReadonlyContext, call: &ToolCallPayload, result: &mut ToolResult) -> Result<ToolResultAction, LoomError>;
        async fn on_turn_end(&self, ctx: &ReadonlyContext, turn: usize, continuation_active: bool) -> Result<TurnEndAction, LoomError>;
        async fn before_settle(&self, ctx: &ReadonlyContext, continuation_active: bool) -> Result<Option<TurnEndAction>, LoomError>;
        async fn compact_before(&self, ctx: &ReadonlyContext, messages: &[Message]) -> Result<Verdict, LoomError>;
        async fn compact_summary(&self, ctx: &ReadonlyContext, messages: &[Message]) -> Result<Option<String>, LoomError>;
        async fn tool_loadout(&self, ctx: &ReadonlyContext, loadout: &mut ToolLoadout) -> Result<(), LoomError>;
        async fn on_system_prompt(&self, ctx: &ReadonlyContext, sections: &mut Vec<PromptSection>) -> Result<(), LoomError>;
        async fn model_select(&self, ctx: &ReadonlyContext, selection: &mut ModelSelectionContext) -> Result<ModelSelectionAction, LoomError>;
        async fn thinking_select(&self, ctx: &ReadonlyContext, selection: &mut ModelSelectionContext) -> Result<ModelSelectionAction, LoomError>;
        async fn provider_headers(&self, ctx: &ReadonlyContext, context: &ProviderHeaderContext) -> Result<Vec<(String, String)>, LoomError>;
        async fn on_event(&self, ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError>;
    }
});

impl_lease_scoped!(LeaseScopedCommand for AbiCommand {
    sync {
        fn spec(&self) -> RichCommandSpec;
        fn supports_completion(&self) -> bool;
    }
    async {
        async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError>;
        async fn complete(&self, prefix: &str, ctx: CommandContext) -> Result<Vec<CommandCompletionItem>, LoomError>;
    }
});

impl_lease_scoped!(LeaseScopedMiddleware for Middleware {
    sync {
        fn name(&self) -> &str;
        fn stream_mode(&self) -> StreamMode;
        fn max_next_calls(&self, point: MiddlewarePoint) -> Option<u32>;
        fn allows_retry_attempt_increment(&self) -> bool;
    }
    async {
        async fn tool_call(&self, ctx: &MiddlewareContext<'_>, call: ToolCallContext, next: Next<ToolCallContext, ToolResult>) -> ToolResult;
        async fn compaction(&self, ctx: &MiddlewareContext<'_>, messages: Vec<Message>, next: Next<Vec<Message>, Result<String, LoomError>>) -> Result<String, LoomError>;
        async fn system_prompt(&self, ctx: &MiddlewareContext<'_>, prompt: SystemPrompt, next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>) -> Result<SystemPrompt, LoomError>;
    }
    extra {
        async fn model_call(
            &self,
            ctx: &MiddlewareContext<'_>,
            request: ModelRequest,
            next: Next<ModelRequest, ModelStream>,
        ) -> ModelStream {
            let inner_stream = with_scoped_native_leases(
                self.generation,
                &self.leases,
                self.inner.model_call(ctx, request, next),
            )
            .await;
            scope_stream(inner_stream, self.generation, Arc::clone(&self.leases))
        }
    }
});

impl_lease_scoped!(LeaseScopedCustomPointHandler for AbiCustomPointHandler {
    async {
        async fn invoke(&self, payload: Value, scope: &AbiExecutionScope, cancel: CancellationToken) -> Result<Value, LoomError>;
    }
});

impl_lease_scoped!(LeaseScopedServiceHandler for ServiceHandler {
    sync {
        fn service_name(&self) -> &str;
        fn required_capability(&self, method: &str) -> Option<&str>;
    }
    async {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError>;
    }
});

lease_wrapper_struct!(LeaseScopedModelProvider, ModelProvider);

impl ModelProvider for LeaseScopedModelProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let leases = Arc::clone(&self.leases);
        let inner_stream = SCOPED_NATIVE_LEASES
            .sync_scope((self.generation, Arc::clone(&leases)), || {
                self.inner.stream(request)
            });
        scope_stream(inner_stream, self.generation, leases)
    }
}

impl_lease_scoped!(LeaseScopedSessionMutationHandler for AbiSessionMutationHandler {
    async {
        async fn before_mutation(&self, mutation: &SessionMutation, scope: &AbiExecutionScope) -> Result<SessionMutationDecision, LoomError>;
    }
});

impl_lease_scoped!(LeaseScopedResourceDiscoveryHook for AbiResourceDiscoveryHook {
    async {
        async fn discover(&self, context: Value, scope: &AbiExecutionScope) -> Result<Value, LoomError>;
    }
});

impl_lease_scoped!(LeaseScopedCompactionHandler for AbiCompactionHandler {
    async {
        async fn compact(&self, request: AbiCompactionRequest, scope: &AbiExecutionScope, cancel: &CancellationToken) -> Result<AbiCompactionResult, LoomError>;
    }
});
