//! Public hosting API: options, handshake, typed registration, and lifetime
//! handles for out-of-process JSON-RPC extensions.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::{
    COMMAND_REGISTER, CapabilityGrant, EVENT_SUBSCRIBE, EXTENSION_API_VERSION, EventKind,
    ExtensionApi, ExtensionHost, ExtensionId, ExtensionManifest, Generation, HOST_VERSION,
    HostCapabilities, RegisteredCommand, RegistrationHandle, TOOL_REGISTER, validate_config,
    validate_config_schema,
};
use serde_json::Value;

use crate::command::RpcCommand;
use crate::event::RpcEventHandler;
use crate::process::{RpcLimits, RpcProcess, RpcProcessConfig};
use crate::protocol::{InitializeParams, InitializeResult, RPC_PROTOCOL_VERSION};
use crate::tool::RpcTool;

/// Default timeout for one extension callback request.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for the `initialize` handshake.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for one out-of-process JSON-RPC extension.
#[derive(Debug, Clone)]
pub struct RpcExtensionOptions {
    pub manifest: ExtensionManifest,
    pub process: RpcProcessConfig,
    pub extension_id: Option<String>,
    /// Explicit capability override. When absent, `load_rpc_generation` uses
    /// the host's capabilities and direct registration falls back to standard
    /// host capabilities.
    pub host_capabilities: Option<HostCapabilities>,
    pub extension_config: Value,
    /// Parsed manifest config schema. When absent, non-empty config fails
    /// closed because `loom_ext::validate_config` rejects unknown keys.
    pub config_schema: Option<Value>,
    /// Workspace path sent in `initialize`; defaults to the process cwd or
    /// the host's current directory.
    pub workspace: Option<PathBuf>,
    pub scope: Option<loom_ext::ExecutionScope>,
    pub session_id: Option<String>,
    pub request_timeout: Duration,
    pub startup_timeout: Duration,
    pub limits: Option<RpcLimits>,
}

impl RpcExtensionOptions {
    pub fn new(manifest: ExtensionManifest, process: RpcProcessConfig) -> Self {
        Self {
            manifest,
            process,
            extension_id: None,
            host_capabilities: None,
            extension_config: Value::Null,
            config_schema: None,
            workspace: None,
            scope: None,
            session_id: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            limits: None,
        }
    }

    pub fn with_extension_id(mut self, extension_id: impl Into<String>) -> Self {
        self.extension_id = Some(extension_id.into());
        self
    }

    pub fn with_host_capabilities(mut self, host_capabilities: HostCapabilities) -> Self {
        self.host_capabilities = Some(host_capabilities);
        self
    }

    pub fn with_config(mut self, extension_config: Value) -> Self {
        self.extension_config = extension_config;
        self
    }

    pub fn with_config_schema(mut self, config_schema: Value) -> Self {
        self.config_schema = Some(config_schema);
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn with_scope(mut self, scope: loom_ext::ExecutionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }

    pub fn with_limits(mut self, limits: RpcLimits) -> Self {
        self.limits = Some(limits);
        self
    }
}

/// Live handle for one registered RPC extension. Dropping it closes the
/// child's stdin, waits the grace period, then kills and reaps it.
pub struct RpcExtension {
    process: RpcProcess,
    extension_id: ExtensionId,
    generation: Generation,
    initialize_result: InitializeResult,
    registrations: Vec<RegistrationHandle>,
}

impl std::fmt::Debug for RpcExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RpcExtension")
            .field("extension_id", &self.extension_id)
            .field("generation", &self.generation)
            .field("pid", &self.process.pid())
            .finish()
    }
}

impl RpcExtension {
    pub fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn pid(&self) -> u32 {
        self.process.pid()
    }

    pub fn initialize_result(&self) -> &InitializeResult {
        &self.initialize_result
    }

    pub fn registrations(&self) -> &[RegistrationHandle] {
        &self.registrations
    }

    pub fn process(&self) -> RpcProcess {
        self.process.clone()
    }

    pub fn has_exited(&self) -> bool {
        self.process.has_exited()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.process.exit_code()
    }

    /// Explicitly shuts down the child process. Idempotent.
    pub fn shutdown(&self) {
        self.process.shutdown();
    }
}

