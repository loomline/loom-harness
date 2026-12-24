//! Host-parameterized subagent discovery, `agents.json` manifests, dependency
//! confinement, precedence, and override resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::definition::{DefinitionSource, LoadedDefinition, SubagentDefinition, SubagentRegistry};
use crate::definition_parse::{DefinitionDiagnostic, ParseOptions, parse_subagent_markdown};
use crate::discovery_paths::{
    ancestor_chain, check_confined_file, entry_name_hint, expand_personal_customization_dir,
    resolve_confined_path, resolve_dependencies, resolve_manifest_ref,
    validate_manifest_no_wildcards, validate_personal_user,
};
use crate::overrides::{SubagentOverride, apply_overrides};

/// Default manifest filename scanned inside each discovery directory.
pub const DEFAULT_AGENTS_MANIFEST_FILENAME: &str = "agents.json";

/// Declarative manifest (`agents.json`) controlling entries, inheritance,
/// filtering, and repo-root personal customization directories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsManifest {
    #[serde(default)]
    pub entries: Vec<String>,
    #[serde(default)]
    pub inherits: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_only: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_customization_dir: Option<String>,
}

/// Host-supplied discovery configuration. `loom-subagent` never hardcodes
/// application directory names such as state or config folders.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub workspace_root: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
    pub workspace_relative_dirs: Vec<PathBuf>,
    pub global_dir: Option<PathBuf>,
    pub personal_user: Option<String>,
    pub trust_project: bool,
    pub manifest_filename: String,
    pub plugin_definitions: Vec<LoadedDefinition>,
    pub builtins: Vec<SubagentDefinition>,
    pub parse_options: ParseOptions,
    pub known_extension_ids: Option<BTreeSet<String>>,
    pub user_overrides: BTreeMap<String, SubagentOverride>,
    pub project_overrides: BTreeMap<String, SubagentOverride>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            workspace_root: None,
            repo_root: None,
            workspace_relative_dirs: Vec::new(),
            global_dir: None,
            personal_user: None,
            trust_project: false,
            manifest_filename: DEFAULT_AGENTS_MANIFEST_FILENAME.to_string(),
            plugin_definitions: Vec::new(),
            builtins: Vec::new(),
            parse_options: ParseOptions::default(),
            known_extension_ids: None,
            user_overrides: BTreeMap::new(),
            project_overrides: BTreeMap::new(),
        }
    }
}

/// Record of a lower-precedence definition replaced by a higher-precedence one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowedDefinition {
    pub name: String,
    pub winner_source: DefinitionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_path: Option<PathBuf>,
    pub shadowed_source: DefinitionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_path: Option<PathBuf>,
}

/// Complete output of [`discover_subagents`].
#[derive(Debug, Clone)]
pub struct DiscoveryReport {
    pub registry: SubagentRegistry,
    pub entries: Vec<LoadedDefinition>,
    pub diagnostics: Vec<DefinitionDiagnostic>,
    pub shadowed: Vec<ShadowedDefinition>,
}

