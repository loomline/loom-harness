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
use crate::execution::ModelAttemptContext;
use crate::guard::{guard_hook, guard_sync, guarded, panic_error};
use crate::hooks::{ContextTransform, HookDecision, HookEvent, HookRegistry, RequestContext};
use crate::message::{Message, Role};
use crate::middleware::MiddlewareRegistry;
use crate::prompt::SystemPrompt;
use crate::provider::{ModelParams, ModelProvider, ModelRequest, ModelStream};
use crate::tool::ToolDefinition;

/// Default upper bound on compaction-triggered re-projections within a single
/// turn so a misbehaving middleware cannot loop forever.
pub const DEFAULT_MAX_COMPACTION_REPROJECTIONS: usize = 8;

/// Read-only inputs to [`RequestProjector::project`] for a single model attempt.
pub struct ProjectionInput<'a> {
    pub messages: &'a [Message],
    pub system_prompt: &'a SystemPrompt,
    pub tools: &'a [ToolDefinition],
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
    fn project(&self, input: &ProjectionInput<'_>) -> Result<Vec<Message>, LoomError>;
}

/// Default [`RequestProjector`] that forwards a clone of the canonical working
/// messages unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdentityRequestProjector;

impl RequestProjector for IdentityRequestProjector {
    fn project(&self, input: &ProjectionInput<'_>) -> Result<Vec<Message>, LoomError> {
        Ok(input.messages.to_vec())
    }
}

pub(crate) struct AssembleRequestArgs<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub prompt: &'a SystemPrompt,
    pub rendered_system: &'a str,
    pub tool_definitions: &'a [ToolDefinition],
    pub params: &'a ModelParams,
    pub attempt: &'a ModelAttemptContext,
    pub projector: &'a dyn RequestProjector,
    pub hooks: &'a HookRegistry,
    pub reprojection_attempt: usize,
    pub overflow_compaction_attempt: usize,
    pub emit_system_prompt_assembled: bool,
    pub turn_span: &'a tracing::Span,
}

/// Assemble a provider-bound [`ModelRequest`] for one model attempt:
/// `RequestProjector` -> `transform_context` (scratch only) ->
/// optional `SystemPromptAssembled` -> `request_context` (into S3
/// `ephemeral_tail`) -> `convert_to_llm` (S1+S2) ->
/// `normalize_request_messages` (S1+S2) -> `before_provider_request`.
pub(crate) async fn assemble_model_request(
    args: AssembleRequestArgs<'_>,
) -> Result<ModelRequest, LoomError> {
    let projection_input = ProjectionInput {
        messages: args.messages,
        system_prompt: args.prompt,
        tools: args.tool_definitions,
        params: args.params,
        compaction_attempt: args.reprojection_attempt,
    };
    let mut request_messages = match guard_sync(ErrorPhase::Setup, "request projector", || {
        args.projector.project(&projection_input)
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
    guard_hook(args.hooks.transform_context(&mut context))
        .instrument(args.turn_span.clone())
        .await?;

    if args.emit_system_prompt_assembled {
        guard_hook(args.hooks.emit(&HookEvent::SystemPromptAssembled {
            prompt: args.rendered_system.to_string(),
        }))
        .instrument(args.turn_span.clone())
        .await?;
    }

    let request_context = RequestContext {
        messages: &request_messages,
        system_prompt: args.prompt,
        tools: args.tool_definitions,
        params: args.params,
    };
    let context_items = guard_hook(args.hooks.request_context(&request_context))
        .instrument(args.turn_span.clone())
        .await?;
    // Materialize S3 request_context items into `ephemeral_tail` so they stay
    // structurally separate from S1+S2 (`request.messages`) and never interfere
    // with S2 tool-call pairing or provider history cache breakpoints.
    let ephemeral_tail: Vec<Message> = context_items
        .into_iter()
        .map(|item| Message::new(Role::User, item.content).with_provenance(item.provenance))
        .collect();

    guard_hook(args.hooks.convert_to_llm(&mut request_messages))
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
        prompt_cache_key: None,
        tools: args.tool_definitions.to_vec(),
        params: args.params.clone(),
        attempt: args.attempt.clone(),
        reprojection_attempt: args.reprojection_attempt,
        overflow_compaction_attempt: args.overflow_compaction_attempt,
    };

    match guard_hook(args.hooks.before_provider_request(&mut request))
        .instrument(args.turn_span.clone())
        .await?
    {
        HookDecision::Continue => Ok(request),
        // Model calls have no approval channel; both Deny and Ask fail closed.
        HookDecision::Deny(reason) | HookDecision::Ask(reason) => Err(model_call_denied(&reason)),
    }
}

pub(crate) enum StartStreamOutcome {
    Stream(ModelStream),
    Error(LoomError),
    Cancelled,
}

/// Start one model stream through the middleware onion, guaranteeing that
/// `normalize_request_messages` runs at the innermost provider boundary right
/// before `provider.stream(req)` even if a hook or middleware mutated messages.
pub(crate) async fn start_model_stream(
    provider: &Arc<dyn ModelProvider>,
    middlewares: &MiddlewareRegistry,
    request: ModelRequest,
    cancel: &CancellationToken,
    model_span: &tracing::Span,
) -> StartStreamOutcome {
    let provider_for_call = Arc::clone(provider);
    let call_fut = middlewares.run_model_call(request, move |mut req| {
        let provider = Arc::clone(&provider_for_call);
        Box::pin(async move {
            // Provider panics are contained here (sync construction) or in
            // next_or_cancel (stream polling) and surface as a terminal stream
            // error with phase Stream.
            match guarded(ErrorPhase::Stream, "model provider", async move {
                crate::normalize::normalize_request_messages(&mut req.messages);
                provider.stream(req)
            })
            .await
            {
                Ok(stream) => stream,
                Err(error) => {
                    let stream: ModelStream =
                        Box::pin(futures::stream::once(
                            async move { ModelEvent::Error(error) },
                        ));
                    stream
                }
            }
        })
    });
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
) -> NextEvent {
    // When cancellation is already requested, still drain the lifecycle
    // notices a middleware may have queued to explain it (for example
    // `RetryEnd(Cancelled)` after `RetryStart`) so the event stream never
    // leaves a start event unbalanced. Everything else ends the run.
    if cancel.is_cancelled() {
        let next_fut = AssertUnwindSafe(stream.next()).catch_unwind();
        futures::pin_mut!(next_fut);
        return match next_fut.now_or_never() {
            Some(Ok(Some(event @ ModelEvent::RetryEnd { .. })))
            | Some(Ok(Some(event @ ModelEvent::CompactionEnd { .. }))) => NextEvent::Event(event),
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
                    // Keep lifecycle closures balanced when cancellation races
                    // a terminal notice; the next poll drains or cancels.
                    ModelEvent::RetryEnd { .. } | ModelEvent::CompactionEnd { .. } => {
                        NextEvent::Event(event)
                    }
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
