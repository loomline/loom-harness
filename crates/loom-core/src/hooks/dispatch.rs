use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
use crate::execution::ReadonlyContext;
use crate::loadout::ToolLoadout;
use crate::message::{AgentInput, Message, ToolResult};
use crate::provider::ModelRequest;

use super::catalog::{HookEvent, HookPoint};
use super::decisions::{
    ContextItem, ContextTransform, InputClaimed, ModelSelectionContext, PromptSections,
    ProviderHeaderContext, RequestContext, ToolCallPayload, ToolGate, ToolResultAction,
    TurnControl, TurnEndAction, Verdict,
};
use super::registry::{HookRegistry, apply_selection_action};

impl HookRegistry {
    pub async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
        self.transform_input_with_ctx(&ReadonlyContext::default(), input)
            .await
    }

    pub async fn transform_input_with_cancel(
        &self,
        input: &mut AgentInput,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.transform_input_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), input)
            .await
    }

    pub async fn transform_input_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::InputTransform) {
                continue;
            }
            self.call_entry(
                entry,
                HookPoint::InputTransform,
                ctx.cancel(),
                entry.hook.transform_input(ctx, input),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn claim_input(&self, input: &AgentInput) -> Result<Option<InputClaimed>, LoomError> {
        self.claim_input_with_ctx(&ReadonlyContext::default(), input)
            .await
    }

    pub async fn claim_input_with_cancel(
        &self,
        input: &AgentInput,
        cancel: &CancellationToken,
    ) -> Result<Option<InputClaimed>, LoomError> {
        self.claim_input_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), input)
            .await
    }

    pub async fn claim_input_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::InputClaim) {
                continue;
            }
            if let Some(Some(claimed)) = self
                .call_entry(
                    entry,
                    HookPoint::InputClaim,
                    ctx.cancel(),
                    entry.hook.claim_input(ctx, input),
                )
                .await?
            {
                self.inner.lock_audit().record_audit(
                    HookPoint::InputClaim,
                    &entry.registration.name,
                    "handled",
                    claimed.message.clone(),
                    None,
                );
                return Ok(Some(claimed));
            }
        }
        Ok(None)
    }

    pub async fn transform_context(
        &self,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        self.transform_context_with_ctx(&ReadonlyContext::default(), context)
            .await
    }

    pub async fn transform_context_with_cancel(
        &self,
        context: &mut ContextTransform<'_>,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.transform_context_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), context)
            .await
    }

    pub async fn transform_context_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ContextTransform) {
                continue;
            }
            self.call_entry(
                entry,
                HookPoint::ContextTransform,
                ctx.cancel(),
                entry.hook.transform_context(ctx, context),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn request_context(
        &self,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        self.request_context_with_ctx(&ReadonlyContext::default(), context)
            .await
    }

    pub async fn request_context_with_cancel(
        &self,
        context: &RequestContext<'_>,
        cancel: &CancellationToken,
    ) -> Result<Vec<ContextItem>, LoomError> {
        self.request_context_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), context)
            .await
    }

    pub async fn request_context_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let plan = self.inner.snapshot();
        let mut items = Vec::new();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ContextInject) {
                continue;
            }
            if let Some(mut more) = self
                .call_entry(
                    entry,
                    HookPoint::ContextInject,
                    ctx.cancel(),
                    entry.hook.request_context(ctx, context),
                )
                .await?
            {
                items.append(&mut more);
            }
        }
        Ok(items)
    }

    pub async fn convert_to_llm(&self, messages: &mut Vec<Message>) -> Result<(), LoomError> {
        self.convert_to_llm_with_ctx(&ReadonlyContext::default(), messages)
            .await
    }

    pub async fn convert_to_llm_with_cancel(
        &self,
        messages: &mut Vec<Message>,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.convert_to_llm_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), messages)
            .await
    }

    pub async fn convert_to_llm_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ModelConvert) {
                continue;
            }
            self.call_entry(
                entry,
                HookPoint::ModelConvert,
                ctx.cancel(),
                entry.hook.convert_to_llm(ctx, messages),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        let ctx = ReadonlyContext::from_cancel(request.attempt.cancel.clone());
        self.before_provider_request_with_ctx(&ctx, request).await
    }

    pub async fn before_provider_request_with_cancel(
        &self,
        request: &mut ModelRequest,
        cancel: &CancellationToken,
    ) -> Result<Verdict, LoomError> {
        let ctx = ReadonlyContext::from_cancel(cancel.clone());
        self.before_provider_request_with_ctx(&ctx, request).await
    }

    pub async fn before_provider_request_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        self.dispatch_before_provider_request(ctx, request, false)
            .await
    }

    /// Re-evaluate `model.request` hooks on a post-middleware rewritten
    /// candidate without skipping `once: true` registrations that already ran
    /// during initial request assembly.
    pub async fn recheck_before_provider_request_with_cancel(
        &self,
        request: &mut ModelRequest,
        cancel: &CancellationToken,
    ) -> Result<Verdict, LoomError> {
        let ctx = ReadonlyContext::from_cancel(cancel.clone());
        self.dispatch_before_provider_request(&ctx, request, true)
            .await
    }

    pub async fn recheck_before_provider_request_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        self.dispatch_before_provider_request(ctx, request, true)
            .await
    }

    async fn dispatch_before_provider_request(
        &self,
        ctx: &ReadonlyContext,
        request: &mut ModelRequest,
        ignore_once: bool,
    ) -> Result<Verdict, LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            let dispatch = if ignore_once {
                self.should_dispatch_ignoring_once(entry, HookPoint::ModelRequest)
            } else {
                self.should_dispatch(entry, HookPoint::ModelRequest)
            };
            if !dispatch {
                continue;
            }
            if let Some(verdict) = self
                .call_entry(
                    entry,
                    HookPoint::ModelRequest,
                    ctx.cancel(),
                    entry.hook.before_provider_request(ctx, request),
                )
                .await?
            {
                match verdict {
                    Verdict::Continue => {}
                    decision => {
                        let (tag, reason) = match &decision {
                            Verdict::Deny { reason } => ("deny", Some(reason.clone())),
                            Verdict::Ask { reason } => ("ask", Some(reason.clone())),
                            Verdict::Continue => unreachable!(),
                        };
                        self.inner.lock_audit().record_audit(
                            HookPoint::ModelRequest,
                            &entry.registration.name,
                            tag,
                            reason,
                            None,
                        );
                        return Ok(decision);
                    }
                }
            }
        }
        Ok(Verdict::Continue)
    }

    pub async fn after_provider_response(&self, message: &mut Message) -> Result<(), LoomError> {
        self.after_provider_response_with_ctx(&ReadonlyContext::default(), message)
            .await
    }

    pub async fn after_provider_response_with_cancel(
        &self,
        message: &mut Message,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.after_provider_response_with_ctx(
            &ReadonlyContext::from_cancel(cancel.clone()),
            message,
        )
        .await
    }

    pub async fn after_provider_response_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ModelResponse) {
                continue;
            }
            self.call_entry(
                entry,
                HookPoint::ModelResponse,
                ctx.cancel(),
                entry.hook.after_provider_response(ctx, message),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn before_tool_call_with<F>(
        &self,
        call: &mut ToolCallPayload,
        refresh: F,
    ) -> Result<ToolGate, LoomError>
    where
        F: FnMut(&mut ToolCallPayload) -> Result<(), LoomError>,
    {
        let ctx = ReadonlyContext::from_cancel(call.cancel.clone());
        self.before_tool_call_with_ctx(&ctx, call, refresh).await
    }

    pub async fn before_tool_call_with_ctx<F>(
        &self,
        ctx: &ReadonlyContext,
        call: &mut ToolCallPayload,
        mut refresh: F,
    ) -> Result<ToolGate, LoomError>
    where
        F: FnMut(&mut ToolCallPayload) -> Result<(), LoomError>,
    {
        let plan = self.inner.snapshot();
        // Defer `ToolGate::Ask` so later hooks (for example loop-guard
        // escalations returning `DenyToModel`, `Unavailable`, `AbortRun`, or
        // an error) cannot be silently masked by an earlier `Ask`.
        let mut pending_ask: Option<String> = None;
        for entry in plan.iter() {
            if !self.should_dispatch_tool(entry, HookPoint::ToolBefore, call) {
                continue;
            }
            refresh(call)?;
            if let Some(gate) = self
                .call_entry(
                    entry,
                    HookPoint::ToolBefore,
                    ctx.cancel(),
                    entry.hook.before_tool_call(ctx, call),
                )
                .await?
            {
                match gate {
                    ToolGate::Allow => {}
                    ToolGate::Rewrite { arguments } => {
                        call.arguments = arguments;
                        self.inner.lock_audit().record_audit(
                            HookPoint::ToolBefore,
                            &entry.registration.name,
                            "rewrite",
                            None,
                            None,
                        );
                    }
                    ToolGate::Ask { reason } => {
                        self.inner.lock_audit().record_audit(
                            HookPoint::ToolBefore,
                            &entry.registration.name,
                            "ask",
                            Some(reason.clone()),
                            None,
                        );
                        pending_ask = match pending_ask {
                            Some(existing) => Some(format!("{existing}; {reason}")),
                            None => Some(reason),
                        };
                    }
                    decision => {
                        let (tag, reason) = match &decision {
                            ToolGate::DenyToModel { reason } => {
                                ("deny_to_model", Some(reason.clone()))
                            }
                            ToolGate::Unavailable { state, reason } => {
                                ("unavailable", Some(format!("{state}: {reason}")))
                            }
                            ToolGate::AbortRun { reason } => ("abort_run", Some(reason.clone())),
                            ToolGate::Allow | ToolGate::Rewrite { .. } | ToolGate::Ask { .. } => {
                                unreachable!("handled above")
                            }
                        };
                        self.inner.lock_audit().record_audit(
                            HookPoint::ToolBefore,
                            &entry.registration.name,
                            tag,
                            reason,
                            None,
                        );
                        return Ok(decision);
                    }
                }
            }
        }
        if let Some(reason) = pending_ask {
            return Ok(ToolGate::Ask { reason });
        }
        Ok(ToolGate::Allow)
    }

    pub async fn before_tool_call(
        &self,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.before_tool_call_with(call, |_| Ok(())).await
    }

    pub async fn after_tool_call(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        let ctx = ReadonlyContext::from_cancel(call.cancel.clone());
        self.after_tool_call_with_ctx(&ctx, call, result).await
    }

    pub async fn after_tool_call_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch_tool(entry, HookPoint::ToolAfter, call) {
                continue;
            }
            if let Some(action) = self
                .call_entry(
                    entry,
                    HookPoint::ToolAfter,
                    ctx.cancel(),
                    entry.hook.after_tool_call(ctx, call, result),
                )
                .await?
            {
                match action {
                    ToolResultAction::Continue => {}
                    ToolResultAction::Replace(replacement) => *result = replacement,
                    ToolResultAction::Block { reason } => {
                        self.inner.lock_audit().record_audit(
                            HookPoint::ToolAfter,
                            &entry.registration.name,
                            "block",
                            Some(reason.clone()),
                            None,
                        );
                        *result = ToolResult::error_kind(
                            ErrorKind::Permission,
                            format!("tool result blocked: {reason}"),
                        );
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn on_turn_end(
        &self,
        turn: usize,
        continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        self.on_turn_end_with_ctx(&ReadonlyContext::default(), turn, continuation_active)
            .await
    }

    pub async fn on_turn_end_with_cancel(
        &self,
        turn: usize,
        continuation_active: bool,
        cancel: &CancellationToken,
    ) -> Result<TurnEndAction, LoomError> {
        self.on_turn_end_with_ctx(
            &ReadonlyContext::from_cancel(cancel.clone()),
            turn,
            continuation_active,
        )
        .await
    }

    pub async fn on_turn_end_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        turn: usize,
        continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        let plan = self.inner.snapshot();
        let mut combined = TurnEndAction::default();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::TurnEnd) {
                continue;
            }
            if let Some(action) = self
                .call_entry(
                    entry,
                    HookPoint::TurnEnd,
                    ctx.cancel(),
                    entry.hook.on_turn_end(ctx, turn, continuation_active),
                )
                .await?
            {
                combined.items.extend(action.items);
                combined.entries.extend(action.entries);
                if action.control == TurnControl::ForceContinue {
                    combined.control = TurnControl::ForceContinue;
                    if action.reason.is_some() {
                        combined.reason = action.reason;
                    }
                }
            }
        }
        Ok(combined)
    }

    pub async fn before_settle(
        &self,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        self.before_settle_with_ctx(&ReadonlyContext::default(), continuation_active)
            .await
    }

    pub async fn before_settle_with_cancel(
        &self,
        continuation_active: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        self.before_settle_with_ctx(
            &ReadonlyContext::from_cancel(cancel.clone()),
            continuation_active,
        )
        .await
    }

    pub async fn before_settle_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::RunBeforeSettle) {
                continue;
            }
            if let Some(Some(action)) = self
                .call_entry(
                    entry,
                    HookPoint::RunBeforeSettle,
                    ctx.cancel(),
                    entry.hook.before_settle(ctx, continuation_active),
                )
                .await?
            {
                return Ok(Some(action));
            }
        }
        Ok(None)
    }

    pub async fn compact_before(&self, messages: &[Message]) -> Result<Verdict, LoomError> {
        self.compact_before_with_ctx(&ReadonlyContext::default(), messages)
            .await
    }

    pub async fn compact_before_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<Verdict, LoomError> {
        self.compact_before_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), messages)
            .await
    }

    pub async fn compact_before_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::CompactBefore) {
                continue;
            }
            if let Some(verdict) = self
                .call_entry(
                    entry,
                    HookPoint::CompactBefore,
                    ctx.cancel(),
                    entry.hook.compact_before(ctx, messages),
                )
                .await?
            {
                match verdict {
                    Verdict::Continue => {}
                    decision => return Ok(decision),
                }
            }
        }
        Ok(Verdict::Continue)
    }

    pub async fn compact_summary(&self, messages: &[Message]) -> Result<Option<String>, LoomError> {
        self.compact_summary_with_ctx(&ReadonlyContext::default(), messages)
            .await
    }

    pub async fn compact_summary_with_cancel(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        self.compact_summary_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), messages)
            .await
    }

    pub async fn compact_summary_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::CompactSummary) {
                continue;
            }
            if let Some(Some(summary)) = self
                .call_entry(
                    entry,
                    HookPoint::CompactSummary,
                    ctx.cancel(),
                    entry.hook.compact_summary(ctx, messages),
                )
                .await?
            {
                return Ok(Some(summary));
            }
        }
        Ok(None)
    }

    pub async fn model_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
        self.model_select_with_ctx(&ReadonlyContext::default(), selection)
            .await
    }

    pub async fn model_select_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ModelSelect) {
                continue;
            }
            if let Some(action) = self
                .call_entry(
                    entry,
                    HookPoint::ModelSelect,
                    ctx.cancel(),
                    entry.hook.model_select(ctx, selection),
                )
                .await?
            {
                apply_selection_action(selection, action)?;
            }
        }
        Ok(())
    }

    pub async fn thinking_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
        self.thinking_select_with_ctx(&ReadonlyContext::default(), selection)
            .await
    }

    pub async fn thinking_select_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ModelThinking) {
                continue;
            }
            if let Some(action) = self
                .call_entry(
                    entry,
                    HookPoint::ModelThinking,
                    ctx.cancel(),
                    entry.hook.thinking_select(ctx, selection),
                )
                .await?
            {
                apply_selection_action(selection, action)?;
            }
        }
        Ok(())
    }

    pub async fn provider_headers(
        &self,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        self.provider_headers_with_ctx(&ReadonlyContext::default(), context)
            .await
    }

    pub async fn provider_headers_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        let plan = self.inner.snapshot();
        let mut headers = Vec::new();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ModelHeaders) {
                continue;
            }
            if let Some(more) = self
                .call_entry(
                    entry,
                    HookPoint::ModelHeaders,
                    ctx.cancel(),
                    entry.hook.provider_headers(ctx, context),
                )
                .await?
            {
                headers.extend(more);
            }
        }
        Ok(headers)
    }

    pub async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        self.tool_loadout_with_ctx(&ReadonlyContext::default(), loadout)
            .await
    }

    pub async fn tool_loadout_with_cancel(
        &self,
        loadout: &mut ToolLoadout,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.tool_loadout_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), loadout)
            .await
    }

    pub async fn tool_loadout_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::ToolLoadout) {
                continue;
            }
            self.call_entry(
                entry,
                HookPoint::ToolLoadout,
                ctx.cancel(),
                entry.hook.tool_loadout(ctx, loadout),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn on_system_prompt(&self, sections: &mut PromptSections) -> Result<(), LoomError> {
        self.on_system_prompt_with_ctx(&ReadonlyContext::default(), sections)
            .await
    }

    pub async fn on_system_prompt_with_cancel(
        &self,
        sections: &mut PromptSections,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.on_system_prompt_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), sections)
            .await
    }

    pub async fn on_system_prompt_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        sections: &mut PromptSections,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch(entry, HookPoint::PromptAssemble) {
                continue;
            }
            self.call_entry(
                entry,
                HookPoint::PromptAssemble,
                ctx.cancel(),
                entry.hook.on_system_prompt(ctx, sections),
            )
            .await?;
        }
        Ok(())
    }

    /// Dispatch a `Notify` event. Errors and timeouts are recorded (and
    /// quarantine-tracked) and swallowed; panics and cancellations propagate.
    pub async fn emit(&self, event: &HookEvent) -> Result<(), LoomError> {
        self.emit_with_ctx(&ReadonlyContext::default(), event).await
    }

    pub async fn emit_with_cancel(
        &self,
        event: &HookEvent,
        cancel: &CancellationToken,
    ) -> Result<(), LoomError> {
        self.emit_with_ctx(&ReadonlyContext::from_cancel(cancel.clone()), event)
            .await
    }

    pub async fn emit_with_ctx(
        &self,
        ctx: &ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        let plan = self.inner.snapshot();
        for entry in plan.iter() {
            if !self.should_dispatch_notify(entry, event) {
                continue;
            }
            self.call_notify_entry(entry, event, ctx.cancel(), entry.hook.on_event(ctx, event))
                .await?;
        }
        Ok(())
    }
}
