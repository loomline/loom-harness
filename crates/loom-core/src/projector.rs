//! Zero-I/O request projection contract and per-attempt request assembly
//! helpers used by [`crate::agent::Agent`].

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::future::Either;
use futures::{FutureExt, StreamExt};
use tracing::Instrument;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::ModelEvent;
use crate::execution::{
    InvocationContext, ModelAttemptContext, ReadonlyContext, SuspensionHeader, SuspensionRequest,
    sha256_hex,
};
use crate::guard::{guard_hook, guard_sync, guarded, panic_error};
use crate::hooks::{ContextTransform, HookEvent, HookRegistry, RequestContext, Verdict};
use crate::message::{Message, Role};
use crate::middleware::{MiddlewareRegistry, model_request_gate_digest};
use crate::observability::redact_text;
use crate::permission::{PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest};
use crate::prompt::SystemPrompt;
use crate::provider::{EphemeralItemMeta, ModelParams, ModelProvider, ModelRequest, ModelStream};
use crate::tool::{ToolDefinition, ToolSpec};

/// Default upper bound on compaction-triggered re-projections within a single
/// turn so a misbehaving middleware cannot loop forever.
pub const DEFAULT_MAX_COMPACTION_REPROJECTIONS: usize = 8;

/// Read-only inputs to [`RequestProjector::project`] for a single model attempt.
pub struct ProjectionInput<'a> {
    pub messages: &'a [Message],
    pub system_prompt: &'a SystemPrompt,
    pub tools: &'a [ToolDefinition],
    /// Full host-side tool specifications (including `annotations` and
    /// `result_compactability`) for the active tools. Providers never see
    /// `tool_specs`; projectors use it to honor `ResultCompactability` even
    /// when used standalone without `RuntimeSession`.
    pub tool_specs: &'a [ToolSpec],
    pub params: &'a ModelParams,
    /// Zero on the initial attempt in a turn; incremented on each
    /// compaction-triggered re-projection within the same turn.
    pub compaction_attempt: usize,
}

/// Zero-I/O per-attempt request projector invoked by `Agent` at the start of
/// every model attempt (initial call and any compaction-triggered
/// re-projection).
///
/// The default [`IdentityRequestProjector`] clones the canonical working
/// transcript unchanged. Higher layers can plug in epoch-aware projection,
/// microcompaction, or context budgeting without mutating `Agent`'s canonical
/// working messages.
pub trait RequestProjector: Send + Sync {
    fn project(
        &self,
        ctx: &ReadonlyContext,
        input: &ProjectionInput<'_>,
    ) -> Result<Vec<Message>, LoomError>;
}

/// Default [`RequestProjector`] that forwards a clone of the canonical working
/// messages unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdentityRequestProjector;

impl RequestProjector for IdentityRequestProjector {
    fn project(
        &self,
        _ctx: &ReadonlyContext,
        input: &ProjectionInput<'_>,
    ) -> Result<Vec<Message>, LoomError> {
        Ok(input.messages.to_vec())
    }
}

pub(crate) struct AssembleRequestArgs<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub prompt: &'a SystemPrompt,
    pub rendered_system: &'a str,
    pub tool_definitions: &'a [ToolDefinition],
    pub tool_specs: &'a [ToolSpec],
    pub params: &'a ModelParams,
    pub attempt: &'a ModelAttemptContext,
    pub ctx: &'a ReadonlyContext,
    pub projector: &'a dyn RequestProjector,
    pub hooks: &'a HookRegistry,
    pub reprojection_attempt: usize,
    pub overflow_compaction_attempt: usize,
    pub emit_system_prompt_assembled: bool,
    pub permission_mode: &'a PermissionMode,
    pub permission_broker: Option<&'a Arc<dyn PermissionBroker>>,
    pub durable_confirmations: bool,
    pub turn_span: &'a tracing::Span,
}

pub(crate) struct AssembledModelRequest {
    pub request: ModelRequest,
    pub gate_approved: bool,
}

pub(crate) enum ModelRequestAssembly {
    Ready(Box<AssembledModelRequest>),
    Suspended(Box<SuspensionRequest>),
}

