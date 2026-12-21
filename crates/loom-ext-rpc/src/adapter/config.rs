//! Launch specification, transport limits, and capability negotiation for the
//! async [`RpcRuntimeAdapter`](crate::adapter::RpcRuntimeAdapter).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use loom_core::LoomError;
use loom_ext::abi::{ExtensionLoadSpec, validate_capability_token};
use loom_ext::{validate_config, validate_config_schema};
use serde::{Deserialize, Serialize};

use crate::process::{DEFAULT_MAX_STDERR_LINE_BYTES, DEFAULT_SHUTDOWN_GRACE};
use crate::protocol::DEFAULT_MAX_MESSAGE_BYTES;

/// Default timeout for one extension request (tool, command, hook, middleware).
pub const DEFAULT_ABI_REQUEST_TIMEOUT_MS: u64 = 30_000;
/// Default timeout for the `initialize` handshake.
pub const DEFAULT_ABI_STARTUP_TIMEOUT_MS: u64 = 10_000;

/// Capabilities the out-of-process JSON-RPC adapter cannot carry.
///
/// Streaming `ModelProvider` registration is not bridged over JSON-RPC, so
/// manifests requiring it fail closed during negotiation.
pub const UNSUPPORTED_RPC_CAPABILITIES: &[&str] = &["provider:register"];

/// Serializable transport limits configured under `runtime_config.limits`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RpcLimitsConfig {
    pub max_message_bytes: usize,
    pub request_timeout_ms: u64,
    pub startup_timeout_ms: u64,
    pub shutdown_grace_ms: u64,
    pub max_stderr_line_bytes: usize,
}

impl Default for RpcLimitsConfig {
    fn default() -> Self {
        Self {
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            request_timeout_ms: DEFAULT_ABI_REQUEST_TIMEOUT_MS,
            startup_timeout_ms: DEFAULT_ABI_STARTUP_TIMEOUT_MS,
            shutdown_grace_ms: u64::try_from(DEFAULT_SHUTDOWN_GRACE.as_millis()).unwrap_or(1_000),
            max_stderr_line_bytes: DEFAULT_MAX_STDERR_LINE_BYTES,
        }
    }
}

impl RpcLimitsConfig {
    pub fn validate(&self) -> Result<(), LoomError> {
        if self.max_message_bytes == 0 {
            return Err(LoomError::config(
                "RPC `limits.max_message_bytes` must be greater than zero",
            ));
        }
        if self.request_timeout_ms == 0 {
            return Err(LoomError::config(
                "RPC `limits.request_timeout_ms` must be greater than zero",
            ));
        }
        if self.startup_timeout_ms == 0 {
            return Err(LoomError::config(
                "RPC `limits.startup_timeout_ms` must be greater than zero",
            ));
        }
        if self.max_stderr_line_bytes == 0 {
            return Err(LoomError::config(
                "RPC `limits.max_stderr_line_bytes` must be greater than zero",
            ));
        }
        Ok(())
    }

    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms)
    }

    pub fn startup_timeout(&self) -> Duration {
        Duration::from_millis(self.startup_timeout_ms)
    }

    pub fn shutdown_grace(&self) -> Duration {
        Duration::from_millis(self.shutdown_grace_ms)
    }
}

/// Launch specification parsed from `manifest.runtime_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcLaunchSpec {
    pub command: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub limits: RpcLimitsConfig,
}

impl RpcLaunchSpec {
    /// Parses and validates `spec.manifest.runtime_config`.
    pub fn from_load_spec(spec: &ExtensionLoadSpec) -> Result<Self, LoomError> {
        let launch: Self =
            serde_json::from_value(spec.manifest.runtime_config.clone()).map_err(|error| {
                LoomError::config(format!(
                    "extension `{}` has invalid RPC runtime_config: {error}",
                    spec.id
                ))
            })?;
        launch.validate(&spec.id)?;
        Ok(launch)
    }

