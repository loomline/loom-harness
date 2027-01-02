//! Point-filtering hook decorator and centralized contribution capability
//! validation shared across all runtime adapters.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    AgentInput, ContextItem, ContextTransform, Hook, HookDispatchTarget, HookEvent, HookPoint,
    InputClaimed, LoomError, Message, Middleware, MiddlewareContext, MiddlewarePoint, ModelEvent,
    ModelRequest, ModelSelectionAction, ModelSelectionContext, ModelStream, Next, PromptSection,
    ProviderHeaderContext, ReadonlyContext, RequestContext, StreamMode, SystemPrompt,
    ToolCallContext, ToolCallPayload, ToolGate, ToolLoadout, ToolResult, ToolResultAction,
    TurnEndAction, Verdict,
};
use loom_ext::abi::{
    COMMAND_REGISTER, COMPACTION_REGISTER, ExtensionContribution, ExtensionLoadError,
    HOOK_REGISTER, INPUT_ADMIT, MCP_REGISTER, MIDDLEWARE_REGISTER, MiddlewareKind, PROMPT_MODIFY,
    PROVIDER_REGISTER, RESOURCE_REGISTER, ResourceKind, RuntimeSupportMatrix, SKILL_REGISTER,
    SUBAGENT_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER, TOOL_REGISTER,
    required_data_plane_capability, required_middleware_capability,
    validate_tool_read_only_consistency,
};

/// Decorator that forwards only [`HookPoint`] methods explicitly declared by
/// a [`loom_ext::abi::HookContribution`].
///
/// Any undeclared hook method is a no-op so an extension can never execute
/// hook code outside its declared points and checked data-plane capabilities.
pub struct FilteredPointHook {
    inner: Arc<dyn Hook>,
    points: BTreeSet<HookPoint>,
    target: HookDispatchTarget,
}

impl FilteredPointHook {
    pub fn new(inner: Arc<dyn Hook>, points: BTreeSet<HookPoint>) -> Self {
        Self::with_target(inner, points, HookDispatchTarget::Any)
    }

    pub fn with_target(
        inner: Arc<dyn Hook>,
        points: BTreeSet<HookPoint>,
        target: HookDispatchTarget,
    ) -> Self {
        Self {
            inner,
            points,
            target,
        }
    }

    pub fn points(&self) -> &BTreeSet<HookPoint> {
        &self.points
    }

    fn allows(&self, point: HookPoint) -> bool {
        self.target != HookDispatchTarget::NotifyOnly && self.points.contains(&point)
    }

    fn allows_notify(&self, point: HookPoint) -> bool {
        self.target != HookDispatchTarget::PointOnly && self.points.contains(&point)
    }
}

#[async_trait]
impl Hook for FilteredPointHook {
    async fn transform_input(
        &self,
        ctx: &ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        if !self.allows(HookPoint::InputTransform) {
            return Ok(());
        }
        self.inner.transform_input(ctx, input).await
    }

    async fn claim_input(
        &self,
        ctx: &ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        if !self.allows(HookPoint::InputClaim) {
            return Ok(None);
        }
        self.inner.claim_input(ctx, input).await
    }

    async fn transform_context(
        &self,
        ctx: &ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        if !self.allows(HookPoint::ContextTransform) {
            return Ok(());
        }
        self.inner.transform_context(ctx, context).await
    }

    async fn request_context(
        &self,
        ctx: &ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        if !self.allows(HookPoint::ContextInject) {
            return Ok(Vec::new());
        }
        self.inner.request_context(ctx, context).await
    }

    async fn convert_to_llm(
        &self,
        ctx: &ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        if !self.allows(HookPoint::ModelConvert) {
            return Ok(());
        }
        self.inner.convert_to_llm(ctx, messages).await
    }

    async fn before_provider_request(
        &self,
        ctx: &ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        if !self.allows(HookPoint::ModelRequest) {
            return Ok(Verdict::Continue);
        }
        self.inner.before_provider_request(ctx, request).await
    }

    async fn after_provider_response(
        &self,
        ctx: &ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        if !self.allows(HookPoint::ModelResponse) {
            return Ok(());
        }
        self.inner.after_provider_response(ctx, message).await
    }

    async fn before_tool_call(
        &self,
        ctx: &ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if !self.allows(HookPoint::ToolBefore) {
            return Ok(ToolGate::Allow);
        }
        self.inner.before_tool_call(ctx, call).await
    }

    async fn after_tool_call(
        &self,
        ctx: &ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if !self.allows(HookPoint::ToolAfter) {
            return Ok(ToolResultAction::Continue);
        }
        self.inner.after_tool_call(ctx, call, result).await
    }