/// Assemble a provider-bound [`ModelRequest`] for one model attempt:
/// `RequestProjector` -> `transform_context` (scratch only) ->
/// optional `SystemPromptAssembled` -> `request_context` (into S3
/// `ephemeral_tail`) -> `convert_to_llm` (S1+S2) ->
/// `normalize_request_messages` (S1+S2) -> `before_provider_request`.
pub(crate) async fn assemble_model_request(
    args: AssembleRequestArgs<'_>,
) -> Result<ModelRequestAssembly, LoomError> {
    let projection_input = ProjectionInput {
        messages: args.messages,
        system_prompt: args.prompt,
        tools: args.tool_definitions,
        tool_specs: args.tool_specs,
        params: args.params,
        compaction_attempt: args.reprojection_attempt,
    };
    let mut request_messages = match guard_sync(ErrorPhase::Setup, "request projector", || {
        args.projector.project(args.ctx, &projection_input)
    }) {
        Ok(Ok(projected)) => projected,
        Ok(Err(error)) | Err(error) => return Err(error),
    };

    // Context transforms operate only on the per-attempt scratch copy and
    // never mutate Agent's canonical working transcript.
    let mut context = ContextTransform {
        messages: &mut request_messages,
        system_prompt: args.prompt,
        tools: args.tool_definitions,
        params: args.params,
    };
    let cancel = args.ctx.cancel();
    guard_hook(args.hooks.transform_context(args.ctx, &mut context))
        .instrument(args.turn_span.clone())
        .await?;

    if args.emit_system_prompt_assembled {
        guard_hook(args.hooks.emit(
            args.ctx,
            &HookEvent::SystemPromptAssembled {
                prompt: args.rendered_system.to_string(),
            },
        ))
        .instrument(args.turn_span.clone())
        .await?;
    }

    let request_context = RequestContext {
        messages: &request_messages,
        system_prompt: args.prompt,
        tools: args.tool_definitions,
        params: args.params,
    };
    let context_items = guard_hook(args.hooks.request_context(args.ctx, &request_context))
        .instrument(args.turn_span.clone())
        .await?;
    // Materialize S3 request_context items into `ephemeral_tail` so they stay
    // structurally separate from S1+S2 (`request.messages`) and never interfere
    // with S2 tool-call pairing or provider history cache breakpoints. Preserve
    // scheduling metadata in `ephemeral_tail_meta` and strip orphan tool blocks
    // upfront.
    let mut ephemeral_tail = Vec::with_capacity(context_items.len());
    let mut ephemeral_tail_meta = Vec::with_capacity(context_items.len());
    for mut item in context_items {
        crate::normalize::sanitize_ephemeral_blocks(&mut item.content);
        if item.content.is_empty() {
            continue;
        }
        let content_digest = sha256_hex(&serde_json::to_vec(&item.content).unwrap_or_default());
        ephemeral_tail_meta.push(EphemeralItemMeta {
            priority: item.priority,
            dedupe_key: item.dedupe_key,
            estimated_tokens: item.estimated_tokens,
            content_digest,
            provenance: Some(item.provenance.clone()),
        });
        ephemeral_tail
            .push(Message::new(Role::User, item.content).with_provenance(item.provenance));
    }

    guard_hook(args.hooks.convert_to_llm(args.ctx, &mut request_messages))
        .instrument(args.turn_span.clone())
        .await?;
    crate::normalize::normalize_request_messages(&mut request_messages);

    let mut request = ModelRequest {
        model: args.model.to_string(),
        system: if args.rendered_system.is_empty() {
            None
        } else {
            Some(args.rendered_system.to_string())
        },
        messages: request_messages,
        ephemeral_tail,
        ephemeral_tail_meta,
        prompt_cache_key: None,
        skip_cache_write: false,
        tools: args.tool_definitions.to_vec(),
        params: args.params.clone(),
        attempt: args.attempt.clone(),
        reprojection_attempt: args.reprojection_attempt,
        overflow_compaction_attempt: args.overflow_compaction_attempt,
        retry_attempt: 0,
    };

    let verdict = guard_hook(args.hooks.before_provider_request(args.ctx, &mut request))
        .instrument(args.turn_span.clone())
        .await?;

    // Normalize after `model.request` hooks (before computing the canonical
    // gate digest or capturing the pre-middleware baseline) so idempotent
    // wire-boundary normalization never causes a false rewrite mismatch.
    crate::normalize::normalize_request_messages(&mut request.messages);
    crate::normalize::normalize_ephemeral_tail_with_meta(
        &mut request.ephemeral_tail,
        &mut request.ephemeral_tail_meta,
    );

    match verdict {
        Verdict::Continue => Ok(ModelRequestAssembly::Ready(Box::new(
            AssembledModelRequest {
                request,
                gate_approved: false,
            },
        ))),
        Verdict::Deny { reason } => Err(model_call_denied(&reason)),
        // C2: route `model.request` Ask through the permission broker, emit a
        // durable `ConfirmationRequired` suspension when enabled without a
        // broker, or fail closed otherwise.
        Verdict::Ask { reason } => {
            let Some(broker) = args.permission_broker else {
                if args.durable_confirmations {
                    let request_digest = model_request_gate_digest(&request);
                    return Ok(ModelRequestAssembly::Suspended(Box::new(
                        SuspensionRequest::ConfirmationRequired {
                            header: SuspensionHeader {
                                interaction_id: format!(
                                    "confirm-model-{}-{}",
                                    args.attempt.model_call_id, args.attempt.attempt
                                ),
                                tool_call_id: args.attempt.model_call_id.clone(),
                                operation_id: args.attempt.model_call_id.clone(),
                                attempt: args.attempt.attempt,
                                argument_digest: Some(request_digest),
                                checkpoint: Some(serde_json::json!({
                                    "model": request.model,
                                })),
                                ..SuspensionHeader::default()
                            },
                            tool_name: "model.request".to_string(),
                            reason: redact_text(&reason),
                            suggestions: Vec::new(),
                            scope_options: Vec::new(),
                        },
                    )));
                }
                return Err(model_call_denied(&format!("approval required: {reason}")));
            };
            if cancel.is_cancelled() {
                return Err(LoomError::cancel());
            }
            let request_digest = model_request_gate_digest(&request);
            let perm_request = PermissionRequest::new(
                args.attempt.model_call_id.clone(),
                "model.request",
                serde_json::json!({
                    "model": request.model,
                    "reason": reason,
                    "request_digest": request_digest,
                }),
                args.permission_mode.clone(),
                false,
            );
            let approval = guarded(ErrorPhase::Setup, "permission broker", async {
                broker.request_approval(&perm_request).await
            });
            futures::pin_mut!(approval);
            let cancel_fut = cancel.cancelled();
            futures::pin_mut!(cancel_fut);
            match futures::future::select(approval, cancel_fut).await {
                Either::Right(_) => Err(LoomError::cancel()),
                Either::Left((Ok(PermissionDecision::Allow), _)) => Ok(
                    ModelRequestAssembly::Ready(Box::new(AssembledModelRequest {
                        request,
                        gate_approved: true,
                    })),
                ),
                Either::Left((Ok(PermissionDecision::Deny { reason }), _)) => {
                    Err(model_call_denied(&reason))
                }
                Either::Left((Ok(PermissionDecision::UserRejected { reason }), _)) => {
                    Err(LoomError::new(
                        ErrorKind::UserRejected,
                        format!("model call rejected by user: {reason}"),
                    )
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Setup))
                }
                Either::Left((Ok(PermissionDecision::TimedOut { reason }), _)) => {
                    Err(LoomError::new(
                        ErrorKind::ApprovalTimeout,
                        format!("model call approval timed out: {reason}"),
                    )
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Setup))
                }
                Either::Left((Ok(PermissionDecision::Ask { reason, .. }), _)) => {
                    Err(model_call_denied(&format!("approval required: {reason}")))
                }
                Either::Left((Err(error), _)) => Err(model_call_denied(&error.message)),
            }
        }
    }
}

