//! Shared SSE streaming execution pipeline for HTTP provider adapters.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use loom_core::{
    CancellationToken, ErrorKind, ErrorPhase, LoomError, ModelEvent, ModelRequest, ModelStream,
    Usage,
};
use serde_json::Value;
use tracing::Instrument;

use crate::auth::{
    AuthStyle, RequestParts, apply_headers, ensure_header, merge_csv_header, set_header,
};
use crate::catalog::{ModelCapabilities, validate_request_capabilities};
use crate::errors::{SendOutcome, classify_stream_read_error, http_status_of, send_once};
use crate::hooks::{
    ProviderHttpResponseObservation, ProviderResponseObserver, RequestHeaderHook,
    apply_header_hooks, notify_response_observers, redact_response_headers,
    truncate_observation_summary,
};
use crate::images::{MediaLimits, validate_request_media};
use crate::retry_after::RetryHeaders;
use crate::shared::{
    NextOutcome, next_stream_or_cancel_with_timeout, race_cancel, stream_idle_timeout_error,
};
use crate::spec::ProviderAuthSpec;
use crate::sse::SseDecoder;

/// Wire-specific SSE payload decoder plugged into [`stream_sse`].
pub(crate) trait StreamDecoder: Send {
    fn handle_payload(&mut self, payload: &str) -> (Vec<ModelEvent>, bool);
    fn missing_termination(&self) -> LoomError;
}

/// Owned per-request transport configuration captured by the returned stream.
pub(crate) struct SseTransportConfig {
    pub provider_name: String,
    /// Fixed label used in HTTP and stream error messages so custom endpoint
    /// names do not alter wire-protocol error prefixes.
    pub error_label: &'static str,
    pub url: String,
    pub auth: ProviderAuthSpec,
    pub auth_style: AuthStyle,
    pub extra_headers: Vec<(String, String)>,
    pub default_headers: Vec<(&'static str, &'static str)>,
    /// Optional comma-separated header tokens merged after header hooks so
    /// protocol-required feature flags coexist with user/hook flags.
    pub merge_csv_headers: Vec<(&'static str, &'static str)>,
    pub header_hooks: Vec<Arc<dyn RequestHeaderHook>>,
    pub response_observers: Vec<Arc<dyn ProviderResponseObserver>>,
    pub client: reqwest::Client,
    pub media_limits: MediaLimits,
    pub capabilities: Option<ModelCapabilities>,
    pub idle_timeout: Option<Duration>,
}

/// Resolve auth headers (standard or custom request-signing), overlay explicit
/// `extra_headers` with case-insensitive replacement, and add missing static
/// defaults, racing auth resolution against `cancel`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_request_headers_for_spec(
    auth: &ProviderAuthSpec,
    extra_headers: &[(String, String)],
    client: &reqwest::Client,
    style: AuthStyle,
    defaults: &[(&str, &str)],
    url: &str,
    body_bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<Vec<(String, String)>, LoomError> {
    let mut headers = match auth {
        ProviderAuthSpec::Standard(standard) => {
            if cancel.is_cancelled() {
                return Err(LoomError::cancel());
            }
            match race_cancel(standard.resolve_headers(client, style), cancel).await {
                Ok(Ok(headers)) => headers,
                Ok(Err(error)) => return Err(error),
                Err(()) => return Err(LoomError::cancel()),
            }
        }
        ProviderAuthSpec::Custom(signer) => {
            let mut parts = RequestParts::new("POST", url, Vec::new(), body_bytes.to_vec());
            match race_cancel(signer.apply_auth(&mut parts), cancel).await {
                Ok(Ok(())) => parts.headers,
                Ok(Err(error)) => return Err(error),
                Err(()) => return Err(LoomError::cancel()),
            }
        }
    };
    for (name, value) in extra_headers {
        set_header(&mut headers, name, value);
    }
    for (name, value) in defaults {
        ensure_header(&mut headers, name, value);
    }
    Ok(headers)
}