    async fn on_turn_end(
        &self,
        ctx: &ReadonlyContext,
        turn: usize,
        continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        if !self.allows(HookPoint::TurnEnd) {
            return Ok(TurnEndAction::default());
        }
        self.inner.on_turn_end(ctx, turn, continuation_active).await
    }

    async fn before_settle(
        &self,
        ctx: &ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        if !self.allows(HookPoint::RunBeforeSettle) {
            return Ok(None);
        }
        self.inner.before_settle(ctx, continuation_active).await
    }

    async fn compact_before(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        if !self.allows(HookPoint::CompactBefore) {
            return Ok(Verdict::Continue);
        }
        self.inner.compact_before(ctx, messages).await
    }

    async fn compact_summary(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        if !self.allows(HookPoint::CompactSummary) {
            return Ok(None);
        }
        self.inner.compact_summary(ctx, messages).await
    }

    async fn tool_loadout(
        &self,
        ctx: &ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        if !self.allows(HookPoint::ToolLoadout) {
            return Ok(());
        }
        self.inner.tool_loadout(ctx, loadout).await
    }

    async fn on_system_prompt(
        &self,
        ctx: &ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        if !self.allows(HookPoint::PromptAssemble) {
            return Ok(());
        }
        self.inner.on_system_prompt(ctx, sections).await
    }

    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        let point = if thinking {
            HookPoint::ModelThinking
        } else {
            HookPoint::ModelSelect
        };
        self.allows(point) && self.inner.has_model_selection_hook(thinking)
    }

    async fn model_select(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if !self.allows(HookPoint::ModelSelect) {
            return Ok(ModelSelectionAction::Continue);
        }
        self.inner.model_select(ctx, selection).await
    }

    async fn thinking_select(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if !self.allows(HookPoint::ModelThinking) {
            return Ok(ModelSelectionAction::Continue);
        }
        self.inner.thinking_select(ctx, selection).await
    }

    async fn provider_headers(
        &self,
        ctx: &ReadonlyContext,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        if !self.allows(HookPoint::ModelHeaders) {
            return Ok(Vec::new());
        }
        self.inner.provider_headers(ctx, context).await
    }

    async fn on_event(&self, ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError> {
        if !self.allows_notify(event.point()) {
            return Ok(());
        }
        self.inner.on_event(ctx, event).await
    }
}

/// Decorator that forwards only [`MiddlewarePoint`] methods explicitly
/// declared on a [`loom_ext::abi::NamedMiddleware`].
///
/// Undeclared points pass straight through to `next` so an extension can
/// never execute middleware code outside its checked data-plane capabilities.
pub struct FilteredPointMiddleware {
    inner: Arc<dyn Middleware>,
    points: BTreeSet<MiddlewarePoint>,
}

impl FilteredPointMiddleware {
    pub fn new(inner: Arc<dyn Middleware>, points: BTreeSet<MiddlewarePoint>) -> Self {
        Self { inner, points }
    }

    pub fn points(&self) -> &BTreeSet<MiddlewarePoint> {
        &self.points
    }

    fn allows(&self, point: MiddlewarePoint) -> bool {
        self.points.contains(&point)
    }
}

#[async_trait]
impl Middleware for FilteredPointMiddleware {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn stream_mode(&self) -> StreamMode {
        if self.allows(MiddlewarePoint::ModelCall) {
            self.inner.stream_mode()
        } else {
            StreamMode::Passthrough
        }
    }

    fn max_next_calls(&self, point: MiddlewarePoint) -> Option<u32> {
        if self.allows(point) {
            self.inner.max_next_calls(point)
        } else {
            Some(1)
        }
    }

    fn allows_retry_attempt_increment(&self) -> bool {
        self.allows(MiddlewarePoint::ModelCall) && self.inner.allows_retry_attempt_increment()
    }

    async fn model_call(
        &self,
        ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        if !self.allows(MiddlewarePoint::ModelCall) {
            return match next.call(request).await {
                Ok(stream) => stream,
                Err(error) => Box::pin(futures::stream::once(
                    async move { ModelEvent::Error(error) },
                )),
            };
        }
        self.inner.model_call(ctx, request, next).await
    }

    async fn tool_call(
        &self,
        ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        if !self.allows(MiddlewarePoint::ToolCall) {
            return match next.call(call).await {
                Ok(result) => result,
                Err(error) => ToolResult::with_error(error.clone(), error.message),
            };
        }
        self.inner.tool_call(ctx, call, next).await
    }

    async fn compaction(
        &self,
        ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        if !self.allows(MiddlewarePoint::Compaction) {
            return next.call(messages).await?;
        }
        self.inner.compaction(ctx, messages, next).await
    }