/// Discover, validate, confine dependencies, resolve precedence, and apply
/// overrides for all configured subagent definition layers.
///
/// Precedence (highest wins):
/// `PersonalCustomization` > `Workspace` (closer ancestor beats farther) >
/// `Global` > `Plugin` > `BuiltIn`.
pub fn discover_subagents(config: &DiscoveryConfig) -> DiscoveryReport {
    let mut diagnostics = Vec::new();
    let mut shadowed = Vec::new();
    let mut entries_map: BTreeMap<String, LoadedDefinition> = BTreeMap::new();

    let validated_user = match config.personal_user.as_deref() {
        Some(user) => match validate_personal_user(user) {
            Ok(()) => Some(user),
            Err(msg) => {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    None,
                    Some("personal_user"),
                    msg,
                ));
                None
            }
        },
        None => None,
    };

    let confinement_repo_root = config
        .repo_root
        .as_deref()
        .or(config.workspace_root.as_deref())
        .and_then(|p| fs::canonicalize(p).ok());
    let canonical_global_dir = config
        .global_dir
        .as_deref()
        .and_then(|p| fs::canonicalize(p).ok());

    let user_disabled_names: BTreeSet<String> = config
        .user_overrides
        .iter()
        .filter(|(_, ov)| ov.enabled == Some(false))
        .map(|(name, _)| name.clone())
        .collect();

    for def in &config.builtins {
        if let Err(err) = def.validate() {
            diagnostics.push(DefinitionDiagnostic::error(
                Some(&def.name),
                None,
                None,
                err.message,
            ));
            continue;
        }
        let loaded = LoadedDefinition::from_definition(def.clone(), DefinitionSource::BuiltIn);
        insert_with_shadow(&mut entries_map, &mut shadowed, loaded);
    }

    for mut loaded in config.plugin_definitions.clone() {
        if let Err(err) = loaded.definition.validate() {
            diagnostics.push(DefinitionDiagnostic::error(
                Some(&loaded.definition.name),
                loaded.origin_path.as_deref(),
                None,
                err.message,
            ));
            continue;
        }
        let plugin_root = loaded
            .origin_path
            .as_deref()
            .and_then(Path::parent)
            .and_then(|p| fs::canonicalize(p).ok());
        if let Err(err) = resolve_dependencies(
            &mut loaded,
            plugin_root.as_deref(),
            confinement_repo_root.as_deref(),
            config.known_extension_ids.as_ref(),
        ) {
            diagnostics.push(err);
            continue;
        }
        insert_with_shadow(&mut entries_map, &mut shadowed, loaded);
    }

    if let Some(global_dir) = &config.global_dir
        && global_dir.is_dir()
    {
        let mut personal_dirs_unused = Vec::new();
        let mut global_manifest_filters = Vec::new();
        let mut visited_manifests = BTreeSet::new();
        let loaded_list = scan_directory(
            global_dir,
            DefinitionSource::Global,
            canonical_global_dir.as_deref(),
            confinement_repo_root.as_deref(),
            config,
            validated_user,
            &mut visited_manifests,
            &mut personal_dirs_unused,
            &mut global_manifest_filters,
            &mut diagnostics,
        );
        for loaded in loaded_list {
            insert_with_shadow(&mut entries_map, &mut shadowed, loaded);
        }
        apply_manifest_filters(
            &global_manifest_filters,
            &user_disabled_names,
            &mut entries_map,
            &mut diagnostics,
        );
    }

    let mut personal_dirs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut manifest_filters: Vec<(PathBuf, AgentsManifest)> = Vec::new();

    if let Some(ws_root) = &config.workspace_root {
        let ancestors = ancestor_chain(config.repo_root.as_deref(), ws_root);
        let mut visited_manifests = BTreeSet::new();
        for ancestor in ancestors {
            for rel_dir in &config.workspace_relative_dirs {
                let candidate = ancestor.join(rel_dir);
                if !candidate.exists() {
                    continue;
                }
                if !config.trust_project {
                    diagnostics.push(DefinitionDiagnostic::ignored(
                        None,
                        Some(&candidate),
                        None,
                        format!(
                            "workspace subagent directory `{}` ignored because project is untrusted",
                            candidate.display()
                        ),
                    ));
                    continue;
                }
                let loaded_list = scan_directory(
                    &candidate,
                    DefinitionSource::Workspace,
                    confinement_repo_root.as_deref(),
                    confinement_repo_root.as_deref(),
                    config,
                    validated_user,
                    &mut visited_manifests,
                    &mut personal_dirs,
                    &mut manifest_filters,
                    &mut diagnostics,
                );
                for loaded in loaded_list {
                    insert_with_shadow(&mut entries_map, &mut shadowed, loaded);
                }
            }
        }
    }

    apply_manifest_filters(
        &manifest_filters,
        &user_disabled_names,
        &mut entries_map,
        &mut diagnostics,
    );

    load_personal_customization_dirs(
        personal_dirs,
        confinement_repo_root.as_deref(),
        config,
        validated_user,
        &mut entries_map,
        &mut shadowed,
        &mut diagnostics,
    );

    if !config.trust_project {
        for (name, ov) in &config.project_overrides {
            if !entries_map.contains_key(name) && !ov.is_empty() {
                diagnostics.push(DefinitionDiagnostic::ignored(
                    Some(name),
                    None,
                    None,
                    format!(
                        "project override for subagent `{name}` ignored because project is untrusted"
                    ),
                ));
            }
        }
    }

    let mut registry = SubagentRegistry::new();
    let mut entries = Vec::with_capacity(entries_map.len());
    for (name, mut loaded) in entries_map {
        let user_ov = config.user_overrides.get(&name);
        let proj_ov = config.project_overrides.get(&name);
        diagnostics.extend(apply_overrides(
            &mut loaded,
            user_ov,
            proj_ov,
            config.trust_project,
        ));
        if let Err(err) = registry.insert_loaded(loaded.clone()) {
            diagnostics.push(DefinitionDiagnostic::error(
                Some(&name),
                loaded.origin_path.as_deref(),
                None,
                err.message,
            ));
            continue;
        }
        entries.push(loaded);
    }

    DiscoveryReport {
        registry,
        entries,
        diagnostics,
        shadowed,
    }
}

