//! Static resource descriptors, factory decoding into [`ResourceContribution`],
//! capability gating, and the [`AbiResourceDiscoveryHook`] RPC adapter.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, CallLease, RESOURCE_REGISTER,
    ResourceContribution, ResourceKind, SKILL_REGISTER, TEMPLATE_REGISTER, THEME_REGISTER,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::adapter::protocol::HookCallParams;
use crate::adapter::transport::RpcAsyncTransport;

/// Maximum entries permitted in an RPC skill's static `virtual_resources` map.
pub const MAX_RPC_VIRTUAL_RESOURCE_ENTRIES: usize = 64;

/// Maximum combined key + value byte size permitted in an RPC skill's static
/// `virtual_resources` map (64 KiB).
pub const MAX_RPC_VIRTUAL_RESOURCE_BYTES: usize = 64 * 1024;

/// Resource category declared by an out-of-process RPC extension during
/// `initialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcResourceKind {
    Skill,
    #[serde(alias = "template")]
    Prompt,
    Theme,
    Custom,
}

impl RpcResourceKind {
    /// Converts this wire resource kind into the corresponding ABI kind.
    /// [`Self::Custom`] requires a non-empty `custom_kind` name.
    pub fn to_abi_kind(self, custom_kind: Option<&str>) -> Result<ResourceKind, String> {
        match self {
            Self::Skill => Ok(ResourceKind::Skill),
            Self::Prompt => Ok(ResourceKind::Prompt),
            Self::Theme => Ok(ResourceKind::Theme),
            Self::Custom => {
                let kind = custom_kind
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        "custom resource descriptor requires non-empty `custom_kind`".to_string()
                    })?;
                Ok(ResourceKind::Custom(kind.to_string()))
            }
        }
    }

    /// Returns the specific registration capability token for this resource kind.
    pub fn primary_capability(self) -> &'static str {
        match self {
            Self::Skill => SKILL_REGISTER,
            Self::Prompt => TEMPLATE_REGISTER,
            Self::Theme => THEME_REGISTER,
            Self::Custom => RESOURCE_REGISTER,
        }
    }

    /// Returns whether `granted` authorizes registering this resource kind
    /// (either via its kind-specific capability or the umbrella
    /// `resource:register` token).
    pub fn is_granted(self, granted: &BTreeSet<String>) -> bool {
        granted.contains(RESOURCE_REGISTER) || granted.contains(self.primary_capability())
    }
}

/// Verifies that `granted` permits an RPC extension to register a resource of
/// `kind`, failing closed with `ErrorKind::Permission` when unauthorized.
pub(crate) fn check_resource_capability(
    extension_id: &str,
    kind: RpcResourceKind,
    granted: &BTreeSet<String>,
) -> Result<(), LoomError> {
    if kind.is_granted(granted) {
        return Ok(());
    }
    let required = if kind == RpcResourceKind::Custom {
        format!("`{RESOURCE_REGISTER}`")
    } else {
        format!("`{}` or `{RESOURCE_REGISTER}`", kind.primary_capability())
    };
    Err(LoomError::new(
        ErrorKind::Permission,
        format!("RPC extension `{extension_id}` missing capability: {required}"),
    ))
}

