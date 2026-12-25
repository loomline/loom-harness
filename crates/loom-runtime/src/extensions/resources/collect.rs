//! Extension resource contribution collection, capability gating, bounds
//! enforcement, and discovery-hook decoding.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, ExtensionContributionSet, HOOK_REGISTER,
    RESOURCE_REGISTER, ResourceContribution, ResourceKind, SKILL_REGISTER, TEMPLATE_REGISTER,
    THEME_REGISTER,
};
use loom_ext_host::GrantedCapabilities;
use loom_resources::{
    CustomResource, DiscoveredResources, PromptTemplate, ResourceDiagnostic,
    ResourceDiagnosticCode, ResourceDiagnosticSeverity, ResourceDiscoveryContext,
    ResourceDiscoveryHook, ResourceError, ResourceFilterSet, ResourceKind as ResKind,
    ResourceSource, Skill, SkillBuilder, SkillOrigin, SkillOriginScope, Theme, validate_theme_name,
};

use super::{
    MAX_EXTENSION_CUSTOM_RESOURCES, MAX_EXTENSION_RESOURCE_JSON_BYTES, MAX_EXTENSION_THEMES,
};

type SharedHookDiagnostics = Arc<Mutex<(Vec<ResourceError>, Vec<ResourceDiagnostic>)>>;

#[derive(Debug, Clone, Copy)]
struct EntryCapabilityGate {
    allow_skills: bool,
    allow_templates: bool,
    allow_themes: bool,
    allow_custom: bool,
    allow_hooks: bool,
}

impl EntryCapabilityGate {
    fn for_extension(
        extension_id: &str,
        extension_grants: Option<&BTreeMap<String, GrantedCapabilities>>,
    ) -> Self {
        let Some(grant_map) = extension_grants else {
            return Self {
                allow_skills: true,
                allow_templates: true,
                allow_themes: true,
                allow_custom: true,
                allow_hooks: true,
            };
        };
        let Some(grants) = grant_map.get(extension_id) else {
            return Self {
                allow_skills: false,
                allow_templates: false,
                allow_themes: false,
                allow_custom: false,
                allow_hooks: false,
            };
        };
        let has_resource = grants.contains(RESOURCE_REGISTER);
        Self {
            allow_skills: has_resource || grants.contains(SKILL_REGISTER),
            allow_templates: has_resource || grants.contains(TEMPLATE_REGISTER),
            allow_themes: has_resource || grants.contains(THEME_REGISTER),
            allow_custom: has_resource,
            allow_hooks: grants.contains(HOOK_REGISTER),
        }
    }
}

fn capability_warning(
    extension_id: &str,
    kind: Option<ResKind>,
    name: Option<String>,
    message: String,
) -> ResourceDiagnostic {
    ResourceDiagnostic {
        code: ResourceDiagnosticCode::Other,
        severity: ResourceDiagnosticSeverity::Warning,
        kind,
        name,
        path: PathBuf::from(extension_id),
        replaced_path: None,
        message,
    }
}

struct AbiDiscoveryHookAdapter {
    extension_id: String,
    hook: Arc<dyn AbiResourceDiscoveryHook>,
    scope: AbiExecutionScope,
    skills_enabled: bool,
    gate: EntryCapabilityGate,
    theme_count: Arc<Mutex<usize>>,
    hook_diagnostics: SharedHookDiagnostics,
}

#[async_trait::async_trait]
impl ResourceDiscoveryHook for AbiDiscoveryHookAdapter {
    fn provider_id(&self) -> Option<&str> {
        Some(&self.extension_id)
    }

    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, loom_core::LoomError> {
        let payload = serde_json::to_value(context).map_err(|err| {
            loom_core::LoomError::new(loom_core::ErrorKind::Internal, err.to_string())
        })?;
        let value = self.hook.discover(payload, &self.scope).await?;
        let (discovered, errors, diagnostics) = {
            let mut theme_count = self.theme_count.lock().unwrap_or_else(|e| e.into_inner());
            decode_discovered_resources(
                &self.extension_id,
                value,
                self.skills_enabled,
                self.gate,
                &mut theme_count,
            )?
        };
        if !errors.is_empty() || !diagnostics.is_empty() {
            let mut guard = self
                .hook_diagnostics
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.0.extend(errors);
            guard.1.extend(diagnostics);
        }
        Ok(discovered)
    }
}