fn apply_manifest_filters(
    manifest_filters: &[(PathBuf, AgentsManifest)],
    user_disabled_names: &BTreeSet<String>,
    entries_map: &mut BTreeMap<String, LoadedDefinition>,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) {
    for (manifest_path, manifest) in manifest_filters {
        for name in &manifest.exclude {
            if entries_map.remove(name).is_some() {
                diagnostics.push(DefinitionDiagnostic::ignored(
                    Some(name),
                    Some(manifest_path),
                    Some("exclude"),
                    format!("subagent `{name}` excluded by manifest"),
                ));
            }
        }
        if let Some(include_only) = &manifest.include_only {
            let allowed: BTreeSet<&str> = include_only.iter().map(String::as_str).collect();
            for name in &allowed {
                if user_disabled_names.contains(*name) {
                    diagnostics.push(DefinitionDiagnostic::warning(
                        Some(name),
                        Some(manifest_path),
                        Some("include_only"),
                        format!(
                            "manifest include_only cannot re-enable subagent `{name}` disabled by user override"
                        ),
                    ));
                }
            }
            let removed: Vec<String> = entries_map
                .keys()
                .filter(|name| !allowed.contains(name.as_str()))
                .cloned()
                .collect();
            for name in removed {
                entries_map.remove(&name);
                diagnostics.push(DefinitionDiagnostic::ignored(
                    Some(&name),
                    Some(manifest_path),
                    Some("include_only"),
                    format!("subagent `{name}` omitted by manifest include_only"),
                ));
            }
        }
        for entry in &manifest.entries {
            if let Some(stem) = entry_name_hint(entry)
                && user_disabled_names.contains(&stem)
            {
                diagnostics.push(DefinitionDiagnostic::warning(
                    Some(&stem),
                    Some(manifest_path),
                    Some("entries"),
                    format!(
                        "manifest entry cannot re-enable subagent `{stem}` disabled by user override"
                    ),
                ));
            }
        }
    }
}

fn load_personal_customization_dirs(
    personal_dirs: Vec<(PathBuf, PathBuf)>,
    confinement_repo_root: Option<&Path>,
    config: &DiscoveryConfig,
    validated_user: Option<&str>,
    entries_map: &mut BTreeMap<String, LoadedDefinition>,
    shadowed: &mut Vec<ShadowedDefinition>,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) {
    for (manifest_path, personal_dir) in personal_dirs {
        if !config.trust_project {
            diagnostics.push(DefinitionDiagnostic::ignored(
                None,
                Some(&personal_dir),
                Some("personal_customization_dir"),
                format!(
                    "personal customization directory `{}` ignored because project is untrusted",
                    personal_dir.display()
                ),
            ));
            continue;
        }
        let Some(repo_canon) = confinement_repo_root else {
            diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(&manifest_path),
                Some("personal_customization_dir"),
                "personal_customization_dir requires repo_root or workspace_root",
            ));
            continue;
        };
        if !personal_dir.exists() {
            continue;
        }
        match fs::canonicalize(&personal_dir) {
            Ok(canon) if canon.starts_with(repo_canon) => {
                let mut unused_personal = Vec::new();
                let mut unused_filters = Vec::new();
                let mut visited = BTreeSet::new();
                let loaded_list = scan_directory(
                    &canon,
                    DefinitionSource::PersonalCustomization,
                    Some(repo_canon),
                    Some(repo_canon),
                    config,
                    validated_user,
                    &mut visited,
                    &mut unused_personal,
                    &mut unused_filters,
                    diagnostics,
                );
                for loaded in loaded_list {
                    insert_with_shadow(entries_map, shadowed, loaded);
                }
            }
            _ => {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    Some(&manifest_path),
                    Some("personal_customization_dir"),
                    format!(
                        "personal_customization_dir `{}` escapes repository root",
                        personal_dir.display()
                    ),
                ));
            }
        }
    }
}

