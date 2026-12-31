//! ABI contribution adapters backed by [`RpcAsyncTransport`].

use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ErrorPhase, ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use loom_ext::abi::{
    AbiCommand, AbiExecutionScope, CallLease, CommandContext, CommandOutcome, RichCommandSpec,
    ServiceCall, ServiceError, ServiceHandler,
};
use serde_json::{Value, json};

pub(crate) use super::contributions_hooks::RpcAbiHook;
pub(crate) use super::contributions_middleware::RpcAbiMiddleware;
use crate::adapter::protocol::{AbiCommandCallParams, AbiCommandCompleteParams, AbiToolCallParams};
use crate::adapter::transport::RpcAsyncTransport;
use crate::protocol::{CommandCallResult, ToolCallResult, ToolDescriptor};

/// `loom_core::Tool` implementation forwarding calls over async JSON-RPC.
pub(crate) struct RpcAbiTool {
    transport: RpcAsyncTransport,
    bound_scope: AbiExecutionScope,
    bound_lease: Option<CallLease>,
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
}

impl RpcAbiTool {
    pub(crate) fn from_descriptor(
        descriptor: ToolDescriptor,
        transport: RpcAsyncTransport,
        bound_scope: AbiExecutionScope,
    ) -> Result<Self, String> {
        descriptor.validate()?;
        let timeout = descriptor.timeout_ms.map(Duration::from_millis);
        let default_active = descriptor.default_active.unwrap_or(!matches!(
            descriptor.exposure,
            ToolExposure::Deferred | ToolExposure::Hidden
        ));
        let annotations = descriptor.effective_annotations();
        Ok(Self {
            transport,
            bound_scope,
            bound_lease: None,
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
        })
    }

    pub(crate) fn with_scope_and_lease(
        &self,
        scope: AbiExecutionScope,
        lease: Option<CallLease>,
    ) -> Self {
        Self {
            transport: self.transport.clone(),
            bound_scope: scope,
            bound_lease: lease,
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            execution_mode: self.execution_mode,
            timeout: self.timeout,
            read_only: self.read_only,
            concurrency_safe: self.concurrency_safe,
            scope: self.scope,
            exposure: self.exposure,
            namespace: self.namespace.clone(),
            default_active: self.default_active,
            annotations: self.annotations.clone(),
        }
    }

    fn call_id(&self, provided: &str) -> String {
        let seq = self.transport.next_call_id();
        if provided.trim().is_empty() {
            format!("rpc-abi-tool-{}-{seq}", self.name)
        } else {
            format!("{provided}-{seq}")
        }
    }
}

