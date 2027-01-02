use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use loom_core::LoomError;
use loom_layout::WorkspaceLayout;
use serde::{Deserialize, Serialize};

use crate::diagnostics::{ResourceDiagnostic, sort_diagnostics};
use crate::filter::{ResourceFilterSet, ResourceKind, ResourceScope};
use crate::frontmatter::parse_markdown;
use crate::fs_util::read_bounded_regular_file_to_string;
use crate::manifest::{ManifestFailurePolicy, resolve_manifests};
pub use crate::model::{ResourceSource, Skill, SkillOriginScope};
pub use crate::options::{
    DEFAULT_SKILLS_METADATA_MAX_BYTES, ResourceLoadOptions, SkillDirSpec, SkillsMetadataRender,
};
use crate::resolve::{
    resolve_skill_candidates, resolve_template_candidates, resolve_theme_candidates,
};
use crate::roots::{
    DEFAULT_AGENTS_SKILLS_PRECEDENCE, DEFAULT_EXTRA_SKILLS_BASE_PRECEDENCE,
    DEFAULT_LAYOUT_SKILLS_PRECEDENCE, OrderedSkillRoot, SkillRootSpec, discover_skill_roots,
};
use crate::snapshot::ResourceLoadRequest;
pub(crate) use crate::validate::{
    parse_theme_content, validate_resource_token_name, validate_theme_name,
};

/// Default maximum byte size for a single prompt template file (1 MiB).
pub const DEFAULT_MAX_TEMPLATE_BYTES: usize = 1024 * 1024;
/// Default maximum byte size for a single theme file (1 MiB).
pub const DEFAULT_MAX_THEME_BYTES: usize = 1024 * 1024;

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

/// Custom extension-registered resource stored by opaque kind key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomResource {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default)]
    pub metadata: serde_json::Value,
    pub source: ResourceSource,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_scope: Option<ResourceScope>,
}

