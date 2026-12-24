//! Static, zero-execution discovery for Lua workflow scripts and
//! `workflows.json` manifests.
//!
//! Discovery never instantiates a Lua VM or executes script code. Metadata is
//! read from `workflows.json` manifests or leading `-- @name` /
//! `-- @description` / `-- @timeout_ms` header comments.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default manifest filename scanned inside workflow discovery directories.
pub const DEFAULT_WORKFLOWS_MANIFEST_FILENAME: &str = "workflows.json";

/// Origin layer of a discovered workflow. Precedence is
/// `Workspace` > `Global` > `Package`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum WorkflowSource {
    Global,
    Workspace,
    Package { package_id: String },
}

/// Metadata describing one discovered workflow without loading its Lua code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDescriptor {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub entry_path: PathBuf,
    pub source: WorkflowSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
}

/// Severity of a diagnostic emitted during workflow discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowDiagnosticSeverity {
    Warning,
    Error,
    Ignored,
}

/// Non-fatal diagnostic emitted while scanning workflow directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowDiagnostic {
    pub severity: WorkflowDiagnosticSeverity,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
}

impl WorkflowDiagnostic {
    fn warning(path: PathBuf, name: Option<String>, message: impl Into<String>) -> Self {
        Self {
            severity: WorkflowDiagnosticSeverity::Warning,
            path,
            name,
            message: message.into(),
        }
    }

    fn error(path: PathBuf, name: Option<String>, message: impl Into<String>) -> Self {
        Self {
            severity: WorkflowDiagnosticSeverity::Error,
            path,
            name,
            message: message.into(),
        }
    }

    fn ignored(path: PathBuf, name: Option<String>, message: impl Into<String>) -> Self {
        Self {
            severity: WorkflowDiagnosticSeverity::Ignored,
            path,
            name,
            message: message.into(),
        }
    }
}

/// Host-supplied workflow discovery configuration.
///
/// Hosts pass all directories explicitly so `loom-script` contains no
/// application-specific default paths.
#[derive(Debug, Clone, Default)]
pub struct WorkflowDiscoveryConfig {
    pub workspace_dirs: Vec<PathBuf>,
    pub global_dirs: Vec<PathBuf>,
    pub package_entries: Vec<(String, PathBuf)>,
    pub trust_project: bool,
    pub repo_root: Option<PathBuf>,
}

/// Result of static workflow discovery.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkflowDiscoveryReport {
    pub workflows: Vec<WorkflowDescriptor>,
    pub diagnostics: Vec<WorkflowDiagnostic>,
}

impl WorkflowDiscoveryReport {
    pub fn find(&self, name: &str) -> Option<&WorkflowDescriptor> {
        self.workflows.iter().find(|wf| wf.name == name)
    }
}

#[derive(Debug, Deserialize)]
struct ManifestEntry {
    name: String,
    #[serde(default)]
    description: String,
    entry: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    parameters: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ManifestFile {
    List(Vec<ManifestEntry>),
    Wrapped { workflows: Vec<ManifestEntry> },
}

fn contains_wildcard(text: &str) -> bool {
    text.contains('*') || text.contains('?')
}

fn validate_workflow_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("workflow name must not be empty".to_string());
    }
    if contains_wildcard(trimmed) {
        return Err(format!(
            "wildcard pattern `{trimmed}` is forbidden in workflow name"
        ));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(format!(
            "workflow name `{trimmed}` must not contain path separators or NUL bytes"
        ));
    }
    Ok(trimmed.to_string())
}

fn confinement_root_for(dir: &Path, repo_root: Option<&Path>) -> Option<PathBuf> {
    let canon_dir = fs::canonicalize(dir).ok()?;
    if let Some(root) = repo_root
        && let Ok(canon_root) = fs::canonicalize(root)
        && canon_dir.starts_with(&canon_root)
    {
        return Some(canon_root);
    }
    Some(canon_dir)
}

