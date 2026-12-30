//! Task-local lease scoping wrappers returned by
//! [`StaticAdapterGeneration::with_call_leases`](crate::StaticAdapterGeneration).
//!
//! Each wrapper binds a call's immutable lease snapshot onto a task-local slot
//! for the duration of that call so concurrent scopes and custom-point
//! dispatches never mutate or clobber a generation's live `active_lease`.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ContextItem, ContextTransform, ExecutionMode, Hook, HookEvent,
    InputClaimed, LoomError, Message, Middleware, MiddlewareContext, MiddlewarePoint,
    ModelProvider, ModelRequest, ModelSelectionAction, ModelSelectionContext, ModelStream, Next,
    PromptSection, ProviderHeaderContext, ReplaySafety, RequestContext, ResultCompactability,
    StreamMode, SystemPrompt, Tool, ToolAnnotations, ToolCallContext, ToolCallPayload, ToolContext,
    ToolExposure, ToolGate, ToolLoadout, ToolResult, ToolResultAction, ToolScope, ToolSpec,
    TurnEndAction, Verdict,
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

tokio::task_local! {
    static SCOPED_NATIVE_LEASES: (u64, Arc<BTreeMap<String, CallLease>>);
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

async fn with_scoped_native_leases<F, T>(
    generation: u64,
    leases: &Arc<BTreeMap<String, CallLease>>,
    fut: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    SCOPED_NATIVE_LEASES
        .scope((generation, Arc::clone(leases)), fut)
        .await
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
    leases: &Arc<BTreeMap<String, CallLease>>,
) -> ExtensionContribution {
    let mut next = entry.clone();
    next.tools = entry
        .tools
        .iter()
        .map(|contrib| {
            ToolContribution::new(
                contrib.origin.clone(),
                Arc::new(LeaseScopedTool {
                    inner: Arc::clone(&contrib.tool),
                    generation,
                    leases: Arc::clone(leases),
                }),
            )
        })
        .collect();
    next.hooks = entry
        .hooks
        .iter()
        .map(|contrib| HookContribution {
            hook: Arc::new(LeaseScopedHook {
                inner: Arc::clone(&contrib.hook),
                generation,
                leases: Arc::clone(leases),
            }),
            registration: contrib.registration.clone(),
            points: contrib.points.clone(),
        })
        .collect();
    next.commands = entry
        .commands
        .iter()
        .map(|cmd| {
            Arc::new(LeaseScopedCommand {
                inner: Arc::clone(cmd),
                generation,
                leases: Arc::clone(leases),
            }) as Arc<dyn AbiCommand>
        })
        .collect();
    next.middlewares = entry
        .middlewares
        .iter()
        .map(|mw| {
            NamedMiddleware::for_points(
                mw.id.clone(),
                mw.points.iter().copied(),
                Arc::new(LeaseScopedMiddleware {
                    inner: Arc::clone(&mw.middleware),
                    generation,
                    leases: Arc::clone(leases),
                }),
            )
        })
        .collect();
    next.custom_points = entry
        .custom_points
        .iter()
        .map(|contrib| {
            CustomPointContribution::new(
                contrib.point.clone(),
                contrib.registration.clone(),
                Arc::new(LeaseScopedCustomPointHandler {
                    inner: Arc::clone(&contrib.handler),
                    generation,
                    leases: Arc::clone(leases),
                }),
            )
        })
        .collect();
    next.rpc_methods = entry
        .rpc_methods
        .iter()
        .map(|contrib| {
            RpcMethodContribution::new(
                contrib.extension_id.clone(),
                contrib.method.clone(),
                contrib.required_capability.clone(),
                Arc::new(LeaseScopedServiceHandler {
                    inner: Arc::clone(&contrib.handler),
                    generation,
                    leases: Arc::clone(leases),
                }),
            )
        })
        .collect();
    next.providers = entry
        .providers
        .iter()
        .map(|contrib| {
            ProviderContribution::new(
                contrib.name.clone(),
                Arc::new(LeaseScopedModelProvider {
                    inner: Arc::clone(&contrib.provider),
                    generation,
                    leases: Arc::clone(leases),
                }),
            )
            .with_catalog_models(contrib.catalog_models.clone())
        })
        .collect();
    next.session_mutations = entry
        .session_mutations
        .iter()
        .map(|(ext_id, handler)| {
            (
                ext_id.clone(),
                Arc::new(LeaseScopedSessionMutationHandler {
                    inner: Arc::clone(handler),
                    generation,
                    leases: Arc::clone(leases),
                }) as Arc<dyn AbiSessionMutationHandler>,
            )
        })
        .collect();
    next.resource_discovery_hooks = entry
        .resource_discovery_hooks
        .iter()
        .map(|hook| {
            Arc::new(LeaseScopedResourceDiscoveryHook {
                inner: Arc::clone(hook),
                generation,
                leases: Arc::clone(leases),
            }) as Arc<dyn AbiResourceDiscoveryHook>
        })
        .collect();
    next.compaction_handler = entry.compaction_handler.as_ref().map(|handler| {
        Arc::new(LeaseScopedCompactionHandler {
            inner: Arc::clone(handler),
            generation,
            leases: Arc::clone(leases),
        }) as Arc<dyn AbiCompactionHandler>
    });
    next
}

struct LeaseScopedTool {
    inner: Arc<dyn Tool>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl Tool for LeaseScopedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    fn timeout(&self) -> Option<Duration> {
        self.inner.timeout()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.inner.execution_mode()
    }

    fn scope(&self) -> ToolScope {
        self.inner.scope()
    }

    fn exposure(&self) -> ToolExposure {
        self.inner.exposure()
    }

    fn namespace(&self) -> Option<&str> {
        self.inner.namespace()
    }

    fn default_active(&self) -> bool {
        self.inner.default_active()
    }

    fn annotations(&self) -> ToolAnnotations {
        self.inner.annotations()
    }

    fn result_compactability(&self) -> ResultCompactability {
        self.inner.result_compactability()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }

    fn replay_safety(&self) -> ReplaySafety {
        self.inner.replay_safety()
    }

    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn as_any(&self) -> Option<&dyn Any> {
        self.inner.as_any()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        with_scoped_native_leases(self.generation, &self.leases, self.inner.execute(args, ctx))
            .await
    }
}

struct LeaseScopedHook {
    inner: Arc<dyn Hook>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl Hook for LeaseScopedHook {
    async fn transform_input(
        &self,
        ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.transform_input(ctx, input),
        )
        .await
    }

    async fn claim_input(
        &self,
        ctx: &loom_core::ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.claim_input(ctx, input),
        )
        .await
    }

    async fn transform_context(
        &self,
        ctx: &loom_core::ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.transform_context(ctx, context),
        )
        .await
    }

    async fn request_context(
        &self,
        ctx: &loom_core::ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.request_context(ctx, context),
        )
        .await
    }

    async fn convert_to_llm(
        &self,
        ctx: &loom_core::ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.convert_to_llm(ctx, messages),
        )
        .await
    }

    async fn before_provider_request(
        &self,
        ctx: &loom_core::ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.before_provider_request(ctx, request),
        )
        .await
    }

    async fn after_provider_response(
        &self,
        ctx: &loom_core::ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.after_provider_response(ctx, message),
        )
        .await
    }

    async fn before_tool_call(
        &self,
        ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.before_tool_call(ctx, call),
        )
        .await
    }

    async fn after_tool_call(
        &self,
        ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.after_tool_call(ctx, call, result),
        )
        .await
    }

    async fn on_turn_end(
        &self,
        ctx: &loom_core::ReadonlyContext,
        turn: usize,
        continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.on_turn_end(ctx, turn, continuation_active),
        )
        .await
    }

    async fn before_settle(
        &self,
        ctx: &loom_core::ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.before_settle(ctx, continuation_active),
        )
        .await
    }

    async fn compact_before(
        &self,
        ctx: &loom_core::ReadonlyContext,
        messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.compact_before(ctx, messages),
        )
        .await
    }

    async fn compact_summary(
        &self,
        ctx: &loom_core::ReadonlyContext,
        messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.compact_summary(ctx, messages),
        )
        .await
    }

    async fn tool_loadout(
        &self,
        ctx: &loom_core::ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.tool_loadout(ctx, loadout),
        )
        .await
    }

    async fn on_system_prompt(
        &self,
        ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.on_system_prompt(ctx, sections),
        )
        .await
    }

    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        self.inner.has_model_selection_hook(thinking)
    }

    async fn model_select(
        &self,
        ctx: &loom_core::ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.model_select(ctx, selection),
        )
        .await
    }

    async fn thinking_select(
        &self,
        ctx: &loom_core::ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.thinking_select(ctx, selection),
        )
        .await
    }

    async fn provider_headers(
        &self,
        ctx: &loom_core::ReadonlyContext,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.provider_headers(ctx, context),
        )
        .await
    }

    async fn on_event(
        &self,
        ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.on_event(ctx, event),
        )
        .await
    }
}