/// Static resource specification advertised by an RPC extension in
/// `AbiInitializeResult.resources`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResourceSpec {
    pub kind: RpcResourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_kind: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(
        default,
        alias = "allowed-tools",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_tools: Option<Value>,
    #[serde(
        default,
        alias = "disable-model-invocation",
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_model_invocation: Option<bool>,
    #[serde(
        default,
        alias = "disable-slash-command",
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_slash_command: Option<bool>,
    #[serde(
        default,
        alias = "virtual-resources",
        skip_serializing_if = "Option::is_none"
    )]
    pub virtual_resources: Option<BTreeMap<String, String>>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl RpcResourceSpec {
    /// Validates descriptor invariants at decode/handshake time.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("resource descriptor `name` must not be empty".to_string());
        }
        match self.kind {
            RpcResourceKind::Custom => {
                if self
                    .custom_kind
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
                {
                    return Err(
                        "custom resource descriptor requires non-empty `custom_kind`".to_string(),
                    );
                }
            }
            _ => {
                if self.custom_kind.is_some() {
                    return Err(format!(
                        "resource `{}` specifies `custom_kind` but `kind` is not `custom`",
                        self.name
                    ));
                }
            }
        }
        if let Some(meta) = &self.metadata
            && !meta.is_null()
            && !meta.is_object()
        {
            return Err(format!(
                "resource `{}` `metadata` must be a JSON object",
                self.name
            ));
        }
        if let Some(allowed) = &self.allowed_tools {
            validate_allowed_tools_value(&self.name, allowed)?;
        }
        if let Some(vr) = &self.virtual_resources {
            validate_virtual_resources(vr)?;
        }
        if self.kind == RpcResourceKind::Skill
            && let Some(Value::Object(meta_obj)) = &self.metadata
            && is_skill_metadata_envelope(self, meta_obj)
        {
            let merged = extract_and_merge_envelope_virtual_resources(
                meta_obj,
                self.virtual_resources.as_ref(),
            )?;
            validate_virtual_resources(&merged)?;
            if let Some(allowed) = meta_obj
                .get("allowed-tools")
                .or_else(|| meta_obj.get("allowed_tools"))
            {
                validate_allowed_tools_value(&self.name, allowed)?;
            }
        }
        Ok(())
    }

    /// Factory helper converting a validated [`RpcResourceSpec`] into a
    /// normalized [`ResourceContribution`] whose `metadata` layout matches
    /// `loom-resources::SkillBuilder::from_structured_metadata`.
    pub(crate) fn into_contribution(self) -> Result<ResourceContribution, String> {
        self.validate()?;
        let kind = self.kind.to_abi_kind(self.custom_kind.as_deref())?;
        let metadata = match self.kind {
            RpcResourceKind::Skill => pack_skill_metadata(&self)?,
            RpcResourceKind::Prompt | RpcResourceKind::Custom => pack_prompt_metadata(&self),
            RpcResourceKind::Theme => pack_theme_metadata(&self),
        };
        Ok(ResourceContribution {
            kind,
            name: self.name,
            path: self.path,
            content: self.content,
            metadata,
        })
    }
}

fn has_top_level_frontmatter_fields(spec: &RpcResourceSpec) -> bool {
    spec.description.is_some()
        || spec.license.is_some()
        || spec.compatibility.is_some()
        || spec.allowed_tools.is_some()
        || spec.disable_model_invocation.is_some()
        || spec.disable_slash_command.is_some()
        || spec.virtual_resources.is_some()
}

fn has_non_scalar_envelope_field(map: &Map<String, Value>) -> bool {
    map.get("metadata").is_some_and(Value::is_object)
        || map.get("virtual_resources").is_some_and(Value::is_object)
        || map.get("virtual-resources").is_some_and(Value::is_object)
        || map.get("allowed-tools").is_some_and(Value::is_array)
        || map.get("allowed_tools").is_some_and(Value::is_array)
}

fn has_envelope_compatible_field(map: &Map<String, Value>) -> bool {
    if map.contains_key("description") || has_non_scalar_envelope_field(map) {
        return true;
    }
    map.get("disable-model-invocation")
        .or_else(|| map.get("disable_model_invocation"))
        .is_some_and(Value::is_boolean)
        || map
            .get("disable-slash-command")
            .or_else(|| map.get("disable_slash_command"))
            .is_some_and(Value::is_boolean)
        || map
            .get("allowed-tools")
            .or_else(|| map.get("allowed_tools"))
            .is_some_and(|v| v.is_string() || v.is_array())
        || map.get("license").is_some_and(Value::is_string)
        || map.get("compatibility").is_some_and(Value::is_string)
}