async fn maybe_refresh_on_401_for_spec(
    mut error: LoomError,
    attempt: u32,
    auth: &ProviderAuthSpec,
    client: &reqwest::Client,
    cancel: &CancellationToken,
) -> LoomError {
    if attempt > 1 || http_status_of(&error) != Some(401) {
        return error;
    }
    let refresh_fut = async {
        match auth {
            ProviderAuthSpec::Standard(standard) => standard.force_refresh(client).await,
            ProviderAuthSpec::Custom(signer) => signer.on_unauthorized().await,
        }
    };
    match race_cancel(refresh_fut, cancel).await {
        Ok(Ok(true)) => {
            error.retryable = true;
            error
        }
        Ok(Ok(false)) => error,
        Ok(Err(refresh_error)) => refresh_error,
        Err(()) => LoomError::cancel(),
    }
}

fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

struct ResponseObservationTracker {
    provider: String,
    model: String,
    status: u16,
    headers: BTreeMap<String, String>,
    observers: Vec<Arc<dyn ProviderResponseObserver>>,
    started_at: Instant,
    ttft_ms: Option<u64>,
    usage: Option<Usage>,
    error_summary: Option<String>,
    emitted: bool,
}

impl ResponseObservationTracker {
    fn new(
        provider: String,
        model: String,
        status: u16,
        headers: BTreeMap<String, String>,
        observers: Vec<Arc<dyn ProviderResponseObserver>>,
        started_at: Instant,
    ) -> Self {
        Self {
            provider,
            model,
            status,
            headers,
            observers,
            started_at,
            ttft_ms: None,
            usage: None,
            error_summary: None,
            emitted: false,
        }
    }

    fn record_event(&mut self, event: &ModelEvent) {
        match event {
            ModelEvent::TextDelta { .. }
            | ModelEvent::ThinkingDelta { .. }
            | ModelEvent::ToolCallStart { .. }
            | ModelEvent::ToolCallArgsDelta { .. }
            | ModelEvent::BlockEnd { .. } => {
                if self.ttft_ms.is_none() {
                    self.ttft_ms = Some(elapsed_ms(self.started_at));
                }
            }
            ModelEvent::Message(message) => {
                if self.ttft_ms.is_none() {
                    self.ttft_ms = Some(elapsed_ms(self.started_at));
                }
                if message.usage.is_some() {
                    self.usage = message.usage;
                }
                // Core Agent stops polling immediately after ModelEvent::Message.
                self.emit_once();
            }
            ModelEvent::Error(error) => {
                if self.error_summary.is_none() {
                    self.error_summary = Some(truncate_observation_summary(&error.message));
                }
                self.emit_once();
            }
            _ => {}
        }
    }

    fn set_error(&mut self, message: &str) {
        if self.error_summary.is_none() {
            self.error_summary = Some(truncate_observation_summary(message));
        }
    }

    fn emit_once(&mut self) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        if self.observers.is_empty() {
            return;
        }
        let observation = ProviderHttpResponseObservation {
            provider: self.provider.clone(),
            model: self.model.clone(),
            status: self.status,
            headers: self.headers.clone(),
            ttft_ms: self.ttft_ms,
            latency_ms: elapsed_ms(self.started_at),
            usage: self.usage,
            error_summary: self.error_summary.clone(),
        };
        notify_response_observers(&self.observers, &observation);
    }
}

impl Drop for ResponseObservationTracker {
    fn drop(&mut self) {
        self.emit_once();
    }
}