struct LeaseScopedCommand {
    inner: Arc<dyn AbiCommand>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl AbiCommand for LeaseScopedCommand {
    fn spec(&self) -> RichCommandSpec {
        self.inner.spec()
    }

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        with_scoped_native_leases(self.generation, &self.leases, self.inner.execute(args, ctx))
            .await
    }

    fn supports_completion(&self) -> bool {
        self.inner.supports_completion()
    }

    async fn complete(
        &self,
        prefix: &str,
        ctx: CommandContext,
    ) -> Result<Vec<CommandCompletionItem>, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.complete(prefix, ctx),
        )
        .await
    }
}

struct LeaseScopedMiddleware {
    inner: Arc<dyn Middleware>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl Middleware for LeaseScopedMiddleware {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn stream_mode(&self) -> StreamMode {
        self.inner.stream_mode()
    }

    fn max_next_calls(&self, point: MiddlewarePoint) -> Option<u32> {
        self.inner.max_next_calls(point)
    }

    async fn model_call(
        &self,
        ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let generation = self.generation;
        let leases = Arc::clone(&self.leases);
        let mut inner_stream = with_scoped_native_leases(
            generation,
            &leases,
            self.inner.model_call(ctx, request, next),
        )
        .await;
        Box::pin(futures::stream::poll_fn(move |cx| {
            SCOPED_NATIVE_LEASES.sync_scope((generation, Arc::clone(&leases)), || {
                inner_stream.as_mut().poll_next(cx)
            })
        }))
    }

    async fn tool_call(
        &self,
        ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.tool_call(ctx, call, next),
        )
        .await
    }

