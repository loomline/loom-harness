//! Immutable resource catalog snapshots, live snapshot handles, and fallible
//! resource load requests.

use std::sync::{Arc, LazyLock, RwLock};

use loom_layout::WorkspaceLayout;

use crate::builder::sha256_hex;
use crate::diagnostics::{
    ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity, sort_diagnostics,
};
use crate::filter::ResourceFilterSet;
use crate::index::{DefaultSkillIndexRenderer, SkillIndexRenderer};
use crate::options::SkillsMetadataRender;
use crate::resources::ResourceSet;

static EMPTY_FILTERS: LazyLock<ResourceFilterSet> = LazyLock::new(ResourceFilterSet::default);

/// Parameters passed to [`crate::ResourceLoader::load_request`].
#[derive(Debug, Clone)]
pub struct ResourceLoadRequest<'a> {
    pub layout: &'a WorkspaceLayout,
    pub project_trusted: bool,
    pub filters: &'a ResourceFilterSet,
    pub load_skills: bool,
    pub load_prompts: bool,
    pub load_themes: bool,
    pub strict_manifests: bool,
}

impl<'a> ResourceLoadRequest<'a> {
    pub fn new(layout: &'a WorkspaceLayout, project_trusted: bool) -> Self {
        Self {
            layout,
            project_trusted,
            filters: &EMPTY_FILTERS,
            load_skills: true,
            load_prompts: true,
            load_themes: true,
            strict_manifests: false,
        }
    }

    pub fn with_filters(mut self, filters: &'a ResourceFilterSet) -> Self {
        self.filters = filters;
        self
    }

    pub fn with_load_skills(mut self, load_skills: bool) -> Self {
        self.load_skills = load_skills;
        self
    }

    pub fn with_load_prompts(mut self, load_prompts: bool) -> Self {
        self.load_prompts = load_prompts;
        self
    }

    pub fn with_load_themes(mut self, load_themes: bool) -> Self {
        self.load_themes = load_themes;
        self
    }

    pub fn with_strict_manifests(mut self, strict_manifests: bool) -> Self {
        self.strict_manifests = strict_manifests;
        self
    }
}

/// Immutable, point-in-time snapshot of merged resources, rendered S0 skill
/// metadata index, deterministic digest, and combined diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub generation: u64,
    pub resources: Arc<ResourceSet>,
    pub rendered_model_index: SkillsMetadataRender,
    pub model_index_digest: String,
    pub has_model_invocable_skills: bool,
    pub command_generation: u64,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

impl ResourceSnapshot {
    /// Construct a deterministic [`ResourceSnapshot`] from a merged
    /// [`ResourceSet`] using the supplied [`SkillIndexRenderer`], optional
    /// metadata byte budget, and `skills_enabled` gate.
    pub fn from_resources(
        generation: u64,
        command_generation: u64,
        resources: Arc<ResourceSet>,
        renderer: &dyn SkillIndexRenderer,
        budget: Option<usize>,
        skills_enabled: bool,
    ) -> Self {
        let (rendered_model_index, has_model_invocable_skills) = if skills_enabled {
            (
                renderer.render(&resources.skills, budget),
                resources.has_model_invocable_skills(),
            )
        } else {
            (
                SkillsMetadataRender {
                    body: None,
                    included_count: 0,
                    degraded_count: 0,
                    omitted_count: 0,
                    total_bytes: 0,
                },
                false,
            )
        };
        let model_index_digest = sha256_hex(
            rendered_model_index
                .body
                .as_deref()
                .unwrap_or("")
                .as_bytes(),
        );

        let mut diagnostics = resources.diagnostics.clone();
        for error in &resources.errors {
            let already_present = diagnostics
                .iter()
                .any(|diag| diag.path == error.path && diag.message == error.message);
            if !already_present {
                diagnostics.push(ResourceDiagnostic {
                    code: ResourceDiagnosticCode::Other,
                    severity: ResourceDiagnosticSeverity::Error,
                    kind: None,
                    name: None,
                    path: error.path.clone(),
                    replaced_path: None,
                    message: error.message.clone(),
                });
            }
        }
        if skills_enabled
            && (rendered_model_index.degraded_count > 0 || rendered_model_index.omitted_count > 0)
            && let Some(max_bytes) = budget
        {
            diagnostics.push(ResourceDiagnostic::metadata_budget_exceeded(
                rendered_model_index.degraded_count,
                rendered_model_index.omitted_count,
                max_bytes,
            ));
        }
        sort_diagnostics(&mut diagnostics);
        diagnostics.dedup();

        Self {
            generation,
            resources,
            rendered_model_index,
            model_index_digest,
            has_model_invocable_skills,
            command_generation,
            diagnostics,
        }
    }
}

/// Thread-safe handle pointing to the active [`ResourceSnapshot`].
///
/// Consumers such as [`crate::SkillTool`] and subagent contexts hold a clone
/// of this handle so atomic snapshot swaps take effect immediately without
/// rebuilding tools or replacing session handles.
#[derive(Clone, Debug)]
pub struct ResourceSnapshotHandle {
    inner: Arc<RwLock<Arc<ResourceSnapshot>>>,
}

impl ResourceSnapshotHandle {
    pub fn new(snapshot: Arc<ResourceSnapshot>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(snapshot)),
        }
    }

    /// Convenience factory wrapping a standalone [`ResourceSet`] in an initial
    /// generation-1 snapshot using [`DefaultSkillIndexRenderer`].
    pub fn from_resource_set(resources: Arc<ResourceSet>) -> Self {
        let budget = resources.metadata_budget_bytes;
        let snapshot = Arc::new(ResourceSnapshot::from_resources(
            1,
            1,
            resources,
            &DefaultSkillIndexRenderer,
            budget,
            true,
        ));
        Self::new(snapshot)
    }

    /// Read the currently active snapshot.
    pub fn current(&self) -> Arc<ResourceSnapshot> {
        Arc::clone(&self.inner.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Read the currently active [`ResourceSet`].
    pub fn resources(&self) -> Arc<ResourceSet> {
        Arc::clone(&self.current().resources)
    }

    /// Atomically replace the active snapshot and return the previous one.
    pub fn swap(&self, next: Arc<ResourceSnapshot>) -> Arc<ResourceSnapshot> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, next)
    }

    /// Generation number of the currently active snapshot.
    pub fn generation(&self) -> u64 {
        self.current().generation
    }
}