    pub fn validate(&self, extension_id: &str) -> Result<(), LoomError> {
        if self.command.is_empty() || self.command[0].trim().is_empty() {
            return Err(LoomError::config(format!(
                "extension `{extension_id}` RPC `command` must be a non-empty array starting with an executable"
            )));
        }
        self.limits.validate()?;
        Ok(())
    }

    /// Program executable (`command[0]`).
    pub fn program(&self) -> &str {
        &self.command[0]
    }

    /// Combined argument list (`command[1..]` followed by `args`).
    pub fn full_args(&self) -> Vec<&str> {
        self.command[1..]
            .iter()
            .chain(self.args.iter())
            .map(String::as_str)
            .collect()
    }

    /// Resolves effective working directory from `cwd`, `root_dir`, or `None`.
    pub fn resolve_cwd(&self, root_dir: Option<&Path>) -> Option<PathBuf> {
        match (&self.cwd, root_dir) {
            (Some(cwd), Some(root)) => {
                let path = Path::new(cwd);
                if path.is_absolute() {
                    Some(path.to_path_buf())
                } else {
                    Some(root.join(path))
                }
            }
            (Some(cwd), None) => Some(PathBuf::from(cwd)),
            (None, Some(root)) => Some(root.to_path_buf()),
            (None, None) => None,
        }
    }
}

/// Validates manifest, config schema/value, and launch spec, then computes the
/// actual negotiated capability set without fabricating default host grants.
pub(crate) fn validate_and_negotiate(
    spec: &ExtensionLoadSpec,
    host_capabilities: &BTreeSet<String>,
) -> Result<(RpcLaunchSpec, BTreeSet<String>), LoomError> {
    spec.manifest.validate()?;
    if spec.manifest.api_version != loom_ext::abi::ABI_API_VERSION {
        return Err(LoomError::config(format!(
            "extension `{}` requires ABI api_version {}, host supports {}",
            spec.id,
            spec.manifest.api_version,
            loom_ext::abi::ABI_API_VERSION
        )));
    }
    if let Some(schema) = &spec.manifest.config_schema {
        validate_config_schema(schema)?;
    }
    validate_config(spec.manifest.config_schema.as_ref(), &spec.config)?;
    let launch = RpcLaunchSpec::from_load_spec(spec)?;
    let granted = negotiate_capabilities(spec, host_capabilities)?;
    Ok((launch, granted))
}

/// Intersects manifest requirements with `host_capabilities`, optional user
/// consent, and RPC-supported capabilities. Missing required capabilities fail
/// closed; optional capabilities are included only when granted.
pub(crate) fn negotiate_capabilities(
    spec: &ExtensionLoadSpec,
    host_capabilities: &BTreeSet<String>,
) -> Result<BTreeSet<String>, LoomError> {
    let mut granted = BTreeSet::new();
    for token in &spec.manifest.requires {
        validate_capability_token(token)?;
        if UNSUPPORTED_RPC_CAPABILITIES.contains(&token.as_str()) {
            return Err(LoomError::config(format!(
                "extension `{}` requires capability `{token}` which is not supported by the RPC runtime",
                spec.id
            )));
        }
        if !host_capabilities.contains(token) {
            return Err(LoomError::config(format!(
                "extension `{}` requires capability `{token}` not granted by host",
                spec.id
            )));
        }
        if let Some(consented) = &spec.consented_capabilities
            && !consented.contains(token)
        {
            return Err(LoomError::config(format!(
                "extension `{}` requires unconsented capability `{token}`",
                spec.id
            )));
        }
        granted.insert(token.clone());
    }
    for token in &spec.manifest.optional_requires {
        if validate_capability_token(token).is_err() {
            continue;
        }
        if UNSUPPORTED_RPC_CAPABILITIES.contains(&token.as_str()) {
            continue;
        }
        if !host_capabilities.contains(token) {
            continue;
        }
        if let Some(consented) = &spec.consented_capabilities
            && !consented.contains(token)
        {
            continue;
        }
        granted.insert(token.clone());
    }
    Ok(granted)
}
