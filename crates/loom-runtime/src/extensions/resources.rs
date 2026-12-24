//! Resource aggregation across host base resources, package resources, and
//! extension registrations.

#[cfg(feature = "extensions")]
use std::collections::BTreeMap;
#[cfg(feature = "extensions")]
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "extensions")]
use loom_ext::abi::{
    AbiExecutionScope, AbiResourceDiscoveryHook, ExtensionContributionSet, ResourceContribution,
    ResourceKind,
};
#[cfg(feature = "extensions")]
use loom_resources::{
    DiscoveredResources, PromptTemplate, ResourceDiagnostic, ResourceDiscoveryHook, ResourceError,
    ResourceKind as ResKind, ResourceSource, Skill, SkillBuilder, SkillOrigin, SkillOriginScope,
    Theme,
};
use loom_resources::{
    ResourceDiscoveryContext, ResourceFilterSet, ResourceSet, apply_discovery_hooks,
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
    sort_diagnostics,
};

/// Host callback applied to the merged resource set after filtering (for
/// example builtin replacement or disabling policy).
pub type ResourcePolicyFn = Arc<dyn Fn(&mut ResourceSet) + Send + Sync>;

/// Inputs for merging base, package, and extension resources.
#[derive(Clone, Default)]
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
struct AbiDiscoveryHookAdapter {
    extension_id: String,
    hook: Arc<dyn AbiResourceDiscoveryHook>,
    scope: AbiExecutionScope,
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
        decode_discovered_resources(value)
    }
}

#[cfg(feature = "extensions")]
fn decode_discovered_resources(
    value: serde_json::Value,
) -> Result<DiscoveredResources, loom_core::LoomError> {
    use loom_resources::{PromptContribution, SkillContribution, ThemeContribution};
    let serde_json::Value::Object(mut map) = value else {
        return Err(loom_core::LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            "invalid resource discovery hook response: expected object",
        ));
    };
    let mut out = DiscoveredResources::default();
    if let Some(raw_skills) = map.remove("skills") {
        let items = raw_skills.as_array().ok_or_else(|| {
            loom_core::LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                "invalid resource discovery hook response: `skills` must be an array",
            )
        })?;
        for item in items {
            let mut obj = item.clone();
            if let Some(skill_map) = obj.as_object_mut() {
                skill_map
                    .entry("description".to_string())
                    .or_insert_with(|| serde_json::Value::String(String::new()));
            }
            let skill: SkillContribution = serde_json::from_value(obj).map_err(|err| {
                loom_core::LoomError::new(
                    loom_core::ErrorKind::InvalidRequest,
                    format!("invalid resource discovery hook response: {err}"),
                )
            })?;
            out.skills.push(skill);
        }
    }
    for key in ["templates", "prompts"] {
        if let Some(raw_prompts) = map.remove(key) {
            let items: Vec<PromptContribution> =
                serde_json::from_value(raw_prompts).map_err(|err| {
                    loom_core::LoomError::new(
                        loom_core::ErrorKind::InvalidRequest,
                        format!("invalid resource discovery hook response: {err}"),
                    )
                })?;
            out.templates.extend(items);
        }
    }
    if let Some(raw_themes) = map.remove("themes") {
        let items: Vec<ThemeContribution> = serde_json::from_value(raw_themes).map_err(|err| {
            loom_core::LoomError::new(
                loom_core::ErrorKind::InvalidRequest,
                format!("invalid resource discovery hook response: {err}"),
            )
        })?;
        out.themes.extend(items);
    }
    Ok(out)
}

#[cfg(feature = "extensions")]
struct CollectedExtensionResources {
    skills: Vec<Skill>,
    templates: Vec<PromptTemplate>,
    themes: Vec<Theme>,
    errors: Vec<ResourceError>,
    diagnostics: Vec<ResourceDiagnostic>,
    hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
}

#[cfg(feature = "extensions")]
fn collect_resource_contribution(
    extension_id: &str,
    resource: ResourceContribution,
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
            let path = resource.path.unwrap_or_else(|| PathBuf::from(extension_id));
            out.templates.push(PromptTemplate {
                name: resource.name,
                description: description.filter(|desc| !desc.is_empty()),
                body: resource.content.unwrap_or_default(),
                source,
                path,
            });
        }
        ResourceKind::Theme => {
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
            });
        }
        ResourceKind::Custom(_) => {}
    }
}

#[cfg(feature = "extensions")]
fn collect_contributed_resources(
    contributions: &ExtensionContributionSet,
    scope: AbiExecutionScope,
) -> CollectedExtensionResources {
    let mut out = CollectedExtensionResources {
        skills: Vec::new(),
        templates: Vec::new(),
        themes: Vec::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
        hooks: Vec::new(),
    };
    for entry in &contributions.entries {
        for resource in &entry.resources {
            collect_resource_contribution(&entry.extension_id, resource.clone(), &mut out);
        }
        for hook in &entry.resource_discovery_hooks {
            out.hooks.push(Arc::new(AbiDiscoveryHookAdapter {
                extension_id: entry.extension_id.clone(),
                hook: Arc::clone(hook),
                scope: scope.clone(),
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
    let ResourceMergeOptions {
        base_resources,
        package_resources,
        discovery_context,
        filters,
        policy,
    } = options;

    let mut skill_candidates = base_resources.skills;
    let mut template_candidates = base_resources.templates;
    let mut theme_candidates = base_resources.themes;
    let mut errors = base_resources.errors;
    let mut diagnostics = base_resources.diagnostics;
    let metadata_budget_bytes = base_resources.metadata_budget_bytes;

    skill_candidates.extend(package_resources.skills);
    template_candidates.extend(package_resources.templates);
    theme_candidates.extend(package_resources.themes);
    errors.extend(package_resources.errors);
    diagnostics.extend(package_resources.diagnostics);

    let hooks = match contributions {
        Some(contributions) => {
            let collected = collect_contributed_resources(contributions, scope);
            skill_candidates.extend(collected.skills);
            template_candidates.extend(collected.templates);
            theme_candidates.extend(collected.themes);
            errors.extend(collected.errors);
            diagnostics.extend(collected.diagnostics);
            collected.hooks
        }
        None => Vec::new(),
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
            apply_discovery_hooks(combined, &hooks, &context, &filters).await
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
    if let Some(policy) = policy {
        policy(&mut merged);
    }
    merged
}

/// Combines base and package resources, applying filters before override and
/// host policy when the `extensions` feature is disabled.
#[cfg(not(feature = "extensions"))]
pub async fn merge_resources(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    let ResourceMergeOptions {
        base_resources,
        package_resources,
        discovery_context,
        filters,
        policy,
    } = options;

    let mut skill_candidates = base_resources.skills;
    let mut template_candidates = base_resources.templates;
    let mut theme_candidates = base_resources.themes;
    let mut errors = base_resources.errors;
    let mut diagnostics = base_resources.diagnostics;
    let metadata_budget_bytes = base_resources.metadata_budget_bytes;

    skill_candidates.extend(package_resources.skills);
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
            apply_discovery_hooks(combined, &[], &context, &filters).await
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
    if let Some(policy) = policy {
        policy(&mut merged);
    }
    merged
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

/// Synchronous wrapper around [`merge_resources`] when `extensions` is disabled.
#[cfg(not(feature = "extensions"))]
pub fn merge_resources_blocking(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("resource merge runtime must build");
                runtime.block_on(merge_resources(None, options))
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