fn record_hook_parse_error(
    extension_id: &str,
    kind: ResKind,
    name: Option<String>,
    message: String,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    let path = PathBuf::from(extension_id);
    errors.push(ResourceError::new(path.clone(), message.clone()));
    diagnostics.push(ResourceDiagnostic::parse_error(kind, name, path, message));
}

fn coerce_skill_entry_fields(
    skill_map: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    skill_map
        .entry("description".to_string())
        .or_insert_with(|| serde_json::Value::String(String::new()));

    if let Some(meta_val) = skill_map.get_mut("metadata") {
        match meta_val {
            serde_json::Value::Null => {
                skill_map.remove("metadata");
            }
            serde_json::Value::Object(meta_map) => {
                for (key, val) in meta_map.iter_mut() {
                    match val {
                        serde_json::Value::String(_) => {}
                        serde_json::Value::Number(n) => {
                            *val = serde_json::Value::String(n.to_string());
                        }
                        serde_json::Value::Bool(b) => {
                            *val = serde_json::Value::String(b.to_string());
                        }
                        serde_json::Value::Null => {
                            return Err(format!(
                                "frontmatter field `metadata.{key}` must be a string, number, or boolean (null is not allowed)"
                            ));
                        }
                        serde_json::Value::Object(_) => {
                            return Err(format!(
                                "frontmatter field `metadata.{key}` must be a scalar (nested mappings are not allowed)"
                            ));
                        }
                        serde_json::Value::Array(_) => {
                            return Err(format!(
                                "frontmatter field `metadata.{key}` must be a scalar (sequences are not allowed)"
                            ));
                        }
                    }
                }
            }
            _ => {
                return Err("frontmatter field `metadata` must be a mapping".to_string());
            }
        }
    }

    for key in ["allowed-tools", "allowed_tools"] {
        if let Some(serde_json::Value::String(text)) = skill_map.get(key) {
            let items: Vec<serde_json::Value> = text
                .split_whitespace()
                .map(|item| serde_json::Value::String(item.to_string()))
                .collect();
            skill_map.insert(key.to_string(), serde_json::Value::Array(items));
        }
    }

    Ok(())
}

fn warn_dropped_hook_item(
    extension_id: &str,
    kind: ResKind,
    name: Option<String>,
    cap: &str,
    label_kind: &str,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    let label = name.as_deref().unwrap_or("<unnamed>");
    let message = format!(
        "extension `{extension_id}` lacks `{cap}` or `{RESOURCE_REGISTER}` capability; dropped {label_kind} `{label}` from resource_discovery hook"
    );
    diagnostics.push(capability_warning(extension_id, Some(kind), name, message));
}

