mod bundled;
pub mod discovery;
pub mod filter;
mod frontmatter;
mod resources;
mod tool;

pub use bundled::{load_package_resources, load_package_resources_with_themes};
pub use discovery::{
    DiscoveredResources, EXTENSION_VIRTUAL_PATH, PromptContribution, ResourceDiscoveryContext,
    ResourceDiscoveryHook, SkillContribution, ThemeContribution, apply_discovery_hooks,
};
pub use filter::{
    ResourceFilterError, ResourceFilterRule, ResourceFilterSet, ResourceKind, ResourceScope,
    scope_for_source, wildcard_match,
};
pub use resources::{
    DefaultResourceLoader, PromptTemplate, ResourceError, ResourceLoader, ResourceSet,
    ResourceSource, Skill, Theme, load_resources,
};
pub use tool::SkillTool;
