//! MCP client: initialize handshake, tool and resource discovery, resource
//! reads, and tool calls.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{CancellationToken, ContentBlock, LoomError};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::http::{HttpConfig, HttpTransport};
use crate::stdio::{StdioConfig, StdioTransport};
use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport, initialize_params,
    validate_initialize_protocol_version,
};
use crate::types::{
    McpCallResult, McpResource, McpServerInfo, McpTool, parse_call_result,
    parse_resource_read_result,
};

pub struct McpClient {
    transport: Arc<dyn Transport>,
    server_info: McpServerInfo,
    request_timeout: Duration,
    next_progress_token: AtomicU64,
    notifications: Mutex<Option<UnboundedReceiver<ServerNotification>>>,
}

impl Drop for McpClient {
    fn drop(&mut self) {
        // Dropping a client without an explicit close still gets the transport
        // a bounded shutdown attempt while a runtime is available.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let transport = self.transport.clone();
            handle.spawn(async move { transport.close().await });
        }
    }
}

const MAX_LIST_PAGES: usize = 1000;

#[derive(Deserialize)]
struct ToolsListResult {
    #[serde(default)]
    tools: Vec<McpTool>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct ResourcesListResult {
    #[serde(default)]
    resources: Vec<McpResource>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

async fn request_with_timeout_and_cancel(
    transport: &dyn Transport,
    method: &str,
    params: Value,
    sink: Option<ProgressSink>,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<Value, LoomError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(LoomError::new(
            ErrorKind::Cancelled,
            format!("mcp request `{method}` cancelled"),
        )
        .with_phase(ErrorPhase::Transport));
    }
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let wrapped_sink = sink.map(|sink| {
        let progress_tx = progress_tx.clone();
        Arc::new(move |params: Value| {
            sink(params);
            let _ = progress_tx.send(());
        }) as ProgressSink
    });
    let future = transport.request_with_progress(method, params, wrapped_sink);
    tokio::pin!(future);
    let sleep = tokio::time::sleep(timeout);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            biased;
            _ = async {
                match cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                // Dropping `future` cancels only this request in the transport
                // and triggers `notifications/cancelled` for its request id.
                return Err(LoomError::new(
                    ErrorKind::Cancelled,
                    format!("mcp request `{method}` cancelled"),
                )
                .with_phase(ErrorPhase::Transport));
            }
            result = &mut future => return result,
            _ = progress_rx.recv() => {
                // Progress means the server is still working: give the request
                // a fresh idle window instead of a fixed whole-exchange limit.
                sleep.as_mut().reset(tokio::time::Instant::now() + timeout);
            }
            _ = &mut sleep => {
                // Dropping the request future cancels only this request in the
                // transport: transports send notifications/cancelled for their
                // own request id.
                return Err(LoomError::new(
                    ErrorKind::Timeout,
                    format!(
                        "mcp request `{method}` timed out after {}ms",
                        timeout.as_millis()
                    ),
                )
                .with_phase(ErrorPhase::Transport));
            }
        }
    }
}

async fn request_with_timeout(
    transport: &dyn Transport,
    method: &str,
    params: Value,
    sink: Option<ProgressSink>,
    timeout: Duration,
) -> Result<Value, LoomError> {
    request_with_timeout_and_cancel(transport, method, params, sink, timeout, None).await
}

impl McpClient {
    pub async fn connect_stdio(config: StdioConfig) -> Result<Self, LoomError> {
        let timeout = config.request_timeout;
        let transport = StdioTransport::connect(config).await?;
        Self::from_transport_with_timeout(Arc::new(transport), timeout).await
    }

    pub async fn connect_http(config: HttpConfig) -> Result<Self, LoomError> {
        let timeout = config.request_timeout;
        let transport = HttpTransport::new(config);
        Self::from_transport_with_timeout(Arc::new(transport), timeout).await
    }

    /// Perform the initialize handshake over an already-built transport using
    /// the default 120s per-request timeout.
    pub async fn from_transport(transport: Arc<dyn Transport>) -> Result<Self, LoomError> {
        Self::from_transport_with_timeout(
            transport,
            Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
        )
        .await
    }

    /// Perform the initialize handshake over an already-built transport with
    /// an explicit per-request timeout.
    pub async fn from_transport_with_timeout(
        transport: Arc<dyn Transport>,
        request_timeout: Duration,
    ) -> Result<Self, LoomError> {
        transport.set_request_timeout(request_timeout);
        let result = request_with_timeout(
            transport.as_ref(),
            "initialize",
            initialize_params(),
            None,
            request_timeout,
        )
        .await?;
        validate_initialize_protocol_version(&result)?;
        let server_info = McpServerInfo::from_initialize_result(&result);
        let notifications = transport.take_notifications();
        let client = Self {
            transport,
            server_info,
            request_timeout,
            next_progress_token: AtomicU64::new(1),
            notifications: Mutex::new(notifications),
        };
        client.notify("notifications/initialized", None).await?;
        Ok(client)
    }

    pub fn server_info(&self) -> &McpServerInfo {
        &self.server_info
    }

