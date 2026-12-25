//! Resource aggregation across host base resources, package resources, and
//! extension registrations.

#[cfg(feature = "extensions")]
mod collect;

use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(feature = "extensions")]
use collect::collect_contributed_resources;
#[cfg(feature = "extensions")]
use loom_ext::abi::{AbiExecutionScope, ExtensionContributionSet};
#[cfg(feature = "extensions")]
use loom_ext_host::GrantedCapabilities;
#[cfg(feature = "extensions")]
use loom_resources::apply_discovery_hooks;
use loom_resources::{
    CustomResource, ResourceDiagnostic, ResourceDiscoveryContext, ResourceFilterSet,
    ResourceKind as ResKind, ResourceSet, ResourceSource, resolve_skill_candidates,
    resolve_template_candidates, resolve_theme_candidates, sort_diagnostics,
    try_apply_discovery_hooks,
};

/// Maximum number of themes admitted from a single extension contribution.
pub const MAX_EXTENSION_THEMES: usize = 64;

/// Maximum number of custom resources admitted from a single extension
/// contribution across all custom kinds.
pub const MAX_EXTENSION_CUSTOM_RESOURCES: usize = 256;

/// Maximum serialized JSON (and optional content) byte size admitted for a
/// single extension-contributed theme or custom resource (64 KiB).
pub const MAX_EXTENSION_RESOURCE_JSON_BYTES: usize = 64 * 1024;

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

fn custom_precedence_tier(source: ResourceSource) -> u8 {
    match source {
        ResourceSource::Extension => 0,
        ResourceSource::Project => 1,
        ResourceSource::User => 2,
    }
}

fn append_custom_resources(
    target: &mut BTreeMap<String, Vec<CustomResource>>,
    source: BTreeMap<String, Vec<CustomResource>>,
) {
    for (kind, incoming) in source {
        target.entry(kind).or_default().extend(incoming);
    }
}

/// Filter custom resource candidates in their own `(scope, Custom)` BEFORE
/// resolving same-name overrides using `User > Project > Extension` source
/// precedence, emitting collision diagnostics for overridden allowed entries.
fn resolve_custom_resources(
    candidates: BTreeMap<String, Vec<CustomResource>>,
    filter: &ResourceFilterSet,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> BTreeMap<String, Vec<CustomResource>> {
    let mut resolved = BTreeMap::new();
    for (kind, items) in candidates {
        let mut allowed: Vec<(u8, usize, CustomResource)> = items
            .into_iter()
            .enumerate()
            .filter(|(_, item)| {
                filter.allows(ResKind::Custom, &item.name, item.effective_filter_scope())
            })
            .map(|(order, item)| (custom_precedence_tier(item.source), order, item))
            .collect();
        allowed.sort_by_key(|(tier, order, _)| (*tier, *order));

        let mut by_name: BTreeMap<String, CustomResource> = BTreeMap::new();
        for (_, _, item) in allowed {
            let name = item.name.clone();
            let winner_path = item.path.clone();
            if let Some(previous) = by_name.insert(name.clone(), item) {
                diagnostics.push(ResourceDiagnostic::collision(
                    ResKind::Custom,
                    format!("{kind}:{name}"),
                    winner_path,
                    previous.path,
                ));
            }
        }
        if !by_name.is_empty() {
            resolved.insert(kind, by_name.into_values().collect());
        }
    }
    resolved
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

    let mut custom_candidates = std::mem::take(&mut target.custom);
    append_custom_resources(&mut custom_candidates, source.custom.clone());
    target.custom =
        resolve_custom_resources(custom_candidates, &empty_filter, &mut target.diagnostics);

    target.errors.extend(source.errors.iter().cloned());
    target
        .diagnostics
        .extend(source.diagnostics.iter().cloned());
    sort_diagnostics(&mut target.diagnostics);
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
    let mut custom = base_resources.custom;
    let mut errors = base_resources.errors;
    let mut diagnostics = base_resources.diagnostics;
    let metadata_budget_bytes = base_resources.metadata_budget_bytes;

    if skills_enabled {
        skill_candidates.extend(package_resources.skills);
    }
    template_candidates.extend(package_resources.templates);
    theme_candidates.extend(package_resources.themes);
    append_custom_resources(&mut custom, package_resources.custom);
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
            append_custom_resources(&mut custom, collected.custom);
            errors.extend(collected.errors);
            diagnostics.extend(collected.diagnostics);
            (collected.hooks, Some(collected.hook_diagnostics))
        }
        None => (Vec::new(), None),
    };

    let custom = resolve_custom_resources(custom, &filters, &mut diagnostics);

    let mut merged = match discovery_context {
        Some(context) => {
            let combined = ResourceSet {
                skills: skill_candidates,
                templates: template_candidates,
                themes: theme_candidates,
                custom,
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
                custom,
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
    let mut custom = base_resources.custom;
    let mut errors = base_resources.errors;
    let mut diagnostics = base_resources.diagnostics;
    let metadata_budget_bytes = base_resources.metadata_budget_bytes;

    if skills_enabled {
        skill_candidates.extend(package_resources.skills);
    }
    template_candidates.extend(package_resources.templates);
    theme_candidates.extend(package_resources.themes);
    append_custom_resources(&mut custom, package_resources.custom);
    errors.extend(package_resources.errors);
    diagnostics.extend(package_resources.diagnostics);

    let custom = resolve_custom_resources(custom, &filters, &mut diagnostics);

    let mut merged = match discovery_context {
        Some(context) => {
            let combined = ResourceSet {
                skills: skill_candidates,
                templates: template_candidates,
                themes: theme_candidates,
                custom,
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
                custom,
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