impl CustomResource {
    /// Effective filter scope used by [`crate::ResourceFilterSet`], falling
    /// back to [`crate::scope_for_source`] when no explicit scope was stamped.
    pub fn effective_filter_scope(&self) -> ResourceScope {
        self.filter_scope
            .unwrap_or_else(|| crate::filter::scope_for_source(self.source))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceSet {
    pub skills: Vec<Skill>,
    pub templates: Vec<PromptTemplate>,
    pub themes: Vec<Theme>,
    pub custom: BTreeMap<String, Vec<CustomResource>>,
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
            custom: BTreeMap::new(),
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

    pub fn custom_resources(&self, kind: &str) -> &[CustomResource] {
        self.custom.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn custom_resource(&self, kind: &str, name: &str) -> Option<&CustomResource> {
        self.custom_resources(kind)
            .iter()
            .find(|resource| resource.name == name)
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

    /// True when no skills, templates, themes, or custom resources loaded;
    /// discovery errors and diagnostics do not count as resources.
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
            && self.templates.is_empty()
            && self.themes.is_empty()
            && self.custom.values().all(Vec::is_empty)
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
            ResourceKind::Custom => self.custom.clear(),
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
        let policy = if request.strict_manifests {
            ManifestFailurePolicy::FailReload
        } else {
            ManifestFailurePolicy::FailManifest
        };
        try_load_resources_with_options(request.layout, request.project_trusted, &effective, policy)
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
/// `.agents/skills` roots, extra skill directories, explicit
/// [`crate::SkillRootSpec`] roots, incremental JSON discovery manifests, trust
/// gating, canonical root deduplication, filter-before-override, and
/// deterministic diagnostics).
///
/// Manifest failures are isolated per manifest (equivalent to
/// [`ManifestFailurePolicy::FailManifest`]). Use
/// [`try_load_resources_with_options`] or
/// [`ResourceLoader::load_request`] with `strict_manifests = true` for strict
/// reload behavior.
pub fn load_resources_with_options(
    layout: &WorkspaceLayout,
    project_trusted: bool,
    options: &ResourceLoadOptions,
) -> ResourceSet {
    try_load_resources_with_options(
        layout,
        project_trusted,
        options,
        ManifestFailurePolicy::FailManifest,
    )
    .expect("FailManifest policy does not return Err")
}

/// Fallible resource discovery entry point supporting explicit
/// [`ManifestFailurePolicy`] (per-manifest startup isolation vs fail-closed
/// strict reload).
pub fn try_load_resources_with_options(
    layout: &WorkspaceLayout,
    project_trusted: bool,
    options: &ResourceLoadOptions,
    manifest_policy: ManifestFailurePolicy,
) -> Result<ResourceSet, LoomError> {
    let mut skill_candidates = Vec::new();
    let mut template_candidates = Vec::new();
    let mut theme_candidates = Vec::new();
    let mut errors = Vec::new();
    let mut diagnostics = Vec::new();

    if options.load_skills {
        let mut ordered_roots: Vec<OrderedSkillRoot> = Vec::new();
        let mut seq = 0usize;
        let mut push_root = |spec: SkillRootSpec| {
            ordered_roots.push(OrderedSkillRoot::standard(spec, seq));
            seq = seq.saturating_add(1);
        };

        // Standard layout roots (user and project).
        if options.include_agents_skills
            && let Some(dir) = &options.user_agents_skills_dir
        {
            push_root(SkillRootSpec::flat(
                dir.clone(),
                SkillOriginScope::User,
                DEFAULT_AGENTS_SKILLS_PRECEDENCE,
                false,
            ));
        }
        if let Some(dir) = layout.user_skills_dir() {
            push_root(SkillRootSpec::flat(
                dir,
                SkillOriginScope::User,
                DEFAULT_LAYOUT_SKILLS_PRECEDENCE,
                false,
            ));
        }
        if options.include_agents_skills {
            push_root(SkillRootSpec::flat(
                layout.workspace_root().join(".agents").join("skills"),
                SkillOriginScope::Project,
                DEFAULT_AGENTS_SKILLS_PRECEDENCE,
                true,
            ));
        }
        push_root(SkillRootSpec::flat(
            layout.skills_dir(),
            SkillOriginScope::Project,
            DEFAULT_LAYOUT_SKILLS_PRECEDENCE,
            true,
        ));

        // Legacy `extra_skill_dirs` mapped onto explicit root specs.
        for (idx, spec) in options.extra_skill_dirs.iter().enumerate() {
            let precedence = DEFAULT_EXTRA_SKILLS_BASE_PRECEDENCE.saturating_add(idx as u32);
            push_root(SkillRootSpec::flat(
                spec.path.clone(),
                spec.origin_scope,
                precedence,
                spec.requires_trust,
            ));
        }

        // Explicit host-supplied `skill_roots`.
        for spec in &options.skill_roots {
            push_root(spec.clone());
        }

        // Incremental JSON discovery manifests.
        let resolved_manifests = resolve_manifests(
            &options.manifests,
            project_trusted,
            manifest_policy,
            &mut seq,
            &mut errors,
            &mut diagnostics,
        )?;
        ordered_roots.extend(resolved_manifests.roots);

        discover_skill_roots(
            ordered_roots,
            project_trusted,
            options.allow_symlinks,
            &mut skill_candidates,
            &mut errors,
            &mut diagnostics,
        );

        // Apply scoped manifest excludes BEFORE precedence override resolution
        // so excluding a higher-tier skill lets lower-tier skills fall back and
        // a project manifest can never exclude user/builtin skills.
        if !resolved_manifests.excluded_by_scope.is_empty() {
            skill_candidates.retain(|skill| {
                !resolved_manifests
                    .excluded_by_scope
                    .get(&skill.origin.scope)
                    .is_some_and(|names| names.contains(&skill.name))
            });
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
    Ok(ResourceSet {
        skills,
        templates,
        themes,
        custom: BTreeMap::new(),
        errors,
        diagnostics,
        metadata_budget_bytes: options.metadata_budget_bytes,
    })
}

pub(crate) fn sorted_entries(
    dir: &Path,
    kind: ResourceKind,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<(std::ffi::OsString, PathBuf)> {
    sorted_entries_with_symlinks(dir, kind, false, errors, diagnostics)
}

pub(crate) fn sorted_entries_with_symlinks(
    dir: &Path,
    kind: ResourceKind,
    allow_symlinks: bool,
    errors: &mut Vec<ResourceError>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<(std::ffi::OsString, PathBuf)> {
    // Check the directory itself before `read_dir` follows it: a symlinked
    // `skills`/`prompts`/`themes` root would otherwise let outside files load
    // when `allow_symlinks` is false.
    let dir_meta = if allow_symlinks {
        fs::metadata(dir)
    } else {
        fs::symlink_metadata(dir)
    };
    match dir_meta {
        Ok(metadata) if !allow_symlinks && metadata.file_type().is_symlink() => {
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
        let content = match read_bounded_regular_file_to_string(
            &path,
            DEFAULT_MAX_TEMPLATE_BYTES,
            "template",
        ) {
            Ok(content) => content,
            Err(message) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Prompt),
                    Some(name),
                    &path,
                    message,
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
        let content =
            match read_bounded_regular_file_to_string(&path, DEFAULT_MAX_THEME_BYTES, "theme") {
                Ok(content) => content,
                Err(message) => {
                    push_diagnostic_error(
                        errors,
                        diagnostics,
                        Some(ResourceKind::Theme),
                        None,
                        &path,
                        message,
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
