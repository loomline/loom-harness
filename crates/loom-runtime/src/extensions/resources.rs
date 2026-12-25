//! Resource aggregation across host base resources, package resources, and
//! extension registrations.

#[cfg(feature = "extensions")]
use std::collections::BTreeMap;
#[cfg(feature = "extensions")]
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "extensions")]
use std::sync::Mutex;

#[cfg(feature = "extensions")]
use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, ExtensionContributionSet, HOOK_REGISTER,
    RESOURCE_REGISTER, ResourceContribution, ResourceKind, SKILL_REGISTER, TEMPLATE_REGISTER,
    THEME_REGISTER,
};
#[cfg(feature = "extensions")]
use loom_ext_host::GrantedCapabilities;
#[cfg(feature = "extensions")]
use loom_resources::{
    DiscoveredResources, PromptTemplate, ResourceDiagnostic, ResourceDiagnosticCode,
    ResourceDiagnosticSeverity, ResourceDiscoveryHook, ResourceError, ResourceKind as ResKind,
    ResourceSource, Skill, SkillBuilder, SkillOrigin, SkillOriginScope, Theme,
    apply_discovery_hooks,
};
use loom_resources::{
    ResourceDiscoveryContext, ResourceFilterSet, ResourceSet, resolve_skill_candidates,
    resolve_template_candidates, resolve_theme_candidates, sort_diagnostics,
    try_apply_discovery_hooks,
};

/// Host callback applied to the merged resource set after filtering (for
/// example builtin replacement or disabling policy).
pub type ResourcePolicyFn = Arc<dyn Fn(&mut ResourceSet) + Send + Sync>;

/// Inputs for merging base, package, and extension resources.
#[derive(Clone)]
pub struct ResourceMergeOptions {
    /// Host base resources (disk discovery or an injected resource loader).
    pub base_resources: ResourceSet,
    /// Resources contributed by installed packages.
    pub package_resources: ResourceSet,
    /// Context for extension resource discovery hooks. When absent, hooks are
    /// skipped and filters still apply to the merged set.
    pub discovery_context: Option<ResourceDiscoveryContext>,
    /// Host resource filter rules applied before precedence override resolution.
    pub filters: ResourceFilterSet,
    /// Optional host policy callback run last.
    pub policy: Option<ResourcePolicyFn>,
    /// Whether skills from base, package, extension, and discovery hook
    /// sources are retained. Defaults to `true`.
    pub skills_enabled: bool,
    /// Whether project-scoped extensions are trusted to contribute resources
    /// and run discovery hooks. Defaults to `true` for standalone callers;
    /// runtime sessions always pass `config.trust_project`.
    pub project_trusted: bool,
    /// Optional per-extension effective capability grants from the active or
    /// staged [`loom_ext_host::CompositeExtensionHost`]. When `Some`, every
    /// static resource contribution and every item emitted by a
    /// `resource_discovery` hook is gated against the owning extension's
    /// grants.
    #[cfg(feature = "extensions")]
    pub extension_grants: Option<BTreeMap<String, GrantedCapabilities>>,
}

impl Default for ResourceMergeOptions {
    fn default() -> Self {
        Self {
            base_resources: ResourceSet::default(),
            package_resources: ResourceSet::default(),
            discovery_context: None,
            filters: ResourceFilterSet::default(),
            policy: None,
            skills_enabled: true,
            project_trusted: true,
            #[cfg(feature = "extensions")]
            extension_grants: None,
        }
    }
}

impl ResourceMergeOptions {
    pub fn new(base_resources: ResourceSet) -> Self {
        Self {
            base_resources,
            ..Self::default()
        }
    }

    pub fn with_package_resources(mut self, package_resources: ResourceSet) -> Self {
        self.package_resources = package_resources;
        self
    }

    pub fn with_discovery_context(mut self, context: ResourceDiscoveryContext) -> Self {
        self.discovery_context = Some(context);
        self
    }

    pub fn with_filters(mut self, filters: ResourceFilterSet) -> Self {
        self.filters = filters;
        self
    }

