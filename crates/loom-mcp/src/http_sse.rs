//! Incremental SSE framing and server-request replies for [`HttpTransport`].

use std::time::Duration;

use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, Response};
use serde_json::Value;

use crate::http::{request_timeout_error, transport_error};
use crate::transport::{
    ProgressSink, dispatch_progress, handle_server_request, is_server_request, parse_response,
    response_matches,
};

/// Bound POST replies to server-initiated requests arriving inside SSE streams.
const SERVER_REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum buffered SSE line or accumulated event payload size (matches stdio).
const MAX_SSE_BUFFER_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct SseReplyContext<'a> {
    pub(crate) client: &'a Client,
    pub(crate) endpoint: &'a str,
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
}

enum SseStep {
    Continue,
    Progress,
    ServerRequest(Value),
    Response(Value),
}

async fn post_server_request_reply(reply: &SseReplyContext<'_>, response: &Value) {
    let mut request = reply.client.post(reply.endpoint);
    for (name, value) in &reply.headers {
        request = request.header(name.clone(), value.clone());
    }
    let result =
        tokio::time::timeout(SERVER_REQUEST_REPLY_TIMEOUT, request.json(response).send()).await;
    match result {
        Ok(Ok(resp)) if resp.status().is_success() => {}
        Ok(Ok(resp)) => {
            tracing::warn!(
                endpoint = %reply.endpoint,
                status = %resp.status(),
                "mcp http server-request reply returned non-success status"
            );
        }
        Ok(Err(error)) => {
            tracing::warn!(
                endpoint = %reply.endpoint,
                error = %error,
                "failed to POST mcp http server-request reply"
            );
        }
        Err(_) => {
            tracing::warn!(
                endpoint = %reply.endpoint,
                "timed out posting mcp http server-request reply"
            );
        }
    }
}

fn sse_buffer_overflow_error() -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        format!("mcp http SSE buffer exceeded maximum size of {MAX_SSE_BUFFER_BYTES} bytes"),
    )
    .with_phase(ErrorPhase::Protocol)
}

/// Read an HTTP response body incrementally while enforcing a hard byte cap
/// and a single overall deadline. When `truncate_on_overflow` is true (used
/// for non-2xx error bodies), reading stops at `max_bytes` and returns a lossy
/// UTF-8 string so status classification stays intact. Otherwise overflow
/// fails closed with an error and invalid UTF-8 is rejected.
pub(crate) async fn read_bounded_body(
    mut response: Response,
    max_bytes: usize,
    timeout: Duration,
    context: &str,
    truncate_on_overflow: bool,
) -> Result<String, LoomError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut bytes = Vec::new();
    loop {
        let chunk = match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(result) => result.map_err(|e| transport_error(context, &e))?,
            Err(_) => {
                return Err(request_timeout_error(&format!(
                    "{context}: request timed out"
                )));
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            if truncate_on_overflow {
                let remaining = max_bytes.saturating_sub(bytes.len());
                bytes.extend_from_slice(&chunk[..remaining]);
                break;
            }
            return Err(LoomError::new(
                ErrorKind::Upstream,
                format!("{context}: response body exceeded maximum size of {max_bytes} bytes"),
            )
            .with_phase(ErrorPhase::Protocol));
        }
        bytes.extend_from_slice(&chunk);
    }
    if truncate_on_overflow {
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        String::from_utf8(bytes).map_err(|e| {
            LoomError::new(
                ErrorKind::Internal,
                format!("{context}: response body was not valid UTF-8: {e}"),
            )
            .with_phase(ErrorPhase::Transport)
        })
    }
}

/// Read a minimal SSE stream incrementally so progress notifications are
/// forwarded as chunks arrive, server-initiated requests are answered using the
/// shared handler, and the matching response returns without waiting for the
/// server to close the stream. `data:` lines are accumulated until a blank
/// line, then parsed as one JSON message; empty or non-JSON keepalive frames,
/// other notifications, and comments are skipped. Matching progress resets the
/// idle read deadline.
pub(crate) async fn read_sse_response(
    mut response: Response,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
    timeout: Duration,
    reply: Option<&SseReplyContext<'_>>,
) -> Result<Value, LoomError> {
    let mut data_lines: Vec<String> = Vec::new();
    let mut data_bytes: usize = 0;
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
        if pending.len().saturating_add(chunk.len()) > MAX_SSE_BUFFER_BYTES {
            return Err(sse_buffer_overflow_error());
        }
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
            match feed_sse_line(&line, &mut data_lines, &mut data_bytes, id, token, sink)? {
                SseStep::Continue => {}
                SseStep::Progress => deadline = tokio::time::Instant::now() + timeout,
                SseStep::ServerRequest(req) => {
                    if let (Some(reply_ctx), Some(body)) = (reply, handle_server_request(&req)) {
                        post_server_request_reply(reply_ctx, &body).await;
                    }
                }
                SseStep::Response(result) => return Ok(result),
            }
        }
    }
    if !pending.is_empty() {
        let remaining = pending.strip_suffix(b"\r").unwrap_or(&pending);
        if !remaining.is_empty() {
            let line = sse_line_text(remaining);
            match feed_sse_line(&line, &mut data_lines, &mut data_bytes, id, token, sink)? {
                SseStep::Continue | SseStep::Progress => {}
                SseStep::ServerRequest(req) => {
                    if let (Some(reply_ctx), Some(body)) = (reply, handle_server_request(&req)) {
                        post_server_request_reply(reply_ctx, &body).await;
                    }
                }
                SseStep::Response(result) => return Ok(result),
            }
        }
    }
    match dispatch_sse_event(&mut data_lines, &mut data_bytes, id, token, sink)? {
        SseStep::Response(result) => return Ok(result),
        SseStep::ServerRequest(req) => {
            if let (Some(reply_ctx), Some(body)) = (reply, handle_server_request(&req)) {
                post_server_request_reply(reply_ctx, &body).await;
            }
        }
        SseStep::Continue | SseStep::Progress => {}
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
    data_bytes: &mut usize,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> Result<SseStep, LoomError> {
    if line.is_empty() {
        return dispatch_sse_event(data_lines, data_bytes, id, token, sink);
    }
    if line.starts_with(':') {
        return Ok(SseStep::Continue);
    }
    if let Some(rest) = line.strip_prefix("data:") {
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        let added = rest.len().saturating_add(1);
        if data_bytes.saturating_add(added) > MAX_SSE_BUFFER_BYTES {
            return Err(sse_buffer_overflow_error());
        }
        *data_bytes += added;
        data_lines.push(rest.to_string());
    }
    // `event:`, `id:` and `retry:` fields do not affect the payload.
    Ok(SseStep::Continue)
}

fn dispatch_sse_event(
    data_lines: &mut Vec<String>,
    data_bytes: &mut usize,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> Result<SseStep, LoomError> {
    if data_lines.is_empty() {
        return Ok(SseStep::Continue);
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    *data_bytes = 0;
    if payload.trim().is_empty() {
        return Ok(SseStep::Continue);
    }
    let Ok(value) = serde_json::from_str::<Value>(&payload) else {
        // Non-JSON keepalive frames are ignored so the stream stays open.
        return Ok(SseStep::Continue);
    };
    if is_server_request(&value) {
        Ok(SseStep::ServerRequest(value))
    } else if response_matches(&value, id) {
        parse_response(id, value).map(SseStep::Response)
    } else if dispatch_progress(&value, token, sink) {
        Ok(SseStep::Progress)
    } else {
        Ok(SseStep::Continue)
    }
}
