//! Candidate-based filter-before-override resolution with scoped layered
//! precedence.

use std::collections::BTreeMap;

use crate::diagnostics::ResourceDiagnostic;
use crate::filter::{ResourceFilterSet, ResourceKind, scope_for_source};
use crate::model::Skill;
use crate::resources::{PromptTemplate, Theme};

/// Resolve skill candidates by:
/// 1. Filtering each candidate in its own `(origin.filter_scope(), Skill)`
///    before override selection so filtering out a higher-precedence skill
///    allows lower-precedence same-named skills to fall back.
/// 2. Ordering surviving candidates by `(origin.scope.precedence_tier(), order)`:
///    `Builtin < User < UserPackage < Project < ProjectPackage < Extension < Custom`.
/// 3. Selecting the highest-precedence winner per name and emitting collision
///    diagnostics carrying real provenance for overridden allowed candidates.
pub fn resolve_skill_candidates(
    candidates: Vec<Skill>,
    filter: &ResourceFilterSet,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<Skill> {
    let mut allowed: Vec<(u8, usize, Skill)> = candidates
        .into_iter()
        .enumerate()
        .filter(|(_, skill)| {
            filter.allows(
                ResourceKind::Skill,
                &skill.name,
                skill.origin.filter_scope(),
            )
        })
        .map(|(order, skill)| (skill.origin.scope.precedence_tier(), order, skill))
        .collect();

    allowed.sort_by_key(|(tier, order, _)| (*tier, *order));

    let mut winners: BTreeMap<String, Skill> = BTreeMap::new();
    for (_, _, skill) in allowed {
        let name = skill.name.clone();
        let winner_origin = skill.origin.clone();
        if let Some(previous) = winners.insert(name.clone(), skill) {
            diagnostics.push(ResourceDiagnostic::skill_collision(
                name,
                &winner_origin,
                &previous.origin,
            ));
        }
    }
    winners.into_values().collect()
}

/// Filter prompt template candidates in their own `(scope, Prompt)` before
/// resolving same-name overrides (later allowed candidate wins).
pub fn resolve_template_candidates(
    candidates: Vec<PromptTemplate>,
    filter: &ResourceFilterSet,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<PromptTemplate> {
    let mut winners: BTreeMap<String, PromptTemplate> = BTreeMap::new();
    for template in candidates {
        let scope = scope_for_source(template.source);
        if !filter.allows(ResourceKind::Prompt, &template.name, scope) {
            continue;
        }
        let name = template.name.clone();
        let winner_path = template.path.clone();
        if let Some(previous) = winners.insert(name.clone(), template) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Prompt,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
    winners.into_values().collect()
}

/// Filter theme candidates in their own `(scope, Theme)` before resolving
/// same-name overrides (later allowed candidate wins).
pub fn resolve_theme_candidates(
    candidates: Vec<Theme>,
    filter: &ResourceFilterSet,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<Theme> {
    let mut winners: BTreeMap<String, Theme> = BTreeMap::new();
    for theme in candidates {
        let scope = scope_for_source(theme.source);
        if !filter.allows(ResourceKind::Theme, &theme.name, scope) {
            continue;
        }
        let name = theme.name.clone();
        let winner_path = theme.path.clone();
        if let Some(previous) = winners.insert(name.clone(), theme) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Theme,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
    winners.into_values().collect()
}
