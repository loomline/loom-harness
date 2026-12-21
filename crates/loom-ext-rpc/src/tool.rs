//! `Tool` adapter for tools advertised by an RPC extension.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ErrorPhase, ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use loom_ext::ExtensionContext;
use serde_json::{Value, json};

use crate::process::RpcProcess;
use crate::protocol::{ToolCallParams, ToolCallResult, ToolDescriptor};

pub(crate) struct RpcTool {
    process: RpcProcess,
    context: ExtensionContext,
    default_request_timeout: Duration,
    name: String,
    description: String,
    parameters: Value,
    execution_mode: ExecutionMode,
    timeout: Option<Duration>,
    read_only: bool,
    concurrency_safe: bool,
    scope: ToolScope,
    exposure: ToolExposure,
    namespace: Option<String>,
    default_active: bool,
    annotations: ToolAnnotations,
    next_call_id: AtomicU64,
}

impl RpcTool {
    pub(crate) fn from_descriptor(
        descriptor: ToolDescriptor,
        context: ExtensionContext,
        process: RpcProcess,
        default_request_timeout: Duration,
    ) -> Result<Self, String> {
        descriptor.validate()?;
        let timeout = descriptor.timeout_ms.map(Duration::from_millis);
        let default_active = descriptor.default_active.unwrap_or(!matches!(
            descriptor.exposure,
            ToolExposure::Deferred | ToolExposure::Hidden
        ));
        let annotations = descriptor.annotations.unwrap_or_else(|| ToolAnnotations {
            read_only_hint: descriptor.read_only,
            ..ToolAnnotations::default()
        });
        Ok(Self {
            process,
            context,
            default_request_timeout,
            name: descriptor.name,
            description: descriptor.description,
            parameters: descriptor.parameters,
            execution_mode: descriptor.execution_mode,
            timeout,
            read_only: descriptor.read_only,
            concurrency_safe: descriptor.concurrency_safe,
            scope: descriptor.scope,
            exposure: descriptor.exposure,
            namespace: descriptor.namespace,
            default_active,
            annotations,
            next_call_id: AtomicU64::new(1),
        })
    }

    fn call_id(&self, provided: &str) -> String {
        if provided.trim().is_empty() {
            format!(
                "rpc-{}-{}",
                self.name,
                self.next_call_id.fetch_add(1, Ordering::SeqCst)
            )
        } else {
            provided.to_string()
        }
    }
}

#[async_trait]
impl Tool for RpcTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.execution_mode
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    fn default_active(&self) -> bool {
        self.default_active
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn is_concurrency_safe(&self) -> bool {
        self.concurrency_safe
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        if let Err(error) = self.context.ensure_current() {
            return ToolResult::with_error(
                error.clone(),
                format!("extension tool `{}` failed: {}", self.name, error.message),
            );
        }
        let call_id = self.call_id(&ctx.call_id);
        let progress_guard = ctx.updates.as_ref().map(|sender| {
            self.process
                .register_progress(call_id.clone(), sender.clone())
        });
        let timeout = self.timeout.unwrap_or(self.default_request_timeout);
        let params = ToolCallParams {
            call_id: call_id.clone(),
            tool_name: self.name.clone(),
            arguments: args,
            deadline_ms: self
                .timeout
                .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
        };
        let params = match serde_json::to_value(params) {
            Ok(params) => params,
            Err(error) => {
                drop(progress_guard);
                return ToolResult::error_kind(
                    ErrorKind::ToolError,
                    format!(
                        "extension tool `{}` could not serialize arguments: {error}",
                        self.name
                    ),
                );
            }
        };
        let cancel_notification = ("$/cancel", json!({ "call_id": call_id }));
        let response = self
            .process
            .request_cancellable(
                "tool/call",
                params,
                timeout,
                Some(&ctx.cancel),
                Some(cancel_notification),
            )
            .await;
        drop(progress_guard);
        match response {
            Ok(value) => match serde_json::from_value::<ToolCallResult>(value) {
                Ok(result) => match result.convert(&self.name) {
                    Ok(result) => result,
                    Err(message) => invalid_result(&self.name, message),
                },
                Err(error) => invalid_result(&self.name, error.to_string()),
            },
            Err(error) => failure_result(&self.name, error),
        }
    }
}

fn invalid_result(tool: &str, message: impl Into<String>) -> ToolResult {
    ToolResult::error_kind(
        ErrorKind::ToolError,
        format!(
            "extension tool `{tool}` returned an invalid result: {}",
            message.into()
        ),
    )
}

fn failure_result(tool: &str, error: LoomError) -> ToolResult {
    let text = match error.kind {
        ErrorKind::Cancelled => format!("extension tool `{tool}` cancelled"),
        ErrorKind::Timeout => format!("extension tool `{tool}` timed out: {}", error.message),
        _ => format!("extension tool `{tool}` failed: {}", error.message),
    };
    let error = if error.phase.is_none() {
        error.with_phase(ErrorPhase::Tool)
    } else {
        error
    };
    ToolResult::with_error(error, text)
}
