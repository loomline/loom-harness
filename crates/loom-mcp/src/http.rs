//! MCP streamable HTTP transport with OAuth token persistence hooks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_providers::{attach_http_status, http_status_of, parse_retry_after};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, PROTOCOL_VERSION, ProgressSink, Transport, dispatch_progress,
    initialize_params, parse_response, progress_token, response_matches, rpc_notification,
    rpc_request, truncate, validate_initialize_protocol_version,
};

const SESSION_HEADER: &str = "mcp-session-id";
const MAX_ERROR_BODY_CHARS: usize = 500;
/// Bound best-effort session termination so shutdown never blocks long.
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
}

/// Persistence hook for OAuth tokens keyed by server name. The crate does not
/// pick a storage backend; apps own token files and refresh flows.
pub trait OAuthTokenStore: Send + Sync {
    fn load(&self, server: &str) -> Option<OAuthToken>;

    /// Fallible variant of [`Self::load`]. Stores backed by files override this
    /// so corrupt or unreadable state surfaces as an error instead of looking
    /// like a missing token and triggering silent re-authentication.
    fn load_checked(&self, server: &str) -> Result<Option<OAuthToken>, LoomError> {
        Ok(self.load(server))
    }

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError>;

    fn clear(&self, _server: &str) -> Result<(), LoomError> {
        Ok(())
    }

    /// Load a token only when it was stored for `endpoint` (the server URL).
    /// Stores that do not bind tokens to an endpoint delegate to [`Self::load`].
    fn load_for_endpoint(&self, server: &str, _endpoint: &str) -> Option<OAuthToken> {
        self.load(server)
    }

    /// Fallible variant of [`Self::load_for_endpoint`]. Overridden by stores
    /// that can report corrupt or unreadable backing state.
    fn load_for_endpoint_checked(
        &self,
        server: &str,
        endpoint: &str,
    ) -> Result<Option<OAuthToken>, LoomError> {
        Ok(self.load_for_endpoint(server, endpoint))
    }

    /// Persist a token bound to `endpoint`. Stores that do not bind tokens to
    /// an endpoint delegate to [`Self::save`].
    fn save_for_endpoint(
        &self,
        server: &str,
        _endpoint: &str,
        token: &OAuthToken,
    ) -> Result<(), LoomError> {
        self.save(server, token)
    }
}

#[derive(Clone)]
pub struct OAuthConfig {
    pub store: Arc<dyn OAuthTokenStore>,
    pub server: String,
}

impl OAuthConfig {
    fn authorization_header(&self, endpoint: &str) -> Result<Option<String>, LoomError> {
        let Some(token) = self
            .store
            .load_for_endpoint_checked(&self.server, endpoint)?
        else {
            return Ok(None);
        };
        let scheme = match token.token_type.as_deref().map(str::trim) {
            Some(kind) if kind.eq_ignore_ascii_case("bearer") => kind,
            _ => "Bearer",
        };
        Ok(Some(format!("{scheme} {}", token.access_token)))
    }
}

/// Bounded reconnect/retry policy for the streamable HTTP transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectConfig {
    /// Maximum attempts, including the first, for one safe request or for the
    /// re-initialize handshake.
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(150),
            max_backoff: Duration::from_secs(2),
        }
    }
}

impl ReconnectConfig {
    /// Delay before retry number `attempt` (1-based), exponential and capped.
    fn delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let delay = self.initial_backoff.saturating_mul(1u32 << shift);
        delay.min(self.max_backoff)
    }
}

#[derive(Clone)]
pub struct HttpConfig {
    pub url: String,
    pub oauth: Option<OAuthConfig>,
    pub headers: Vec<(String, String)>,
    /// Per-request timeout for both the HTTP client and the MCP client layer.
    pub request_timeout: Duration,
    /// Reconnect/retry policy used after the initialize handshake succeeded.
    pub reconnect: ReconnectConfig,
}