fn decode_hook_entries<T: serde::de::DeserializeOwned>(
    extension_id: &str,
    map: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    kind: ResKind,
    allowed: bool,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Result<Vec<T>, loom_core::LoomError> {
    let cap = match kind {
        ResKind::Skill => SKILL_REGISTER,
        ResKind::Prompt => TEMPLATE_REGISTER,
        ResKind::Theme => THEME_REGISTER,
        ResKind::Custom => RESOURCE_REGISTER,
    };
    let Some(raw) = map.remove(key) else {
        return Ok(Vec::new());
    };
    let items = raw.as_array().ok_or_else(|| {
        loom_core::LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            format!("invalid resource discovery hook response: `{key}` must be an array"),
        )
    })?;
    let mut out = Vec::new();
    for item in items {
        let name = item
            .as_object()
            .and_then(|m| m.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if !allowed {
            warn_dropped_hook_item(extension_id, kind, name, cap, kind.as_str(), diagnostics);
            continue;
        }
        match serde_json::from_value::<T>(item.clone()) {
            Ok(parsed) => out.push(parsed),
            Err(err) => {
                let label = name.as_deref().unwrap_or("<unnamed>");
                let msg = format!("invalid {kind} contribution `{label}`: {err}");
                record_hook_parse_error(extension_id, kind, name, msg, errors, diagnostics);
            }
        }
    }
    Ok(out)
}

fn decode_discovered_resources(
    extension_id: &str,
    value: serde_json::Value,
    skills_enabled: bool,
    gate: EntryCapabilityGate,
    theme_count: &mut usize,
) -> Result<
    (
        DiscoveredResources,
        Vec<ResourceError>,
        Vec<ResourceDiagnostic>,
    ),
    loom_core::LoomError,
> {
    use loom_resources::{PromptContribution, SkillContribution, ThemeContribution};
    let serde_json::Value::Object(mut map) = value else {
        return Err(loom_core::LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            "invalid resource discovery hook response: expected object",
        ));
    };
    let mut out = DiscoveredResources::default();
    let mut errors = Vec::new();
    let mut diagnostics = Vec::new();

    if skills_enabled && let Some(raw_skills) = map.remove("skills") {
        let items = raw_skills.as_array().ok_or_else(|| {
            loom_core::LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "invalid resource discovery hook response: `skills` must be an array",
            )
        })?;
        for item in items {
            let entry_name = item
                .as_object()
                .and_then(|m| m.get("name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if !gate.allow_skills {
                warn_dropped_hook_item(
                    extension_id,
                    ResKind::Skill,
                    entry_name,
                    SKILL_REGISTER,
                    "skill",
                    &mut diagnostics,
                );
                continue;
            }
            let mut obj = item.clone();
            let Some(skill_map) = obj.as_object_mut() else {
                record_hook_parse_error(
                    extension_id,
                    ResKind::Skill,
                    None,
                    "invalid skill contribution: expected object".to_string(),
                    &mut errors,
                    &mut diagnostics,
                );
                continue;
            };
            if let Err(reason) = coerce_skill_entry_fields(skill_map) {
                let label = entry_name.as_deref().unwrap_or("<unnamed>");
                let msg = format!("invalid skill contribution `{label}`: {reason}");
                record_hook_parse_error(
                    extension_id,
                    ResKind::Skill,
                    entry_name,
                    msg,
                    &mut errors,
                    &mut diagnostics,
                );
                continue;
            }
            match serde_json::from_value::<SkillContribution>(obj) {
                Ok(skill) => out.skills.push(skill),
                Err(err) => {
                    let label = entry_name.as_deref().unwrap_or("<unnamed>");
                    let msg = format!("invalid skill contribution `{label}`: {err}");
                    record_hook_parse_error(
                        extension_id,
                        ResKind::Skill,
                        entry_name,
                        msg,
                        &mut errors,
                        &mut diagnostics,
                    );
                }
            }
        }
    }

    for key in ["templates", "prompts"] {
        out.templates
            .extend(decode_hook_entries::<PromptContribution>(
                extension_id,
                &mut map,
                key,
                ResKind::Prompt,
                gate.allow_templates,
                &mut errors,
                &mut diagnostics,
            )?);
    }
    let decoded_themes = decode_hook_entries::<ThemeContribution>(
        extension_id,
        &mut map,
        "themes",
        ResKind::Theme,
        gate.allow_themes,
        &mut errors,
        &mut diagnostics,
    )?;
    for theme in decoded_themes {
        if *theme_count >= MAX_EXTENSION_THEMES {
            let msg = format!(
                "extension `{extension_id}` exceeded maximum of {MAX_EXTENSION_THEMES} themes; skipped theme `{}`",
                theme.name
            );
            diagnostics.push(capability_warning(
                extension_id,
                Some(ResKind::Theme),
                Some(theme.name),
                msg,
            ));
            continue;
        }
        let payload_bytes = serialized_json_len(&theme.data);
        if payload_bytes > MAX_EXTENSION_RESOURCE_JSON_BYTES {
            let msg = format!(
                "theme `{}` from extension `{extension_id}` exceeds maximum JSON size of {MAX_EXTENSION_RESOURCE_JSON_BYTES} bytes ({payload_bytes} bytes); skipped",
                theme.name
            );
            diagnostics.push(capability_warning(
                extension_id,
                Some(ResKind::Theme),
                Some(theme.name),
                msg,
            ));
            continue;
        }
        *theme_count += 1;
        out.themes.push(theme);
    }

    Ok((out, errors, diagnostics))
}