fn is_skill_metadata_envelope(spec: &RpcResourceSpec, map: &Map<String, Value>) -> bool {
    if has_top_level_frontmatter_fields(spec) {
        has_non_scalar_envelope_field(map)
    } else {
        has_envelope_compatible_field(map)
    }
}

fn extract_and_merge_envelope_virtual_resources(
    envelope: &Map<String, Value>,
    top_level: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, String> {
    let mut merged = BTreeMap::new();
    for key in ["virtual-resources", "virtual_resources"] {
        if let Some(raw) = envelope.get(key)
            && !raw.is_null()
        {
            let Some(vr_map) = raw.as_object() else {
                return Err(
                    "skill `virtual_resources` must be an object mapping paths to strings"
                        .to_string(),
                );
            };
            if vr_map.len() > MAX_RPC_VIRTUAL_RESOURCE_ENTRIES {
                return Err(format!(
                    "skill `virtual_resources` exceeds maximum of {MAX_RPC_VIRTUAL_RESOURCE_ENTRIES} entries"
                ));
            }
            for (k, v) in vr_map {
                let Some(text) = v.as_str() else {
                    return Err(format!("skill `virtual_resources.{k}` must be a string"));
                };
                merged.insert(k.clone(), text.to_string());
            }
        }
    }
    if let Some(top) = top_level {
        for (k, v) in top {
            merged.insert(k.clone(), v.clone());
        }
    }
    Ok(merged)
}

fn pack_skill_metadata(spec: &RpcResourceSpec) -> Result<Value, String> {
    let mut out = Map::new();
    for (k, v) in &spec.extra {
        out.insert(k.clone(), v.clone());
    }
    let mut envelope_vr = BTreeMap::new();

    if let Some(Value::Object(meta_obj)) = &spec.metadata {
        if is_skill_metadata_envelope(spec, meta_obj) {
            envelope_vr = extract_and_merge_envelope_virtual_resources(
                meta_obj,
                spec.virtual_resources.as_ref(),
            )?;
            validate_virtual_resources(&envelope_vr)?;
            for (k, v) in meta_obj {
                if k == "virtual-resources" || k == "virtual_resources" {
                    continue;
                }
                out.insert(k.clone(), v.clone());
            }
        } else {
            out.insert("metadata".to_string(), Value::Object(meta_obj.clone()));
        }
    }

    if let Some(description) = &spec.description {
        out.insert(
            "description".to_string(),
            Value::String(description.clone()),
        );
    }
    if let Some(license) = &spec.license {
        out.insert("license".to_string(), Value::String(license.clone()));
    }
    if let Some(compatibility) = &spec.compatibility {
        out.insert(
            "compatibility".to_string(),
            Value::String(compatibility.clone()),
        );
    }
    if let Some(allowed_tools) = &spec.allowed_tools
        && !allowed_tools.is_null()
    {
        out.remove("allowed_tools");
        out.insert("allowed-tools".to_string(), allowed_tools.clone());
    }
    if let Some(disable_model) = spec.disable_model_invocation {
        out.remove("disable_model_invocation");
        out.insert(
            "disable-model-invocation".to_string(),
            Value::Bool(disable_model),
        );
    }
    if let Some(disable_slash) = spec.disable_slash_command {
        out.remove("disable_slash_command");
        out.insert(
            "disable-slash-command".to_string(),
            Value::Bool(disable_slash),
        );
    }

    let final_vr = if !envelope_vr.is_empty() {
        Some(envelope_vr)
    } else {
        spec.virtual_resources.clone()
    };
    if let Some(vr) = final_vr {
        validate_virtual_resources(&vr)?;
        let mut vr_obj = Map::with_capacity(vr.len());
        for (k, v) in vr {
            vr_obj.insert(k, Value::String(v));
        }
        out.insert("virtual_resources".to_string(), Value::Object(vr_obj));
    }

    Ok(Value::Object(out))
}

fn pack_prompt_metadata(spec: &RpcResourceSpec) -> Value {
    let mut out = match &spec.metadata {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    if let Some(description) = &spec.description {
        out.insert(
            "description".to_string(),
            Value::String(description.clone()),
        );
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

fn pack_theme_metadata(spec: &RpcResourceSpec) -> Value {
    if let Some(Value::Object(map)) = &spec.metadata {
        let mut out = map.clone();
        if let Some(description) = &spec.description {
            out.insert(
                "description".to_string(),
                Value::String(description.clone()),
            );
        }
        return Value::Object(out);
    }
    if let Some(description) = &spec.description {
        // When theme data was supplied via `content` as a JSON object alongside
        // top-level `description`, merge `description` into that object so
        // `loom-runtime` preserves both theme data and description.
        if let Some(raw) = &spec.content
            && let Ok(Value::Object(mut parsed)) = serde_json::from_str::<Value>(raw)
        {
            parsed.insert(
                "description".to_string(),
                Value::String(description.clone()),
            );
            return Value::Object(parsed);
        }
        return json!({ "description": description });
    }
    Value::Null
}

fn validate_allowed_tools_value(name: &str, value: &Value) -> Result<(), String> {
    match value {
        Value::Null | Value::String(_) => Ok(()),
        Value::Array(items) if items.iter().all(Value::is_string) => Ok(()),
        _ => Err(format!(
            "resource `{name}` `allowed-tools` must be a string or list of strings"
        )),
    }
}

pub(crate) fn validate_virtual_resources(
    virtual_resources: &BTreeMap<String, String>,
) -> Result<(), String> {
    if virtual_resources.len() > MAX_RPC_VIRTUAL_RESOURCE_ENTRIES {
        return Err(format!(
            "skill `virtual_resources` exceeds maximum of {MAX_RPC_VIRTUAL_RESOURCE_ENTRIES} entries"
        ));
    }
    let mut total_bytes = 0usize;
    for (key, value) in virtual_resources {
        validate_virtual_resource_key(key)?;
        total_bytes = total_bytes
            .saturating_add(key.len())
            .saturating_add(value.len());
        if total_bytes > MAX_RPC_VIRTUAL_RESOURCE_BYTES {
            return Err(format!(
                "skill `virtual_resources` exceeds maximum size of {MAX_RPC_VIRTUAL_RESOURCE_BYTES} bytes"
            ));
        }
    }
    Ok(())
}

fn validate_virtual_resource_key(key: &str) -> Result<(), String> {
    if key.trim().is_empty() {
        return Err("skill `virtual_resources` keys must not be empty".to_string());
    }
    if key
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(format!(
            "invalid virtual resource key `{key}`: must not contain control characters"
        ));
    }
    if key.starts_with('/') || key.starts_with('\\') || Path::new(key).is_absolute() {
        return Err(format!(
            "invalid virtual resource key `{key}`: must be a relative path"
        ));
    }
    let mut has_normal = false;
    for component in Path::new(key).components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "invalid virtual resource key `{key}`: path traversal and rooted paths are not allowed"
                ));
            }
        }
    }
    if key.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(format!(
            "invalid virtual resource key `{key}`: path traversal is not allowed"
        ));
    }
    if !has_normal {
        return Err(format!(
            "invalid virtual resource key `{key}`: must name a relative resource path"
        ));
    }
    Ok(())
}

