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

fn floor_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_body(body: String, max_bytes: Option<usize>) -> (String, bool) {
    let Some(max_bytes) = max_bytes else {
        return (body, false);
    };
    if body.len() <= max_bytes {
        return (body, false);
    }
    let marker_len = CONTEXT_TRUNCATED_MARKER.len();
    if max_bytes <= marker_len {
        let marker = CONTEXT_TRUNCATED_MARKER.trim_start_matches('\n');
        return (floor_utf8_prefix(marker, max_bytes).to_string(), true);
    }
    let content_budget = max_bytes - marker_len;
    let mut truncated = floor_utf8_prefix(&body, content_budget).to_string();
    truncated.push_str(CONTEXT_TRUNCATED_MARKER);
    (truncated, true)
}

fn render_merged_section(path: &Path, contents: &str) -> String {
    format!("# {}\n{}", path.display(), contents)
}

fn render_merged_body(entries: &[(PathBuf, String, bool)]) -> String {
    entries
        .iter()
        .map(|(path, contents, _)| render_merged_section(path, contents))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Render and budget merged ancestor files (`[user_config?, outermost, ...,
/// workspace]`) so the final body (including `"\n[context truncated]"`) is
/// strictly `<= max_bytes`.
///
/// When over budget, retains user global config and workspace-nearest files
/// first, then nearer ancestors, trimming or dropping outermost ancestors
/// first. Retained sections are reassembled in canonical display order (user
/// global config first, then retained ancestors outermost-to-workspace) so
/// workspace-nearest rules always appear last.
fn render_and_truncate_merged(
    entries: &[(PathBuf, String, bool)],
    max_bytes: Option<usize>,
) -> (String, Vec<PathBuf>, bool) {
    let full = render_merged_body(entries);
    let all_files: Vec<PathBuf> = entries.iter().map(|(path, _, _)| path.clone()).collect();
    let Some(max_bytes) = max_bytes else {
        return (full, all_files, false);
    };
    if full.len() <= max_bytes {
        return (full, all_files, false);
    }
    let marker_len = CONTEXT_TRUNCATED_MARKER.len();
    if max_bytes <= marker_len {
        let marker = CONTEXT_TRUNCATED_MARKER.trim_start_matches('\n');
        return (
            floor_utf8_prefix(marker, max_bytes).to_string(),
            Vec::new(),
            true,
        );
    }

    let content_budget = max_bytes - marker_len;
    let sep_len = 2usize; // "\n\n"
    let rendered: Vec<(usize, PathBuf, String, usize)> = entries
        .iter()
        .enumerate()
        .map(|(idx, (path, contents, _))| {
            let header_len = format!("# {}\n", path.display()).len();
            (
                idx,
                path.clone(),
                render_merged_section(path, contents),
                header_len,
            )
        })
        .collect();

    let user_idx = entries
        .first()
        .and_then(|(_, _, is_user)| is_user.then_some(0usize));
    let first_ancestor_idx = usize::from(user_idx.is_some());
    let ancestor_count = entries.len().saturating_sub(first_ancestor_idx);
    let nearest_idx = (ancestor_count > 0).then(|| entries.len() - 1);

    let mut chosen: Vec<(usize, PathBuf, String)> = Vec::new();
    let mut remaining = content_budget;

    match (user_idx, nearest_idx) {
        (Some(u_idx), Some(n_idx)) => {
            let (_, u_path, u_text, _) = &rendered[u_idx];
            let (_, n_path, n_text, _) = &rendered[n_idx];
            let pair_len = u_text
                .len()
                .saturating_add(sep_len)
                .saturating_add(n_text.len());
            if pair_len <= remaining {
                chosen.push((u_idx, u_path.clone(), u_text.clone()));
                chosen.push((n_idx, n_path.clone(), n_text.clone()));
                remaining -= pair_len;
                // Fill remaining budget with nearer ancestors first, trimming
                // outermost ancestors first.
                for idx in (first_ancestor_idx..n_idx).rev() {
                    let (_, path, text, header_len) = &rendered[idx];
                    let needed = sep_len.saturating_add(text.len());
                    if needed <= remaining {
                        chosen.push((idx, path.clone(), text.clone()));
                        remaining -= needed;
                    } else if remaining > sep_len.saturating_add(*header_len) {
                        let slice = floor_utf8_prefix(text, remaining - sep_len);
                        if !slice.is_empty() {
                            chosen.push((idx, path.clone(), slice.to_string()));
                        }
                        break;
                    } else {
                        break;
                    }
                }
            } else {
                // User global config and workspace-nearest alone exceed the
                // budget: drop all other ancestors and split budget without
                // letting either one completely starve the other.
                let available = remaining.saturating_sub(sep_len);
                let half = available / 2;
                let (u_budget, n_budget) = if u_text.len() <= half {
                    (u_text.len(), available.saturating_sub(u_text.len()))
                } else if n_text.len() <= half {
                    (available.saturating_sub(n_text.len()), n_text.len())
                } else {
                    (half, available.saturating_sub(half))
                };
                let u_slice = floor_utf8_prefix(u_text, u_budget);
                let n_slice = floor_utf8_prefix(n_text, n_budget);
                if !u_slice.is_empty() {
                    chosen.push((u_idx, u_path.clone(), u_slice.to_string()));
                }
                if !n_slice.is_empty() {
                    chosen.push((n_idx, n_path.clone(), n_slice.to_string()));
                }
            }
        }
        (Some(u_idx), None) => {
            let (_, u_path, u_text, _) = &rendered[u_idx];
            let slice = floor_utf8_prefix(u_text, remaining);
            if !slice.is_empty() {
                chosen.push((u_idx, u_path.clone(), slice.to_string()));
            }
        }
        (None, Some(n_idx)) => {
            for idx in (0..=n_idx).rev() {
                let (_, path, text, header_len) = &rendered[idx];
                let sep = if chosen.is_empty() { 0 } else { sep_len };
                let needed = sep.saturating_add(text.len());
                if needed <= remaining {
                    chosen.push((idx, path.clone(), text.clone()));
                    remaining -= needed;
                } else if chosen.is_empty() {
                    let slice = floor_utf8_prefix(text, remaining);
                    if !slice.is_empty() {
                        chosen.push((idx, path.clone(), slice.to_string()));
                    }
                    break;
                } else if remaining > sep.saturating_add(*header_len) {
                    let slice = floor_utf8_prefix(text, remaining - sep);
                    if !slice.is_empty() {
                        chosen.push((idx, path.clone(), slice.to_string()));
                    }
                    break;
                } else {
                    break;
                }
            }
        }
        (None, None) => {}
    }

    // Restore canonical outermost-to-workspace order so workspace-nearest rules
    // stay last (highest recency/precedence).
    chosen.sort_by_key(|(idx, _, _)| *idx);
    let files: Vec<PathBuf> = chosen.iter().map(|(_, path, _)| path.clone()).collect();
    let mut body = chosen
        .into_iter()
        .map(|(_, _, text)| text)
        .collect::<Vec<_>>()
        .join("\n\n");
    body.push_str(CONTEXT_TRUNCATED_MARKER);
    (body, files, true)
}

fn load_merged_ancestors(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    file_name: &str,
    include_workspace: bool,
) -> Vec<(PathBuf, bool)> {
    let mut paths = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(config_dir) = user_config_dir {
        let user_path = config_dir.join(file_name);
        if is_regular_file(&user_path) {
            seen.insert(dedupe_key(&user_path));
            paths.push((user_path, true));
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
            paths.push((candidate, false));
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
            for (path, is_user) in paths {
                if let Some(contents) = read_regular_file(&path) {
                    entries.push((path, contents, is_user));
                }
            }
            if entries.is_empty() {
                return None;
            }
            let (body, files, truncated) = render_and_truncate_merged(&entries, entry.max_bytes);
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