impl Drop for RpcExtension {
    fn drop(&mut self) {
        self.process.shutdown();
    }
}

/// Validates manifest, capability, and config options, spawns the process,
/// performs `initialize`, and registers advertised tools, commands, and event
/// handlers through the capability-checked [`ExtensionApi`].
pub async fn register_rpc_extension(
    api: &mut ExtensionApi<'_>,
    options: RpcExtensionOptions,
) -> Result<RpcExtension, LoomError> {
    let extension_id = api.extension_id().clone();
    if let Some(requested) = &options.extension_id
        && requested != extension_id.as_str()
    {
        return Err(LoomError::config(format!(
            "RPC extension id `{requested}` does not match registered extension id `{extension_id}`"
        )));
    }
    options.manifest.validate()?;
    options.manifest.check_api_version(EXTENSION_API_VERSION)?;
    options.manifest.check_host_compatibility(HOST_VERSION)?;
    let host_capabilities = options
        .host_capabilities
        .clone()
        .unwrap_or_else(|| HostCapabilities::from_set(api.capabilities().tokens().clone()));
    let grant = CapabilityGrant::from_manifest(&options.manifest, &host_capabilities)?;
    for token in grant.tokens().iter() {
        api.capabilities().require(token)?;
    }
    if let Some(schema) = &options.config_schema {
        validate_config_schema(schema)?;
    }
    validate_config(options.config_schema.as_ref(), &options.extension_config)?;
    api.context().ensure_current()?;
    let workspace = workspace_path(&options).to_string_lossy().into_owned();
    let workspace = if workspace.is_empty() {
        ".".to_string()
    } else {
        workspace
    };
    let limits = options.limits.clone().unwrap_or_default();
    let process = RpcProcess::spawn(options.process.clone(), limits)?;
    match setup_extension(api, &options, &process, &extension_id, &grant, workspace).await {
        Ok((initialize_result, registrations)) => Ok(RpcExtension {
            process,
            extension_id,
            generation: api.generation(),
            initialize_result,
            registrations,
        }),
        Err(error) => {
            process.shutdown();
            Err(error)
        }
    }
}

/// Begins and publishes a new extension generation containing one RPC
/// extension. The extension id defaults to the manifest name.
pub async fn load_rpc_generation(
    host: &ExtensionHost,
    mut options: RpcExtensionOptions,
) -> Result<RpcExtension, LoomError> {
    if options.host_capabilities.is_none() {
        options.host_capabilities = Some(host.host_capabilities());
    }
    let id = options
        .extension_id
        .clone()
        .unwrap_or_else(|| options.manifest.name.clone());
    let manifest = options.manifest.clone();
    let scope = options.scope.clone();
    let mut builder = host.begin_generation();
    builder.set_scope(scope);
    let mut api = builder.begin_extension(id, manifest)?;
    let extension = register_rpc_extension(&mut api, options).await?;
    drop(api);
    builder.publish()?;
    Ok(extension)
}

fn workspace_path(options: &RpcExtensionOptions) -> PathBuf {
    options
        .workspace
        .clone()
        .or_else(|| options.process.cwd.clone())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

async fn setup_extension(
    api: &mut ExtensionApi<'_>,
    options: &RpcExtensionOptions,
    process: &RpcProcess,
    extension_id: &ExtensionId,
    grant: &CapabilityGrant,
    workspace: String,
) -> Result<(InitializeResult, Vec<RegistrationHandle>), LoomError> {
    let scope = options
        .scope
        .clone()
        .or_else(|| api.context().scope().cloned());
    let params = InitializeParams {
        protocol_version: RPC_PROTOCOL_VERSION,
        api_version: EXTENSION_API_VERSION,
        extension_id: extension_id.as_str().to_string(),
        generation: api.generation().get(),
        capabilities: grant.tokens().as_slice().to_vec(),
        config: options.extension_config.clone(),
        workspace,
        session_id: options.session_id.clone(),
        scope,
    };
    let params = serde_json::to_value(&params).map_err(|error| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize initialize params: {error}"),
        )
    })?;
    let response = process
        .request("initialize", params, options.startup_timeout)
        .await?;
    let initialize_result: InitializeResult = serde_json::from_value(response)
        .map_err(|error| invalid_initialize(extension_id, error.to_string()))?;
    let event_kinds = validate_initialize(api, extension_id, &initialize_result)?;
    let registrations = register_adapters(
        api,
        extension_id,
        &initialize_result,
        &event_kinds,
        process,
        options.request_timeout,
    )?;
    Ok((initialize_result, registrations))
}