pub(super) struct CollectedExtensionResources {
    pub(super) skills: Vec<Skill>,
    pub(super) templates: Vec<PromptTemplate>,
    pub(super) themes: Vec<Theme>,
    pub(super) custom: BTreeMap<String, Vec<CustomResource>>,
    pub(super) errors: Vec<ResourceError>,
    pub(super) diagnostics: Vec<ResourceDiagnostic>,
    pub(super) hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
    pub(super) hook_diagnostics: SharedHookDiagnostics,
}

#[derive(Debug, Default)]
struct ExtensionResourceCounts {
    themes: usize,
    custom: usize,
}

fn serialized_json_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn parse_extension_theme_data(
    extension_id: &str,
    name: &str,
    metadata: serde_json::Value,
    content: Option<&str>,
    out: &mut CollectedExtensionResources,
) -> Option<serde_json::Value> {
    let data = if !metadata.is_null() {
        metadata
    } else if let Some(raw) = content {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => value,
            Err(err) => {
                let msg = format!(
                    "invalid theme contribution `{name}`: failed to parse theme JSON: {err}"
                );
                record_hook_parse_error(
                    extension_id,
                    ResKind::Theme,
                    Some(name.into()),
                    msg,
                    &mut out.errors,
                    &mut out.diagnostics,
                );
                return None;
            }
        }
    } else {
        serde_json::Value::Null
    };
    let err_reason = match &data {
        serde_json::Value::Object(map) if !map.is_empty() => return Some(data),
        serde_json::Value::Object(_) => "theme data object must not be empty",
        _ => "theme data must be an object",
    };
    let msg = format!("invalid theme contribution `{name}`: {err_reason}");
    record_hook_parse_error(
        extension_id,
        ResKind::Theme,
        Some(name.into()),
        msg,
        &mut out.errors,
        &mut out.diagnostics,
    );
    None
}