fn resolve_entry_file(base_dir: &Path, rel: &str, root: &Path) -> Result<PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("workflow entry path must not be empty".to_string());
    }
    if contains_wildcard(rel) {
        return Err(format!(
            "wildcard pattern `{rel}` is forbidden in workflow entry path"
        ));
    }
    if rel.contains('\0') {
        return Err("workflow entry path must not contain NUL bytes".to_string());
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!("workflow entry `{rel}` must be a relative path"));
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "workflow entry `{rel}` must not escape discovery root"
                ));
            }
        }
    }
    let joined = base_dir.join(rel_path);
    let meta = fs::symlink_metadata(&joined)
        .map_err(|err| format!("missing workflow entry `{rel}`: {err}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("workflow entry `{rel}` must not be a symlink"));
    }
    if !meta.is_file() {
        return Err(format!("workflow entry `{rel}` must be a regular file"));
    }
    let canon_root = fs::canonicalize(root)
        .map_err(|err| format!("invalid discovery root `{}`: {err}", root.display()))?;
    let canon_full = fs::canonicalize(&joined)
        .map_err(|err| format!("failed to resolve workflow entry `{rel}`: {err}"))?;
    if !canon_full.starts_with(&canon_root) {
        return Err(format!(
            "workflow entry `{rel}` escapes discovery root `{}`",
            root.display()
        ));
    }
    Ok(canon_full)
}

#[derive(Default)]
struct HeaderMeta {
    name: Option<String>,
    description: Option<String>,
    timeout_ms: Option<u64>,
    timeout_warning: Option<String>,
}

fn parse_header_comments(source: &str) -> HeaderMeta {
    let mut meta = HeaderMeta::default();
    let mut desc_lines = Vec::new();
    for raw in source.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(comment) = trimmed.strip_prefix("--") else {
            break;
        };
        let comment = comment.trim_start();
        if let Some(rest) = comment.strip_prefix("@name") {
            let value = rest.trim();
            if !value.is_empty() && meta.name.is_none() {
                meta.name = Some(value.to_string());
            }
        } else if let Some(rest) = comment.strip_prefix("@description") {
            let value = rest.trim();
            if !value.is_empty() {
                desc_lines.push(value.to_string());
            }
        } else if let Some(rest) = comment.strip_prefix("@timeout_ms") {
            let value = rest.trim();
            if !value.is_empty() {
                match value.parse::<u64>() {
                    Ok(ms) => meta.timeout_ms = Some(ms),
                    Err(err) => {
                        meta.timeout_warning =
                            Some(format!("invalid @timeout_ms `{value}`: {err}"));
                    }
                }
            }
        }
    }
    if !desc_lines.is_empty() {
        meta.description = Some(desc_lines.join(" "));
    }
    meta
}