pub(crate) enum StartStreamOutcome {
    Stream(ModelStream),
    Error(LoomError),
    Cancelled,
}

pub(crate) struct StartModelStreamArgs<'a> {
    pub provider: &'a Arc<dyn ModelProvider>,
    pub middlewares: &'a MiddlewareRegistry,
    pub hooks: &'a HookRegistry,
    pub invocation: &'a InvocationContext,
    pub request: ModelRequest,
    pub gate_approved: bool,
    pub cancel: &'a CancellationToken,
    pub model_span: &'a tracing::Span,
}

/// Start one model stream through the middleware onion, guaranteeing that
/// `normalize_request_messages` runs at the innermost provider boundary right
/// before `provider.stream(req)` and emitting `model.attempt_start` /
/// `model.attempt_end` around every physical provider attempt (including retries).
pub(crate) async fn start_model_stream(args: StartModelStreamArgs<'_>) -> StartStreamOutcome {
    let StartModelStreamArgs {
        provider,
        middlewares,
        hooks,
        invocation,
        request,
        gate_approved,
        cancel,
        model_span,
    } = args;
    let provider_for_call = Arc::clone(provider);
    let hooks_for_call = hooks.clone();
    let invocation_for_call = invocation.clone();
    let (call_fut, report) =
        middlewares.run_model_call_with_report_and_gate(request, gate_approved, move |mut req| {
            let provider = Arc::clone(&provider_for_call);
            let hooks = hooks_for_call.clone();
            let invocation = invocation_for_call.clone();
            Box::pin(async move {
                let attempt_model = req.model.clone();
                let model_call_id = req.attempt.model_call_id.clone();
                let attempt_num = req.attempt.attempt;
                let attempt_cancel = req.attempt.cancel.clone();
                let attempt_ctx =
                    invocation.readonly_with_cancel(req.attempt.frame(), attempt_cancel);
                if let Err(error) = guard_hook(hooks.emit(
                    &attempt_ctx,
                    &HookEvent::ModelAttemptStart {
                        model: attempt_model.clone(),
                        model_call_id: model_call_id.clone(),
                        attempt: attempt_num,
                    },
                ))
                .await
                {
                    let stream: ModelStream =
                        Box::pin(futures::stream::once(
                            async move { ModelEvent::Error(error) },
                        ));
                    return stream;
                }
                // Provider panics are contained here (sync construction) or in
                // next_or_cancel (stream polling) and surface as a terminal stream
                // error with phase Stream.
                let inner = match guarded(ErrorPhase::Stream, "model provider", async move {
                    crate::normalize::normalize_request_messages(&mut req.messages);
                    crate::normalize::normalize_ephemeral_tail_with_meta(
                        &mut req.ephemeral_tail,
                        &mut req.ephemeral_tail_meta,
                    );
                    provider.stream(req)
                })
                .await
                {
                    Ok(stream) => stream,
                    Err(error) => {
                        let _ = guard_hook(hooks.emit(
                            &attempt_ctx,
                            &HookEvent::ModelAttemptEnd {
                                model: attempt_model,
                                model_call_id,
                                attempt: attempt_num,
                                adopted: false,
                                error: Some(error.message.clone()),
                            },
                        ))
                        .await;
                        let stream: ModelStream =
                            Box::pin(futures::stream::once(
                                async move { ModelEvent::Error(error) },
                            ));
                        return stream;
                    }
                };
                let stream: ModelStream = Box::pin(async_stream::stream! {
                    let mut inner = inner;
                    let mut settled = false;
                    while let Some(event) = inner.next().await {
                        if !settled {
                            match &event {
                                ModelEvent::Message(_) => {
                                    settled = true;
                                    let _ = guard_hook(hooks.emit(
                                        &attempt_ctx,
                                        &HookEvent::ModelAttemptEnd {
                                            model: attempt_model.clone(),
                                            model_call_id: model_call_id.clone(),
                                            attempt: attempt_num,
                                            adopted: true,
                                            error: None,
                                        },
                                    ))
                                    .await;
                                }
                                ModelEvent::Error(err) => {
                                    settled = true;
                                    let _ = guard_hook(hooks.emit(
                                        &attempt_ctx,
                                        &HookEvent::ModelAttemptEnd {
                                            model: attempt_model.clone(),
                                            model_call_id: model_call_id.clone(),
                                            attempt: attempt_num,
                                            adopted: false,
                                            error: Some(err.message.clone()),
                                        },
                                    ))
                                    .await;
                                }
                                _ => {}
                            }
                        }
                        yield event;
                    }
                    if !settled {
                        let _ = guard_hook(hooks.emit(
                            &attempt_ctx,
                            &HookEvent::ModelAttemptEnd {
                                model: attempt_model,
                                model_call_id,
                                attempt: attempt_num,
                                adopted: false,
                                error: Some("stream ended without terminal message".to_string()),
                            },
                        ))
                        .await;
                    }
                });
                stream
            })
        });
    middlewares.set_last_report(report);
    let guarded_call = guarded(ErrorPhase::Middleware, "middleware", call_fut);
    let mut guarded_call = Box::pin(guarded_call);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(
        guarded_call.as_mut().instrument(model_span.clone()),
        cancel_fut,
    )
    .await
    {
        Either::Left((Ok(stream), _)) => StartStreamOutcome::Stream(stream),
        Either::Left((Err(error), _)) => StartStreamOutcome::Error(error),
        Either::Right((_, _)) => StartStreamOutcome::Cancelled,
    }
}

