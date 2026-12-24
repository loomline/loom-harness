use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use loom_layout::WorkspaceLayout;
use serde::{Deserialize, Serialize};

use crate::diagnostics::{ResourceDiagnostic, sort_diagnostics};
use crate::filter::ResourceKind;
use crate::frontmatter::parse_markdown;
pub use crate::options::{
    DEFAULT_SKILLS_METADATA_MAX_BYTES, ResourceLoadOptions, SkillDirSpec, SkillsMetadataRender,
};
pub(crate) use crate::validate::{
    parse_allowed_tools, parse_theme_content, required_field, validate_resource_token_name,
    validate_skill_description, validate_skill_name, validate_theme_name,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSource {
    User,
    Project,
    Extension,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source: ResourceSource,
    pub path: PathBuf,
    pub disable_model_invocation: bool,
    /// Optional `allowed-tools` frontmatter parsed strictly as metadata;
    /// never grants permissions or widens tool authorization.
    pub allowed_tools: Option<Vec<String>>,
}

pub(crate) const SKILL_PATH_GUIDANCE: &str = "Resolve relative paths in a skill against that skill's directory (the parent of SKILL.md); use absolute paths in tool calls.";

impl Skill {
    /// Directory containing the skill's `SKILL.md`, used to resolve relative
    /// paths referenced by the skill instructions.
    pub fn directory(&self) -> &Path {
        self.path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(&self.path)
    }

    /// Real filesystem directory for disk-backed skills, or `None` for
    /// inline/content-only virtual skills (empty path, `<extension>`, or
    /// `extension:<name>`).
    pub fn filesystem_directory(&self) -> Option<&Path> {
        if self.path.as_os_str().is_empty() {
            return None;
        }
        if let Some(raw) = self.path.to_str()
            && (raw == crate::discovery::EXTENSION_VIRTUAL_PATH || raw.starts_with("extension:"))
        {
            return None;
        }
        self.path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
    }

    /// Expand this skill for model or user invocation, including its directory
    /// and path-resolution guidance plus optional verbatim arguments.
    pub fn expand(&self, args: &str) -> String {
        let mut expanded = format!(
            "Skill directory: {}\n{}\n\n{}",
            self.directory().display(),
            SKILL_PATH_GUIDANCE,
            self.body
        );
        if !args.trim().is_empty() {
            expanded.push_str("\n\nArguments:\n");
            expanded.push_str(args);
        }
        expanded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTemplate {
    pub name: String,
    pub description: Option<String>,
    pub body: String,
    pub source: ResourceSource,
    pub path: PathBuf,
}

impl PromptTemplate {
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
/// root deduplication, and deterministic collision/skip diagnostics).
///
/// Skill precedence (low to high):
/// 1. user layout skills
/// 2. user `.agents/skills` (when enabled and configured)
/// 3. user extra skill dirs (untrusted-ok)
/// 4. project layout skills (when trusted)
/// 5. project `.agents/skills` (when enabled and trusted)
/// 6. project extra skill dirs (when trusted)
/// 7. extension-source extra skill dirs
pub fn load_resources_with_options(
    layout: &WorkspaceLayout,
    project_trusted: bool,
    options: &ResourceLoadOptions,
) -> ResourceSet {
    let mut skills = BTreeMap::new();
    let mut templates = BTreeMap::new();
    let mut themes = BTreeMap::new();
    let mut errors = Vec::new();
    let mut diagnostics = Vec::new();

    let mut skill_roots: Vec<SkillDirSpec> = Vec::new();
    if let Some(dir) = layout.user_skills_dir() {
        skill_roots.push(SkillDirSpec::new(dir, ResourceSource::User, false));
    }
    if options.include_agents_skills
        && let Some(dir) = &options.user_agents_skills_dir
    {
        skill_roots.push(SkillDirSpec::new(dir.clone(), ResourceSource::User, false));
    }
    for spec in &options.extra_skill_dirs {
        if spec.source == ResourceSource::User && !spec.requires_trust {
            skill_roots.push(spec.clone());
        }
    }
    skill_roots.push(SkillDirSpec::new(
        layout.skills_dir(),
        ResourceSource::Project,
        true,
    ));
    if options.include_agents_skills {
        skill_roots.push(SkillDirSpec::new(
            layout.workspace_root().join(".agents").join("skills"),
            ResourceSource::Project,
            true,
        ));
    }
    for spec in &options.extra_skill_dirs {
        if spec.source == ResourceSource::Project
            || (spec.source == ResourceSource::User && spec.requires_trust)
        {
            skill_roots.push(spec.clone());
        }
    }
    for spec in &options.extra_skill_dirs {
        if spec.source == ResourceSource::Extension {
            skill_roots.push(spec.clone());
        }
    }

    // 1. Trust-gate BEFORE canonicalization and dedup so an untrusted project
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

    // 2. Reject symlinked roots before loading and deduplicate canonical roots
    // keeping the highest-precedence spec (iterate highest -> lowest, then
    // reverse back to ascending load order).
    enum ResolvedRoot {
        Directory {
            canonical_path: PathBuf,
            source: ResourceSource,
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
                            source: spec.source,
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
                source,
            } => load_skills(
                &canonical_path,
                source,
                &mut skills,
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

    if let Some(dir) = layout.user_prompts_dir() {
        load_templates(
            &dir,
            ResourceSource::User,
            &mut templates,
            &mut errors,
            &mut diagnostics,
        );
    }
    if let Some(dir) = layout.user_themes_dir() {
        load_themes(
            &dir,
            ResourceSource::User,
            &mut themes,
            &mut errors,
            &mut diagnostics,
        );
    }
    if project_trusted {
        load_templates(
            &layout.prompts_dir(),
            ResourceSource::Project,
            &mut templates,
            &mut errors,
            &mut diagnostics,
        );
        load_themes(
            &layout.themes_dir(),
            ResourceSource::Project,
            &mut themes,
            &mut errors,
            &mut diagnostics,
        );
    }

    sort_diagnostics(&mut diagnostics);
    ResourceSet {
        skills: skills.into_values().collect(),
        templates: templates.into_values().collect(),
        themes: themes.into_values().collect(),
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

pub(crate) fn parse_skill_markdown(
    content: &str,
    source: ResourceSource,
    path: PathBuf,
) -> Result<Skill, (Option<String>, String)> {
    let parsed = parse_markdown(content).map_err(|message| (None, message))?;
    let Some(fields) = parsed.frontmatter else {
        return Err((None, "missing frontmatter".to_string()));
    };
    let name = required_field(&fields, "name").map_err(|message| (None, message))?;
    validate_skill_name(&name).map_err(|message| (Some(name.clone()), message))?;
    let description = required_field(&fields, "description")
        .and_then(|value| validate_skill_description(&value).map(|()| value))
        .map_err(|message| (Some(name.clone()), message))?;
    let disable_model_invocation = fields
        .get_bool("disable-model-invocation")
        .map_err(|message| (Some(name.clone()), message))?
        .unwrap_or(false);
    let allowed_tools =
        parse_allowed_tools(&fields).map_err(|message| (Some(name.clone()), message))?;
    Ok(Skill {
        name,
        description,
        body: parsed.body,
        source,
        path,
        disable_model_invocation,
        allowed_tools,
    })
}

fn load_skills(
    dir: &Path,
    source: ResourceSource,
    skills: &mut BTreeMap<String, Skill>,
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
        let content = match fs::read_to_string(&canonical_path) {
            Ok(content) => content,
            Err(err) => {
                push_diagnostic_error(
                    errors,
                    diagnostics,
                    Some(ResourceKind::Skill),
                    None,
                    &canonical_path,
                    format!("failed to read file: {err}"),
                );
                continue;
            }
        };
        let skill = match parse_skill_markdown(&content, source, canonical_path.clone()) {
            Ok(skill) => skill,
            Err((name, message)) => {
                push_parse_error(
                    errors,
                    diagnostics,
                    ResourceKind::Skill,
                    name,
                    &canonical_path,
                    message,
                );
                continue;
            }
        };
        let name = skill.name.clone();
        let winner_path = skill.path.clone();
        if let Some(previous) = skills.insert(name.clone(), skill) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Skill,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
}

fn load_templates(
    dir: &Path,
    source: ResourceSource,
    templates: &mut BTreeMap<String, PromptTemplate>,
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
        let winner_path = path.clone();
        if let Some(previous) = templates.insert(
            name.clone(),
            PromptTemplate {
                name: name.clone(),
                description,
                body: parsed.body,
                source,
                path,
            },
        ) {
            diagnostics.push(ResourceDiagnostic::collision(
                ResourceKind::Prompt,
                name,
                winner_path,
                previous.path,
            ));
        }
    }
}

fn load_themes(
    dir: &Path,
    source: ResourceSource,
    themes: &mut BTreeMap<String, Theme>,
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
            Ok(theme) => {
                let name = theme.name.clone();
                let winner_path = theme.path.clone();
                if let Some(previous) = themes.insert(name.clone(), theme) {
                    diagnostics.push(ResourceDiagnostic::collision(
                        ResourceKind::Theme,
                        name,
                        winner_path,
                        previous.path,
                    ));
                }
            }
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
