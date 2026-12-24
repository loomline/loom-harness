mod builder;
mod bundled;
pub mod diagnostics;
pub mod discovery;
pub mod filter;
mod frontmatter;
mod index;
mod model;
mod options;
mod resolve;
mod resources;
mod tool;
mod validate;

pub use builder::{
    BuiltSkill, DiskSkillNameRule, InlineSkillInput, MAX_SKILL_COMPATIBILITY_LEN,
    MAX_SKILL_EXTRA_BYTES, MAX_SKILL_EXTRA_KEYS, MAX_SKILL_FRONTMATTER_BYTES,
    MAX_SKILL_METADATA_BYTES, MAX_SKILL_METADATA_ENTRIES, SkillBuildError, SkillBuilder,
    WARN_SKILL_BODY_BYTES, WARN_SKILL_BODY_LINES, compute_frontmatter_digest,
};
pub use bundled::{
    load_package_resources, load_package_resources_with_origin, load_package_resources_with_themes,
};
pub use diagnostics::{
    ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity, sort_diagnostics,
};
pub use discovery::{
    DiscoveredResources, EXTENSION_VIRTUAL_PATH, PromptContribution, ResourceDiscoveryContext,
    ResourceDiscoveryHook, SkillContribution, ThemeContribution, apply_discovery_hooks,
};
pub use filter::{
    ResourceFilterError, ResourceFilterRule, ResourceFilterSet, ResourceKind, ResourceScope,
    scope_for_source, wildcard_match,
};
pub use model::{
    FileIntegrity, ResourceSource, Skill, SkillBodyProvider, SkillBodySource, SkillDefinition,
    SkillOrigin, SkillOriginScope, SkillSourceLocation, SkillTrust,
};
pub use resolve::{
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
};
pub use resources::{
    DEFAULT_SKILLS_METADATA_MAX_BYTES, DefaultResourceLoader, PromptTemplate, ResourceError,
    ResourceLoadOptions, ResourceLoader, ResourceSet, SkillDirSpec, SkillsMetadataRender, Theme,
    load_resources, load_resources_with_options,
};
pub use tool::{DEFAULT_SKILL_BODY_MAX_BYTES, SkillTool};
pub use validate::{MAX_SKILL_DESCRIPTION_LEN, MAX_SKILL_NAME_LEN, normalize_skill_description};