fn insert_with_shadow(
    map: &mut BTreeMap<String, LoadedDefinition>,
    shadowed: &mut Vec<ShadowedDefinition>,
    loaded: LoadedDefinition,
) {
    let name = loaded.definition.name.clone();
    if let Some(prev) = map.insert(name.clone(), loaded) {
        let winner = map.get(&name).expect("just inserted");
        if prev.origin_path.is_some() && prev.origin_path == winner.origin_path {
            return;
        }
        shadowed.push(ShadowedDefinition {
            name,
            winner_source: winner.source.clone(),
            winner_path: winner.origin_path.clone(),
            shadowed_source: prev.source,
            shadowed_path: prev.origin_path,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_directory(
    dir: &Path,
    source: DefinitionSource,
    confinement_root: Option<&Path>,
    repo_root: Option<&Path>,
    config: &DiscoveryConfig,
    validated_user: Option<&str>,
    visited_manifests: &mut BTreeSet<PathBuf>,
    personal_dirs: &mut Vec<(PathBuf, PathBuf)>,
    manifest_filters: &mut Vec<(PathBuf, AgentsManifest)>,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) -> Vec<LoadedDefinition> {
    let mut results = Vec::new();
    let mut manifest_stack = Vec::new();
    let mut manifest_loaded_paths = BTreeSet::new();

    let manifest_path = dir.join(&config.manifest_filename);
    if manifest_path.exists() {
        let from_manifest = load_manifest_recursive(
            &manifest_path,
            source.clone(),
            confinement_root,
            repo_root,
            config,
            validated_user,
            visited_manifests,
            &mut manifest_stack,
            personal_dirs,
            manifest_filters,
            diagnostics,
        );
        for item in &from_manifest {
            if let Some(path) = &item.origin_path {
                manifest_loaded_paths.insert(path.clone());
            }
        }
        results.extend(from_manifest);
    }

    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(dir),
                None,
                format!("failed to read directory `{}`: {err}", dir.display()),
            ));
            return results;
        }
    };
    let mut children: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    children.sort();

    for child in children {
        let Some(file_name) = child.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name == config.manifest_filename {
            continue;
        }
        let meta = match fs::symlink_metadata(&child) {
            Ok(m) => m,
            Err(err) => {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    Some(&child),
                    None,
                    format!("failed to inspect `{}`: {err}", child.display()),
                ));
                continue;
            }
        };
        if meta.is_dir() || (meta.file_type().is_symlink() && child.is_dir()) {
            let agent_file = child.join("agent.md");
            if agent_file.exists()
                && !fs::canonicalize(&agent_file)
                    .ok()
                    .is_some_and(|canon| manifest_loaded_paths.contains(&canon))
                && let Some(loaded) = load_definition_file(
                    &agent_file,
                    Some(file_name),
                    source.clone(),
                    confinement_root,
                    repo_root,
                    config,
                    diagnostics,
                )
            {
                results.push(loaded);
            }
        } else if (meta.is_file() || meta.file_type().is_symlink())
            && child
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && !fs::canonicalize(&child)
                .ok()
                .is_some_and(|canon| manifest_loaded_paths.contains(&canon))
        {
            let stem = child.file_stem().and_then(|s| s.to_str());
            if let Some(loaded) = load_definition_file(
                &child,
                stem,
                source.clone(),
                confinement_root,
                repo_root,
                config,
                diagnostics,
            ) {
                results.push(loaded);
            }
        }
    }

    results
}

