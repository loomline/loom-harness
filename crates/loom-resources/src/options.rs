//! Composable resource loading options and metadata rendering types.

use std::path::PathBuf;

use crate::filter::ResourceFilterSet;
use crate::manifest::ManifestSpec;
use crate::model::{ResourceSource, SkillOriginScope};
use crate::roots::SkillRootSpec;

/// Default byte cap for rendered skill metadata injected into system prompts.
pub const DEFAULT_SKILLS_METADATA_MAX_BYTES: usize = 16 * 1024;

/// Additional skill directory root supplied by a host or configuration layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDirSpec {
    pub path: PathBuf,
    pub source: ResourceSource,
    pub origin_scope: SkillOriginScope,
    pub requires_trust: bool,
}

impl SkillDirSpec {
    pub fn new(path: impl Into<PathBuf>, source: ResourceSource, requires_trust: bool) -> Self {
        Self {
            path: path.into(),
            source,
            origin_scope: SkillOriginScope::from_resource_source(source),
            requires_trust,
        }
    }

    pub fn with_origin_scope(mut self, scope: SkillOriginScope) -> Self {
        self.origin_scope = scope;
        self.source = scope.resource_source();
        self
    }
}

/// Composable discovery options for
/// [`crate::DefaultResourceLoader`] and [`crate::load_resources_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLoadOptions {
    pub extra_skill_dirs: Vec<SkillDirSpec>,
    pub skill_roots: Vec<SkillRootSpec>,
    pub manifests: Vec<ManifestSpec>,
    pub include_agents_skills: bool,
    pub user_agents_skills_dir: Option<PathBuf>,
    pub metadata_budget_bytes: Option<usize>,
    pub filters: ResourceFilterSet,
    pub load_skills: bool,
    pub load_prompts: bool,
    pub load_themes: bool,
    /// Opt-in flag allowing symbolic links inside skill resource directories.
    /// Defaults to `false` (fail-closed).
    pub allow_symlinks: bool,
}

impl Default for ResourceLoadOptions {
    fn default() -> Self {
        Self {
            extra_skill_dirs: Vec::new(),
            skill_roots: Vec::new(),
            manifests: Vec::new(),
            include_agents_skills: false,
            user_agents_skills_dir: None,
            metadata_budget_bytes: Some(DEFAULT_SKILLS_METADATA_MAX_BYTES),
            filters: ResourceFilterSet::default(),
            load_skills: true,
            load_prompts: true,
            load_themes: true,
            allow_symlinks: false,
        }
    }
}

impl ResourceLoadOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_agents_skills(mut self, include: bool) -> Self {
        self.include_agents_skills = include;
        self
    }

    pub fn with_user_agents_skills_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.user_agents_skills_dir = Some(dir.into());
        self
    }

    pub fn with_extra_skill_dirs<I>(mut self, dirs: I) -> Self
    where
        I: IntoIterator<Item = SkillDirSpec>,
    {
        self.extra_skill_dirs = dirs.into_iter().collect();
        self
    }

    pub fn with_extra_skill_dir(mut self, dir: SkillDirSpec) -> Self {
        self.extra_skill_dirs.push(dir);
        self
    }

    pub fn with_skill_root(mut self, root: SkillRootSpec) -> Self {
        self.skill_roots.push(root);
        self
    }

    pub fn with_skill_roots<I>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = SkillRootSpec>,
    {
        self.skill_roots.extend(roots);
        self
    }

    pub fn with_manifest(mut self, manifest: ManifestSpec) -> Self {
        self.manifests.push(manifest);
        self
    }

    pub fn with_manifests<I>(mut self, manifests: I) -> Self
    where
        I: IntoIterator<Item = ManifestSpec>,
    {
        self.manifests.extend(manifests);
        self
    }

    pub fn with_metadata_budget_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.metadata_budget_bytes = max_bytes;
        self
    }

    pub fn with_filters(mut self, filters: ResourceFilterSet) -> Self {
        self.filters = filters;
        self
    }

    pub fn with_load_skills(mut self, load: bool) -> Self {
        self.load_skills = load;
        self
    }

    pub fn with_load_prompts(mut self, load: bool) -> Self {
        self.load_prompts = load;
        self
    }

    pub fn with_load_themes(mut self, load: bool) -> Self {
        self.load_themes = load;
        self
    }

    pub fn with_allow_symlinks(mut self, allow: bool) -> Self {
        self.allow_symlinks = allow;
        self
    }
}

/// Rendered skill metadata block plus degradation and truncation accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsMetadataRender {
    pub body: Option<String>,
    pub included_count: usize,
    pub degraded_count: usize,
    pub omitted_count: usize,
    pub total_bytes: usize,
}
