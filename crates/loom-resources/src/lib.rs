mod body;
mod builder;
mod builder_fields;
mod bundle;
mod bundled;
mod cache;
pub mod diagnostics;
pub mod discovery;
pub mod filter;
mod frontmatter;
mod fs_util;
mod index;
mod manifest;
mod manifest_path;
mod model;
mod options;
mod resolve;
mod resources;
mod roots;
mod snapshot;
mod tool;
mod validate;

pub use body::{
    DEFAULT_MAX_SKILL_FILE_BYTES, DEFAULT_SKILL_BODY_MAX_BYTES, PagedSlice, SkillBodyReader,
    VerifiedSkillBodyReader, expand_skill_args, paginate_utf8, read_verified_skill_body,
    read_verified_skill_body_sync,
};
pub use builder::{
    BuiltSkill, DiskSkillNameRule, FrontmatterDigestInput, InlineSkillInput,
    MAX_SKILL_COMPATIBILITY_LEN, MAX_SKILL_EXTRA_BYTES, MAX_SKILL_EXTRA_KEYS,
    MAX_SKILL_FRONTMATTER_BYTES, MAX_SKILL_METADATA_BYTES, MAX_SKILL_METADATA_ENTRIES,
    MAX_VIRTUAL_RESOURCE_BYTES, MAX_VIRTUAL_RESOURCE_ENTRIES, SkillBuildError, SkillBuilder,
    WARN_SKILL_BODY_BYTES, WARN_SKILL_BODY_LINES, compute_frontmatter_digest,
};
pub use bundle::{
    ALLOWED_BUNDLE_SUBDIRS, BundleManifestOptions, BundleManifestRender,
    DEFAULT_SKILL_BUNDLE_MAX_BYTES, DEFAULT_SKILL_BUNDLE_MAX_DEPTH,
    DEFAULT_SKILL_BUNDLE_MAX_ENTRIES, build_bundle_manifest,
};
pub use bundled::{
    load_package_resources, load_package_resources_with_integrity,
    load_package_resources_with_origin, load_package_resources_with_themes,
};
pub use cache::{
    BoundedSkillLoadCache, DEFAULT_SKILL_CACHE_MAX_ENTRIES, SkillCacheKey, SkillLoadCache,
};
pub use diagnostics::{
    ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity, sort_diagnostics,
};
pub use discovery::{
    DiscoveredResources, EXTENSION_VIRTUAL_PATH, PromptContribution, ResourceDiscoveryContext,
    ResourceDiscoveryHook, SkillContribution, ThemeContribution, apply_discovery_hooks,
    try_apply_discovery_hooks,
};
pub use filter::{
    ResourceFilterError, ResourceFilterRule, ResourceFilterSet, ResourceKind, ResourceScope,
    scope_for_source, wildcard_match,
};
pub use index::{DefaultSkillIndexRenderer, SkillIndexRenderer};
pub use manifest::{
    MAX_MANIFEST_ENTRIES, MAX_MANIFEST_FILE_BYTES, MAX_MANIFEST_FILES, MAX_MANIFEST_INHERIT_DEPTH,
    MAX_MANIFEST_SCAN_DEPTH, ManifestFailurePolicy, ManifestSpec,
};
pub use model::{
    FileIntegrity, ResourceSource, Skill, SkillBodyProvider, SkillBodySource, SkillDefinition,
    SkillOrigin, SkillOriginScope, SkillSourceLocation, SkillTrust,
};
pub use resolve::{
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
};
pub use resources::{
    CustomResource, DEFAULT_SKILLS_METADATA_MAX_BYTES, DefaultResourceLoader, PromptTemplate,
    ResourceError, ResourceLoadOptions, ResourceLoader, ResourceSet, SkillDirSpec,
    SkillsMetadataRender, Theme, load_resources, load_resources_with_options,
    try_load_resources_with_options,
};
pub use roots::{
    DEFAULT_AGENTS_SKILLS_PRECEDENCE, DEFAULT_ANCESTOR_BASE_PRECEDENCE,
    DEFAULT_EXTRA_SKILLS_BASE_PRECEDENCE, DEFAULT_LAYOUT_SKILLS_PRECEDENCE,
    DEFAULT_MANIFEST_SKILLS_PRECEDENCE, DEFAULT_VERSIONED_CHANNEL, SkillRootLayout, SkillRootSpec,
    collect_ancestor_skill_roots,
};
pub use snapshot::{ResourceLoadRequest, ResourceSnapshot, ResourceSnapshotHandle};
pub use tool::SkillTool;
pub use validate::{
    MAX_SKILL_DESCRIPTION_LEN, MAX_SKILL_NAME_LEN, normalize_skill_description, validate_theme_name,
};
