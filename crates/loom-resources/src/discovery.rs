//! Dynamic resource discovery hooks.
//!
//! Hooks run after base resource discovery and may contribute skills, prompt
//! templates, and themes. Contributions always carry
//! [`ResourceSource::Extension`] and a virtual `<extension>` path. Later hooks
//! override earlier hooks and base resources with the same name per kind.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;
use serde::{Deserialize, Serialize};

use crate::diagnostics::{ResourceDiagnostic, sort_diagnostics};
use crate::filter::{ResourceFilterSet, ResourceKind, ResourceScope};
use crate::resources::{
    PromptTemplate, ResourceError, ResourceSet, ResourceSource, Skill, Theme,
    push_diagnostic_error, push_parse_error, validate_resource_token_name,
    validate_skill_description, validate_skill_name, validate_theme_name,
};

/// Virtual path assigned to resources contributed by discovery hooks.
pub const EXTENSION_VIRTUAL_PATH: &str = "<extension>";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDiscoveryContext {
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub project_trusted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillContribution {
    pub name: String,
    pub description: String,
    pub body: String,
    #[serde(default)]
    pub disable_model_invocation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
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
    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError>;
}

/// Runs `hooks` in order over `base`, records hook and contribution errors,
/// merges valid contributions (later same-name entries win), and finally
/// applies `filter` with each resource's own source scope.
pub async fn apply_discovery_hooks(
    base: ResourceSet,
    hooks: &[Arc<dyn ResourceDiscoveryHook>],
    context: &ResourceDiscoveryContext,
    filter: &ResourceFilterSet,
) -> ResourceSet {
    let mut skills: BTreeMap<String, Skill> = base
        .skills
        .into_iter()
        .map(|skill| (skill.name.clone(), skill))
        .collect();
    let mut templates: BTreeMap<String, PromptTemplate> = base
        .templates
        .into_iter()
        .map(|template| (template.name.clone(), template))
        .collect();
    let mut themes: BTreeMap<String, Theme> = base
        .themes
        .into_iter()
        .map(|theme| (theme.name.clone(), theme))
        .collect();
    let mut errors = base.errors;
    let mut diagnostics = base.diagnostics;
    let metadata_budget_bytes = base.metadata_budget_bytes;

    for hook in hooks {
        match hook.discover(context, filter).await {
            Ok(discovered) => {
                merge_skills(
                    discovered.skills,
                    &mut skills,
                    &mut errors,
                    &mut diagnostics,
                );
                merge_templates(
                    discovered.templates,
                    &mut templates,
                    &mut errors,
                    &mut diagnostics,
                );
                merge_themes(
                    discovered.themes,
                    &mut themes,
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

    sort_diagnostics(&mut diagnostics);
    let mut result = ResourceSet {
        skills: skills.into_values().collect(),
        templates: templates.into_values().collect(),
        themes: themes.into_values().collect(),
        errors,
        diagnostics,
        metadata_budget_bytes,
    };
    filter.apply(&mut result, ResourceScope::All);
    result
}

fn extension_path() -> PathBuf {
    PathBuf::from(EXTENSION_VIRTUAL_PATH)
}

fn push_contribution_error(
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
    kind: ResourceKind,
    name: &str,
    message: impl AsRef<str>,
) {
    let formatted = format!("invalid {kind} contribution `{name}`: {}", message.as_ref());
    push_parse_error(
        errors,
        diagnostics,
        kind,
        Some(name.to_string()),
        EXTENSION_VIRTUAL_PATH,
        formatted,
    );
}

fn merge_skills(
    contributions: Vec<SkillContribution>,
    skills: &mut BTreeMap<String, Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for contribution in contributions {
        if let Err(message) = validate_skill_name(&contribution.name) {
            push_contribution_error(
                errors,
                diagnostics,
                ResourceKind::Skill,
                &contribution.name,
                message,
            );
            continue;
        }
        if let Err(message) = validate_skill_description(&contribution.description) {
            push_contribution_error(
                errors,
                diagnostics,
                ResourceKind::Skill,
                &contribution.name,
                message,
            );
            continue;
        }
        let name = contribution.name;
        let path = extension_path();
        if let Some(previous) = skills.insert(
            name.clone(),
            Skill {
                name: name.clone(),
                description: contribution.description,
                body: contribution.body,
                source: ResourceSource::Extension,
                path: path.clone(),
                disable_model_invocation: contribution.disable_model_invocation,
                allowed_tools: contribution.allowed_tools,
            },
        ) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Skill,
                name,
                path,
                previous.path,
            ));
        }
    }
}

fn merge_templates(
    contributions: Vec<PromptContribution>,
    templates: &mut BTreeMap<String, PromptTemplate>,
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
                message,
            );
            continue;
        }
        let name = contribution.name;
        let path = extension_path();
        if let Some(previous) = templates.insert(
            name.clone(),
            PromptTemplate {
                name: name.clone(),
                description: contribution.description,
                body: contribution.body,
                source: ResourceSource::Extension,
                path: path.clone(),
            },
        ) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Prompt,
                name,
                path,
                previous.path,
            ));
        }
    }
}

fn merge_themes(
    contributions: Vec<ThemeContribution>,
    themes: &mut BTreeMap<String, Theme>,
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
                    "theme data must be an object",
                );
                continue;
            }
        }
        let name = contribution.name;
        let path = extension_path();
        if let Some(previous) = themes.insert(
            name.clone(),
            Theme {
                name: name.clone(),
                description: contribution.description,
                data: contribution.data,
                source: ResourceSource::Extension,
                path: path.clone(),
            },
        ) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Theme,
                name,
                path,
                previous.path,
            ));
        }
    }
}