    pub fn with_policy(
        mut self,
        policy: impl Fn(&mut ResourceSet) + Send + Sync + 'static,
    ) -> Self {
        self.policy = Some(Arc::new(policy));
        self
    }

    pub fn with_skills_enabled(mut self, enabled: bool) -> Self {
        self.skills_enabled = enabled;
        self
    }

    pub fn with_project_trusted(mut self, trusted: bool) -> Self {
        self.project_trusted = trusted;
        self
    }

    #[cfg(feature = "extensions")]
    pub fn with_extension_grants(mut self, grants: BTreeMap<String, GrantedCapabilities>) -> Self {
        self.extension_grants = Some(grants);
        self
    }
}

/// Merges skills, prompt templates, and themes from `source` into `target`.
/// Skills follow scoped layered precedence (`Builtin < User < UserPackage <
/// Project < ProjectPackage < Extension < Custom`, later entries win within a
/// tier); same-named entries emit collision diagnostics; all lists stay sorted
/// by name and source errors/diagnostics are merged deterministically.
pub fn merge_resource_sets(target: &mut ResourceSet, source: &ResourceSet) {
    let empty_filter = ResourceFilterSet::default();

    let mut skill_candidates = std::mem::take(&mut target.skills);
    skill_candidates.extend(source.skills.iter().cloned());
    target.skills =
        resolve_skill_candidates(skill_candidates, &empty_filter, &mut target.diagnostics);

    let mut template_candidates = std::mem::take(&mut target.templates);
    template_candidates.extend(source.templates.iter().cloned());
    target.templates =
        resolve_template_candidates(template_candidates, &empty_filter, &mut target.diagnostics);

    let mut theme_candidates = std::mem::take(&mut target.themes);
    theme_candidates.extend(source.themes.iter().cloned());
    target.themes =
        resolve_theme_candidates(theme_candidates, &empty_filter, &mut target.diagnostics);

    target.errors.extend(source.errors.iter().cloned());
    target
        .diagnostics
        .extend(source.diagnostics.iter().cloned());
    sort_diagnostics(&mut target.diagnostics);
}

#[cfg(feature = "extensions")]
type SharedHookDiagnostics = Arc<Mutex<(Vec<ResourceError>, Vec<ResourceDiagnostic>)>>;

#[cfg(feature = "extensions")]
#[derive(Debug, Clone, Copy)]
struct EntryCapabilityGate {
    allow_skills: bool,
    allow_templates: bool,
    allow_themes: bool,
    allow_hooks: bool,
}

#[cfg(feature = "extensions")]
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
                allow_hooks: true,
            };
        };
        let Some(grants) = grant_map.get(extension_id) else {
            return Self {
                allow_skills: false,
                allow_templates: false,
                allow_themes: false,
                allow_hooks: false,
            };
        };
        let has_resource = grants.contains(RESOURCE_REGISTER);
        Self {
            allow_skills: has_resource || grants.contains(SKILL_REGISTER),
            allow_templates: has_resource || grants.contains(TEMPLATE_REGISTER),
            allow_themes: has_resource || grants.contains(THEME_REGISTER),
            allow_hooks: grants.contains(HOOK_REGISTER),
        }
    }
}

#[cfg(feature = "extensions")]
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

#[cfg(feature = "extensions")]
struct AbiDiscoveryHookAdapter {
    extension_id: String,
    hook: Arc<dyn AbiResourceDiscoveryHook>,
    scope: AbiExecutionScope,
    skills_enabled: bool,
    gate: EntryCapabilityGate,
    hook_diagnostics: SharedHookDiagnostics,
}

#[cfg(feature = "extensions")]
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
        let (discovered, errors, diagnostics) =
            decode_discovered_resources(&self.extension_id, value, self.skills_enabled, self.gate)?;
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

#[cfg(feature = "extensions")]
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

#[cfg(feature = "extensions")]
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