#[async_trait]
impl Tool for RpcAbiTool {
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
        let call_id = self.call_id(&ctx.call_id);
        let host_call_id = if ctx.call_id.trim().is_empty() {
            call_id.as_str()
        } else {
            ctx.call_id.as_str()
        };
        let argument_digest = loom_core::canonical_arguments_digest(&args);
        let operation_id = ctx
            .execution
            .operation_id
            .clone()
            .unwrap_or_else(|| host_call_id.to_string());
        let attempt = ctx.attempt;
        let scope = self.bound_scope.clone();
        let _scope_guard = self.transport.enter_tool_call_scope(
            &call_id,
            host_call_id,
            &scope,
            self.bound_lease.as_ref(),
        );
        let progress_guard = ctx.updates.as_ref().map(|sender| {
            self.transport
                .register_progress(call_id.clone(), sender.clone())
        });
        let timeout = self
            .timeout
            .unwrap_or_else(|| self.transport.request_timeout());
        let params = AbiToolCallParams {
            call_id: call_id.clone(),
            name: self.name.clone(),
            args,
            deadline_ms: self
                .timeout
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            call_lease: self.bound_lease.clone(),
            execution: None,
            resume: ctx.resume.clone(),
            scope,
        };
        let params = match serde_json::to_value(params) {
            Ok(value) => value,
            Err(error) => {
                drop(progress_guard);
                return ToolResult::error_kind(
                    ErrorKind::ToolError,
                    format!(
                        "extension tool `{}` failed to serialize arguments: {error}",
                        self.name
                    ),
                );
            }
        };
        let response = self
            .transport
            .request(
                "tool/call",
                params,
                timeout,
                Some(&ctx.cancel),
                Some(&call_id),
            )
            .await;
        drop(progress_guard);
        match response {
            Ok(value) => match serde_json::from_value::<ToolCallResult>(value) {
                Ok(result) => {
                    if let Some(suspend_val) = result.suspend.as_ref().filter(|v| !v.is_null()) {
                        let req = match loom_ext::abi::parse_tool_suspend_payload(
                            suspend_val,
                            loom_ext::abi::ToolSuspendContext {
                                call_id: host_call_id,
                                tool_name: &self.name,
                                operation_id: &operation_id,
                                attempt,
                                argument_digest: &argument_digest,
                                extension_id: self.transport.extension_id(),
                                extension_generation: self.transport.generation(),
                            },
                        ) {
                            Ok(req) => req,
                            Err(err) => {
                                return ToolResult::with_error(
                                    err.clone(),
                                    format!(
                                        "extension tool `{}` returned an invalid suspend payload: {}",
                                        self.name, err.message
                                    ),
                                );
                            }
                        };
                        if let Err(err) = ctx.request_suspension(req) {
                            return ToolResult::error_kind(
                                ErrorKind::ToolError,
                                format!(
                                    "extension tool `{}` cannot suspend: {}",
                                    self.name, err.message
                                ),
                            );
                        }
                        return ToolResult::text("suspended");
                    }
                    match result.convert(&self.name) {
                        Ok(result) => result,
                        Err(msg) => ToolResult::error_kind(
                            ErrorKind::ToolError,
                            format!(
                                "extension tool `{}` returned an invalid result: {msg}",
                                self.name
                            ),
                        ),
                    }
                }
                Err(error) => ToolResult::error_kind(
                    ErrorKind::ToolError,
                    format!(
                        "extension tool `{}` returned an invalid result: {error}",
                        self.name
                    ),
                ),
            },
            Err(error) => {
                let text = match error.kind {
                    ErrorKind::Cancelled => format!("extension tool `{}` cancelled", self.name),
                    ErrorKind::Timeout => {
                        format!(
                            "extension tool `{}` timed out: {}",
                            self.name, error.message
                        )
                    }
                    _ => format!("extension tool `{}` failed: {}", self.name, error.message),
                };
                let error = if error.phase.is_none() {
                    error.with_phase(ErrorPhase::Tool)
                } else {
                    error
                };
                ToolResult::with_error(error, text)
            }
        }
    }
}

/// `AbiCommand` implementation forwarding slash commands over async JSON-RPC.
pub(crate) struct RpcAbiCommand {
    transport: RpcAsyncTransport,
    spec: RichCommandSpec,
    bound_lease: Option<CallLease>,
}

impl RpcAbiCommand {
    pub(crate) fn new(transport: RpcAsyncTransport, spec: RichCommandSpec) -> Self {
        Self {
            transport,
            spec,
            bound_lease: None,
        }
    }

    pub(crate) fn with_lease(&self, lease: Option<CallLease>) -> Self {
        Self {
            transport: self.transport.clone(),
            spec: self.spec.clone(),
            bound_lease: lease,
        }
    }
}

