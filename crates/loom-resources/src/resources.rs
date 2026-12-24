use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use loom_layout::WorkspaceLayout;
use serde::{Deserialize, Serialize};

use crate::builder::{DiskSkillNameRule, SkillBuilder};
use crate::diagnostics::{ResourceDiagnostic, sort_diagnostics};
use crate::filter::{ResourceFilterSet, ResourceKind, ResourceScope};
use crate::frontmatter::parse_markdown;
pub use crate::model::{ResourceSource, Skill, SkillOrigin, SkillOriginScope};
pub use crate::options::{
    DEFAULT_SKILLS_METADATA_MAX_BYTES, ResourceLoadOptions, SkillDirSpec, SkillsMetadataRender,
};
use crate::resolve::{
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
};
use crate::snapshot::ResourceLoadRequest;
pub(crate) use crate::validate::{
    parse_theme_content, validate_resource_token_name, validate_theme_name,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTemplate {
    pub name: String,
    pub description: Option<String>,
    pub body: String,
    pub source: ResourceSource,
    pub path: PathBuf,
    pub filter_scope: Option<ResourceScope>,
}

impl PromptTemplate {
    /// Effective filter scope used by [`crate::ResourceFilterSet`], falling
    /// back to [`crate::scope_for_source`] when no explicit scope was stamped.
    pub fn effective_filter_scope(&self) -> ResourceScope {
        self.filter_scope
            .unwrap_or_else(|| crate::filter::scope_for_source(self.source))
    }
    /// Replace `{{key}}` occurrences using `values`; placeholders without a
    /// matching key are left untouched so callers can layer rendering.
    pub fn render(&self, values: &BTreeMap<String, String>) -> String {
        let mut out = String::with_capacity(self.body.len());
        let mut rest = self.body.as_str();
        while let Some(start) = rest.find("{{") {
            out.push_str(&rest[..start]);
            let after_open = &rest[start + 2..];
            if let Some(end) = after_open.find("}}") {
                let key = &after_open[..end];
                match values.get(key) {
                    Some(value) => out.push_str(value),
                    None => out.push_str(&rest[start..start + 2 + end + 2]),
                }
                rest = &after_open[end + 2..];
            } else {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
        out.push_str(rest);
        out
    }

    /// Replace positional placeholders from a whitespace-separated argument
    /// string: `$1`..`$9` and `${N}` for any positive `N` expand to the
    /// positional (empty when missing) and `${N:-default}` falls back to
    /// `default` when the position is absent or empty. A bare placeholder is a
    /// single digit, so `$10` expands `$1` followed by the literal `0`. Other
    /// `$` text is left untouched.
    pub fn render_args(&self, args: &str) -> String {
        let positionals: Vec<&str> = args.split_whitespace().collect();
        let mut out = String::with_capacity(self.body.len());
        let mut rest = self.body.as_str();
        while let Some(dollar) = rest.find('$') {
            out.push_str(&rest[..dollar]);
            let after = &rest[dollar + 1..];
            if let Some(braced) = after.strip_prefix('{') {
                if let Some(close) = braced.find('}') {
                    let inner = &braced[..close];
                    if let Some(value) = braced_arg(inner, &positionals) {
                        out.push_str(&value);
                        rest = &braced[close + 1..];
                        continue;
                    }
                }
                out.push('$');
                rest = after;
                continue;
            }
            match after.as_bytes().first().copied() {
                Some(byte @ b'1'..=b'9') => {
                    let index = usize::from(byte - b'0');
                    if let Some(arg) = positionals.get(index - 1) {
                        out.push_str(arg);
                    }
                    rest = &after[1..];
                }
                _ => {
                    out.push('$');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }
}

fn braced_arg(inner: &str, positionals: &[&str]) -> Option<String> {
    let (index_part, default) = match inner.split_once(":-") {
        Some((index_part, default)) => (index_part, Some(default)),
        None => (inner, None),
    };
    if index_part.is_empty() || !index_part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // `usize` parsing bounds the accepted digit length; zero is not a valid
    // positional and stays literal.
    let index: usize = index_part.parse().ok()?;
    if index == 0 {
        return None;
    }
    let value = positionals.get(index - 1).copied().unwrap_or("");
    if value.is_empty() {
        Some(default.unwrap_or("").to_string())
    } else {
        Some(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceError {
    pub path: PathBuf,
    pub message: String,
}

/// Free-form UI theme contributed by user config, trusted project config, a
/// package, or an extension discovery hook. `data` holds the parsed JSON/TOML
/// object; frontends decide how to interpret its fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Theme {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub data: serde_json::Value,
    pub source: ResourceSource,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_scope: Option<ResourceScope>,
}

impl Theme {
    /// Effective filter scope used by [`crate::ResourceFilterSet`], falling
    /// back to [`crate::scope_for_source`] when no explicit scope was stamped.
    pub fn effective_filter_scope(&self) -> ResourceScope {
        self.filter_scope
            .unwrap_or_else(|| crate::filter::scope_for_source(self.source))
    }
}

impl ResourceError {
    pub fn new(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for ResourceError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSet {
    pub skills: Vec<Skill>,
    pub templates: Vec<PromptTemplate>,
    pub themes: Vec<Theme>,
    pub errors: Vec<ResourceError>,
    pub diagnostics: Vec<ResourceDiagnostic>,
    pub metadata_budget_bytes: Option<usize>,
}

impl Default for ResourceSet {
    fn default() -> Self {
        Self {
            skills: Vec::new(),
            templates: Vec::new(),
            themes: Vec::new(),
            errors: Vec::new(),
            diagnostics: Vec::new(),
            metadata_budget_bytes: Some(DEFAULT_SKILLS_METADATA_MAX_BYTES),
        }
    }
}

impl ResourceSet {
    pub fn skill(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    pub fn template(&self, name: &str) -> Option<&PromptTemplate> {
        self.templates.iter().find(|template| template.name == name)
    }

    pub fn theme(&self, name: &str) -> Option<&Theme> {
        self.themes.iter().find(|theme| theme.name == name)
    }

    /// True when at least one loaded skill allows model invocation.
    pub fn has_model_invocable_skills(&self) -> bool {
        self.skills
            .iter()
            .any(|skill| !skill.disable_model_invocation)
    }

    /// Render model-invocable skill metadata entries within an optional hard
    /// byte budget using fair two-phase degradation (`full -> name-only -> omitted`).
    pub fn render_skills_metadata(&self, max_bytes: Option<usize>) -> SkillsMetadataRender {
        crate::index::render_skills_metadata(&self.skills, max_bytes)
    }

    /// Render model-invocable skill metadata entries using this set's
    /// configured [`Self::metadata_budget_bytes`].
    pub fn render_skills_metadata_default(&self) -> SkillsMetadataRender {
        self.render_skills_metadata(self.metadata_budget_bytes)
    }

    /// Deterministic skill metadata lines for prompt injection, including each
    /// skill directory and guidance for resolving relative paths, capped at
    /// [`Self::metadata_budget_bytes`].
    pub fn skills_metadata_body(&self) -> Option<String> {
        self.render_skills_metadata_default().body
    }

    /// Like [`Self::skills_metadata_body`], with an explicit byte budget
    /// (`None` disables truncation).
    pub fn skills_metadata_body_with_budget(&self, max_bytes: Option<usize>) -> Option<String> {
        self.render_skills_metadata(max_bytes).body
    }

    /// True when no skills, templates, or themes loaded; discovery errors and
    /// diagnostics do not count as resources.
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.templates.is_empty() && self.themes.is_empty()
    }

    /// Clear all loaded entries of `kind`, strip all diagnostics for `kind`,
    /// and remove any [`ResourceError`] entries whose `(path, message)` matched
    /// a stripped diagnostic so callers synthesizing diagnostics from remaining
    /// errors never resurrect stripped entries.
    pub fn strip_kind(&mut self, kind: ResourceKind) {
        match kind {
            ResourceKind::Skill => self.skills.clear(),
            ResourceKind::Prompt => self.templates.clear(),
            ResourceKind::Theme => self.themes.clear(),
        }
        let mut stripped_errors: HashSet<(PathBuf, String)> = HashSet::new();
        self.diagnostics.retain(|diag| {
            if diag.kind == Some(kind) {
                stripped_errors.insert((diag.path.clone(), diag.message.clone()));
                false
            } else {
                true
            }
        });
        if !stripped_errors.is_empty() {
            self.errors
                .retain(|err| !stripped_errors.contains(&(err.path.clone(), err.message.clone())));
        }
    }

    /// Clear loaded skills, strip all [`ResourceKind::Skill`] diagnostics, and
    /// remove matching [`ResourceError`] entries.
    pub fn strip_skills(&mut self) {
        self.strip_kind(ResourceKind::Skill);
    }

    /// Clear loaded prompt templates, strip all [`ResourceKind::Prompt`]
    /// diagnostics, and remove matching [`ResourceError`] entries.
    pub fn strip_prompts(&mut self) {
        self.strip_kind(ResourceKind::Prompt);
    }

    /// Clear loaded themes, strip all [`ResourceKind::Theme`] diagnostics, and
    /// remove matching [`ResourceError`] entries.
    pub fn strip_themes(&mut self) {
        self.strip_kind(ResourceKind::Theme);
    }
}

pub(crate) fn push_parse_error(
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
    kind: ResourceKind,
    name: Option<String>,
    path: impl Into<PathBuf>,
    message: impl Into<String>,
) {
    let path = path.into();
    let message = message.into();
    errors.push(ResourceError::new(path.clone(), message.clone()));
    diagnostics.push(ResourceDiagnostic::parse_error(kind, name, path, message));
}

pub(crate) fn push_diagnostic_error(
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
    kind: Option<ResourceKind>,
    name: Option<String>,
    path: impl Into<PathBuf>,
    message: impl Into<String>,
) {
    let path = path.into();
    let message = message.into();
    errors.push(ResourceError::new(path.clone(), message.clone()));
    diagnostics.push(ResourceDiagnostic::error(kind, name, path, message));
}

/// Injectable source of base resources for embedded hosts.
///
/// Hosts such as `loom-coding-agent` read resources through this trait so a
/// secondary application can supply its own skill, template, and theme set
/// while package bundles, extension contributions, discovery hooks, and config
/// filters continue to layer on top.
pub trait ResourceLoader: Send + Sync {
    fn load(&self, layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet;

    /// Load resources applying `filters` to every candidate in its own
    /// `(scope, kind)` BEFORE precedence override resolution.
    fn load_with_filters(
        &self,
        layout: &WorkspaceLayout,
        project_trusted: bool,
        filters: &ResourceFilterSet,
    ) -> ResourceSet {
        let mut set = self.load(layout, project_trusted);
        if !filters.is_empty() {
            filters.apply(&mut set, ResourceScope::All);
        }
        set
    }

    /// Load resources with `filters` and an explicit toggle controlling
    /// whether skill discovery runs.
    fn load_with_filters_and_skills(
        &self,
        layout: &WorkspaceLayout,
        project_trusted: bool,
        filters: &ResourceFilterSet,
        load_skills: bool,
    ) -> ResourceSet {
        let mut set = self.load_with_filters(layout, project_trusted, filters);
        if !load_skills {
            set.strip_skills();
        }
        set
    }

    /// Fallible resource load entry point receiving an explicit
    /// [`ResourceLoadRequest`].
    fn load_request(&self, request: &ResourceLoadRequest<'_>) -> Result<ResourceSet, LoomError> {
        let mut set = self.load_with_filters_and_skills(
            request.layout,
            request.project_trusted,
            request.filters,
            request.load_skills,
        );
        if !request.load_prompts {
            set.strip_prompts();
        }
        if !request.load_themes {
            set.strip_themes();
        }
        Ok(set)
    }
}

/// Default loader backed by filesystem discovery in
/// [`load_resources_with_options`].
#[derive(Debug, Clone, Default)]
pub struct DefaultResourceLoader {
    options: ResourceLoadOptions,
}

impl DefaultResourceLoader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_options(options: ResourceLoadOptions) -> Self {
        Self { options }
    }

    pub fn options(&self) -> &ResourceLoadOptions {
        &self.options
    }
}

impl ResourceLoader for DefaultResourceLoader {
    fn load(&self, layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet {
        load_resources_with_options(layout, project_trusted, &self.options)
    }

    fn load_with_filters(
        &self,
        layout: &WorkspaceLayout,
        project_trusted: bool,
        filters: &ResourceFilterSet,
    ) -> ResourceSet {
        self.load_with_filters_and_skills(layout, project_trusted, filters, true)
    }

    fn load_with_filters_and_skills(
        &self,
        layout: &WorkspaceLayout,
        project_trusted: bool,
        filters: &ResourceFilterSet,
        load_skills: bool,
    ) -> ResourceSet {
        if filters.is_empty() && (load_skills || !self.options.load_skills) {
            return load_resources_with_options(layout, project_trusted, &self.options);
        }
        let mut effective = self.options.clone();
        effective.load_skills = effective.load_skills && load_skills;
        if !filters.is_empty() {
            effective.filters = if effective.filters.is_empty() {
                filters.clone()
            } else {
                effective.filters.extended_with(filters)
            };
        }
        load_resources_with_options(layout, project_trusted, &effective)
    }

    fn load_request(&self, request: &ResourceLoadRequest<'_>) -> Result<ResourceSet, LoomError> {
        let mut effective = self.options.clone();
        effective.load_skills = effective.load_skills && request.load_skills;
        effective.load_prompts = effective.load_prompts && request.load_prompts;
        effective.load_themes = effective.load_themes && request.load_themes;
        if !request.filters.is_empty() {
            effective.filters = if effective.filters.is_empty() {
                request.filters.clone()
            } else {
                effective.filters.extended_with(request.filters)
            };
        }
        Ok(load_resources_with_options(
            request.layout,
            request.project_trusted,
            &effective,
        ))
    }
}

/// Discover user resources from the layout's config directory and, when
/// trusted, project resources from the layout's state directory. User
/// resources load first, then project resources overwrite same-named entries;
/// all lists are emitted sorted by name so callers see deterministic output
/// regardless of load order.
pub fn load_resources(layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet {
    load_resources_with_options(layout, project_trusted, &ResourceLoadOptions::default())
}

/// Discover resources with explicit composable options (optional
/// `.agents/skills` roots, extra skill directories, trust gating, canonical
/// root deduplication, filter-before-override, and deterministic diagnostics).
///
/// Skill precedence (low to high):
/// 1. builtin extra skill dirs
/// 2. user `.agents/skills` (when enabled and configured)
/// 3. user layout skills (`<config_dir>/skills`)
/// 4. user extra skill dirs (untrusted-ok)
/// 5. user package extra skill dirs
/// 6. project `.agents/skills` (when enabled and trusted)
/// 7. project layout skills (`<state_dir>/skills`, when trusted)
/// 8. project extra skill dirs (when trusted)
/// 9. project package extra skill dirs (when trusted)
/// 10. extension / custom extra skill dirs
pub fn load_resources_with_options(
    layout: &WorkspaceLayout,
    project_trusted: bool,
    options: &ResourceLoadOptions,
) -> ResourceSet {
    let mut skill_candidates = Vec::new();
    let mut template_candidates = Vec::new();
    let mut theme_candidates = Vec::new();
    let mut errors = Vec::new();
    let mut diagnostics = Vec::new();

    if options.load_skills {
        let mut skill_roots: Vec<SkillDirSpec> = Vec::new();
        // 1. Builtin extra dirs
        for spec in &options.extra_skill_dirs {
            if spec.origin_scope == SkillOriginScope::Builtin {
                skill_roots.push(spec.clone());
            }
        }
        // 2. User tier: ~/.agents/skills < <config_dir>/skills < user extra dirs
        if options.include_agents_skills
            && let Some(dir) = &options.user_agents_skills_dir
        {
            skill_roots.push(SkillDirSpec::new(dir.clone(), ResourceSource::User, false));
        }
        if let Some(dir) = layout.user_skills_dir() {
            skill_roots.push(SkillDirSpec::new(dir, ResourceSource::User, false));
        }
        for spec in &options.extra_skill_dirs {
            if spec.origin_scope == SkillOriginScope::User && !spec.requires_trust {
                skill_roots.push(spec.clone());
            }
        }
        // 3. UserPackage extra dirs
        for spec in &options.extra_skill_dirs {
            if spec.origin_scope == SkillOriginScope::UserPackage {
                skill_roots.push(spec.clone());
            }
        }
        // 4. Project tier: .agents/skills < <state_dir>/skills < project extra dirs
        if options.include_agents_skills {
            skill_roots.push(SkillDirSpec::new(
                layout.workspace_root().join(".agents").join("skills"),
                ResourceSource::Project,
                true,
            ));
        }
        skill_roots.push(SkillDirSpec::new(
            layout.skills_dir(),
            ResourceSource::Project,
            true,
        ));
        for spec in &options.extra_skill_dirs {
            if spec.origin_scope == SkillOriginScope::Project
                || (spec.origin_scope == SkillOriginScope::User && spec.requires_trust)
            {
                skill_roots.push(spec.clone());
            }
        }
        // 5. ProjectPackage extra dirs
        for spec in &options.extra_skill_dirs {
            if spec.origin_scope == SkillOriginScope::ProjectPackage {
                skill_roots.push(spec.clone());
            }
        }
        // 6. Extension / Custom extra dirs
        for spec in &options.extra_skill_dirs {
            if matches!(
                spec.origin_scope,
                SkillOriginScope::Extension | SkillOriginScope::Custom
            ) {
                skill_roots.push(spec.clone());
            }
        }

        // Trust-gate BEFORE canonicalization and dedup so an untrusted project
        // root sharing a path with a user root never suppresses the user root.
        let mut trusted_roots = Vec::with_capacity(skill_roots.len());
        for spec in skill_roots {
            if spec.requires_trust && !project_trusted {
                if fs::symlink_metadata(&spec.path).is_ok() {
                    diagnostics.push(ResourceDiagnostic::untrusted_skipped(
                        &spec.path,
                        format!("skipped untrusted skill directory {}", spec.path.display()),
                    ));
                }
                continue;
            }
            trusted_roots.push(spec);
        }

        // Reject symlinked roots before loading and deduplicate canonical roots
        // keeping the highest-precedence spec (iterate highest -> lowest, then
        // reverse back to ascending load order).
        enum ResolvedRoot {
            Directory {
                canonical_path: PathBuf,
                origin_scope: SkillOriginScope,
            },
            Symlink {
                path: PathBuf,
            },
            Error {
                path: PathBuf,
                message: String,
            },
        }

        let mut seen_canonical_roots: HashSet<PathBuf> = HashSet::new();
        let mut seen_rejected_paths: HashSet<PathBuf> = HashSet::new();
        let mut resolved_roots: Vec<ResolvedRoot> = Vec::with_capacity(trusted_roots.len());
        for spec in trusted_roots.into_iter().rev() {
            match fs::symlink_metadata(&spec.path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    if seen_rejected_paths.insert(spec.path.clone()) {
                        resolved_roots.push(ResolvedRoot::Symlink { path: spec.path });
                    }
                }
                Ok(_) => match fs::canonicalize(&spec.path) {
                    Ok(canonical) => {
                        if seen_canonical_roots.insert(canonical.clone()) {
                            resolved_roots.push(ResolvedRoot::Directory {
                                canonical_path: canonical,
                                origin_scope: spec.origin_scope,
                            });
                        }
                    }
                    Err(err) => {
                        if seen_rejected_paths.insert(spec.path.clone()) {
                            resolved_roots.push(ResolvedRoot::Error {
                                path: spec.path,
                                message: format!("failed to resolve directory: {err}"),
                            });
                        }
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    if seen_rejected_paths.insert(spec.path.clone()) {
                        resolved_roots.push(ResolvedRoot::Error {
                            path: spec.path,
                            message: format!("failed to read metadata: {err}"),
                        });
                    }
                }
            }
        }
        resolved_roots.reverse();

        for root in resolved_roots {
            match root {
                ResolvedRoot::Directory {
                    canonical_path,
                    origin_scope,
                } => load_skills(
                    &canonical_path,
                    origin_scope,
                    &mut skill_candidates,
                    &mut errors,
                    &mut diagnostics,
                ),
                ResolvedRoot::Symlink { path } => push_diagnostic_error(
                    &mut errors,
                    &mut diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    path,
                    "symbolic links are not allowed in resource directories",
                ),
                ResolvedRoot::Error { path, message } => push_diagnostic_error(
                    &mut errors,
                    &mut diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    path,
                    message,
                ),
            }
        }
    }

    if options.load_prompts {
        if let Some(dir) = layout.user_prompts_dir() {
            load_templates(
                &dir,
                ResourceSource::User,
                &mut template_candidates,
                &mut errors,
                &mut diagnostics,
            );
        }
        if project_trusted {
            load_templates(
                &layout.prompts_dir(),
                ResourceSource::Project,
                &mut template_candidates,
                &mut errors,
                &mut diagnostics,
            );
        }
    }
    if options.load_themes {
        if let Some(dir) = layout.user_themes_dir() {
            load_themes(
                &dir,
                ResourceSource::User,
                &mut theme_candidates,
                &mut errors,
                &mut diagnostics,
            );
        }
        if project_trusted {
            load_themes(
                &layout.themes_dir(),
                ResourceSource::Project,
                &mut theme_candidates,
                &mut errors,
                &mut diagnostics,
            );
        }
    }

    let skills = resolve_skill_candidates(skill_candidates, &options.filters, &mut diagnostics);
    let templates =
        resolve_template_candidates(template_candidates, &options.filters, &mut diagnostics);
    let themes = resolve_theme_candidates(theme_candidates, &options.filters, &mut diagnostics);

    sort_diagnostics(&mut diagnostics);
    ResourceSet {
        skills,
        templates,
        themes,
        errors,
        diagnostics,
        metadata_budget_bytes: options.metadata_budget_bytes,
    }
}

fn sorted_entries(
    dir: &Path,
    kind: ResourceKind,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<(std::ffi::OsString, PathBuf)> {
    // Check the directory itself before `read_dir` follows it: a symlinked
    // `skills`/`prompts`/`themes` root would otherwise let outside files load.
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                dir,
                "symbolic links are not allowed in resource directories",
            );
            return Vec::new();
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                dir,
                format!("failed to read metadata: {err}"),
            );
            return Vec::new();
        }
    }
    let read_dir = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                dir,
                format!("failed to read directory: {err}"),
            );
            return Vec::new();
        }
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => entries.push((entry.file_name(), entry.path())),
            Err(err) => push_diagnostic_error(
                errors,
                diagnostics,
                Some(kind),
                None,
                dir,
                format!("failed to read directory entry: {err}"),
            ),
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

pub(crate) fn is_ignored_skill_subdir(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|text| text.starts_with('.') || text.starts_with('_'))
}

fn load_skills(
    dir: &Path,
    origin_scope: SkillOriginScope,
    skills: &mut Vec<Skill>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for (entry_name, entry_path) in sorted_entries(dir, ResourceKind::Skill, errors, diagnostics) {
        if is_ignored_skill_subdir(&entry_name) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&entry_path) {
            Ok(metadata) => metadata,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &entry_path,
                    format!("failed to read metadata: {err}"),
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &entry_path,
                "symbolic links are not allowed in resource directories",
            );
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        let path = entry_path.join("SKILL.md");
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Ordinary directory scans silently skip subdirectories
                // without `SKILL.md` (helper/empty directories).
                continue;
            }
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &path,
                    format!("failed to read metadata: {err}"),
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &path,
                "SKILL.md must not be a symbolic link",
            );
            continue;
        }
        if !metadata.is_file() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &path,
                "SKILL.md is not a regular file",
            );
            continue;
        }
        let canonical_path = match fs::canonicalize(&path) {
            Ok(canonical) => canonical,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &path,
                    format!("failed to resolve file path: {err}"),
                );
                continue;
            }
        };
        let Some(dir_name) = entry_name.to_str().map(str::to_string) else {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Skill),
                None,
                &canonical_path,
                "skill directory name is not valid UTF-8",
            );
            continue;
        };
        let bundle_root = canonical_path.parent().map(Path::to_path_buf);
        let origin = SkillOrigin::file(origin_scope, canonical_path.clone());
        match SkillBuilder::from_file(
            canonical_path,
            bundle_root,
            DiskSkillNameRule::DirectoryMatch(dir_name),
            origin,
            None,
        ) {
            Ok(built) => {
                skills.push(built.skill);
                diagnostics.extend(built.warnings);
            }
            Err(err) => {
                if err.is_parse_error {
                    push_parse_error(
                        errors,
                        diagnostics,
                        ResourceKind::Skill,
                        err.name,
                        err.path,
                        err.message,
                    );
                } else {
                    push_diagnostic_error(
                        errors,
                        diagnostics,
                        Some(ResourceKind::Skill),
                        err.name,
                        err.path,
                        err.message,
                    );
                }
            }
        }
    }
}