impl HttpConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            oauth: None,
            headers: Vec::new(),
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
            reconnect: ReconnectConfig::default(),
        }
    }

    /// Inject an [`OAuthTokenStore`] for `server`. The transport looks up
    /// tokens with [`OAuthTokenStore::load_for_endpoint`] and sends the access
    /// token as a bearer `Authorization` header on each request. Hosts can
    /// supply their own store or use [`crate::MemoryOAuthTokenStore`] or
    /// [`crate::JsonFileOAuthTokenStore`].
    pub fn with_oauth(
        mut self,
        store: Arc<dyn OAuthTokenStore>,
        server: impl Into<String>,
    ) -> Self {
        self.oauth = Some(OAuthConfig {
            store,
            server: server.into(),
        });
        self
    }

    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((key.into(), value.into()));
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_reconnect(mut self, reconnect: ReconnectConfig) -> Self {
        self.reconnect = reconnect;
        self
    }
}

fn set_header(headers: &mut Vec<(HeaderName, HeaderValue)>, name: HeaderName, value: HeaderValue) {
    if let Some(existing) = headers
        .iter_mut()
        .find(|(existing, _)| existing.as_str().eq_ignore_ascii_case(name.as_str()))
    {
        *existing = (name, value);
    } else {
        headers.push((name, value));
    }
}

fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Config, message).with_phase(ErrorPhase::Setup)
}

fn transport_error(context: &str, error: &reqwest::Error) -> LoomError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Network
    };
    LoomError::new(kind, format!("{context}: {error}")).with_phase(ErrorPhase::Transport)
}

fn malformed_json(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Internal, message).with_phase(ErrorPhase::Transport)
}

fn request_timeout_error(message: &str) -> LoomError {
    LoomError::new(ErrorKind::Timeout, message).with_phase(ErrorPhase::Transport)
}

/// Classify a non-2xx HTTP status the same way providers do so retry and
/// protocol layers can branch on `kind` without parsing messages.
fn status_error(
    status: u16,
    retry_after: Option<&str>,
    www_authenticate: Option<&str>,
    body: &str,
) -> LoomError {
    let body = truncate(body.trim(), MAX_ERROR_BODY_CHARS);
    let message = format!("mcp http error (HTTP {status}): {body}");
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        404 => ErrorKind::NotFound,
        408 => ErrorKind::Timeout,
        429 => ErrorKind::RateLimit,
        400..=499 => ErrorKind::InvalidRequest,
        500..=599 => ErrorKind::Upstream,
        _ => ErrorKind::Upstream,
    };
    let mut error = attach_http_status(
        LoomError::new(kind, message).with_phase(ErrorPhase::Transport),
        status,
    );
    if let Some(header) = www_authenticate {
        // 401 challenges carry OAuth discovery metadata; keep the raw header
        // in structured details instead of dropping it with the response.
        let mut details = error.details.take().unwrap_or_else(|| json!({}));
        if let Some(object) = details.as_object_mut() {
            object.insert("www_authenticate".to_string(), json!(header));
        }
        error = error.with_details(details);
    }
    if matches!(status, 408 | 429)
        && let Some(ms) = retry_after
            .and_then(parse_retry_after)
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    {
        error = error.with_retry_after_ms(ms);
    }
    if matches!(kind, ErrorKind::Upstream) && !(500..=599).contains(&status) {
        error = error.with_retryable(false);
    }
    error
}

/// MCP streamable HTTP transport.
///
/// Server-initiated list-change notifications are not exposed: streamable HTTP
/// would need a separate GET SSE notification stream that this transport does
/// not open. Callers rely on reconnect/re-list instead. Notifications
/// multiplexed into a POST response SSE stream are skipped unless they are
/// progress for that request.
pub struct HttpTransport {
    endpoint: String,
    client: Client,
    oauth: Option<OAuthConfig>,
    headers: Vec<(String, String)>,
    session_id: Mutex<Option<String>>,
    request_timeout: Mutex<Duration>,
    protocol_version: Mutex<Option<String>>,
    next_id: AtomicU64,
    reconnect: ReconnectConfig,
    initialized: AtomicBool,
    in_flight: Mutex<Vec<(u64, String)>>,
    /// Serializes re-initialization handshakes so a failing concurrent
    /// attempt cannot restore stale state over another attempt's new session.
    reinit_lock: tokio::sync::Mutex<()>,
}

/// Removes an in-flight request id even when the request future is dropped,
/// and sends `notifications/cancelled` for exactly that id unless the exchange
/// completed normally.
struct HttpCancelContext {
    client: Client,
    endpoint: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    method: String,
    timeout: Duration,
}

