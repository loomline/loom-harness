//! Resource aggregation across host base resources, package resources, and
//! extension registrations.

use std::path::PathBuf;
use std::sync::Arc;

use loom_ext::ExtensionRuntimeHost;
use loom_resources::{
    PromptTemplate, ResourceDiscoveryContext, ResourceDiscoveryHook, ResourceFilterSet,
    ResourceScope, ResourceSet, ResourceSource, Skill, apply_discovery_hooks,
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

fn replace_or_push<T>(entries: &mut Vec<T>, entry: T, name: impl Fn(&T) -> &str) {
    let key = name(&entry).to_string();
    if let Some(existing) = entries.iter_mut().find(|existing| name(existing) == key) {
        *existing = entry;
    } else {
        entries.push(entry);
    }
}

/// Merges skills, prompt templates, and themes from `source` into `target`.
/// Same-named entries from `source` replace target entries; all lists stay
/// sorted by name and source errors are appended. Source-level diagnostics are
/// owned by the caller when a separate diagnostic channel exists.
pub fn merge_resource_sets(target: &mut ResourceSet, source: &ResourceSet) {
    for skill in &source.skills {
        replace_or_push(&mut target.skills, skill.clone(), |skill| {
            skill.name.as_str()
        });
    }
    for template in &source.templates {
        replace_or_push(&mut target.templates, template.clone(), |template| {
            template.name.as_str()
        });
    }
    for theme in &source.themes {
        replace_or_push(&mut target.themes, theme.clone(), |theme| {
            theme.name.as_str()
        });
    }
    target.errors.extend(source.errors.iter().cloned());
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

fn merge_registered_resources(
    host: &dyn ExtensionRuntimeHost,
    merged: &mut ResourceSet,
) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
    let snapshot = host.snapshot();
    for skill in snapshot.skills() {
        let entry = Skill {
            name: skill.name.clone(),
            description: skill.description,
            body: skill.instructions,
            source: ResourceSource::Extension,
            path: PathBuf::from(format!("extension:{}", skill.name)),
        };
        replace_or_push(&mut merged.skills, entry, |skill| skill.name.as_str());
    }
    for template in snapshot.templates() {
        let entry = PromptTemplate {
            name: template.name.clone(),
            description: (!template.description.is_empty()).then_some(template.description),
            body: template.template,
            source: ResourceSource::Extension,
            path: PathBuf::from(format!("extension:{}", template.name)),
        };
        replace_or_push(&mut merged.templates, entry, |template| {
            template.name.as_str()
        });
    }
    merged
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    merged
        .templates
        .sort_by(|left, right| left.name.cmp(&right.name));
    host.resource_discovery_hooks()
}

/// Combines base, package, and extension-registered resources, applies
/// extension resource discovery hooks when a discovery context is supplied,
/// applies the host filter set, and finally runs the optional host policy.
///
/// Precedence: base < package < extension registrations < discovery hook
/// contributions (later same-name entries win within each layer).
pub async fn merge_resources(
    host: Option<&Arc<dyn ExtensionRuntimeHost>>,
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
    let mut hooks = Vec::new();
    if let Some(host) = host {
        hooks = merge_registered_resources(host.as_ref(), &mut base_resources);
    }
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

/// Synchronous wrapper around [`merge_resources`] for session assembly.
///
/// The merge may run async discovery hooks; executing it on a dedicated thread
/// with its own runtime avoids nesting runtimes or blocking the caller's tokio
/// worker when session construction happens inside an async host.
pub fn merge_resources_blocking(
    host: Option<&Arc<dyn ExtensionRuntimeHost>>,
    options: ResourceMergeOptions,
) -> ResourceSet {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("resource merge runtime must build");
                runtime.block_on(merge_resources(host, options))
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
