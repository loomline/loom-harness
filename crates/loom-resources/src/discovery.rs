//! Dynamic resource discovery hooks.
//!
//! Hooks run after base resource discovery and may contribute skills, prompt
//! templates, and themes. Skill contributions route through [`SkillBuilder`]
//! and filter in their own scope before precedence override resolution.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;
use serde::{Deserialize, Serialize};

use crate::builder::{InlineSkillInput, SkillBuilder};
use crate::diagnostics::{ResourceDiagnostic, sort_diagnostics};
use crate::filter::{ResourceFilterSet, ResourceKind};
use crate::model::{ResourceSource, Skill, SkillOrigin, SkillOriginScope};
use crate::resolve::{
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
};
use crate::resources::{
    PromptTemplate, ResourceError, ResourceSet, Theme, push_diagnostic_error, push_parse_error,
    validate_resource_token_name, validate_theme_name,
};

/// Virtual label assigned to hook-contributed resources when the hook does not
/// declare an explicit `provider_id`.
pub const EXTENSION_VIRTUAL_PATH: &str = "<extension>";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDiscoveryContext {
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub project_trusted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillContribution {
    pub name: String,
    pub description: String,
    pub body: String,
    #[serde(default, alias = "disable-model-invocation")]
    pub disable_model_invocation: bool,
    #[serde(default, alias = "disable-slash-command")]
    pub disable_slash_command: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    #[serde(
        default,
        alias = "allowed-tools",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(
        default,
        alias = "virtual-resources",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub virtual_resources: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptContribution {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeContribution {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredResources {
    #[serde(default)]
    pub skills: Vec<SkillContribution>,
    #[serde(default)]
    pub templates: Vec<PromptContribution>,
    #[serde(default)]
    pub themes: Vec<ThemeContribution>,
}

#[async_trait]
pub trait ResourceDiscoveryHook: Send + Sync {
    /// Optional provider/extension identifier stamped on contributed skills
    /// for diagnostics and provenance.
    fn provider_id(&self) -> Option<&str> {
        None
    }

    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError>;
}

/// Runs `hooks` in order over `base`, validates every contribution through
/// [`SkillBuilder`], records hook and contribution errors, filters every
/// candidate in its own `(scope, kind)` BEFORE override resolution, and
/// selects winners deterministically.
pub async fn apply_discovery_hooks(
    base: ResourceSet,
    hooks: &[Arc<dyn ResourceDiscoveryHook>],
    context: &ResourceDiscoveryContext,
    filter: &ResourceFilterSet,
) -> ResourceSet {
    let mut skill_candidates = base.skills;
    let mut template_candidates = base.templates;
    let mut theme_candidates = base.themes;
    let mut errors = base.errors;
    let mut diagnostics = base.diagnostics;
    let metadata_budget_bytes = base.metadata_budget_bytes;

    for hook in hooks {
        let provider_id = hook.provider_id().map(str::to_string);
        match hook.discover(context, filter).await {
            Ok(discovered) => {
                collect_skills(
                    discovered.skills,
                    provider_id.as_deref(),
                    &mut skill_candidates,
                    &mut errors,
                    &mut diagnostics,
                );
                collect_templates(
                    discovered.templates,
                    &mut template_candidates,
                    &mut errors,
                    &mut diagnostics,
                );
                collect_themes(
                    discovered.themes,
                    &mut theme_candidates,
                    &mut errors,
                    &mut diagnostics,
                );
            }
            Err(err) => push_diagnostic_error(
                &mut errors,
                &mut diagnostics,
                None,
                None,
                context.workspace.clone(),
                format!("resource discovery hook failed: {err}"),
            ),
        }
    }

    let skills = resolve_skill_candidates(skill_candidates, filter, &mut diagnostics);
    let templates = resolve_template_candidates(template_candidates, filter, &mut diagnostics);
    let themes = resolve_theme_candidates(theme_candidates, filter, &mut diagnostics);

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

fn extension_path() -> PathBuf {
    PathBuf::from(EXTENSION_VIRTUAL_PATH)
}

fn push_contribution_error(
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
    kind: ResourceKind,
    name: &str,
    diag_path: impl Into<PathBuf>,
    message: impl AsRef<str>,
) {
    let formatted = format!("invalid {kind} contribution `{name}`: {}", message.as_ref());
    push_parse_error(
        errors,
        diagnostics,
        kind,
        Some(name.to_string()),
        diag_path,
        formatted,
    );
}

fn collect_skills(
    contributions: Vec<SkillContribution>,
    provider_id: Option<&str>,
    skills: &mut Vec<Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for contribution in contributions {
        let name_for_err = contribution.name.clone();
        let origin = match provider_id {
            Some(id) => SkillOrigin::inline(SkillOriginScope::Extension, id).with_provider_id(id),
            None => SkillOrigin::inline(SkillOriginScope::Extension, EXTENSION_VIRTUAL_PATH),
        };
        let input = InlineSkillInput {
            name: contribution.name,
            description: contribution.description,
            body: contribution.body,
            license: contribution.license,
            compatibility: contribution.compatibility,
            metadata: contribution.metadata,
            allowed_tools: contribution.allowed_tools,
            extra: BTreeMap::new(),
            disable_model_invocation: contribution.disable_model_invocation,
            disable_slash_command: contribution.disable_slash_command,
            virtual_resources: contribution.virtual_resources,
        };
        match SkillBuilder::from_inline(input, origin) {
            Ok(built) => {
                skills.push(built.skill);
                diagnostics.extend(built.warnings);
            }
            Err(err) => push_contribution_error(
                errors,
                diagnostics,
                ResourceKind::Skill,
                &name_for_err,
                err.path,
                err.message,
            ),
        }
    }
}

fn collect_templates(
    contributions: Vec<PromptContribution>,
    templates: &mut Vec<PromptTemplate>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for contribution in contributions {
        if let Err(message) = validate_resource_token_name("prompt", &contribution.name) {
            push_contribution_error(
                errors,
                diagnostics,
                ResourceKind::Prompt,
                &contribution.name,
                EXTENSION_VIRTUAL_PATH,
                message,
            );
            continue;
        }
        templates.push(PromptTemplate {
            name: contribution.name,
            description: contribution.description,
            body: contribution.body,
            source: ResourceSource::Extension,
            path: extension_path(),
            filter_scope: None,
        });
    }
}

fn collect_themes(
    contributions: Vec<ThemeContribution>,
    themes: &mut Vec<Theme>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for contribution in contributions {
        if let Err(message) = validate_theme_name(&contribution.name) {
            push_contribution_error(
                errors,
                diagnostics,
                ResourceKind::Theme,
                &contribution.name,
                EXTENSION_VIRTUAL_PATH,
                message,
            );
            continue;
        }
        match &contribution.data {
            serde_json::Value::Object(map) if !map.is_empty() => {}
            serde_json::Value::Object(_) => {
                push_contribution_error(
                    errors,
                    diagnostics,
                    ResourceKind::Theme,
                    &contribution.name,
                    EXTENSION_VIRTUAL_PATH,
                    "theme data object must not be empty",
                );
                continue;
            }
            _ => {
                push_contribution_error(
                    errors,
                    diagnostics,
                    ResourceKind::Theme,
                    &contribution.name,
                    EXTENSION_VIRTUAL_PATH,
                    "theme data must be an object",
                );
                continue;
            }
        }
        themes.push(Theme {
            name: contribution.name,
            description: contribution.description,
            data: contribution.data,
            source: ResourceSource::Extension,
            path: extension_path(),
            filter_scope: None,
        });
    }
}