    async fn system_prompt(
        &self,
        ctx: &MiddlewareContext<'_>,
        prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        if !self.allows(MiddlewarePoint::SystemPrompt) {
            return next.call(prompt).await?;
        }
        self.inner.system_prompt(ctx, prompt, next).await
    }
}

/// Wraps every contributed hook in a [`FilteredPointHook`] enforcing its
/// declared [`HookPoint`] set and [`HookDispatchTarget`] at runtime.
pub fn wrap_contribution_hooks(entry: &mut ExtensionContribution) {
    for hook in &mut entry.hooks {
        let inner = Arc::clone(&hook.hook);
        let points = hook.points.clone();
        let target = hook.registration.target;
        hook.hook = Arc::new(FilteredPointHook::with_target(inner, points, target));
    }
}

/// Wraps every contributed middleware in a [`FilteredPointMiddleware`]
/// enforcing its declared [`MiddlewarePoint`] set at runtime.
pub fn wrap_contribution_middlewares(entry: &mut ExtensionContribution) {
    for middleware in &mut entry.middlewares {
        let inner = Arc::clone(&middleware.middleware);
        let points = middleware.points.clone();
        middleware.middleware = Arc::new(FilteredPointMiddleware::new(inner, points));
    }
}

/// Enforces all contribution invariants, registration capabilities, data-plane
/// hook capabilities, and adapter support-matrix rules centrally across all
/// [`loom_ext::abi::RuntimeAdapter`] implementations.
pub fn validate_contribution_capabilities(
    extension_id: &str,
    runtime_kind: &str,
    contribution: &ExtensionContribution,
    grants: &BTreeSet<String>,
    support_matrix: &RuntimeSupportMatrix,
) -> Result<(), ExtensionLoadError> {
    for tool in &contribution.tools {
        validate_tool_read_only_consistency(tool.tool.as_ref())
            .map_err(|err| ExtensionLoadError::new(extension_id, runtime_kind, err.message))?;
    }
    contribution
        .validate()
        .map_err(|err| ExtensionLoadError::new(extension_id, runtime_kind, err.message))?;

    if !contribution.tools.is_empty() && !grants.contains(TOOL_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("tool registration requires capability `{TOOL_REGISTER}`"),
        ));
    }
    if !contribution.tool_groups.is_empty() && !grants.contains(TOOL_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("tool group registration requires capability `{TOOL_REGISTER}`"),
        ));
    }
    if !contribution.prompt_sections.is_empty() && !grants.contains(PROMPT_MODIFY) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("prompt section registration requires capability `{PROMPT_MODIFY}`"),
        ));
    }
    if !contribution.mcp_servers.is_empty() && !grants.contains(MCP_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("MCP server registration requires capability `{MCP_REGISTER}`"),
        ));
    }
    if !contribution.input_admission_predicates.is_empty() && !grants.contains(INPUT_ADMIT) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("input admission predicate registration requires capability `{INPUT_ADMIT}`"),
        ));
    }
    if !contribution.hooks.is_empty() && !grants.contains(HOOK_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("hook registration requires capability `{HOOK_REGISTER}`"),
        ));
    }
    if !contribution.session_mutations.is_empty() {
        if !support_matrix.supports_session_mutations {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!("session mutations are not supported by runtime `{runtime_kind}`"),
            ));
        }
        if !grants.contains(HOOK_REGISTER) {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!("session mutation registration requires capability `{HOOK_REGISTER}`"),
            ));
        }
    }
    if !contribution.resource_discovery_hooks.is_empty() && !grants.contains(HOOK_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("resource discovery hook registration requires capability `{HOOK_REGISTER}`"),
        ));
    }
    if !contribution.rpc_methods.is_empty() && !support_matrix.supports_rpc_methods {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("RPC method registration is not supported by runtime `{runtime_kind}`"),
        ));
    }
    for hook in &contribution.hooks {
        for &point in &hook.points {
            if !support_matrix.supports_hook(point) {
                return Err(ExtensionLoadError::new(
                    extension_id,
                    runtime_kind,
                    format!(
                        "hook point `{}` is not supported by runtime `{runtime_kind}`",
                        point.as_str()
                    ),
                ));
            }
            if let Some(cap) = required_data_plane_capability(point)
                && !grants.contains(cap)
            {
                return Err(ExtensionLoadError::new(
                    extension_id,
                    runtime_kind,
                    format!(
                        "hook point `{}` requires capability `{cap}`",
                        point.as_str()
                    ),
                ));
            }
        }
    }
    if !contribution.middlewares.is_empty() && !grants.contains(MIDDLEWARE_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("middleware registration requires capability `{MIDDLEWARE_REGISTER}`"),
        ));
    }
    for middleware in &contribution.middlewares {
        if middleware.points.is_empty() {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!(
                    "middleware `{}` must declare at least one middleware point",
                    middleware.id
                ),
            ));
        }
        for &point in &middleware.points {
            let kind = match point {
                MiddlewarePoint::ModelCall => MiddlewareKind::ModelCall,
                MiddlewarePoint::ToolCall => MiddlewareKind::ToolCall,
                MiddlewarePoint::Compaction => MiddlewareKind::Compaction,
                MiddlewarePoint::SystemPrompt => MiddlewareKind::SystemPrompt,
            };
            if !support_matrix.supports_middleware(kind) {
                return Err(ExtensionLoadError::new(
                    extension_id,
                    runtime_kind,
                    format!(
                        "middleware `{}` point `{}` is not supported by runtime `{runtime_kind}`",
                        middleware.id,
                        point.as_str()
                    ),
                ));
            }
            let cap = required_middleware_capability(point);
            if !grants.contains(cap) {
                return Err(ExtensionLoadError::new(
                    extension_id,
                    runtime_kind,
                    format!(
                        "middleware `{}` point `{}` requires capability `{cap}`",
                        middleware.id,
                        point.as_str()
                    ),
                ));
            }
        }
    }
    if !contribution.commands.is_empty() && !grants.contains(COMMAND_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("command registration requires capability `{COMMAND_REGISTER}`"),
        ));
    }
    if !contribution.providers.is_empty() && !grants.contains(PROVIDER_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("provider registration requires capability `{PROVIDER_REGISTER}`"),
        ));
    }
    if !contribution.subagents.is_empty() && !grants.contains(SUBAGENT_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("subagent registration requires capability `{SUBAGENT_REGISTER}`"),
        ));
    }
    if contribution.compaction_handler.is_some() && !grants.contains(COMPACTION_REGISTER) {
        return Err(ExtensionLoadError::new(
            extension_id,
            runtime_kind,
            format!("compaction handler requires capability `{COMPACTION_REGISTER}`"),
        ));
    }
    if !contribution.custom_points.is_empty() {
        if !support_matrix.supports_custom_points {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!("custom points are not supported by runtime `{runtime_kind}`"),
            ));
        }
        if !grants.contains(HOOK_REGISTER) {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!("custom point registration requires capability `{HOOK_REGISTER}`"),
            ));
        }
        for sub in &contribution.custom_points {
            if loom_ext::abi::is_reserved_point_name(&sub.point) {
                return Err(ExtensionLoadError::new(
                    extension_id,
                    runtime_kind,
                    format!(
                        "custom point `{}` collides with a reserved built-in hook or lifecycle event",
                        sub.point
                    ),
                ));
            }
        }
    }
    validate_resource_capabilities(extension_id, runtime_kind, contribution, grants)?;
    Ok(())
}

