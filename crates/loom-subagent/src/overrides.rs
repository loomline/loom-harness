//! User and project overrides for discovered [`LoadedDefinition`] entries.

use serde::{Deserialize, Serialize};

use crate::definition::LoadedDefinition;
use crate::definition_parse::DefinitionDiagnostic;

/// Overlay preferences that customize a definition without editing built-in,
/// plugin, or workspace definition files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(
        default,
        alias = "thoughtLevel",
        skip_serializing_if = "Option::is_none"
    )]
    pub thought_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
}

impl SubagentOverride {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.model.is_none()
            && self.thought_level.is_none()
            && self.background.is_none()
    }
}

/// Apply user and optional project overrides to a [`LoadedDefinition`].
///
/// Enforces monotonic user disable: if the user layer sets `enabled = false`,
/// project overrides cannot re-enable the definition and a warning diagnostic
/// is emitted. Untrusted project overrides emit an `Ignored` diagnostic.
pub fn apply_overrides(
    loaded: &mut LoadedDefinition,
    user_override: Option<&SubagentOverride>,
    project_override: Option<&SubagentOverride>,
    trust_project: bool,
) -> Vec<DefinitionDiagnostic> {
    let mut diagnostics = Vec::new();
    let name = loaded.definition.name.clone();
    let origin = loaded.origin_path.as_deref();
    let mut ctx = OverrideContext {
        overridden_fields: &mut loaded.overridden_fields,
        name: &name,
        origin,
        diagnostics: &mut diagnostics,
    };

    if let Some(ov) = user_override {
        if let Some(enabled) = ov.enabled {
            loaded.definition.enabled = enabled;
            loaded.disabled_by_user = !enabled;
            record_overridden(ctx.overridden_fields, "enabled");
        }
        if let Some(model) = &ov.model {
            ctx.apply_non_empty_string(&mut loaded.definition.model, "model", model, "user");
        }
        if let Some(thought_level) = &ov.thought_level {
            ctx.apply_non_empty_string(
                &mut loaded.definition.thought_level,
                "thought_level",
                thought_level,
                "user",
            );
        }
        if let Some(background) = ov.background {
            loaded.definition.background = Some(background);
            record_overridden(ctx.overridden_fields, "background");
        }
    }

    if let Some(ov) = project_override {
        if !trust_project {
            if !ov.is_empty() {
                ctx.diagnostics.push(DefinitionDiagnostic::ignored(
                    Some(&name),
                    origin,
                    None,
                    format!(
                        "project override for subagent `{name}` ignored because project is untrusted"
                    ),
                ));
            }
            return diagnostics;
        }
        if let Some(enabled) = ov.enabled {
            if enabled && loaded.disabled_by_user {
                ctx.diagnostics.push(DefinitionDiagnostic::warning(
                    Some(&name),
                    origin,
                    Some("enabled"),
                    format!(
                        "project override cannot re-enable subagent `{name}` disabled by user override"
                    ),
                ));
            } else {
                loaded.definition.enabled = enabled;
                record_overridden(ctx.overridden_fields, "enabled");
            }
        }
        if let Some(model) = &ov.model {
            ctx.apply_non_empty_string(&mut loaded.definition.model, "model", model, "project");
        }
        if let Some(thought_level) = &ov.thought_level {
            ctx.apply_non_empty_string(
                &mut loaded.definition.thought_level,
                "thought_level",
                thought_level,
                "project",
            );
        }
        if let Some(background) = ov.background {
            loaded.definition.background = Some(background);
            record_overridden(ctx.overridden_fields, "background");
        }
    }

    diagnostics
}

struct OverrideContext<'a> {
    overridden_fields: &'a mut Vec<String>,
    name: &'a str,
    origin: Option<&'a std::path::Path>,
    diagnostics: &'a mut Vec<DefinitionDiagnostic>,
}

impl OverrideContext<'_> {
    fn apply_non_empty_string(
        &mut self,
        target: &mut Option<String>,
        field: &str,
        value: &str,
        layer: &str,
    ) {
        if value.trim().is_empty() {
            self.diagnostics.push(DefinitionDiagnostic::error(
                Some(self.name),
                self.origin,
                Some(field),
                format!(
                    "{layer} override for subagent `{}` field `{field}` must not be empty",
                    self.name
                ),
            ));
            return;
        }
        *target = Some(value.to_string());
        record_overridden(self.overridden_fields, field);
    }
}

fn record_overridden(fields: &mut Vec<String>, field: &str) {
    if !fields.iter().any(|existing| existing == field) {
        fields.push(field.to_string());
    }
}
