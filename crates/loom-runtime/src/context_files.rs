//! Generic instruction/context file loading.
//!
//! Hosts declare which files to load through a [`ContextFilePolicy`] instead
//! of naming any application default. The loader takes an explicit workspace
//! root, optional user config directory, and explicit project trust. It never
//! follows symlinks or reads non-regular files, ignores unreadable or
//! non-UTF-8 files, and caps rendered section bodies at a caller-selected byte
//! limit on a UTF-8 character boundary.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use loom_core::PromptSection;

/// Default byte cap for a rendered section body.
pub const DEFAULT_CONTEXT_MAX_BYTES: usize = 32 * 1024;
const CONTEXT_TRUNCATED_MARKER: &str = "\n[context truncated]";

/// How candidate files for one section are selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextFileStrategy {
    /// Include the user config directory file first (if present), then every
    /// ancestor file from the outermost directory down to the workspace,
    /// skipping duplicates by canonical path. Entries render with a
    /// `# path` header and are joined by blank lines.
    MergedAncestors,
    /// Use the nearest ancestor file (walking workspace up to filesystem root)
    /// when trusted, otherwise fall back to the user config directory. The
    /// body is the raw file contents.
    Nearest,
}

/// One section entry in a [`ContextFilePolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFileEntry {
    pub id: String,
    pub title: String,
    pub file_name: String,
    pub strategy: ContextFileStrategy,
    /// When true, workspace/ancestor candidates are ignored unless
    /// `trust_project` is true. The user config directory file is still
    /// eligible.
    pub require_trust: bool,
    /// Optional byte cap for the rendered body; `None` uses no cap for this
    /// entry.
    pub max_bytes: Option<usize>,
}

impl ContextFileEntry {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        file_name: impl Into<String>,
        strategy: ContextFileStrategy,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            file_name: file_name.into(),
            strategy,
            require_trust: false,
            max_bytes: Some(DEFAULT_CONTEXT_MAX_BYTES),
        }
    }

    pub fn merged_ancestors(
        id: impl Into<String>,
        title: impl Into<String>,
        file_name: impl Into<String>,
    ) -> Self {
        Self::new(id, title, file_name, ContextFileStrategy::MergedAncestors)
    }

    pub fn nearest(
        id: impl Into<String>,
        title: impl Into<String>,
        file_name: impl Into<String>,
    ) -> Self {
        Self::new(id, title, file_name, ContextFileStrategy::Nearest)
    }

    pub fn require_trust(mut self, require_trust: bool) -> Self {
        self.require_trust = require_trust;
        self
    }

    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    pub fn without_max_bytes(mut self) -> Self {
        self.max_bytes = None;
        self
    }
}

/// Ordered entries defining every instruction section the host wants loaded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextFilePolicy {
    pub entries: Vec<ContextFileEntry>,
}

impl ContextFilePolicy {
    pub fn new(entries: impl IntoIterator<Item = ContextFileEntry>) -> Self {
        Self {
            entries: entries.into_iter().collect(),
        }
    }

    pub fn push(mut self, entry: ContextFileEntry) -> Self {
        self.entries.push(entry);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// One loaded section with its source paths and truncation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedContextSection {
    pub id: String,
    pub title: String,
    pub body: String,
    pub files: Vec<PathBuf>,
    pub truncated: bool,
}

impl LoadedContextSection {
    pub fn to_prompt_section(&self) -> PromptSection {
        PromptSection::new(self.id.clone(), self.title.clone(), self.body.clone())
    }
}

/// Structured result of loading a policy. Sections appear in policy entry
/// order; entries with no readable files produce no section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedContext {
    pub sections: Vec<LoadedContextSection>,
}

impl LoadedContext {
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    pub fn section(&self, id: &str) -> Option<&LoadedContextSection> {
        self.sections.iter().find(|section| section.id == id)
    }

    pub fn prompt_sections(&self) -> Vec<PromptSection> {
        self.sections
            .iter()
            .map(LoadedContextSection::to_prompt_section)
            .collect()
    }

    pub fn into_prompt_sections(self) -> Vec<PromptSection> {
        self.sections
            .iter()
            .map(LoadedContextSection::to_prompt_section)
            .collect()
    }
}