/// Validates resource contribution capabilities against `grants`.
pub fn validate_resource_capabilities(
    extension_id: &str,
    runtime_kind: &str,
    contribution: &ExtensionContribution,
    grants: &BTreeSet<String>,
) -> Result<(), ExtensionLoadError> {
    for resource in &contribution.resources {
        if resource.name.trim().is_empty() {
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!("extension `{extension_id}` registered a resource with an empty name"),
            ));
        }
        let allowed = match &resource.kind {
            ResourceKind::Skill => {
                grants.contains(SKILL_REGISTER) || grants.contains(RESOURCE_REGISTER)
            }
            ResourceKind::Prompt => {
                grants.contains(TEMPLATE_REGISTER) || grants.contains(RESOURCE_REGISTER)
            }
            ResourceKind::Theme => {
                grants.contains(THEME_REGISTER) || grants.contains(RESOURCE_REGISTER)
            }
            ResourceKind::Custom(_) => grants.contains(RESOURCE_REGISTER),
        };
        if !allowed {
            let required = match &resource.kind {
                ResourceKind::Skill => format!("{SKILL_REGISTER}` or `{RESOURCE_REGISTER}"),
                ResourceKind::Prompt => format!("{TEMPLATE_REGISTER}` or `{RESOURCE_REGISTER}"),
                ResourceKind::Theme => format!("{THEME_REGISTER}` or `{RESOURCE_REGISTER}"),
                ResourceKind::Custom(_) => RESOURCE_REGISTER.to_string(),
            };
            return Err(ExtensionLoadError::new(
                extension_id,
                runtime_kind,
                format!(
                    "resource `{}` requires capability `{required}`",
                    resource.name
                ),
            ));
        }
    }
    Ok(())
}