fn scan_manifest_file(
    manifest_path: &Path,
    root: &Path,
    source: &WorkflowSource,
    untrusted_workspace: bool,
    seen_entries: &mut HashSet<PathBuf>,
    found: &mut BTreeMap<String, WorkflowDescriptor>,
    diagnostics: &mut Vec<WorkflowDiagnostic>,
) {
    let base_dir = manifest_path.parent().unwrap_or(root);
    let Ok(meta) = fs::symlink_metadata(manifest_path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        diagnostics.push(WorkflowDiagnostic::error(
            manifest_path.to_path_buf(),
            None,
            "workflows.json must not be a symbolic link",
        ));
        return;
    }
    if !meta.is_file() {
        return;
    }
    let raw = match fs::read_to_string(manifest_path) {
        Ok(raw) => raw,
        Err(err) => {
            diagnostics.push(WorkflowDiagnostic::error(
                manifest_path.to_path_buf(),
                None,
                format!("failed to read workflows manifest: {err}"),
            ));
            return;
        }
    };
    let parsed: ManifestFile = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            diagnostics.push(WorkflowDiagnostic::error(
                manifest_path.to_path_buf(),
                None,
                format!("invalid workflows manifest JSON: {err}"),
            ));
            return;
        }
    };
    let entries = match parsed {
        ManifestFile::List(entries) => entries,
        ManifestFile::Wrapped { workflows } => workflows,
    };
    for entry in entries {
        let name = match validate_workflow_name(&entry.name) {
            Ok(name) => name,
            Err(msg) => {
                diagnostics.push(WorkflowDiagnostic::error(
                    manifest_path.to_path_buf(),
                    Some(entry.name),
                    msg,
                ));
                continue;
            }
        };
        let entry_path = match resolve_entry_file(base_dir, &entry.entry, root) {
            Ok(path) => path,
            Err(msg) => {
                diagnostics.push(WorkflowDiagnostic::error(
                    manifest_path.to_path_buf(),
                    Some(name),
                    msg,
                ));
                continue;
            }
        };
        seen_entries.insert(entry_path.clone());
        if untrusted_workspace {
            diagnostics.push(WorkflowDiagnostic::ignored(
                entry_path,
                Some(name),
                "workspace workflow ignored because trust_project is false",
            ));
            continue;
        }
        found.insert(
            name.clone(),
            WorkflowDescriptor {
                name,
                description: entry.description,
                entry_path,
                source: source.clone(),
                timeout_ms: entry.timeout_ms,
                parameters: entry.parameters,
            },
        );
    }
}