fn apply_response_retry_headers(mut error: LoomError, retry_headers: &RetryHeaders) -> LoomError {
    if error.request_id.is_none()
        && let Some(request_id) = &retry_headers.request_id
    {
        error = error.with_request_id(request_id.clone());
    }
    if error.retry_after_ms.is_none()
        && let Some(delay) = retry_headers.delay
    {
        error = error.with_retry_after_ms(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
    }
    if retry_headers.should_retry == Some(false) && error.kind != ErrorKind::ContextOverflow {
        error.retryable = false;
    }
    error
}

fn parse_traceparent_ids(traceparent: &str) -> (Option<&str>, Option<&str>) {
    let mut parts = traceparent.split('-');
    let Some(_version) = parts.next() else {
        return (None, None);
    };
    let trace_id = parts.next().filter(|s| !s.is_empty());
    let span_id = parts.next().filter(|s| !s.is_empty());
    (trace_id, span_id)
}

fn effective_read_timeout(
    idle_timeout: Option<Duration>,
    deadline: Option<loom_core::Deadline>,
) -> (Option<Duration>, bool) {
    match (idle_timeout, deadline) {
        (Some(idle), Some(dl)) => {
            let rem = dl.remaining();
            if rem <= idle {
                (Some(rem), true)
            } else {
                (Some(idle), false)
            }
        }
        (Some(idle), None) => (Some(idle), false),
        (None, Some(dl)) => (Some(dl.remaining()), true),
        (None, None) => (None, false),
    }
}

async fn race_deadline<F, T>(fut: F, deadline: loom_core::Deadline) -> Result<T, ()>
where
    F: std::future::Future<Output = T>,
{
    if deadline.is_expired() {
        return Err(());
    }
    let delay = futures_timer::Delay::new(deadline.remaining());
    futures::pin_mut!(fut);
    futures::pin_mut!(delay);
    match futures::future::select(fut, delay).await {
        futures::future::Either::Left((value, _)) => Ok(value),
        futures::future::Either::Right((_, _)) => Err(()),
    }
}

/// Execute a single streaming SSE POST request with validation, header hooks,
/// one-shot 401 refresh signaling, idle timeout, deadline enforcement, trace
/// propagation, and cancellation handling.
pub(crate) fn stream_sse<B, D, M>(
    config: SseTransportConfig,
    request: ModelRequest,
    build_body: B,
    make_decoder: M,
) -> ModelStream
where
    B: FnOnce(&ModelRequest, Option<&ModelCapabilities>) -> Result<Value, LoomError>
        + Send
        + 'static,
    M: FnOnce(&ModelRequest) -> D + Send + 'static,
    D: StreamDecoder + 'static,
{
    Box::pin(async_stream::stream! {
        let traceparent = request.attempt.trace.traceparent.clone();
        let (trace_id, span_id) = traceparent
            .as_deref()
            .map(parse_traceparent_ids)
            .unwrap_or((None, None));
        let request_span = tracing::debug_span!(
            "provider.request",
            provider = %config.provider_name,
            model = %request.model,
            trace_id = trace_id.unwrap_or(""),
            span_id = span_id.unwrap_or(""),
            status = tracing::field::Empty,
        );
        let deadline = request.attempt.deadline;
        if deadline.is_some_and(loom_core::Deadline::is_expired) {
            yield ModelEvent::Error(
                LoomError::deadline_exceeded("provider request deadline exceeded before start")
                    .with_phase(ErrorPhase::Transport),
            );
            return;
        }
        if let Err(error) = validate_request_media(&request, config.media_limits) {
            yield ModelEvent::Error(error);
            return;
        }
        if let Some(ref caps) = config.capabilities
            && let Err(error) = validate_request_capabilities(&request, caps)
        {
            yield ModelEvent::Error(error);
            return;
        }
        let body = match build_body(&request, config.capabilities.as_ref()) {
            Ok(body) => body,
            Err(error) => {
                yield ModelEvent::Error(error);
                return;
            }
        };
        let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
        let cancel = request.attempt.cancel.clone();
        let header_fut = prepare_request_headers_for_spec(
            &config.auth,
            &config.extra_headers,
            &config.client,
            config.auth_style,
            &config.default_headers,
            &config.url,
            body_text.as_bytes(),
            &cancel,
        );
        let mut headers = match deadline {
            Some(dl) => match race_deadline(header_fut, dl).await {
                Ok(Ok(headers)) => headers,
                Ok(Err(error)) if error.kind == ErrorKind::Cancelled => return,
                Ok(Err(error)) => {
                    yield ModelEvent::Error(error);
                    return;
                }
                Err(()) => {
                    yield ModelEvent::Error(
                        LoomError::deadline_exceeded(
                            "provider request deadline exceeded while resolving headers",
                        )
                        .with_phase(ErrorPhase::Transport),
                    );
                    return;
                }
            },
            None => match header_fut.await {
                Ok(headers) => headers,
                Err(error) if error.kind == ErrorKind::Cancelled => return,
                Err(error) => {
                    yield ModelEvent::Error(error);
                    return;
                }
            },
        };
        if let Err(error) = apply_header_hooks(
            &config.header_hooks,
            &config.provider_name,
            &request.model,
            &mut headers,
        ) {
            yield ModelEvent::Error(error);
            return;
        }
        if let Some(tp) = traceparent.as_deref() {
            ensure_header(&mut headers, "traceparent", tp);
        }
        for (name, value) in &config.merge_csv_headers {
            merge_csv_header(&mut headers, name, value);
        }

        if deadline.is_some_and(loom_core::Deadline::is_expired) {
            yield ModelEvent::Error(
                LoomError::deadline_exceeded("provider request deadline exceeded before send")
                    .with_phase(ErrorPhase::Transport),
            );
            return;
        }

        // One attempt only: retries are owned by the core RetryMiddleware.
        let started_at = Instant::now();
        let send_fut = send_once(config.error_label, &cancel, || {
            apply_headers(config.client.post(&config.url), &headers).body(body_text.clone())
        })
        .instrument(request_span.clone());
        let outcome = match deadline {
            Some(dl) => match race_deadline(send_fut, dl).await {
                Ok(outcome) => outcome,
                Err(()) => SendOutcome::Error(
                    LoomError::deadline_exceeded("provider request deadline exceeded")
                        .with_phase(ErrorPhase::Transport),
                    None,
                ),
            },
            None => send_fut.await,
        };

        let response = match outcome {
            SendOutcome::Cancelled => return,
            SendOutcome::Error(error, http_meta) => {
                if let Some(meta) = http_meta {
                    let observation = ProviderHttpResponseObservation {
                        provider: config.provider_name.clone(),
                        model: request.model.clone(),
                        status: meta.status,
                        headers: meta.headers,
                        ttft_ms: None,
                        latency_ms: elapsed_ms(started_at),
                        usage: None,
                        error_summary: Some(truncate_observation_summary(&error.message)),
                    };
                    notify_response_observers(&config.response_observers, &observation);
                }
                if let Some(status) = http_status_of(&error) {
                    request_span.record("status", status);
                }
                let error = maybe_refresh_on_401_for_spec(
                    error,
                    request.attempt.attempt,
                    &config.auth,
                    &config.client,
                    &cancel,
                )
                .await;
                if error.kind == ErrorKind::Cancelled {
                    return;
                }
                {
                    let _enter = request_span.enter();
                    tracing::debug!(error = %error, "provider request failed");
                }
                yield ModelEvent::Error(error);
                return;
            }
            SendOutcome::Response(response) => {
                request_span.record("status", response.status().as_u16());
                response
            }
        };

        let response_retry_headers = RetryHeaders::from_header_map(response.headers());
        let mut observer_state = ResponseObservationTracker::new(
            config.provider_name.clone(),
            request.model.clone(),
            response.status().as_u16(),
            redact_response_headers(response.headers()),
            config.response_observers.clone(),
            started_at,
        );
        let mut state = make_decoder(&request);
        let mut decoder = SseDecoder::new();
        let byte_stream = response.bytes_stream();
        futures::pin_mut!(byte_stream);
        let mut terminated = false;
        let mut cancelled = false;

        'read: loop {
            if deadline.is_some_and(loom_core::Deadline::is_expired) {
                let error = apply_response_retry_headers(
                    LoomError::deadline_exceeded("provider stream deadline exceeded")
                        .with_phase(ErrorPhase::Stream),
                    &response_retry_headers,
                );
                observer_state.set_error(&error.message);
                observer_state.emit_once();
                yield ModelEvent::Error(error);
                terminated = true;
                break 'read;
            }
            let (read_timeout, limited_by_deadline) =
                effective_read_timeout(config.idle_timeout, deadline);
            match next_stream_or_cancel_with_timeout(
                byte_stream.as_mut(),
                &cancel,
                read_timeout,
            )
            .instrument(request_span.clone())
            .await
            {
                NextOutcome::Cancelled => {
                    cancelled = true;
                    break 'read;
                }
                NextOutcome::TimedOut => {
                    let base_err = if limited_by_deadline {
                        LoomError::deadline_exceeded("provider stream deadline exceeded")
                            .with_phase(ErrorPhase::Stream)
                    } else {
                        stream_idle_timeout_error()
                    };
                    let error = apply_response_retry_headers(base_err, &response_retry_headers);
                    observer_state.set_error(&error.message);
                    observer_state.emit_once();
                    yield ModelEvent::Error(error);
                    terminated = true;
                    break 'read;
                }
                NextOutcome::Eof => {
                    for payload in decoder.finish() {
                        let (events, done) = state.handle_payload(&payload);
                        for event in events {
                            let event = match event {
                                ModelEvent::Error(err) => ModelEvent::Error(
                                    apply_response_retry_headers(err, &response_retry_headers),
                                ),
                                other => other,
                            };
                            observer_state.record_event(&event);
                            yield event;
                        }
                        if done {
                            observer_state.emit_once();
                            terminated = true;
                            break 'read;
                        }
                    }
                    break 'read;
                }
                NextOutcome::Item(Ok(bytes)) => {
                    for payload in decoder.push(&bytes) {
                        let (events, done) = state.handle_payload(&payload);
                        for event in events {
                            let event = match event {
                                ModelEvent::Error(err) => ModelEvent::Error(
                                    apply_response_retry_headers(err, &response_retry_headers),
                                ),
                                other => other,
                            };
                            observer_state.record_event(&event);
                            yield event;
                        }
                        if done {
                            observer_state.emit_once();
                            terminated = true;
                            break 'read;
                        }
                    }
                }
                NextOutcome::Item(Err(error)) => {
                    let error = apply_response_retry_headers(
                        classify_stream_read_error(config.error_label, &error),
                        &response_retry_headers,
                    );
                    observer_state.set_error(&error.message);
                    observer_state.emit_once();
                    {
                        let _enter = request_span.enter();
                        tracing::debug!(error = %error, "provider stream read failed");
                    }
                    yield ModelEvent::Error(error);
                    terminated = true;
                    break 'read;
                }
            }
        }

        if !cancelled && !terminated {
            let error =
                apply_response_retry_headers(state.missing_termination(), &response_retry_headers);
            observer_state.set_error(&error.message);
            observer_state.emit_once();
            yield ModelEvent::Error(error);
        } else {
            observer_state.emit_once();
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures::StreamExt;
    use loom_core::{ErrorPhase, Message, StopReason};
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::auth::AuthProvider;
    use crate::hooks::StaticHeaderHook;
    use crate::images::OPENAI_MEDIA_LIMITS;
    use crate::shared::stream_transport_error;

    struct DummyDecoder {
        label: &'static str,
    }

    impl StreamDecoder for DummyDecoder {
        fn handle_payload(&mut self, payload: &str) -> (Vec<ModelEvent>, bool) {
            if payload == "[DONE]" {
                (
                    vec![ModelEvent::Message(Message {
                        role: loom_core::Role::Assistant,
                        content: Vec::new(),
                        stop_reason: Some(StopReason::EndTurn),
                        usage: None,
                        provider: None,
                        model: None,
                        provenance: None,
                    })],
                    true,
                )
            } else {
                (
                    vec![ModelEvent::TextDelta {
                        index: 0,
                        delta: payload.to_string(),
                    }],
                    false,
                )
            }
        }

        fn missing_termination(&self) -> LoomError {
            stream_transport_error(format!("{} stream ended before [DONE]", self.label))
        }
    }

    struct RefreshingAuth {
        calls: AtomicUsize,
        refresh_result: bool,
    }

    #[async_trait]
    impl AuthProvider for RefreshingAuth {
        async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError> {
            parts.set_header("authorization", "Bearer custom-token");
            parts.set_header("x-override", "from-auth");
            Ok(())
        }

        async fn on_unauthorized(&self) -> Result<bool, LoomError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.refresh_result)
        }
    }

    fn base_config(url: String, auth: ProviderAuthSpec) -> SseTransportConfig {
        SseTransportConfig {
            provider_name: "custom-endpoint".to_string(),
            error_label: "openai",
            url,
            auth,
            auth_style: AuthStyle::Bearer,
            extra_headers: vec![("X-Override".to_string(), "from-extra".to_string())],
            default_headers: vec![("content-type", "application/json")],
            merge_csv_headers: Vec::new(),
            header_hooks: vec![Arc::new(
                StaticHeaderHook::new(Vec::new()).with_header("x-hook", "applied"),
            )],
            response_observers: Vec::new(),
            client: reqwest::Client::new(),
            media_limits: OPENAI_MEDIA_LIMITS,
            capabilities: None,
            idle_timeout: None,
        }
    }

    fn test_request() -> ModelRequest {
        ModelRequest {
            model: "m1".into(),
            messages: vec![Message::user("hi")],
            attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn stream_sse_applies_custom_auth_extra_headers_hooks_and_decodes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .and(header("authorization", "Bearer custom-token"))
            .and(header("x-override", "from-extra"))
            .and(header("x-hook", "applied"))
            .and(header("content-type", "application/json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("data: hello\n\ndata: [DONE]\n\n"),
            )
            .mount(&server)
            .await;

        let config = base_config(
            format!("{}/v1/test", server.uri()),
            ProviderAuthSpec::custom(Arc::new(RefreshingAuth {
                calls: AtomicUsize::new(0),
                refresh_result: false,
            })),
        );
        let request = test_request();
        let events: Vec<ModelEvent> = stream_sse(
            config,
            request,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;
        assert!(
            matches!(events.first(), Some(ModelEvent::TextDelta { delta, .. }) if delta == "hello")
        );
        assert!(matches!(events.last(), Some(ModelEvent::Message(_))));
    }

    #[tokio::test]
    async fn stream_sse_uses_error_label_and_refreshes_on_401_first_attempt() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&server)
            .await;

        let signer = Arc::new(RefreshingAuth {
            calls: AtomicUsize::new(0),
            refresh_result: true,
        });
        let config = base_config(
            format!("{}/v1/test", server.uri()),
            ProviderAuthSpec::custom(signer.clone()),
        );
        let request = test_request();
        let events: Vec<ModelEvent> = stream_sse(
            config,
            request,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;
        assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
        match events.as_slice() {
            [ModelEvent::Error(error)] => {
                assert_eq!(error.kind, ErrorKind::Auth);
                assert!(error.retryable);
                assert_eq!(error.phase, Some(ErrorPhase::Transport));
                assert!(error.message.starts_with("openai API error (HTTP 401):"));
            }
            other => panic!("expected single error event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_sse_emits_missing_termination_on_early_eof() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("data: partial\n\n"))
            .mount(&server)
            .await;

        let config = base_config(
            format!("{}/v1/test", server.uri()),
            ProviderAuthSpec::api_key("sk-test"),
        );
        let request = test_request();
        let events: Vec<ModelEvent> = stream_sse(
            config,
            request,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;
        assert!(matches!(events.first(), Some(ModelEvent::TextDelta { .. })));
        assert!(matches!(
            events.last(),
            Some(ModelEvent::Error(err)) if err.message == "openai stream ended before [DONE]"
        ));
    }

    #[test]
    fn apply_response_retry_headers_populates_retry_after_ms_without_overwriting() {
        let headers = RetryHeaders {
            should_retry: None,
            delay: Some(Duration::from_millis(2500)),
            request_id: Some("req-hdr".into()),
        };
        let err = apply_response_retry_headers(LoomError::provider("overloaded"), &headers);
        assert_eq!(err.request_id.as_deref(), Some("req-hdr"));
        assert_eq!(err.retry_after_ms, Some(2500));

        let existing = LoomError::provider("limited")
            .with_request_id("req-body")
            .with_retry_after_ms(400);
        let preserved = apply_response_retry_headers(existing, &headers);
        assert_eq!(preserved.request_id.as_deref(), Some("req-body"));
        assert_eq!(preserved.retry_after_ms, Some(400));

        let no_retry = RetryHeaders {
            should_retry: Some(false),
            delay: Some(Duration::from_secs(5)),
            request_id: None,
        };
        let disabled = apply_response_retry_headers(LoomError::provider("nope"), &no_retry);
        assert!(!disabled.retryable);
        assert_eq!(disabled.retry_after_ms, Some(5000));
    }

    #[tokio::test]
    async fn stream_sse_fails_closed_on_pre_expired_deadline_without_network_io() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("data: [DONE]\n\n"))
            .expect(0)
            .mount(&server)
            .await;

        let config = base_config(
            format!("{}/v1/test", server.uri()),
            ProviderAuthSpec::api_key("sk-test"),
        );
        let mut request = test_request();
        let expired = Instant::now() - Duration::from_secs(1);
        request.attempt.deadline = Some(loom_core::Deadline::from_instant(expired));

        let events: Vec<ModelEvent> = stream_sse(
            config,
            request,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;

        match events.as_slice() {
            [ModelEvent::Error(err)] => {
                assert_eq!(err.kind, ErrorKind::Timeout);
                assert_eq!(
                    err.details
                        .as_ref()
                        .and_then(|d| d.get("code"))
                        .and_then(Value::as_str),
                    Some("deadline_exceeded")
                );
            }
            other => panic!("expected deadline_exceeded error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_sse_enforces_mid_request_deadline() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;

        let config = base_config(
            format!("{}/v1/test", server.uri()),
            ProviderAuthSpec::api_key("sk-test"),
        );
        let mut request = test_request();
        request.attempt.deadline = loom_core::Deadline::from_duration(Duration::from_millis(50));

        let events: Vec<ModelEvent> = stream_sse(
            config,
            request,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;

        match events.as_slice() {
            [ModelEvent::Error(err)] => {
                assert_eq!(err.kind, ErrorKind::Timeout);
                assert_eq!(
                    err.details
                        .as_ref()
                        .and_then(|d| d.get("code"))
                        .and_then(Value::as_str),
                    Some("deadline_exceeded")
                );
            }
            other => panic!("expected deadline_exceeded error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_sse_injects_traceparent_without_overwriting_explicit_header() {
        let server = MockServer::start().await;
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .and(header("traceparent", tp))
            .respond_with(ResponseTemplate::new(200).set_body_string("data: [DONE]\n\n"))
            .expect(1)
            .mount(&server)
            .await;

        let config = base_config(
            format!("{}/v1/test", server.uri()),
            ProviderAuthSpec::api_key("sk-test"),
        );
        let mut request = test_request();
        request.attempt.trace = loom_core::TraceContext::new()
            .with_traceparent(tp)
            .expect("valid traceparent");

        let events: Vec<ModelEvent> = stream_sse(
            config,
            request,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;
        assert!(matches!(events.last(), Some(ModelEvent::Message(_))));

        // Explicit header wins over trace context.
        let server2 = MockServer::start().await;
        let override_tp = "00-11111111111111111111111111111111-2222222222222222-01";
        Mock::given(method("POST"))
            .and(path("/v1/test"))
            .and(header("traceparent", override_tp))
            .respond_with(ResponseTemplate::new(200).set_body_string("data: [DONE]\n\n"))
            .expect(1)
            .mount(&server2)
            .await;

        let mut config2 = base_config(
            format!("{}/v1/test", server2.uri()),
            ProviderAuthSpec::api_key("sk-test"),
        );
        config2
            .extra_headers
            .push(("traceparent".to_string(), override_tp.to_string()));
        let mut request2 = test_request();
        request2.attempt.trace = loom_core::TraceContext::new()
            .with_traceparent(tp)
            .expect("valid traceparent");

        let events2: Vec<ModelEvent> = stream_sse(
            config2,
            request2,
            |_, _| Ok(json!({"ok": true})),
            |_| DummyDecoder { label: "openai" },
        )
        .collect()
        .await;
        assert!(matches!(events2.last(), Some(ModelEvent::Message(_))));
    }
}