#[cfg(feature = "extensions")]
fn decode_discovered_resources(
    extension_id: &str,
    value: serde_json::Value,
    skills_enabled: bool,
    gate: EntryCapabilityGate,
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
                let message = {
                    let label = entry_name.as_deref().unwrap_or("<unnamed>");
                    format!(
                        "extension `{extension_id}` lacks `{SKILL_REGISTER}` or `{RESOURCE_REGISTER}` capability; dropped skill `{label}` from resource_discovery hook"
                    )
                };
                diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Skill),
                    entry_name,
                    message,
                ));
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
                let message = format!("invalid skill contribution `{label}`: {reason}");
                record_hook_parse_error(
                    extension_id,
                    ResKind::Skill,
                    entry_name,
                    message,
                    &mut errors,
                    &mut diagnostics,
                );
                continue;
            }
            match serde_json::from_value::<SkillContribution>(obj) {
                Ok(skill) => out.skills.push(skill),
                Err(err) => {
                    let label = entry_name.as_deref().unwrap_or("<unnamed>");
                    let message = format!("invalid skill contribution `{label}`: {err}");
                    record_hook_parse_error(
                        extension_id,
                        ResKind::Skill,
                        entry_name,
                        message,
                        &mut errors,
                        &mut diagnostics,
                    );
                }
            }
        }
    }

    for key in ["templates", "prompts"] {
        if let Some(raw_prompts) = map.remove(key) {
            let items = raw_prompts.as_array().ok_or_else(|| {
                loom_core::LoomError::new(
                    loom_core::ErrorKind::InvalidRequest,
                    format!("invalid resource discovery hook response: `{key}` must be an array"),
                )
            })?;
            for item in items {
                let entry_name = item
                    .as_object()
                    .and_then(|m| m.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                if !gate.allow_templates {
                    let message = {
                        let label = entry_name.as_deref().unwrap_or("<unnamed>");
                        format!(
                            "extension `{extension_id}` lacks `{TEMPLATE_REGISTER}` or `{RESOURCE_REGISTER}` capability; dropped prompt `{label}` from resource_discovery hook"
                        )
                    };
                    diagnostics.push(capability_warning(
                        extension_id,
                        Some(ResKind::Prompt),
                        entry_name,
                        message,
                    ));
                    continue;
                }
                match serde_json::from_value::<PromptContribution>(item.clone()) {
                    Ok(prompt) => out.templates.push(prompt),
                    Err(err) => {
                        let label = entry_name.as_deref().unwrap_or("<unnamed>");
                        let message = format!("invalid prompt contribution `{label}`: {err}");
                        record_hook_parse_error(
                            extension_id,
                            ResKind::Prompt,
                            entry_name,
                            message,
                            &mut errors,
                            &mut diagnostics,
                        );
                    }
                }
            }
        }
    }

    if let Some(raw_themes) = map.remove("themes") {
        let items = raw_themes.as_array().ok_or_else(|| {
            loom_core::LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "invalid resource discovery hook response: `themes` must be an array",
            )
        })?;
        for item in items {
            let entry_name = item
                .as_object()
                .and_then(|m| m.get("name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if !gate.allow_themes {
                let message = {
                    let label = entry_name.as_deref().unwrap_or("<unnamed>");
                    format!(
                        "extension `{extension_id}` lacks `{THEME_REGISTER}` or `{RESOURCE_REGISTER}` capability; dropped theme `{label}` from resource_discovery hook"
                    )
                };
                diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Theme),
                    entry_name,
                    message,
                ));
                continue;
            }
            match serde_json::from_value::<ThemeContribution>(item.clone()) {
                Ok(theme) => out.themes.push(theme),
                Err(err) => {
                    let label = entry_name.as_deref().unwrap_or("<unnamed>");
                    let message = format!("invalid theme contribution `{label}`: {err}");
                    record_hook_parse_error(
                        extension_id,
                        ResKind::Theme,
                        entry_name,
                        message,
                        &mut errors,
                        &mut diagnostics,
                    );
                }
            }
        }
    }

    Ok((out, errors, diagnostics))
}

