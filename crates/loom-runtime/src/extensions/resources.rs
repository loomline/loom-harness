//! Resource aggregation across host base resources, package resources, and
//! extension registrations.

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
    DiscoveredResources, PromptTemplate, ResourceDiscoveryHook, ResourceSource, Skill, Theme,
};
use loom_resources::{
    ResourceDiagnostic, ResourceDiscoveryContext, ResourceFilterSet, ResourceKind as ResKind,
    ResourceScope, ResourceSet, apply_discovery_hooks, sort_diagnostics,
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
    /// Host resource filter rules applied after discovery hooks.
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

fn replace_or_push<T>(entries: &mut Vec<T>, entry: T, name: impl Fn(&T) -> &str) -> Option<T> {
    let key = name(&entry).to_string();
    if let Some(existing) = entries.iter_mut().find(|existing| name(existing) == key) {
        Some(std::mem::replace(existing, entry))
    } else {
        entries.push(entry);
        None
    }
}

/// Merges skills, prompt templates, and themes from `source` into `target`.
/// Same-named entries from `source` replace target entries and emit collision
/// diagnostics; all lists stay sorted by name and source errors/diagnostics are
/// merged deterministically.
pub fn merge_resource_sets(target: &mut ResourceSet, source: &ResourceSet) {
    for skill in &source.skills {
        let name = skill.name.clone();
        let winner_path = skill.path.clone();
        if let Some(previous) = replace_or_push(&mut target.skills, skill.clone(), |skill| {
            skill.name.as_str()
        }) {
            target.diagnostics.push(ResourceDiagnostic::collision(
                ResKind::Skill,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
    for template in &source.templates {
        let name = template.name.clone();
        let winner_path = template.path.clone();
        if let Some(previous) =
            replace_or_push(&mut target.templates, template.clone(), |t| t.name.as_str())
        {
            target.diagnostics.push(ResourceDiagnostic::collision(
                ResKind::Prompt,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
    for theme in &source.themes {
        let name = theme.name.clone();
        let winner_path = theme.path.clone();
        if let Some(previous) = replace_or_push(&mut target.themes, theme.clone(), |theme| {
            theme.name.as_str()
        }) {
            target.diagnostics.push(ResourceDiagnostic::collision(
                ResKind::Theme,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
    target.errors.extend(source.errors.iter().cloned());
    target
        .diagnostics
        .extend(source.diagnostics.iter().cloned());
    sort_diagnostics(&mut target.diagnostics);
    target
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    target
        .templates
        .sort_by(|left, right| left.name.cmp(&right.name));
    target
        .themes
        .sort_by(|left, right| left.name.cmp(&right.name));
}

#[cfg(feature = "extensions")]
struct AbiDiscoveryHookAdapter {
    hook: Arc<dyn AbiResourceDiscoveryHook>,
    scope: AbiExecutionScope,
}

#[cfg(feature = "extensions")]
#[async_trait::async_trait]
impl ResourceDiscoveryHook for AbiDiscoveryHookAdapter {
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
fn apply_resource_contribution(merged: &mut ResourceSet, resource: ResourceContribution) {
    let source = ResourceSource::Extension;
    let description = resource
        .metadata
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let path = resource
        .path
        .unwrap_or_else(|| PathBuf::from(format!("extension:{}", resource.name)));
    match resource.kind {
        ResourceKind::Skill => {
            let disable_model_invocation = resource
                .metadata
                .get("disable_model_invocation")
                .or_else(|| resource.metadata.get("disable-model-invocation"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let name = resource.name.clone();
            let winner_path = path.clone();
            let entry = Skill {
                name: resource.name,
                description: description.unwrap_or_default(),
                body: resource.content.unwrap_or_default(),
                source,
                path,
                disable_model_invocation,
                allowed_tools: None,
            };
            if let Some(previous) =
                replace_or_push(&mut merged.skills, entry, |skill| skill.name.as_str())
            {
                merged.diagnostics.push(ResourceDiagnostic::collision(
                    ResKind::Skill,
                    name,
                    winner_path,
                    previous.path,
                ));
            }
        }
        ResourceKind::Prompt => {
            let name = resource.name.clone();
            let winner_path = path.clone();
            let entry = PromptTemplate {
                name: resource.name,
                description: description.filter(|desc| !desc.is_empty()),
                body: resource.content.unwrap_or_default(),
                source,
                path,
            };
            if let Some(previous) = replace_or_push(&mut merged.templates, entry, |template| {
                template.name.as_str()
            }) {
                merged.diagnostics.push(ResourceDiagnostic::collision(
                    ResKind::Prompt,
                    name,
                    winner_path,
                    previous.path,
                ));
            }
        }
        ResourceKind::Theme => {
            let data = if !resource.metadata.is_null() {
                resource.metadata
            } else {
                resource
                    .content
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or(serde_json::Value::Null)
            };
            let name = resource.name.clone();
            let winner_path = path.clone();
            let entry = Theme {
                name: resource.name,
                description,
                data,
                source,
                path,
            };
            if let Some(previous) =
                replace_or_push(&mut merged.themes, entry, |theme| theme.name.as_str())
            {
                merged.diagnostics.push(ResourceDiagnostic::collision(
                    ResKind::Theme,
                    name,
                    winner_path,
                    previous.path,
                ));
            }
        }
        ResourceKind::Custom(_) => {}
    }
}

#[cfg(feature = "extensions")]
fn merge_contributed_resources(
    contributions: &ExtensionContributionSet,
    merged: &mut ResourceSet,
    scope: AbiExecutionScope,
) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
    for resource in contributions.resources() {
        apply_resource_contribution(merged, resource.clone());
    }
    sort_diagnostics(&mut merged.diagnostics);
    merged
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    merged
        .templates
        .sort_by(|left, right| left.name.cmp(&right.name));
    merged
        .themes
        .sort_by(|left, right| left.name.cmp(&right.name));
    contributions
        .resource_discovery_hooks()
        .map(|hook| {
            Arc::new(AbiDiscoveryHookAdapter {
                hook: Arc::clone(hook),
                scope: scope.clone(),
            }) as Arc<dyn ResourceDiscoveryHook>
        })
        .collect()
}

/// Combines base, package, and extension-registered resources, applies
/// extension resource discovery hooks when a discovery context is supplied,
/// applies the host filter set, and finally runs the optional host policy.
///
/// Precedence: base < package < extension registrations < discovery hook
/// contributions (later same-name entries win within each layer).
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
        mut base_resources,
        package_resources,
        discovery_context,
        filters,
        policy,
    } = options;
    merge_resource_sets(&mut base_resources, &package_resources);
    let hooks = match contributions {
        Some(contributions) => {
            merge_contributed_resources(contributions, &mut base_resources, scope)
        }
        None => Vec::new(),
    };
    let mut merged = match discovery_context {
        Some(context) => apply_discovery_hooks(base_resources, &hooks, &context, &filters).await,
        None => {
            if !filters.is_empty() {
                filters.apply(&mut base_resources, ResourceScope::All);
            }
            base_resources
        }
    };
    if let Some(policy) = policy {
        policy(&mut merged);
    }
    merged
}

/// Combines base and package resources, applying filters and host policy when
/// the `extensions` feature is disabled.
#[cfg(not(feature = "extensions"))]
pub async fn merge_resources(
    _contributions: Option<()>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    let ResourceMergeOptions {
        mut base_resources,
        package_resources,
        discovery_context,
        filters,
        policy,
    } = options;
    merge_resource_sets(&mut base_resources, &package_resources);
    let mut merged = match discovery_context {
        Some(context) => apply_discovery_hooks(base_resources, &[], &context, &filters).await,
        None => {
            if !filters.is_empty() {
                filters.apply(&mut base_resources, ResourceScope::All);
            }
            base_resources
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