fn collect_resource_contribution(
    extension_id: &str,
    resource: ResourceContribution,
    skills_enabled: bool,
    gate: EntryCapabilityGate,
    counts: &mut ExtensionResourceCounts,
    out: &mut CollectedExtensionResources,
) {
    let source = ResourceSource::Extension;
    let virtual_path = PathBuf::from(extension_id);
    let description = resource
        .metadata
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    match resource.kind {
        ResourceKind::Skill => {
            if !skills_enabled {
                return;
            }
            if !gate.allow_skills {
                let msg = format!(
                    "extension `{extension_id}` lacks `{SKILL_REGISTER}` or `{RESOURCE_REGISTER}` capability; skipped skill `{}`",
                    resource.name
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Skill),
                    Some(resource.name),
                    msg,
                ));
                return;
            }
            let origin = SkillOrigin::inline(SkillOriginScope::Extension, extension_id)
                .with_provider_id(extension_id);
            let body = resource.content.unwrap_or_default();
            match SkillBuilder::from_structured_metadata(
                resource.name.clone(),
                body,
                resource.metadata,
                BTreeMap::new(),
                origin,
            ) {
                Ok(built) => {
                    out.skills.push(built.skill);
                    out.diagnostics.extend(built.warnings);
                }
                Err(err) => {
                    let message = format!(
                        "invalid skill contribution `{}`: {}",
                        resource.name, err.message
                    );
                    out.errors
                        .push(ResourceError::new(err.path.clone(), message.clone()));
                    out.diagnostics.push(ResourceDiagnostic::parse_error(
                        ResKind::Skill,
                        Some(resource.name),
                        err.path,
                        message,
                    ));
                }
            }
        }
        ResourceKind::Prompt => {
            if !gate.allow_templates {
                let msg = format!(
                    "extension `{extension_id}` lacks `{TEMPLATE_REGISTER}` or `{RESOURCE_REGISTER}` capability; skipped prompt `{}`",
                    resource.name
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Prompt),
                    Some(resource.name),
                    msg,
                ));
                return;
            }
            out.templates.push(PromptTemplate {
                name: resource.name,
                description: description.filter(|desc| !desc.is_empty()),
                body: resource.content.unwrap_or_default(),
                source,
                path: virtual_path,
                filter_scope: None,
            });
        }
        ResourceKind::Theme => {
            if !gate.allow_themes {
                let msg = format!(
                    "extension `{extension_id}` lacks `{THEME_REGISTER}` or `{RESOURCE_REGISTER}` capability; skipped theme `{}`",
                    resource.name
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Theme),
                    Some(resource.name),
                    msg,
                ));
                return;
            }
            if counts.themes >= MAX_EXTENSION_THEMES {
                let msg = format!(
                    "extension `{extension_id}` exceeded maximum of {MAX_EXTENSION_THEMES} themes; skipped theme `{}`",
                    resource.name
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Theme),
                    Some(resource.name),
                    msg,
                ));
                return;
            }
            if let Err(reason) = validate_theme_name(&resource.name) {
                let msg = format!("invalid theme contribution `{}`: {reason}", resource.name);
                record_hook_parse_error(
                    extension_id,
                    ResKind::Theme,
                    Some(resource.name),
                    msg,
                    &mut out.errors,
                    &mut out.diagnostics,
                );
                return;
            }
            let Some(data) = parse_extension_theme_data(
                extension_id,
                &resource.name,
                resource.metadata,
                resource.content.as_deref(),
                out,
            ) else {
                return;
            };
            let payload_bytes = serialized_json_len(&data);
            if payload_bytes > MAX_EXTENSION_RESOURCE_JSON_BYTES {
                let msg = format!(
                    "theme `{}` from extension `{extension_id}` exceeds maximum JSON size of {MAX_EXTENSION_RESOURCE_JSON_BYTES} bytes ({payload_bytes} bytes); skipped",
                    resource.name
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Theme),
                    Some(resource.name),
                    msg,
                ));
                return;
            }
            let description = description.or_else(|| {
                data.get("description")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            });
            counts.themes += 1;
            out.themes.push(Theme {
                name: resource.name,
                description,
                data,
                source,
                path: virtual_path,
                filter_scope: None,
            });
        }
        ResourceKind::Custom(custom_kind) => {
            let custom_kind = custom_kind.trim().to_string();
            let label = format!("{custom_kind}:{}", resource.name);
            if !gate.allow_custom {
                let msg = format!(
                    "extension `{extension_id}` lacks `{RESOURCE_REGISTER}` capability; skipped custom resource `{label}`"
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Custom),
                    Some(label),
                    msg,
                ));
                return;
            }
            if custom_kind.is_empty() {
                let msg = format!(
                    "extension `{extension_id}` contributed custom resource `{}` with empty kind; skipped",
                    resource.name
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Custom),
                    Some(resource.name),
                    msg,
                ));
                return;
            }
            if counts.custom >= MAX_EXTENSION_CUSTOM_RESOURCES {
                let msg = format!(
                    "extension `{extension_id}` exceeded maximum of {MAX_EXTENSION_CUSTOM_RESOURCES} custom resources; skipped `{label}`"
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Custom),
                    Some(label),
                    msg,
                ));
                return;
            }
            let payload_bytes = serialized_json_len(&resource.metadata)
                .saturating_add(resource.content.as_deref().map_or(0, str::len));
            if payload_bytes > MAX_EXTENSION_RESOURCE_JSON_BYTES {
                let msg = format!(
                    "custom resource `{label}` from extension `{extension_id}` exceeds maximum payload size of {MAX_EXTENSION_RESOURCE_JSON_BYTES} bytes ({payload_bytes} bytes); skipped"
                );
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Custom),
                    Some(label),
                    msg,
                ));
                return;
            }
            counts.custom += 1;
            out.custom
                .entry(custom_kind.clone())
                .or_default()
                .push(CustomResource {
                    kind: custom_kind,
                    name: resource.name,
                    description: description.filter(|desc| !desc.is_empty()),
                    content: resource.content,
                    metadata: resource.metadata,
                    source,
                    path: virtual_path,
                    filter_scope: None,
                });
        }
    }
}