#[async_trait]
impl AbiCommand for RpcAbiCommand {
    fn spec(&self) -> RichCommandSpec {
        self.spec.clone()
    }

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        let call_id = format!(
            "rpc-abi-cmd-{}-{}",
            self.spec.name,
            self.transport.next_call_id()
        );
        let _scope_guard =
            self.transport
                .enter_call_scope(&call_id, &ctx.scope, self.bound_lease.as_ref());
        let params = AbiCommandCallParams {
            call_id: call_id.clone(),
            command: self.spec.name.clone(),
            args: args.to_string(),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope: ctx.scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to serialize command call `{}`: {error}",
                    self.spec.name
                ),
            )
        })?;
        let response = self
            .transport
            .request(
                "command/call",
                params,
                self.transport.request_timeout(),
                Some(&ctx.cancel),
                Some(&call_id),
            )
            .await?;
        let result: CommandCallResult = serde_json::from_value(response).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!(
                    "extension command `{}` returned an invalid result: {error}",
                    self.spec.name
                ),
            )
        })?;
        Ok(CommandOutcome {
            output: result.output,
            output_mode: Some(self.spec.output_mode),
        })
    }

    fn supports_completion(&self) -> bool {
        self.spec.has_completions
    }

    async fn complete(
        &self,
        prefix: &str,
        ctx: CommandContext,
    ) -> Result<Vec<loom_ext::abi::CommandCompletionItem>, LoomError> {
        if !self.spec.has_completions {
            return Ok(Vec::new());
        }
        let call_id = format!(
            "rpc-abi-cmd-complete-{}-{}",
            self.spec.name,
            self.transport.next_call_id()
        );
        let _scope_guard =
            self.transport
                .enter_call_scope(&call_id, &ctx.scope, self.bound_lease.as_ref());
        let params = AbiCommandCompleteParams {
            call_id: call_id.clone(),
            command: self.spec.name.clone(),
            prefix: prefix.to_string(),
            limit: Some(loom_ext::abi::MAX_COMMAND_COMPLETION_ITEMS),
            call_lease: self.bound_lease.clone(),
            scope: ctx.scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to serialize command complete `{}`: {error}",
                    self.spec.name
                ),
            )
        })?;
        let response = self
            .transport
            .request(
                "command/complete",
                params,
                self.transport.request_timeout(),
                Some(&ctx.cancel),
                Some(&call_id),
            )
            .await?;
        let raw_items = if let Some(items) = response.get("items") {
            items.clone()
        } else {
            response
        };
        let items: Vec<loom_ext::abi::CommandCompletionItem> = serde_json::from_value(raw_items)
            .map_err(|error| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "extension command `{}` returned invalid completion items: {error}",
                        self.spec.name
                    ),
                )
            })?;
        let (sanitized, _) = loom_ext::abi::sanitize_command_completion_items(
            items,
            loom_ext::abi::MAX_COMMAND_COMPLETION_ITEMS,
        );
        Ok(sanitized)
    }
}

/// Exposes an extension-declared namespaced RPC method (`ext/<id>/<method>`).
pub(crate) struct RpcAbiServiceHandler {
    extension_id: String,
    method: String,
    required_capability: Option<String>,
    transport: RpcAsyncTransport,
}

impl RpcAbiServiceHandler {
    pub(crate) fn new(
        extension_id: String,
        method: String,
        required_capability: Option<String>,
        transport: RpcAsyncTransport,
    ) -> Self {
        Self {
            extension_id,
            method,
            required_capability,
            transport,
        }
    }
}

#[async_trait]
impl ServiceHandler for RpcAbiServiceHandler {
    fn service_name(&self) -> &str {
        &self.extension_id
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        self.required_capability.as_deref()
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let call_id = format!(
            "rpc-method-{}-{}",
            self.method,
            self.transport.next_call_id()
        );
        let _guard = self
            .transport
            .enter_call_scope(&call_id, &call.scope, call.lease.as_ref());
        let params = json!({
            "call_id": call_id,
            "method": self.method,
            "params": call.params,
            "call_lease": call.lease,
            "scope": call.scope,
        });
        self.transport
            .request(
                "rpc/call",
                params,
                self.transport.request_timeout(),
                Some(&call.cancel),
                Some(&call_id),
            )
            .await
            .map_err(|error| ServiceError::Internal(error.message))
    }
}