#[cfg(feature = "extensions")]
struct CollectedExtensionResources {
    skills: Vec<Skill>,
    templates: Vec<PromptTemplate>,
    themes: Vec<Theme>,
    errors: Vec<ResourceError>,
    diagnostics: Vec<ResourceDiagnostic>,
    hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
    hook_diagnostics: SharedHookDiagnostics,
}

#[cfg(feature = "extensions")]
fn collect_resource_contribution(
    extension_id: &str,
    resource: ResourceContribution,
    skills_enabled: bool,
    gate: EntryCapabilityGate,
    out: &mut CollectedExtensionResources,
) {
    let source = ResourceSource::Extension;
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
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Skill),
                    Some(resource.name.clone()),
                    format!(
                        "extension `{extension_id}` lacks `{SKILL_REGISTER}` or `{RESOURCE_REGISTER}` capability; skipped skill `{}`",
                        resource.name
                    ),
                ));
                return;
            }
            // Extension-registered skills always route through SkillBuilder
            // with host-stamped inline provenance (never fabricating fake
            // filesystem paths or trusting extension-supplied paths).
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
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Prompt),
                    Some(resource.name.clone()),
                    format!(
                        "extension `{extension_id}` lacks `{TEMPLATE_REGISTER}` or `{RESOURCE_REGISTER}` capability; skipped prompt `{}`",
                        resource.name
                    ),
                ));
                return;
            }
            let path = resource.path.unwrap_or_else(|| PathBuf::from(extension_id));
            out.templates.push(PromptTemplate {
                name: resource.name,
                description: description.filter(|desc| !desc.is_empty()),
                body: resource.content.unwrap_or_default(),
                source,
                path,
                filter_scope: None,
            });
        }
        ResourceKind::Theme => {
            if !gate.allow_themes {
                out.diagnostics.push(capability_warning(
                    extension_id,
                    Some(ResKind::Theme),
                    Some(resource.name.clone()),
                    format!(
                        "extension `{extension_id}` lacks `{THEME_REGISTER}` or `{RESOURCE_REGISTER}` capability; skipped theme `{}`",
                        resource.name
                    ),
                ));
                return;
            }
            let path = resource.path.unwrap_or_else(|| PathBuf::from(extension_id));
            let data = if !resource.metadata.is_null() {
                resource.metadata
            } else {
                resource
                    .content
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or(serde_json::Value::Null)
            };
            out.themes.push(Theme {
                name: resource.name,
                description,
                data,
                source,
                path,
                filter_scope: None,
            });
        }
        ResourceKind::Custom(_) => {}
    }
}

#[cfg(feature = "extensions")]
fn collect_contributed_resources(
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
        for resource in &entry.resources {
            collect_resource_contribution(
                &entry.extension_id,
                resource.clone(),
                skills_enabled,
                gate,
                &mut out,
            );
        }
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
                hook_diagnostics: Arc::clone(&hook_diagnostics),
            }) as Arc<dyn ResourceDiscoveryHook>);
        }
    }
    out
}

/// Combines base, package, and extension-registered resources, applies
/// extension resource discovery hooks when a discovery context is supplied,
/// filters every candidate in its own `(scope, kind)` BEFORE override
/// resolution with scoped layered precedence (`Builtin < User < UserPackage <
/// Project < ProjectPackage < Extension`), and finally runs the optional host
/// policy.
#[cfg(feature = "extensions")]
pub async fn merge_resources(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    merge_resources_with_scope(contributions, options, AbiExecutionScope::root("resources")).await
}

/// Like [`merge_resources`], using `scope` for resource discovery hooks.
#[cfg(feature = "extensions")]
pub async fn merge_resources_with_scope(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
    scope: AbiExecutionScope,
) -> ResourceSet {
    merge_resources_with_scope_inner(contributions, options, scope, false)
        .await
        .expect("non-strict resource merge never returns Err")
}