fn load_templates(
    dir: &Path,
    source: ResourceSource,
    templates: &mut Vec<PromptTemplate>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for (_, path) in sorted_entries(dir, ResourceKind::Prompt, errors, diagnostics) {
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Prompt),
                    None,
                    &path,
                    format!("failed to read metadata: {err}"),
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Prompt),
                None,
                &path,
                "symbolic links are not allowed in resource directories",
            );
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Some(name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
        else {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Prompt),
                None,
                &path,
                "template file name is not valid UTF-8",
            );
            continue;
        };
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Prompt),
                    Some(name),
                    &path,
                    format!("failed to read file: {err}"),
                );
                continue;
            }
        };
        let parsed = match parse_markdown(&content) {
            Ok(parsed) => parsed,
            Err(message) => {
                push_parse_error(
                    errors,
                    diagnostics,
                    ResourceKind::Prompt,
                    Some(name),
                    &path,
                    message,
                );
                continue;
            }
        };
        let description = match parsed
            .frontmatter
            .as_ref()
            .map(|fields| fields.get_str("description"))
            .transpose()
        {
            Ok(value) => value.flatten(),
            Err(message) => {
                push_parse_error(
                    errors,
                    diagnostics,
                    ResourceKind::Prompt,
                    Some(name),
                    &path,
                    message,
                );
                continue;
            }
        };
        templates.push(PromptTemplate {
            name,
            description,
            body: parsed.body,
            source,
            path,
            filter_scope: None,
        });
    }
}

fn load_themes(
    dir: &Path,
    source: ResourceSource,
    themes: &mut Vec<Theme>,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) {
    for (_, path) in sorted_entries(dir, ResourceKind::Theme, errors, diagnostics) {
        let extension = path.extension().and_then(|ext| ext.to_str());
        let is_toml = match extension {
            Some("json") => false,
            Some("toml") => true,
            _ => continue,
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Theme),
                    None,
                    &path,
                    format!("failed to read metadata: {err}"),
                );
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            push_diagnostic_error(
                errors,
                diagnostics,
                Some(ResourceKind::Theme),
                None,
                &path,
                "symbolic links are not allowed in resource directories",
            );
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Theme),
                    None,
                    &path,
                    format!("failed to read file: {err}"),
                );
                continue;
            }
        };
        match parse_theme_content(&path, source, &content, is_toml) {
            Ok(theme) => themes.push(theme),
            Err(message) => {
                push_parse_error(
                    errors,
                    diagnostics,
                    ResourceKind::Theme,
                    None,
                    &path,
                    message,
                );
            }
        }
    }
}