pub(super) fn collect_contributed_resources(
    contributions: &ExtensionContributionSet,
    scope: AbiExecutionScope,
    skills_enabled: bool,
    project_trusted: bool,
    extension_grants: Option<&BTreeMap<String, GrantedCapabilities>>,
) -> CollectedExtensionResources {
    let hook_diagnostics: SharedHookDiagnostics = Arc::new(Mutex::new((Vec::new(), Vec::new())));
    let mut out = CollectedExtensionResources {
        skills: Vec::new(),
        templates: Vec::new(),
        themes: Vec::new(),
        custom: BTreeMap::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
        hooks: Vec::new(),
        hook_diagnostics: Arc::clone(&hook_diagnostics),
    };
    for entry in &contributions.entries {
        if entry.origin.is_untrusted_project(project_trusted) {
            if !entry.resources.is_empty() || !entry.resource_discovery_hooks.is_empty() {
                out.diagnostics.push(ResourceDiagnostic {
                    code: ResourceDiagnosticCode::UntrustedSkipped,
                    severity: ResourceDiagnosticSeverity::Warning,
                    kind: None,
                    name: Some(entry.extension_id.clone()),
                    path: PathBuf::from(&entry.extension_id),
                    replaced_path: None,
                    message: format!(
                        "skipped resource contributions from untrusted project extension `{}`",
                        entry.extension_id
                    ),
                });
            }
            continue;
        }
        let gate = EntryCapabilityGate::for_extension(&entry.extension_id, extension_grants);
        let mut counts = ExtensionResourceCounts::default();
        for resource in &entry.resources {
            collect_resource_contribution(
                &entry.extension_id,
                resource.clone(),
                skills_enabled,
                gate,
                &mut counts,
                &mut out,
            );
        }
        let shared_theme_count = Arc::new(Mutex::new(counts.themes));
        for hook in &entry.resource_discovery_hooks {
            if !gate.allow_hooks {
                out.diagnostics.push(capability_warning(
                    &entry.extension_id,
                    None,
                    Some(entry.extension_id.clone()),
                    format!(
                        "extension `{}` lacks `{HOOK_REGISTER}` capability; skipped resource_discovery hook",
                        entry.extension_id
                    ),
                ));
                continue;
            }
            out.hooks.push(Arc::new(AbiDiscoveryHookAdapter {
                extension_id: entry.extension_id.clone(),
                hook: Arc::clone(hook),
                scope: scope.clone(),
                skills_enabled,
                gate,
                theme_count: Arc::clone(&shared_theme_count),
                hook_diagnostics: Arc::clone(&hook_diagnostics),
            }) as Arc<dyn ResourceDiscoveryHook>);
        }
    }
    out
}