    async fn compaction(
        &self,
        ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.compaction(ctx, messages, next),
        )
        .await
    }

    async fn system_prompt(
        &self,
        ctx: &MiddlewareContext<'_>,
        prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.system_prompt(ctx, prompt, next),
        )
        .await
    }
}

struct LeaseScopedCustomPointHandler {
    inner: Arc<dyn AbiCustomPointHandler>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl AbiCustomPointHandler for LeaseScopedCustomPointHandler {
    async fn invoke(
        &self,
        payload: Value,
        scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.invoke(payload, scope, cancel),
        )
        .await
    }
}

struct LeaseScopedServiceHandler {
    inner: Arc<dyn ServiceHandler>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl ServiceHandler for LeaseScopedServiceHandler {
    fn service_name(&self) -> &str {
        self.inner.service_name()
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        self.inner.required_capability(method)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        with_scoped_native_leases(self.generation, &self.leases, self.inner.invoke(call)).await
    }
}

struct LeaseScopedModelProvider {
    inner: Arc<dyn ModelProvider>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

impl ModelProvider for LeaseScopedModelProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let generation = self.generation;
        let leases = Arc::clone(&self.leases);
        let mut inner_stream = SCOPED_NATIVE_LEASES
            .sync_scope((generation, Arc::clone(&leases)), || {
                self.inner.stream(request)
            });
        Box::pin(futures::stream::poll_fn(move |cx| {
            SCOPED_NATIVE_LEASES.sync_scope((generation, Arc::clone(&leases)), || {
                inner_stream.as_mut().poll_next(cx)
            })
        }))
    }
}

struct LeaseScopedSessionMutationHandler {
    inner: Arc<dyn AbiSessionMutationHandler>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl AbiSessionMutationHandler for LeaseScopedSessionMutationHandler {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.before_mutation(mutation, scope),
        )
        .await
    }
}

struct LeaseScopedResourceDiscoveryHook {
    inner: Arc<dyn AbiResourceDiscoveryHook>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl AbiResourceDiscoveryHook for LeaseScopedResourceDiscoveryHook {
    async fn discover(
        &self,
        context: Value,
        scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.discover(context, scope),
        )
        .await
    }
}

struct LeaseScopedCompactionHandler {
    inner: Arc<dyn AbiCompactionHandler>,
    generation: u64,
    leases: Arc<BTreeMap<String, CallLease>>,
}

#[async_trait]
impl AbiCompactionHandler for LeaseScopedCompactionHandler {
    async fn compact(
        &self,
        request: AbiCompactionRequest,
        scope: &AbiExecutionScope,
        cancel: &CancellationToken,
    ) -> Result<AbiCompactionResult, LoomError> {
        with_scoped_native_leases(
            self.generation,
            &self.leases,
            self.inner.compact(request, scope, cancel),
        )
        .await
    }
}