    /// Take the receiver for server-initiated notifications forwarded by the
    /// transport. Returns `None` when the transport does not expose a
    /// notification stream (the HTTP transport does not) or the receiver was
    /// already taken.
    pub fn take_notifications(&self) -> Option<UnboundedReceiver<ServerNotification>> {
        self.notifications
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Idle timeout applied to every request, reset whenever a progress
    /// notification arrives for it.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Best-effort graceful shutdown of the underlying transport.
    pub async fn close(&self) {
        self.transport.close().await;
    }

    /// True once the underlying transport has permanently closed.
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    /// Optional recent diagnostic excerpt from the underlying transport.
    pub fn recent_diagnostics(&self) -> Option<String> {
        self.transport.recent_diagnostics()
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self.transport.set_request_timeout(timeout);
        self
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        match tokio::time::timeout(self.request_timeout, self.transport.notify(method, params))
            .await
        {
            Ok(result) => result,
            Err(_) => Err(LoomError::new(
                ErrorKind::Timeout,
                format!(
                    "mcp notification `{method}` timed out after {}ms",
                    self.request_timeout.as_millis()
                ),
            )
            .with_phase(ErrorPhase::Transport)),
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        self.request_with_cancel(method, params, sink, None).await
    }

    async fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, LoomError> {
        request_with_timeout_and_cancel(
            self.transport.as_ref(),
            method,
            params,
            sink,
            self.request_timeout,
            cancel,
        )
        .await
    }

    /// Fetch every page of a list method, following `nextCursor` until the
    /// server stops returning one. `extract` maps each result page onto its
    /// items and optional next cursor.
    async fn list_pages<T>(
        &self,
        method: &str,
        mut extract: impl FnMut(Value) -> Result<(Vec<T>, Option<String>), LoomError>,
    ) -> Result<Vec<T>, LoomError> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();
        let mut pages = 0usize;
        loop {
            if pages >= MAX_LIST_PAGES {
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    format!("mcp `{method}` pagination exceeded {MAX_LIST_PAGES} pages"),
                )
                .with_phase(ErrorPhase::Protocol));
            }
            pages += 1;
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request(method, params, None).await?;
            let (mut page_items, next_cursor) = extract(result)?;
            items.append(&mut page_items);
            match next_cursor {
                // A repeated cursor would loop forever against a buggy server.
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(items)
    }

    pub async fn list_tools(&self) -> Result<Vec<McpTool>, LoomError> {
        let mut tools = self
            .list_pages("tools/list", |result| {
                let page: ToolsListResult = serde_json::from_value(result).map_err(|e| {
                    LoomError::new(
                        ErrorKind::Internal,
                        format!("invalid tools/list result: {e}"),
                    )
                    .with_phase(ErrorPhase::Protocol)
                })?;
                Ok((page.tools, page.next_cursor))
            })
            .await?;
        tools.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.description.cmp(&b.description))
        });
        Ok(tools)
    }

    pub async fn list_resources(&self) -> Result<Vec<McpResource>, LoomError> {
        let mut resources = self
            .list_pages("resources/list", |result| {
                let page: ResourcesListResult = serde_json::from_value(result).map_err(|e| {
                    LoomError::new(
                        ErrorKind::Internal,
                        format!("invalid resources/list result: {e}"),
                    )
                    .with_phase(ErrorPhase::Protocol)
                })?;
                Ok((page.resources, page.next_cursor))
            })
            .await?;
        resources.sort_by(|a, b| a.uri.cmp(&b.uri).then_with(|| a.name.cmp(&b.name)));
        Ok(resources)
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Vec<ContentBlock>, LoomError> {
        let result = self
            .request("resources/read", json!({ "uri": uri }), None)
            .await?;
        parse_resource_read_result(result)
    }

    pub async fn read_resource_with_cancel(
        &self,
        uri: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<ContentBlock>, LoomError> {
        let result = self
            .request_with_cancel("resources/read", json!({ "uri": uri }), None, Some(cancel))
            .await?;
        parse_resource_read_result(result)
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<McpCallResult, LoomError> {
        self.call_tool_with_progress(name, arguments, None).await
    }

    /// Call a tool, forwarding `notifications/progress` for this call to
    /// `sink`. When a sink is attached the request carries a generated
    /// `_meta.progressToken` the server is expected to echo.
    pub async fn call_tool_with_progress(
        &self,
        name: &str,
        arguments: Value,
        sink: Option<ProgressSink>,
    ) -> Result<McpCallResult, LoomError> {
        self.call_tool_with_progress_and_cancel(name, arguments, sink, None)
            .await
    }

    /// Call a tool with optional progress forwarding and cooperative
    /// cancellation (`notifications/cancelled` is sent when `cancel` fires).
    pub async fn call_tool_with_progress_and_cancel(
        &self,
        name: &str,
        arguments: Value,
        sink: Option<ProgressSink>,
        cancel: Option<&CancellationToken>,
    ) -> Result<McpCallResult, LoomError> {
        let mut params = json!({
            "name": name,
            "arguments": arguments,
        });
        if sink.is_some() {
            let token = self.next_progress_token.fetch_add(1, Ordering::SeqCst);
            params["_meta"] = json!({ "progressToken": format!("loom-progress-{token}") });
        }
        let result = self
            .request_with_cancel("tools/call", params, sink, cancel)
            .await?;
        parse_call_result(result)
    }
}