/// Fallible variant of [`merge_resources_with_scope`] that propagates fatal
/// resource discovery hook errors as `Err(LoomError)` instead of recording
/// them as diagnostics. Individual invalid resource contributions remain
/// per-item diagnostics on the candidate [`ResourceSet`].
#[cfg(feature = "extensions")]
pub async fn try_merge_resources_with_scope(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
    scope: AbiExecutionScope,
) -> Result<ResourceSet, loom_core::LoomError> {
    merge_resources_with_scope_inner(contributions, options, scope, true).await
}

#[cfg(feature = "extensions")]
async fn merge_resources_with_scope_inner(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
    scope: AbiExecutionScope,
    fail_on_hook_error: bool,
) -> Result<ResourceSet, loom_core::LoomError> {
    let ResourceMergeOptions {
        base_resources,
        package_resources,
        discovery_context,
        filters,
        policy,
        skills_enabled,
        project_trusted,
        extension_grants,
    } = options;
    let effective_project_trusted = project_trusted
        && discovery_context
            .as_ref()
            .is_none_or(|ctx| ctx.project_trusted);

    let mut skill_candidates = if skills_enabled {
        base_resources.skills
    } else {
        Vec::new()
    };
    let mut template_candidates = base_resources.templates;
    let mut theme_candidates = base_resources.themes;
    let mut errors = base_resources.errors;
    let mut diagnostics = base_resources.diagnostics;
    let metadata_budget_bytes = base_resources.metadata_budget_bytes;

    if skills_enabled {
        skill_candidates.extend(package_resources.skills);
    }
    template_candidates.extend(package_resources.templates);
    theme_candidates.extend(package_resources.themes);
    errors.extend(package_resources.errors);
    diagnostics.extend(package_resources.diagnostics);

    let (hooks, hook_diagnostics) = match contributions {
        Some(contributions) => {
            let collected = collect_contributed_resources(
                contributions,
                scope,
                skills_enabled,
                effective_project_trusted,
                extension_grants.as_ref(),
            );
            if skills_enabled {
                skill_candidates.extend(collected.skills);
            }
            template_candidates.extend(collected.templates);
            theme_candidates.extend(collected.themes);
            errors.extend(collected.errors);
            diagnostics.extend(collected.diagnostics);
            (collected.hooks, Some(collected.hook_diagnostics))
        }
        None => (Vec::new(), None),
    };

    let mut merged = match discovery_context {
        Some(context) => {
            let combined = ResourceSet {
                skills: skill_candidates,
                templates: template_candidates,
                themes: theme_candidates,
                errors,
                diagnostics,
                metadata_budget_bytes,
            };
            let mut merged = if fail_on_hook_error {
                try_apply_discovery_hooks(combined, &hooks, &context, &filters).await?
            } else {
                apply_discovery_hooks(combined, &hooks, &context, &filters).await
            };
            if let Some(hook_diags) = hook_diagnostics {
                let mut guard = hook_diags.lock().unwrap_or_else(|e| e.into_inner());
                merged.errors.append(&mut guard.0);
                merged.diagnostics.append(&mut guard.1);
                sort_diagnostics(&mut merged.diagnostics);
            }
            merged
        }
        None => {
            let skills = resolve_skill_candidates(skill_candidates, &filters, &mut diagnostics);
            let templates =
                resolve_template_candidates(template_candidates, &filters, &mut diagnostics);
            let themes = resolve_theme_candidates(theme_candidates, &filters, &mut diagnostics);
            sort_diagnostics(&mut diagnostics);
            ResourceSet {
                skills,
                templates,
                themes,
                errors,
                diagnostics,
                metadata_budget_bytes,
            }
        }
    };
    if !skills_enabled {
        merged.strip_skills();
    }
    if let Some(policy) = policy {
        policy(&mut merged);
    }
    Ok(merged)
}

/// Combines base and package resources, applying filters before override and
/// host policy when the `extensions` feature is disabled.
#[cfg(not(feature = "extensions"))]
pub async fn merge_resources(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    try_merge_resources(None, options)
        .await
        .expect("resource merge without extension hooks never returns Err")
}