fn invalid_initialize(extension_id: &ExtensionId, message: impl Into<String>) -> LoomError {
    LoomError::new(
        ErrorKind::Upstream,
        format!(
            "RPC extension `{extension_id}` returned an invalid initialize result: {}",
            message.into()
        ),
    )
    .with_phase(ErrorPhase::Protocol)
}

fn validate_initialize(
    api: &ExtensionApi<'_>,
    extension_id: &ExtensionId,
    initialize: &InitializeResult,
) -> Result<Vec<EventKind>, LoomError> {
    if !initialize.hooks.is_empty() {
        return Err(invalid_initialize(
            extension_id,
            "hook descriptors are not supported by this host",
        ));
    }
    if let Some(version) = initialize.protocol_version
        && version != RPC_PROTOCOL_VERSION
    {
        return Err(invalid_initialize(
            extension_id,
            format!("unsupported protocol version {version}; host requires {RPC_PROTOCOL_VERSION}"),
        ));
    }
    if let Some(version) = initialize.api_version
        && version != EXTENSION_API_VERSION
    {
        return Err(invalid_initialize(
            extension_id,
            format!(
                "unsupported extension API version {version}; host requires {EXTENSION_API_VERSION}"
            ),
        ));
    }
    for tool in &initialize.tools {
        tool.validate()
            .map_err(|message| invalid_initialize(extension_id, message))?;
    }
    for command in &initialize.commands {
        command
            .validate()
            .map_err(|message| invalid_initialize(extension_id, message))?;
    }
    let mut event_kinds = Vec::new();
    for name in &initialize.events {
        let kind = EventKind::parse(name).ok_or_else(|| {
            invalid_initialize(extension_id, format!("unknown event kind `{name}`"))
        })?;
        if !event_kinds.contains(&kind) {
            event_kinds.push(kind);
        }
    }
    api.context().ensure_current()?;
    if !initialize.tools.is_empty() {
        api.capabilities().require(TOOL_REGISTER)?;
    }
    if !initialize.commands.is_empty() {
        api.capabilities().require(COMMAND_REGISTER)?;
    }
    if !event_kinds.is_empty() {
        api.capabilities().require(EVENT_SUBSCRIBE)?;
    }
    Ok(event_kinds)
}

fn register_adapters(
    api: &mut ExtensionApi<'_>,
    extension_id: &ExtensionId,
    initialize: &InitializeResult,
    event_kinds: &[EventKind],
    process: &RpcProcess,
    request_timeout: Duration,
) -> Result<Vec<RegistrationHandle>, LoomError> {
    let mut handles = Vec::new();
    let outcome: Result<(), LoomError> = (|| {
        let context = api.context().clone();
        for descriptor in &initialize.tools {
            let tool = RpcTool::from_descriptor(
                descriptor.clone(),
                context.clone(),
                process.clone(),
                request_timeout,
            )
            .map_err(|message| invalid_initialize(extension_id, message))?;
            handles.push(api.register_tool(Arc::new(tool))?);
        }
        for descriptor in &initialize.commands {
            let handler = Arc::new(RpcCommand::new(
                process.clone(),
                context.clone(),
                request_timeout,
                descriptor.name.clone(),
            ));
            let command = RegisteredCommand::new(
                descriptor.name.clone(),
                descriptor.description.clone(),
                handler,
            );
            handles.push(api.register_command(command)?);
        }
        for kind in event_kinds {
            let handler = Arc::new(RpcEventHandler::new(
                process.clone(),
                context.clone(),
                *kind,
            ));
            handles.push(api.on(*kind, handler)?);
        }
        if !handles.is_empty() {
            api.context().ensure_current()?;
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        for handle in handles.into_iter().rev() {
            let _ = api.unregister(handle);
        }
        return Err(error);
    }
    Ok(handles)
}