#[allow(clippy::too_many_arguments)]
fn load_manifest_recursive(
    manifest_path: &Path,
    source: DefinitionSource,
    confinement_root: Option<&Path>,
    repo_root: Option<&Path>,
    config: &DiscoveryConfig,
    validated_user: Option<&str>,
    visited_manifests: &mut BTreeSet<PathBuf>,
    manifest_stack: &mut Vec<PathBuf>,
    personal_dirs: &mut Vec<(PathBuf, PathBuf)>,
    manifest_filters: &mut Vec<(PathBuf, AgentsManifest)>,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) -> Vec<LoadedDefinition> {
    let mut results = Vec::new();
    let canon_manifest = match check_confined_file(manifest_path, confinement_root) {
        Ok(p) => p,
        Err(msg) => {
            diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(manifest_path),
                None,
                msg,
            ));
            return results;
        }
    };
    if manifest_stack.contains(&canon_manifest) {
        diagnostics.push(DefinitionDiagnostic::error(
            None,
            Some(&canon_manifest),
            Some("inherits"),
            format!(
                "manifest inheritance cycle detected involving `{}`",
                canon_manifest.display()
            ),
        ));
        return results;
    }
    if !visited_manifests.insert(canon_manifest.clone()) {
        return results;
    }
    manifest_stack.push(canon_manifest.clone());

    let raw = match fs::read_to_string(&canon_manifest) {
        Ok(text) => text,
        Err(err) => {
            diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(&canon_manifest),
                None,
                format!("failed to read manifest: {err}"),
            ));
            manifest_stack.pop();
            return results;
        }
    };
    let manifest: AgentsManifest = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(&canon_manifest),
                None,
                format!("invalid manifest JSON: {err}"),
            ));
            manifest_stack.pop();
            return results;
        }
    };

    if !validate_manifest_no_wildcards(&manifest, &canon_manifest, diagnostics) {
        manifest_stack.pop();
        return results;
    }

    let base_dir = canon_manifest.parent().unwrap_or(Path::new("."));

    for inherit_ref in &manifest.inherits {
        let Some(resolved) = resolve_manifest_ref(
            inherit_ref,
            base_dir,
            confinement_root,
            repo_root,
            &source,
            &config.manifest_filename,
        ) else {
            diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(&canon_manifest),
                Some("inherits"),
                format!("manifest inherits path `{inherit_ref}` is invalid or escapes root"),
            ));
            continue;
        };
        results.extend(load_manifest_recursive(
            &resolved,
            source.clone(),
            confinement_root,
            repo_root,
            config,
            validated_user,
            visited_manifests,
            manifest_stack,
            personal_dirs,
            manifest_filters,
            diagnostics,
        ));
    }

    for entry_ref in &manifest.entries {
        let resolved = match resolve_confined_path(
            entry_ref,
            base_dir,
            confinement_root,
            repo_root,
            &source,
        ) {
            Ok(p) => p,
            Err(msg) => {
                diagnostics.push(DefinitionDiagnostic::error(
                    None,
                    Some(&canon_manifest),
                    Some("entries"),
                    format!("manifest entry `{entry_ref}` rejected: {msg}"),
                ));
                continue;
            }
        };
        let hint = entry_name_hint(entry_ref);
        if let Some(loaded) = load_definition_file(
            &resolved,
            hint.as_deref(),
            source.clone(),
            confinement_root,
            repo_root,
            config,
            diagnostics,
        ) {
            results.push(loaded);
        }
    }

    if let Some(raw_personal_dir) = &manifest.personal_customization_dir {
        match expand_personal_customization_dir(raw_personal_dir, validated_user, repo_root) {
            Ok(path) => personal_dirs.push((canon_manifest.clone(), path)),
            Err(msg) => diagnostics.push(DefinitionDiagnostic::error(
                None,
                Some(&canon_manifest),
                Some("personal_customization_dir"),
                msg,
            )),
        }
    }

    manifest_filters.push((canon_manifest, manifest));
    manifest_stack.pop();
    results
}

fn load_definition_file(
    path: &Path,
    fallback_name: Option<&str>,
    source: DefinitionSource,
    confinement_root: Option<&Path>,
    repo_root: Option<&Path>,
    config: &DiscoveryConfig,
    diagnostics: &mut Vec<DefinitionDiagnostic>,
) -> Option<LoadedDefinition> {
    let canon = match check_confined_file(path, confinement_root) {
        Ok(p) => p,
        Err(msg) => {
            diagnostics.push(DefinitionDiagnostic::error(
                fallback_name,
                Some(path),
                None,
                msg,
            ));
            return None;
        }
    };
    let text = match fs::read_to_string(&canon) {
        Ok(text) => text,
        Err(err) => {
            diagnostics.push(DefinitionDiagnostic::error(
                fallback_name,
                Some(&canon),
                None,
                format!("failed to read subagent file: {err}"),
            ));
            return None;
        }
    };
    let parsed = parse_subagent_markdown(&text, Some(&canon), fallback_name, &config.parse_options);
    diagnostics.extend(parsed.diagnostics);
    let def = parsed.definition?;
    let mut loaded = LoadedDefinition {
        definition: def,
        source,
        origin_path: Some(canon),
        overridden_fields: Vec::new(),
        token_estimate: parsed.token_estimate,
        resolved_rules: Vec::new(),
        disabled_by_user: false,
    };
    if let Err(err) = resolve_dependencies(
        &mut loaded,
        confinement_root,
        repo_root,
        config.known_extension_ids.as_ref(),
    ) {
        diagnostics.push(err);
        return None;
    }
    Some(loaded)
}