/// Fallible variant of [`merge_resources`] when `extensions` is disabled.
#[cfg(not(feature = "extensions"))]
pub async fn try_merge_resources(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> Result<ResourceSet, loom_core::LoomError> {
    let ResourceMergeOptions {
        base_resources,
        package_resources,
        discovery_context,
        filters,
        policy,
        skills_enabled,
        project_trusted: _,
    } = options;

    let mut skill_candidates = if skills_enabled {
        base_resources.skills
    } else {
        Vec::new()
    };
    let mut template_candidates = base_resources.templates;
    let mut theme_candidates = base_resources.themes;
    let mut errors = base_resources.errors;
    let mut diagnostics = base_resources.diagnostics;
    let metadata_budget_bytes = base_resources.metadata_budget_bytes;

    if skills_enabled {
        skill_candidates.extend(package_resources.skills);
    }
    template_candidates.extend(package_resources.templates);
    theme_candidates.extend(package_resources.themes);
    errors.extend(package_resources.errors);
    diagnostics.extend(package_resources.diagnostics);

    let mut merged = match discovery_context {
        Some(context) => {
            let combined = ResourceSet {
                skills: skill_candidates,
                templates: template_candidates,
                themes: theme_candidates,
                errors,
                diagnostics,
                metadata_budget_bytes,
            };
            try_apply_discovery_hooks(combined, &[], &context, &filters).await?
        }
        None => {
            let skills = resolve_skill_candidates(skill_candidates, &filters, &mut diagnostics);
            let templates =
                resolve_template_candidates(template_candidates, &filters, &mut diagnostics);
            let themes = resolve_theme_candidates(theme_candidates, &filters, &mut diagnostics);
            sort_diagnostics(&mut diagnostics);
            ResourceSet {
                skills,
                templates,
                themes,
                errors,
                diagnostics,
                metadata_budget_bytes,
            }
        }
    };
    if !skills_enabled {
        merged.strip_skills();
    }
    if let Some(policy) = policy {
        policy(&mut merged);
    }
    Ok(merged)
}

/// Synchronous wrapper around [`merge_resources`] for session assembly.
#[cfg(feature = "extensions")]
pub fn merge_resources_blocking(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    let owned = contributions.cloned();
    super::spec::block_on_runtime(async move { merge_resources(owned.as_ref(), options).await })
}

/// Synchronous wrapper around [`merge_resources_with_scope`] for session assembly.
#[cfg(feature = "extensions")]
pub fn merge_resources_with_scope_blocking(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
    scope: AbiExecutionScope,
) -> ResourceSet {
    let owned = contributions.cloned();
    super::spec::block_on_runtime(async move {
        merge_resources_with_scope(owned.as_ref(), options, scope).await
    })
}

/// Synchronous wrapper around [`try_merge_resources_with_scope`] for atomic
/// resource reloads.
#[cfg(feature = "extensions")]
pub fn try_merge_resources_with_scope_blocking(
    contributions: Option<&ExtensionContributionSet>,
    options: ResourceMergeOptions,
    scope: AbiExecutionScope,
) -> Result<ResourceSet, loom_core::LoomError> {
    let owned = contributions.cloned();
    super::spec::block_on_runtime(async move {
        try_merge_resources_with_scope(owned.as_ref(), options, scope).await
    })
}

/// Synchronous wrapper around [`merge_resources`] when `extensions` is disabled.
#[cfg(not(feature = "extensions"))]
pub fn merge_resources_blocking(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    try_merge_resources_blocking(None, options)
        .expect("resource merge without extension hooks never returns Err")
}

/// Synchronous wrapper around [`try_merge_resources`] when `extensions` is disabled.
#[cfg(not(feature = "extensions"))]
pub fn try_merge_resources_blocking(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> Result<ResourceSet, loom_core::LoomError> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("resource merge runtime must build");
                runtime.block_on(try_merge_resources(None, options))
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