struct InFlightGuard<'a> {
    in_flight: &'a Mutex<Vec<(u64, String)>>,
    id: u64,
    cancel: Option<HttpCancelContext>,
}

impl InFlightGuard<'_> {
    fn finish(&mut self) {
        self.cancel = None;
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|(id, _)| *id != self.id);
        let Some(context) = self.cancel.take() else {
            return;
        };
        if context.method == "initialize" {
            return;
        }
        let payload = rpc_notification(
            "notifications/cancelled",
            Some(json!({"requestId": self.id, "reason": "Request cancelled"})),
        );
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut request = context.client.post(&context.endpoint);
                for (name, value) in context.headers {
                    request = request.header(name, value);
                }
                let _ = tokio::time::timeout(context.timeout, request.json(&payload).send()).await;
            });
        }
    }
}

async fn send_session_delete(
    client: Client,
    endpoint: String,
    headers: Vec<(HeaderName, HeaderValue)>,
) {
    let mut request = client.delete(&endpoint);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let _ = tokio::time::timeout(SESSION_CLOSE_TIMEOUT, request.send()).await;
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        let Some(headers) = self.take_session_headers() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(send_session_delete(
                self.client.clone(),
                self.endpoint.clone(),
                headers,
            ));
        }
    }
}

impl HttpTransport {
    pub fn new(config: HttpConfig) -> Self {
        // The timeout is applied per request so `McpClient::with_request_timeout`
        // can raise or lower it after construction; baking it into the client
        // would keep a short timeout in force forever.
        let client = Client::builder().build().unwrap_or_else(|_| Client::new());
        Self {
            endpoint: config.url,
            client,
            oauth: config.oauth,
            headers: config.headers,
            session_id: Mutex::new(None),
            request_timeout: Mutex::new(config.request_timeout),
            protocol_version: Mutex::new(None),
            next_id: AtomicU64::new(1),
            reconnect: config.reconnect,
            initialized: AtomicBool::new(false),
            in_flight: Mutex::new(Vec::new()),
            reinit_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn request_timeout(&self) -> Duration {
        *self
            .request_timeout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn protocol_version(&self) -> Option<String> {
        self.protocol_version
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_protocol_version(&self, version: Option<String>) {
        *self
            .protocol_version
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = version;
    }

    fn session_id(&self) -> Option<String> {
        self.session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_session_id(&self, session_id: String) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session_id);
    }

    /// Takes the session id and builds DELETE headers once so close and drop
    /// cannot both terminate the same session.
    fn take_session_headers(&self) -> Option<Vec<(HeaderName, HeaderValue)>> {
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()?;
        let protocol_version = self
            .protocol_version()
            .unwrap_or_else(|| PROTOCOL_VERSION.to_string());
        self.build_headers_for(Some(&session_id), &protocol_version)
            .ok()
    }

    /// Best-effort MCP session termination: streamable HTTP servers expect a
    /// DELETE carrying the negotiated session id. Failures are ignored because
    /// the session may already be gone.
    async fn delete_session(&self) {
        let Some(headers) = self.take_session_headers() else {
            return;
        };
        send_session_delete(self.client.clone(), self.endpoint.clone(), headers).await;
    }

    fn cancel_context(
        &self,
        method: &str,
        headers: Vec<(HeaderName, HeaderValue)>,
    ) -> HttpCancelContext {
        HttpCancelContext {
            client: self.client.clone(),
            endpoint: self.endpoint.clone(),
            headers,
            method: method.to_string(),
            timeout: self.request_timeout(),
        }
    }

    fn build_headers(&self) -> Result<Vec<(HeaderName, HeaderValue)>, LoomError> {
        let protocol_version = self
            .protocol_version()
            .unwrap_or_else(|| PROTOCOL_VERSION.to_string());
        let session_id = self.session_id();
        self.build_headers_for(session_id.as_deref(), &protocol_version)
    }

    fn build_headers_for(
        &self,
        session_id: Option<&str>,
        protocol_version: &str,
    ) -> Result<Vec<(HeaderName, HeaderValue)>, LoomError> {
        let protocol_value = HeaderValue::from_str(protocol_version)
            .map_err(|e| config_error(format!("invalid mcp protocol version header value: {e}")))?;
        // Later entries replace earlier ones by case-insensitive name, so
        // custom headers win over defaults, session, and OAuth values instead
        // of producing duplicate header values.
        let mut headers = Vec::new();
        set_header(
            &mut headers,
            CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        set_header(
            &mut headers,
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        // MCP streamable HTTP requires the negotiated protocol version on
        // post-initialize requests, falling back to the client revision.
        set_header(
            &mut headers,
            HeaderName::from_static("mcp-protocol-version"),
            protocol_value,
        );
        if let Some(session_id) = session_id {
            let value = HeaderValue::from_str(session_id)
                .map_err(|e| config_error(format!("invalid mcp session id header value: {e}")))?;
            set_header(&mut headers, HeaderName::from_static(SESSION_HEADER), value);
        }
        if let Some(oauth) = self.oauth.as_ref()
            && let Some(authorization) = oauth.authorization_header(&self.endpoint)?
        {
            let value = HeaderValue::from_str(&authorization)
                .map_err(|e| config_error(format!("invalid mcp OAuth token header value: {e}")))?;
            set_header(&mut headers, AUTHORIZATION, value);
        }
        for (key, value) in &self.headers {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| config_error(format!("invalid mcp header name `{key}`: {e}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|e| config_error(format!("invalid mcp header value for `{key}`: {e}")))?;
            set_header(&mut headers, name, value);
        }
        Ok(headers)
    }

    async fn send_inner(
        &self,
        payload: &Value,
        headers: &[(HeaderName, HeaderValue)],
        update_session: bool,
    ) -> Result<(Response, Option<String>), LoomError> {
        let timeout = self.request_timeout();
        let mut request = self.client.post(&self.endpoint);
        for (name, value) in headers {
            request = request.header(name.clone(), value.clone());
        }
        let response = tokio::time::timeout(timeout, request.json(payload).send())
            .await
            .map_err(|_| request_timeout_error("mcp http request failed: request timed out"))?
            .map_err(|e| transport_error("mcp http request failed", &e))?;
        let session_id = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if update_session && let Some(session_id) = &session_id {
            self.set_session_id(session_id.clone());
        }

        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let www_authenticate = response
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = tokio::time::timeout(timeout, response.text())
                .await
                .map_err(|_| {
                    request_timeout_error("mcp http error body read failed: request timed out")
                })?
                .map_err(|e| transport_error("mcp http error body read failed", &e))?;
            return Err(status_error(
                status.as_u16(),
                retry_after.as_deref(),
                www_authenticate.as_deref(),
                &body,
            ));
        }
        Ok((response, session_id))
    }

    async fn send(
        &self,
        payload: &Value,
        headers: &[(HeaderName, HeaderValue)],
    ) -> Result<Response, LoomError> {
        self.send_inner(payload, headers, true)
            .await
            .map(|(response, _)| response)
    }

    async fn parse_rpc_response(
        &self,
        response: Response,
        id: u64,
        token: Option<&Value>,
        sink: Option<&ProgressSink>,
    ) -> Result<Value, LoomError> {
        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
        if is_sse {
            read_sse_response(response, id, token, sink, self.request_timeout()).await
        } else {
            let body = tokio::time::timeout(self.request_timeout(), response.text())
                .await
                .map_err(|_| request_timeout_error("mcp http body read failed: request timed out"))?
                .map_err(|e| transport_error("mcp http body read failed", &e))?;
            let value: Value = serde_json::from_str(&body)
                .map_err(|e| malformed_json(format!("invalid JSON from mcp http server: {e}")))?;
            parse_response(id, value)
        }
    }

    async fn send_rpc_request(
        &self,
        id: u64,
        method: &str,
        params: &Value,
        sink: Option<ProgressSink>,
        headers: &[(HeaderName, HeaderValue)],
    ) -> Result<Value, LoomError> {
        let token = progress_token(params);
        let payload = rpc_request(id, method, params.clone());
        let response = self.send(&payload, headers).await?;
        let result = self
            .parse_rpc_response(response, id, token.as_ref(), sink.as_ref())
            .await?;
        if method == "initialize" {
            let negotiated = validate_initialize_protocol_version(&result)?;
            self.set_protocol_version(Some(negotiated));
            self.initialized.store(true, Ordering::SeqCst);
        }
        Ok(result)
    }

    fn is_session_not_found(&self, error: &LoomError) -> bool {
        http_status_of(error) == Some(404)
            && error.kind == ErrorKind::NotFound
            && self.session_id().is_some()
    }

    async fn reinitialize(&self) -> Result<(), LoomError> {
        let attempts = self.reconnect.max_attempts.max(1);
        let mut last_error = None;
        for attempt in 1..=attempts {
            match self.reinitialize_once().await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if attempt < attempts {
                        tokio::time::sleep(self.reconnect.delay(attempt)).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            LoomError::new(ErrorKind::Internal, "mcp http reconnect failed")
                .with_phase(ErrorPhase::Transport)
        }))
    }

    async fn reinitialize_once(&self) -> Result<(), LoomError> {
        let _reinit_guard = self.reinit_lock.lock().await;
        // The handshake runs against a fresh session without touching shared
        // state: concurrent requests keep using the previous session and
        // protocol version while it is in flight, and only a completed
        // handshake replaces them. A failed handshake therefore leaves the
        // prior state intact so a later 404 can still trigger recovery.
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let params = initialize_params();
        let headers = self.build_headers_for(None, PROTOCOL_VERSION)?;
        let payload = rpc_request(id, "initialize", params);
        let (response, session_id) = self.send_inner(&payload, &headers, false).await?;
        let result = self.parse_rpc_response(response, id, None, None).await?;
        let negotiated = validate_initialize_protocol_version(&result)?;
        let headers = self.build_headers_for(session_id.as_deref(), &negotiated)?;
        let payload = rpc_notification("notifications/initialized", None);
        let (_, notification_session) = self.send_inner(&payload, &headers, false).await?;
        let final_session = session_id.or(notification_session);
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = final_session;
        self.set_protocol_version(Some(negotiated));
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Requests that are safe to retry after a post-send transport failure.
/// `tools/call` is deliberately excluded: it may mutate server state, so a
/// transport error after the request was sent is surfaced at most once (only
/// a 404 session-not-found rejection, which the server did not execute, is
/// retried after re-initialization).
fn is_safe_to_retry(method: &str) -> bool {
    matches!(method, "tools/list" | "resources/list" | "resources/read")
}

fn is_retryable_transport(error: &LoomError) -> bool {
    matches!(
        error.kind,
        ErrorKind::Network | ErrorKind::Timeout | ErrorKind::Upstream
    ) && error.retryable
}

#[async_trait]
impl Transport for HttpTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        let initialized = self.initialized.load(Ordering::SeqCst);
        let max_attempts = if initialized && is_safe_to_retry(method) {
            self.reconnect.max_attempts.max(1)
        } else {
            1
        };
        let mut attempt = 0u32;
        let mut reinitialized = false;
        loop {
            attempt += 1;
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let headers = self.build_headers()?;
            let cancel_context = self.cancel_context(method, headers.clone());
            self.in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((id, method.to_string()));
            let mut guard = InFlightGuard {
                in_flight: &self.in_flight,
                id,
                cancel: Some(cancel_context),
            };
            let outcome = self
                .send_rpc_request(id, method, &params, sink.clone(), &headers)
                .await;
            match outcome {
                Ok(value) => {
                    guard.finish();
                    drop(guard);
                    return Ok(value);
                }
                Err(error) => {
                    // Transport timeouts with no HTTP response leave the
                    // server working; dropping the guard notifies it with the
                    // exact request id. Other completed exchanges disarm it.
                    if error.kind != ErrorKind::Timeout
                        || http_status_of(&error).is_some()
                        || method == "initialize"
                    {
                        guard.finish();
                    }
                    drop(guard);
                    if initialized && !reinitialized && self.is_session_not_found(&error) {
                        self.reinitialize().await?;
                        reinitialized = true;
                        continue;
                    }
                    if attempt < max_attempts && is_retryable_transport(&error) {
                        tokio::time::sleep(self.reconnect.delay(attempt)).await;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        let payload = rpc_notification(method, params);
        self.send(&payload, &self.build_headers()?).await?;
        Ok(())
    }

    async fn close(&self) {
        self.delete_session().await;
    }

    fn set_request_timeout(&self, timeout: Duration) {
        *self
            .request_timeout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = timeout;
    }
}

enum SseStep {
    Continue,
    Progress,
    Response(Value),
}

/// Read a minimal SSE stream incrementally so progress notifications are
/// forwarded as chunks arrive and the matching response returns without
/// waiting for the server to close the stream. `data:` lines are accumulated
/// until a blank line, then parsed as one JSON message; empty or non-JSON
/// keepalive frames, other notifications, and comments are skipped. Matching
/// progress resets the idle read deadline.
async fn read_sse_response(
    mut response: Response,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
    timeout: Duration,
) -> Result<Value, LoomError> {
    let mut data_lines: Vec<String> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut deadline = tokio::time::Instant::now() + timeout;
    loop {
        let chunk = match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(result) => result.map_err(|e| transport_error("mcp http stream read failed", &e))?,
            Err(_) => {
                return Err(request_timeout_error(
                    "mcp http stream read failed: request timed out",
                ));
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        pending.extend_from_slice(&chunk);
        while let Some(pos) = pending
            .iter()
            .position(|byte| *byte == b'\n' || *byte == b'\r')
        {
            let terminator = pending[pos];
            let next = if terminator == b'\r' {
                if pos + 1 >= pending.len() {
                    // Wait for the next chunk to distinguish CR from CRLF.
                    break;
                }
                if pending[pos + 1] == b'\n' {
                    pos + 2
                } else {
                    pos + 1
                }
            } else {
                pos + 1
            };
            let line = sse_line_text(&pending[..pos]);
            pending.drain(..next);
            match feed_sse_line(&line, &mut data_lines, id, token, sink)? {
                SseStep::Continue => {}
                SseStep::Progress => deadline = tokio::time::Instant::now() + timeout,
                SseStep::Response(result) => return Ok(result),
            }
        }
    }
    if !pending.is_empty() {
        let remaining = pending.strip_suffix(b"\r").unwrap_or(&pending);
        if !remaining.is_empty() {
            let line = sse_line_text(remaining);
            match feed_sse_line(&line, &mut data_lines, id, token, sink)? {
                SseStep::Continue | SseStep::Progress => {}
                SseStep::Response(result) => return Ok(result),
            }
        }
    }
    if let SseStep::Response(result) = dispatch_sse_event(&mut data_lines, id, token, sink)? {
        return Ok(result);
    }
    Err(LoomError::new(
        ErrorKind::Internal,
        "mcp http stream ended without response",
    )
    .with_phase(ErrorPhase::Protocol))
}

fn sse_line_text(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    String::from_utf8_lossy(line).into_owned()
}

fn feed_sse_line(
    line: &str,
    data_lines: &mut Vec<String>,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> Result<SseStep, LoomError> {
    if line.is_empty() {
        return dispatch_sse_event(data_lines, id, token, sink);
    }
    if line.starts_with(':') {
        return Ok(SseStep::Continue);
    }
    if let Some(rest) = line.strip_prefix("data:") {
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        data_lines.push(rest.to_string());
    }
    // `event:`, `id:` and `retry:` fields do not affect the payload.
    Ok(SseStep::Continue)
}

fn dispatch_sse_event(
    data_lines: &mut Vec<String>,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> Result<SseStep, LoomError> {
    if data_lines.is_empty() {
        return Ok(SseStep::Continue);
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    if payload.trim().is_empty() {
        return Ok(SseStep::Continue);
    }
    let Ok(value) = serde_json::from_str::<Value>(&payload) else {
        // Non-JSON keepalive frames are ignored so the stream stays open.
        return Ok(SseStep::Continue);
    };
    if response_matches(&value, id) {
        parse_response(id, value).map(SseStep::Response)
    } else if dispatch_progress(&value, token, sink) {
        Ok(SseStep::Progress)
    } else {
        Ok(SseStep::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    struct InitHandler {
        calls: Arc<AtomicUsize>,
    }

    impl Respond for InitHandler {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            match body["method"].as_str().unwrap_or("") {
                "initialize" => {
                    let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        ResponseTemplate::new(200)
                            .set_body_json(json!({
                                "jsonrpc": "2.0",
                                "id": body["id"],
                                "result": {
                                    "protocolVersion": PROTOCOL_VERSION,
                                    "capabilities": {},
                                    "serverInfo": {"name": "s", "version": "1"},
                                }
                            }))
                            .insert_header("Mcp-Session-Id", "sess-2")
                            .set_delay(Duration::from_millis(80))
                    } else {
                        ResponseTemplate::new(500)
                            .set_body_string("still down")
                            .set_delay(Duration::from_millis(160))
                    }
                }
                "notifications/initialized" => ResponseTemplate::new(202),
                _ => ResponseTemplate::new(400),
            }
        }
    }

    #[tokio::test]
    async fn concurrent_reinitialize_failure_keeps_new_session() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(InitHandler { calls })
            .mount(&server)
            .await;
        let transport = Arc::new(HttpTransport::new(HttpConfig::new(format!(
            "{}/mcp",
            server.uri()
        ))));
        let first = {
            let transport = transport.clone();
            tokio::spawn(async move { transport.reinitialize_once().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = {
            let transport = transport.clone();
            tokio::spawn(async move { transport.reinitialize_once().await })
        };
        assert!(first.await.unwrap().is_ok());
        assert!(second.await.unwrap().is_err());
        assert_eq!(transport.session_id().as_deref(), Some("sess-2"));
    }

    type SeenRequest = (String, Option<String>, Option<String>);

    #[derive(Clone)]
    struct HandshakeState {
        seen: Arc<std::sync::Mutex<Vec<SeenRequest>>>,
    }

    impl Respond for HandshakeState {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let rpc_method = body["method"].as_str().unwrap_or("").to_string();
            let session = request
                .headers
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let protocol = request
                .headers
                .get("mcp-protocol-version")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            self.seen
                .lock()
                .unwrap()
                .push((rpc_method.clone(), session, protocol));
            match rpc_method.as_str() {
                "initialize" => ResponseTemplate::new(200)
                    .set_body_json(json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "protocolVersion": PROTOCOL_VERSION,
                            "capabilities": {},
                            "serverInfo": {"name": "s", "version": "1"},
                        }
                    }))
                    .insert_header("Mcp-Session-Id", "sess-new")
                    .set_delay(Duration::from_millis(120)),
                "notifications/initialized" => ResponseTemplate::new(202),
                "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {"tools": []},
                })),
                _ => ResponseTemplate::new(400),
            }
        }
    }

    #[tokio::test]
    async fn reinitialize_keeps_shared_session_available_during_handshake() {
        let server = MockServer::start().await;
        let state = HandshakeState {
            seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(state.clone())
            .mount(&server)
            .await;
        let transport = Arc::new(HttpTransport::new(HttpConfig::new(format!(
            "{}/mcp",
            server.uri()
        ))));
        transport.set_session_id("sess-old".to_string());
        transport.set_protocol_version(Some("2025-11-25".to_string()));
        transport.initialized.store(true, Ordering::SeqCst);

        let reinit = {
            let transport = transport.clone();
            tokio::spawn(async move { transport.reinitialize_once().await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        transport.request("tools/list", json!({})).await.unwrap();
        reinit.await.unwrap().unwrap();

        let seen = state.seen.lock().unwrap().clone();
        let list = seen
            .iter()
            .find(|(method, _, _)| method == "tools/list")
            .expect("tools/list request recorded");
        assert_eq!(list.1.as_deref(), Some("sess-old"), "{seen:?}");
        assert_eq!(list.2.as_deref(), Some("2025-11-25"), "{seen:?}");
        assert_eq!(transport.session_id().as_deref(), Some("sess-new"));
        assert_eq!(
            transport.protocol_version().as_deref(),
            Some(PROTOCOL_VERSION)
        );
    }

    #[tokio::test]
    async fn sse_null_id_error_response_fails_the_request() {
        let server = MockServer::start().await;
        let body = format!(
            "data: {}\n\n",
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}})
        );
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .mount(&server)
            .await;
        let transport = HttpTransport::new(HttpConfig::new(format!("{}/mcp", server.uri())));
        let error = transport
            .request("tools/list", json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::ToolError, "{error:?}");
        assert!(error.message.contains("parse error"), "{error:?}");
    }
}