pub(crate) fn model_call_denied(reason: &str) -> LoomError {
    // A deliberate hook denial is a policy failure, not a transient provider
    // error; classifying it as retryable would make callers retry a refusal.
    LoomError::new(
        ErrorKind::Permission,
        format!("model call denied: {reason}"),
    )
}

pub(crate) fn record_model_error(span: &tracing::Span, error: &LoomError) {
    span.record("error", true);
    let _enter = span.enter();
    tracing::debug!(error = %error, "model call failed");
}

pub(crate) enum NextEvent {
    Event(ModelEvent),
    Ended,
    Cancelled,
    Panicked(LoomError),
}

pub(crate) async fn next_or_cancel(
    stream: &mut ModelStream,
    cancel: &CancellationToken,
    what: &str,
    post_commit_compaction: bool,
) -> NextEvent {
    if post_commit_compaction {
        // Compaction has already committed and yielded `ContextReplaced`;
        // finish draining post-commit cleanup (such as async `CompactAfter`
        // hooks) to completion instead of aborting mid-await on cancellation.
        let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
        return match next_fut.await {
            Ok(Some(event)) => {
                if !cancel.is_cancelled() {
                    return NextEvent::Event(event);
                }
                match event {
                    ModelEvent::RetryEnd { .. }
                    | ModelEvent::CompactionStart { .. }
                    | ModelEvent::CompactionEnd { .. }
                    | ModelEvent::ContextReplaced { .. } => NextEvent::Event(event),
                    _ => NextEvent::Cancelled,
                }
            }
            Ok(None) => {
                if cancel.is_cancelled() {
                    NextEvent::Cancelled
                } else {
                    NextEvent::Ended
                }
            }
            Err(payload) => NextEvent::Panicked(panic_error(ErrorPhase::Stream, what, payload)),
        };
    }
    // When cancellation is already requested, still drain the lifecycle
    // notices a middleware may have queued to explain it (for example
    // `RetryEnd(Cancelled)` after `RetryStart`) so the event stream never
    // leaves a start event unbalanced. Everything else ends the run.
    if cancel.is_cancelled() {
        let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
        futures::pin_mut!(next_fut);
        return match next_fut.now_or_never() {
            Some(Ok(Some(event @ ModelEvent::RetryEnd { .. })))
            | Some(Ok(Some(event @ ModelEvent::CompactionStart { .. })))
            | Some(Ok(Some(event @ ModelEvent::CompactionEnd { .. })))
            | Some(Ok(Some(event @ ModelEvent::ContextReplaced { .. }))) => NextEvent::Event(event),
            Some(Err(payload)) => {
                NextEvent::Panicked(panic_error(ErrorPhase::Stream, what, payload))
            }
            _ => NextEvent::Cancelled,
        };
    }
    let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
    futures::pin_mut!(next_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(next_fut, cancel_fut).await {
        Either::Left((result, _)) => match result {
            Ok(Some(event)) => {
                if !cancel.is_cancelled() {
                    return NextEvent::Event(event);
                }
                match event {
                    // Keep lifecycle closures and committed compaction state
                    // transitions balanced when cancellation races a terminal
                    // notice; the next poll drains or cancels.
                    ModelEvent::RetryEnd { .. }
                    | ModelEvent::CompactionStart { .. }
                    | ModelEvent::CompactionEnd { .. }
                    | ModelEvent::ContextReplaced { .. } => NextEvent::Event(event),
                    // Cancellation that arrived while the stream was in flight
                    // wins over the interrupted error, matching `retry.rs`.
                    ModelEvent::Error(_) => NextEvent::Cancelled,
                    other => NextEvent::Event(other),
                }
            }
            Ok(None) => {
                if cancel.is_cancelled() {
                    NextEvent::Cancelled
                } else {
                    NextEvent::Ended
                }
            }
            Err(payload) => NextEvent::Panicked(panic_error(ErrorPhase::Stream, what, payload)),
        },
        Either::Right((_, _)) => NextEvent::Cancelled,
    }
}