fn scan_loose_file(
    path: &Path,
    root: &Path,
    source: &WorkflowSource,
    untrusted_workspace: bool,
    seen_entries: &HashSet<PathBuf>,
    found: &mut BTreeMap<String, WorkflowDescriptor>,
    diagnostics: &mut Vec<WorkflowDiagnostic>,
) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        diagnostics.push(WorkflowDiagnostic::warning(
            path.to_path_buf(),
            None,
            "skipping symlinked workflow script",
        ));
        return;
    }
    if !meta.is_file() {
        return;
    }
    let canon_root = match fs::canonicalize(root) {
        Ok(canon) => canon,
        Err(err) => {
            diagnostics.push(WorkflowDiagnostic::error(
                path.to_path_buf(),
                None,
                format!("invalid discovery root: {err}"),
            ));
            return;
        }
    };
    let canon_path = match fs::canonicalize(path) {
        Ok(canon) => canon,
        Err(err) => {
            diagnostics.push(WorkflowDiagnostic::error(
                path.to_path_buf(),
                None,
                format!("failed to resolve workflow path: {err}"),
            ));
            return;
        }
    };
    if !canon_path.starts_with(&canon_root) {
        diagnostics.push(WorkflowDiagnostic::error(
            path.to_path_buf(),
            None,
            format!(
                "workflow script escapes discovery root `{}`",
                root.display()
            ),
        ));
        return;
    }
    if seen_entries.contains(&canon_path) {
        return;
    }
    let content = match fs::read_to_string(&canon_path) {
        Ok(content) => content,
        Err(err) => {
            diagnostics.push(WorkflowDiagnostic::error(
                canon_path,
                None,
                format!("failed to read workflow script: {err}"),
            ));
            return;
        }
    };
    let header = parse_header_comments(&content);
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let raw_name = header.name.unwrap_or(fallback_name);
    let name = match validate_workflow_name(&raw_name) {
        Ok(name) => name,
        Err(msg) => {
            diagnostics.push(WorkflowDiagnostic::error(canon_path, Some(raw_name), msg));
            return;
        }
    };
    if let Some(warning) = header.timeout_warning {
        diagnostics.push(WorkflowDiagnostic::warning(
            canon_path.clone(),
            Some(name.clone()),
            warning,
        ));
    }
    if untrusted_workspace {
        diagnostics.push(WorkflowDiagnostic::ignored(
            canon_path,
            Some(name),
            "workspace workflow ignored because trust_project is false",
        ));
        return;
    }
    found.insert(
        name.clone(),
        WorkflowDescriptor {
            name,
            description: header.description.unwrap_or_default(),
            entry_path: canon_path,
            source: source.clone(),
            timeout_ms: header.timeout_ms,
            parameters: None,
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn scan_directory(
    dir: &Path,
    repo_root: Option<&Path>,
    source: &WorkflowSource,
    untrusted_workspace: bool,
    found: &mut BTreeMap<String, WorkflowDescriptor>,
    diagnostics: &mut Vec<WorkflowDiagnostic>,
) {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if dir_meta.file_type().is_symlink() {
        diagnostics.push(WorkflowDiagnostic::warning(
            dir.to_path_buf(),
            None,
            "skipping symlinked workflow directory",
        ));
        return;
    }
    if !dir_meta.is_dir() {
        return;
    }
    let Some(root) = confinement_root_for(dir, repo_root) else {
        return;
    };
    let mut seen_entries = HashSet::new();
    let manifest_path = dir.join(DEFAULT_WORKFLOWS_MANIFEST_FILENAME);
    if fs::symlink_metadata(&manifest_path).is_ok() {
        scan_manifest_file(
            &manifest_path,
            &root,
            source,
            untrusted_workspace,
            &mut seen_entries,
            found,
            diagnostics,
        );
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut lua_files = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let is_lua = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"));
        if is_lua {
            lua_files.push(path);
        }
    }
    lua_files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    for path in lua_files {
        scan_loose_file(
            &path,
            &root,
            source,
            untrusted_workspace,
            &seen_entries,
            found,
            diagnostics,
        );
    }
}

/// Statically discover workflows from package entries, global directories, and
/// workspace directories without executing any Lua code.
///
/// Precedence is `Workspace` > `Global` > `Package`. Workspace directories are
/// gated strictly on `config.trust_project`; untrusted workspace entries emit
/// [`WorkflowDiagnosticSeverity::Ignored`] diagnostics.
pub fn discover_workflows(config: &WorkflowDiscoveryConfig) -> WorkflowDiscoveryReport {
    let mut found: BTreeMap<String, WorkflowDescriptor> = BTreeMap::new();
    let mut diagnostics = Vec::new();

    for (package_id, path) in &config.package_entries {
        let source = WorkflowSource::Package {
            package_id: package_id.clone(),
        };
        let Ok(meta) = fs::symlink_metadata(path) else {
            diagnostics.push(WorkflowDiagnostic::warning(
                path.clone(),
                None,
                format!("package workflow path missing for `{package_id}`"),
            ));
            continue;
        };
        if meta.file_type().is_symlink() {
            diagnostics.push(WorkflowDiagnostic::error(
                path.clone(),
                None,
                format!("package workflow path for `{package_id}` must not be a symlink"),
            ));
            continue;
        }
        if meta.is_dir() {
            scan_directory(
                path,
                config.repo_root.as_deref(),
                &source,
                false,
                &mut found,
                &mut diagnostics,
            );
        } else if meta.is_file() {
            let Some(parent) = path.parent() else {
                continue;
            };
            let is_manifest = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == DEFAULT_WORKFLOWS_MANIFEST_FILENAME);
            let mut seen = HashSet::new();
            if is_manifest {
                scan_manifest_file(
                    path,
                    parent,
                    &source,
                    false,
                    &mut seen,
                    &mut found,
                    &mut diagnostics,
                );
            } else {
                scan_loose_file(
                    path,
                    parent,
                    &source,
                    false,
                    &seen,
                    &mut found,
                    &mut diagnostics,
                );
            }
        }
    }

    for dir in &config.global_dirs {
        scan_directory(
            dir,
            None,
            &WorkflowSource::Global,
            false,
            &mut found,
            &mut diagnostics,
        );
    }

    let untrusted = !config.trust_project;
    for dir in &config.workspace_dirs {
        scan_directory(
            dir,
            config.repo_root.as_deref(),
            &WorkflowSource::Workspace,
            untrusted,
            &mut found,
            &mut diagnostics,
        );
    }

    WorkflowDiscoveryReport {
        workflows: found.into_values().collect(),
        diagnostics,
    }
}