/// [`AbiResourceDiscoveryHook`] adapter forwarding `resource_discovery` hook
/// invocations to an out-of-process RPC extension over `hook/call`.
pub(crate) struct RpcResourceDiscoveryHook {
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: Arc<AtomicU64>,
}

impl RpcResourceDiscoveryHook {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            transport,
            bound_scope,
            bound_lease: None,
            next_call_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn with_scope_and_lease(
        &self,
        scope: AbiExecutionScope,
        lease: Option<CallLease>,
    ) -> Self {
        Self {
            transport: self.transport.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: Arc::clone(&self.next_call_id),
        }
    }

    fn next_call_id(&self) -> String {
        format!(
            "rpc-abi-hook-resource_discovery-{}",
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        )
    }

    async fn discover_with_cancel(
        &self,
        context: Value,
        scope: &AbiExecutionScope,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, LoomError> {
        let active_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let call_id = self.next_call_id();
        let _scope_guard = self.transport.enter_call_scope(&call_id, &active_scope);
        let timeout = self.transport.request_timeout();
        let params = HookCallParams {
            call_id: call_id.clone(),
            hook: "resource_discovery".to_string(),
            handler_id: None,
            payload: context,
            timeout_ms: Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope: active_scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize hook `resource_discovery`: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        let response = self
            .transport
            .request("hook/call", params, timeout, cancel, Some(&call_id))
            .await?;
        match response {
            Value::Null => Ok(json!({ "skills": [], "prompts": [], "themes": [] })),
            Value::Object(_) => Ok(response),
            _ => Err(LoomError::new(
                ErrorKind::Upstream,
                "invalid resource_discovery hook response: expected JSON object or null",
            )
            .with_phase(ErrorPhase::Hook)),
        }
    }
}

#[async_trait]
impl AbiResourceDiscoveryHook for RpcResourceDiscoveryHook {
    async fn discover(
        &self,
        context: Value,
        scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        self.discover_with_cancel(context, scope, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_spec_deserializes_aliases_and_packs_skill_metadata() {
        let spec: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "skill",
            "name": "review",
            "content": "# Review",
            "description": "Review code",
            "license": "MIT",
            "compatibility": "Linux",
            "metadata": { "author": "alice", "version": "1.0" },
            "allowed-tools": ["read_file"],
            "disable-model-invocation": true,
            "disable-slash-command": false,
            "virtual-resources": { "references/guide.md": "hello" }
        }))
        .unwrap();

        let contrib = spec.into_contribution().unwrap();
        assert_eq!(contrib.kind, ResourceKind::Skill);
        assert_eq!(contrib.name, "review");
        assert_eq!(contrib.content.as_deref(), Some("# Review"));
        assert_eq!(contrib.metadata["description"], json!("Review code"));
        assert_eq!(contrib.metadata["license"], json!("MIT"));
        assert_eq!(contrib.metadata["compatibility"], json!("Linux"));
        assert_eq!(
            contrib.metadata["metadata"],
            json!({ "author": "alice", "version": "1.0" })
        );
        assert_eq!(contrib.metadata["allowed-tools"], json!(["read_file"]));
        assert_eq!(contrib.metadata["disable-model-invocation"], json!(true));
        assert_eq!(contrib.metadata["disable-slash-command"], json!(false));
        assert_eq!(
            contrib.metadata["virtual_resources"],
            json!({ "references/guide.md": "hello" })
        );
    }

    #[test]
    fn prompt_accepts_template_alias() {
        let spec: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "template",
            "name": "greet",
            "description": "Greeting",
            "content": "Hi {{name}}"
        }))
        .unwrap();
        assert_eq!(spec.kind, RpcResourceKind::Prompt);
        let contrib = spec.into_contribution().unwrap();
        assert_eq!(contrib.kind, ResourceKind::Prompt);
        assert_eq!(contrib.metadata["description"], json!("Greeting"));
    }

    #[test]
    fn virtual_resources_enforces_exact_entry_and_byte_caps_and_key_safety() {
        // Exactly 64 entries succeeds; 65 fails.
        let mut exact_entries = BTreeMap::new();
        for i in 0..MAX_RPC_VIRTUAL_RESOURCE_ENTRIES {
            exact_entries.insert(format!("references/f{i:02}.md"), "x".to_string());
        }
        assert!(validate_virtual_resources(&exact_entries).is_ok());

        exact_entries.insert("references/overflow.md".to_string(), "x".to_string());
        let err = validate_virtual_resources(&exact_entries).unwrap_err();
        assert!(err.contains("exceeds maximum of 64 entries"), "{err}");

        // Exactly 64 KiB total (key + value) succeeds; +1 byte fails.
        let key = "references/exact.md".to_string();
        let exact_val = "a".repeat(MAX_RPC_VIRTUAL_RESOURCE_BYTES - key.len());
        let mut exact_bytes = BTreeMap::new();
        exact_bytes.insert(key.clone(), exact_val);
        assert!(validate_virtual_resources(&exact_bytes).is_ok());

        exact_bytes.insert(key, "a".repeat(MAX_RPC_VIRTUAL_RESOURCE_BYTES));
        let err = validate_virtual_resources(&exact_bytes).unwrap_err();
        assert!(err.contains("exceeds maximum size of 65536 bytes"), "{err}");

        // Unsafe keys rejected.
        for bad_key in [
            "",
            "   ",
            "/etc/passwd",
            "\\windows\\system.ini",
            "../secret.md",
            "references/../../secret.md",
            "references\\..\\secret.md",
            "references/bad\nname.md",
            ".",
        ] {
            let mut map = BTreeMap::new();
            map.insert(bad_key.to_string(), "content".to_string());
            assert!(
                validate_virtual_resources(&map).is_err(),
                "expected bad key {bad_key:?} to be rejected"
            );
        }
    }

    #[test]
    fn envelope_and_top_level_virtual_resources_enforce_combined_cap() {
        let mut envelope_vr = Map::new();
        for i in 0..40 {
            envelope_vr.insert(format!("references/a{i:02}.md"), json!("x"));
        }
        let mut top_vr = Map::new();
        for i in 0..25 {
            top_vr.insert(format!("references/b{i:02}.md"), json!("x"));
        }
        let spec: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "skill",
            "name": "combined-overflow",
            "content": "body",
            "metadata": {
                "description": "Combined overflow",
                "virtual_resources": envelope_vr
            },
            "virtual_resources": top_vr
        }))
        .unwrap();
        let err = spec.into_contribution().unwrap_err();
        assert!(err.contains("exceeds maximum of 64 entries"), "{err}");
    }

    #[test]
    fn resource_capability_checks_specific_and_umbrella_tokens() {
        let empty = BTreeSet::new();
        assert!(check_resource_capability("ext", RpcResourceKind::Skill, &empty).is_err());
        assert!(check_resource_capability("ext", RpcResourceKind::Prompt, &empty).is_err());
        assert!(check_resource_capability("ext", RpcResourceKind::Theme, &empty).is_err());

        let umbrella: BTreeSet<String> = [RESOURCE_REGISTER.to_string()].into_iter().collect();
        assert!(check_resource_capability("ext", RpcResourceKind::Skill, &umbrella).is_ok());
        assert!(check_resource_capability("ext", RpcResourceKind::Prompt, &umbrella).is_ok());
        assert!(check_resource_capability("ext", RpcResourceKind::Theme, &umbrella).is_ok());

        let skill_only: BTreeSet<String> = [SKILL_REGISTER.to_string()].into_iter().collect();
        assert!(check_resource_capability("ext", RpcResourceKind::Skill, &skill_only).is_ok());
        assert!(check_resource_capability("ext", RpcResourceKind::Prompt, &skill_only).is_err());
        assert!(check_resource_capability("ext", RpcResourceKind::Theme, &skill_only).is_err());
    }

    #[test]
    fn frontmatter_metadata_map_with_colliding_scalar_keys_stays_nested_under_metadata() {
        let spec: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "skill",
            "name": "colliding-meta",
            "content": "# Instructions",
            "description": "Skill with colliding scalar metadata keys",
            "metadata": {
                "virtual_resources": "none",
                "allowed_tools": "bash",
                "metadata": "info",
                "disable_model_invocation": "yes"
            }
        }))
        .unwrap();

        let contrib = spec
            .into_contribution()
            .expect("colliding scalar keys in frontmatter metadata must not be rejected");
        assert_eq!(
            contrib.metadata["description"],
            json!("Skill with colliding scalar metadata keys")
        );
        assert_eq!(
            contrib.metadata["metadata"],
            json!({
                "virtual_resources": "none",
                "allowed_tools": "bash",
                "metadata": "info",
                "disable_model_invocation": "yes"
            })
        );
        assert!(contrib.metadata.get("virtual_resources").is_none());
        assert!(contrib.metadata.get("allowed_tools").is_none());
        assert!(contrib.metadata.get("allowed-tools").is_none());
        assert!(contrib.metadata.get("disable_model_invocation").is_none());
        assert!(contrib.metadata.get("disable-model-invocation").is_none());
    }

    #[test]
    fn frontmatter_skill_forwards_unknown_extra_fields() {
        let spec: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "skill",
            "name": "with-extra",
            "content": "# Instructions",
            "description": "Skill with custom extra keys",
            "allowed-tools": ["read_file"],
            "x-team": "platform",
            "x-priority": 3
        }))
        .unwrap();

        let contrib = spec.into_contribution().unwrap();
        assert_eq!(
            contrib.metadata["description"],
            json!("Skill with custom extra keys")
        );
        assert_eq!(contrib.metadata["allowed-tools"], json!(["read_file"]));
        assert_eq!(contrib.metadata["x-team"], json!("platform"));
        assert_eq!(contrib.metadata["x-priority"], json!(3));
    }

    #[test]
    fn custom_resource_requires_non_empty_custom_kind_and_resource_register_capability() {
        let spec: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "custom",
            "custom_kind": "persona",
            "name": "analyst",
            "description": "Analytical persona",
            "content": "Be concise",
            "metadata": { "tone": "direct" }
        }))
        .unwrap();
        let contrib = spec.into_contribution().unwrap();
        assert_eq!(contrib.kind, ResourceKind::Custom("persona".to_string()));
        assert_eq!(contrib.name, "analyst");
        assert_eq!(contrib.content.as_deref(), Some("Be concise"));
        assert_eq!(contrib.metadata["description"], json!("Analytical persona"));
        assert_eq!(contrib.metadata["tone"], json!("direct"));

        let missing_kind: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "custom",
            "name": "orphan"
        }))
        .unwrap();
        assert!(
            missing_kind
                .into_contribution()
                .unwrap_err()
                .contains("custom_kind")
        );

        let blank_kind: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "custom",
            "custom_kind": "   ",
            "name": "blank"
        }))
        .unwrap();
        assert!(
            blank_kind
                .into_contribution()
                .unwrap_err()
                .contains("custom_kind")
        );

        let unexpected_kind: RpcResourceSpec = serde_json::from_value(json!({
            "kind": "prompt",
            "custom_kind": "persona",
            "name": "mismatch"
        }))
        .unwrap();
        assert!(
            unexpected_kind
                .into_contribution()
                .unwrap_err()
                .contains("custom_kind")
        );

        let empty = BTreeSet::new();
        let skill_only: BTreeSet<String> = [SKILL_REGISTER.to_string()].into_iter().collect();
        let umbrella: BTreeSet<String> = [RESOURCE_REGISTER.to_string()].into_iter().collect();
        assert!(check_resource_capability("ext", RpcResourceKind::Custom, &empty).is_err());
        assert!(check_resource_capability("ext", RpcResourceKind::Custom, &skill_only).is_err());
        assert!(check_resource_capability("ext", RpcResourceKind::Custom, &umbrella).is_ok());
    }
}