/// A readable regular file (symlinks are rejected so a repository cannot point
/// instruction files outside the workspace).
fn read_regular_file(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn is_regular_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => !metadata.file_type().is_symlink() && metadata.is_file(),
        Err(_) => false,
    }
}

fn dedupe_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn truncate_body(body: String, max_bytes: Option<usize>) -> (String, bool) {
    let Some(max_bytes) = max_bytes else {
        return (body, false);
    };
    if body.len() <= max_bytes {
        return (body, false);
    }
    let mut end = max_bytes;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = body[..end].to_string();
    truncated.push_str(CONTEXT_TRUNCATED_MARKER);
    (truncated, true)
}

fn render_merged_body(entries: &[(PathBuf, String)]) -> String {
    entries
        .iter()
        .map(|(path, contents)| format!("# {}\n{}", path.display(), contents))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn load_merged_ancestors(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    file_name: &str,
    include_workspace: bool,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(config_dir) = user_config_dir {
        let user_path = config_dir.join(file_name);
        if is_regular_file(&user_path) {
            seen.insert(dedupe_key(&user_path));
            paths.push(user_path);
        }
    }
    if include_workspace {
        // Outermost ancestor first so closer, more specific files read last.
        let ancestors: Vec<&Path> = workspace.ancestors().collect();
        for dir in ancestors.into_iter().rev() {
            let candidate = dir.join(file_name);
            if !is_regular_file(&candidate) {
                continue;
            }
            if !seen.insert(dedupe_key(&candidate)) {
                continue;
            }
            paths.push(candidate);
        }
    }
    paths
}

fn load_nearest(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    file_name: &str,
    include_workspace: bool,
) -> Option<PathBuf> {
    if include_workspace {
        for dir in workspace.ancestors() {
            let candidate = dir.join(file_name);
            if is_regular_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    let fallback = user_config_dir?.join(file_name);
    is_regular_file(&fallback).then_some(fallback)
}

fn load_entry(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    trust_project: bool,
    entry: &ContextFileEntry,
) -> Option<LoadedContextSection> {
    let include_workspace = !entry.require_trust || trust_project;
    match entry.strategy {
        ContextFileStrategy::MergedAncestors => {
            let paths = load_merged_ancestors(
                workspace,
                user_config_dir,
                &entry.file_name,
                include_workspace,
            );
            let mut entries = Vec::new();
            for path in paths {
                if let Some(contents) = read_regular_file(&path) {
                    entries.push((path, contents));
                }
            }
            if entries.is_empty() {
                return None;
            }
            let files = entries.iter().map(|(path, _)| path.clone()).collect();
            let (body, truncated) = truncate_body(render_merged_body(&entries), entry.max_bytes);
            Some(LoadedContextSection {
                id: entry.id.clone(),
                title: entry.title.clone(),
                body,
                files,
                truncated,
            })
        }
        ContextFileStrategy::Nearest => {
            let path = load_nearest(
                workspace,
                user_config_dir,
                &entry.file_name,
                include_workspace,
            )?;
            let contents = read_regular_file(&path)?;
            let (body, truncated) = truncate_body(contents, entry.max_bytes);
            Some(LoadedContextSection {
                id: entry.id.clone(),
                title: entry.title.clone(),
                body,
                files: vec![path],
                truncated,
            })
        }
    }
}

/// Load all instruction sections for `workspace` under `policy`. Missing or
/// unreadable files are skipped; symlinks and non-regular files are ignored.
pub fn load_context_files(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    trust_project: bool,
    policy: &ContextFilePolicy,
) -> LoadedContext {
    let sections = policy
        .entries
        .iter()
        .filter_map(|entry| load_entry(workspace, user_config_dir, trust_project, entry))
        .collect();
    LoadedContext { sections }
}

/// Convenience wrapper returning core [`PromptSection`]s directly.
pub fn load_context_sections(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    trust_project: bool,
    policy: &ContextFilePolicy,
) -> Vec<PromptSection> {
    load_context_files(workspace, user_config_dir, trust_project, policy).prompt_sections()
}
