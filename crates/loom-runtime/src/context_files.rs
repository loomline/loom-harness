//! Generic instruction/context file loading.
//!
//! Hosts declare which files to load through a [`ContextFilePolicy`] instead
//! of naming any application default. The loader takes an explicit workspace
//! root, optional user config directory, and explicit project trust. It never
//! follows symlinks or reads non-regular files, ignores unreadable or
//! non-UTF-8 files, and caps rendered section bodies at a caller-selected byte
//! limit on a UTF-8 character boundary.

use std::collections::HashSet;
#[cfg(unix)]
use std::fs::File;
#[cfg(not(unix))]
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use loom_core::PromptSection;

/// Default byte cap for a rendered section body.
pub const DEFAULT_CONTEXT_MAX_BYTES: usize = 32 * 1024;
/// Hard safety read cap for `max_bytes: None` entries so sparse or gigantic
/// files cannot trigger OOM.
const MAX_UNBOUNDED_CONTEXT_FILE_BYTES: usize = 4 * 1024 * 1024;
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FileIdentity {
    #[cfg(unix)]
    Inode { dev: u64, ino: u64 },
    #[cfg(not(unix))]
    CanonicalPath(PathBuf),
}

struct LoadedFile {
    path: PathBuf,
    contents: String,
    is_user: bool,
    read_truncated: bool,
}

fn validate_relative_file_name(file_name: &str) -> Option<Vec<std::ffi::OsString>> {
    let rel = Path::new(file_name);
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) if !seg.is_empty() => parts.push(seg.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            Component::Normal(_) => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// Open a regular file under `base_dir` at relative `file_name` without
/// following symlinks at the leaf or any intermediate component of `file_name`.
///
/// On Unix, walks every intermediate relative segment with `openat(...,
/// O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and opens the leaf with
/// `openat(..., O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)`, verifying
/// `file.metadata().is_file()` on the opened FD itself to eliminate both
/// intermediate-directory and leaf symlink TOCTOU races.
#[cfg(unix)]
fn open_regular_file_nofollow(
    base_dir: &Path,
    file_name: &str,
) -> Option<(PathBuf, File, FileIdentity)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let segments = validate_relative_file_name(file_name)?;
    let c_base = CString::new(base_dir.as_os_str().as_bytes()).ok()?;
    // `base_dir` itself may sit under OS-level symlinks (e.g. `/var -> /private/var`
    // on macOS), so only the relative segments inside `file_name` require O_NOFOLLOW.
    let base_fd = unsafe {
        libc::open(
            c_base.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if base_fd < 0 {
        return None;
    }
    let mut dir_file = unsafe { File::from_raw_fd(base_fd) };
    let mut display_path = base_dir.to_path_buf();

    for dir_seg in &segments[..segments.len() - 1] {
        let c_seg = CString::new(dir_seg.as_bytes()).ok()?;
        let next_fd = unsafe {
            libc::openat(
                dir_file.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return None;
        }
        dir_file = unsafe { File::from_raw_fd(next_fd) };
        display_path.push(dir_seg);
    }

    let leaf_seg = &segments[segments.len() - 1];
    let c_leaf = CString::new(leaf_seg.as_bytes()).ok()?;
    // O_NOFOLLOW prevents leaf symlink TOCTOU; O_NONBLOCK prevents hanging if
    // the leaf is swapped with a FIFO before `is_file()` runs.
    let leaf_fd = unsafe {
        libc::openat(
            dir_file.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if leaf_fd < 0 {
        return None;
    }
    let file = unsafe { File::from_raw_fd(leaf_fd) };
    display_path.push(leaf_seg);

    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let identity = FileIdentity::Inode {
        dev: meta.dev(),
        ino: meta.ino(),
    };
    Some((display_path, file, identity))
}

#[cfg(not(unix))]
fn open_regular_file_nofollow(
    base_dir: &Path,
    file_name: &str,
) -> Option<(PathBuf, File, FileIdentity)> {
    let segments = validate_relative_file_name(file_name)?;
    let mut current = base_dir.to_path_buf();
    for dir_seg in &segments[..segments.len() - 1] {
        current.push(dir_seg);
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    current.push(&segments[segments.len() - 1]);

    let meta = fs::symlink_metadata(&current).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let file = OpenOptions::new().read(true).open(&current).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let identity =
        FileIdentity::CanonicalPath(fs::canonicalize(&current).unwrap_or_else(|_| current.clone()));
    Some((current, file, identity))
}

/// Bounded streaming UTF-8 read from an already-opened regular file descriptor.
///
/// Reads at most `limit + 1` bytes (or `MAX_UNBOUNDED_CONTEXT_FILE_BYTES + 1`
/// when `max_bytes` is `None`) so sparse or gigantic files cannot OOM the host.
/// Gracefully handles multi-byte UTF-8 characters split at the read cap while
/// still rejecting genuinely non-UTF-8 files.
fn read_bounded_utf8(file: File, max_bytes: Option<usize>) -> Option<(String, bool)> {
    let cap_bytes = max_bytes.unwrap_or(MAX_UNBOUNDED_CONTEXT_FILE_BYTES);
    let read_limit = cap_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(read_limit.min(DEFAULT_CONTEXT_MAX_BYTES + 1));
    file.take(read_limit as u64).read_to_end(&mut buf).ok()?;

    let read_truncated = buf.len() > cap_bytes;
    let valid_len = match std::str::from_utf8(&buf) {
        Ok(_) => {
            if read_truncated {
                // Trim back to at most `cap_bytes` on a UTF-8 char boundary.
                let mut end = cap_bytes.min(buf.len());
                while end > 0 && (buf[end] & 0b1100_0000) == 0b1000_0000 {
                    end -= 1;
                }
                end
            } else {
                buf.len()
            }
        }
        Err(err) if read_truncated && err.error_len().is_none() => {
            // Valid UTF-8 up to an incomplete trailing multi-byte sequence cut
            // short by `Read::take`.
            err.valid_up_to().min(cap_bytes)
        }
        Err(_) => return None,
    };

    buf.truncate(valid_len);
    let contents = String::from_utf8(buf).ok()?;
    Some((contents, read_truncated))
}

fn floor_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_body(body: String, max_bytes: Option<usize>, read_truncated: bool) -> (String, bool) {
    let Some(max_bytes) = max_bytes else {
        if !read_truncated {
            return (body, false);
        }
        let mut truncated = body;
        truncated.push_str(CONTEXT_TRUNCATED_MARKER);
        return (truncated, true);
    };
    if !read_truncated && body.len() <= max_bytes {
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

fn merged_header(path: &Path) -> String {
    format!("# {}\n", path.display())
}

fn write_sliced_section(out: &mut String, header: &str, contents: &str, limit: usize) -> bool {
    if limit == 0 {
        return false;
    }
    if limit <= header.len() {
        let slice = floor_utf8_prefix(header, limit);
        if slice.is_empty() {
            return false;
        }
        out.push_str(slice);
        return true;
    }
    out.push_str(header);
    let body_budget = limit - header.len();
    out.push_str(floor_utf8_prefix(contents, body_budget));
    true
}

/// Render and budget merged ancestor files (`[user_config?, outermost, ...,
/// workspace]`) without cloning full intermediate bodies so the final body
/// (including `"\n[context truncated]"`) is strictly `<= max_bytes`.
///
/// When over budget, retains user global config and workspace-nearest files
/// first, then nearer ancestors, trimming or dropping outermost ancestors
/// first. Retained sections are reassembled in canonical display order (user
/// global config first, then retained ancestors outermost-to-workspace) so
/// workspace-nearest rules always appear last.
fn render_and_truncate_merged(
    entries: &[LoadedFile],
    max_bytes: Option<usize>,
) -> (String, Vec<PathBuf>, bool) {
    let sep_len = 2usize; // "\n\n"
    let headers: Vec<String> = entries.iter().map(|e| merged_header(&e.path)).collect();
    let section_lens: Vec<usize> = entries
        .iter()
        .zip(&headers)
        .map(|(e, h)| h.len().saturating_add(e.contents.len()))
        .collect();
    let any_read_truncated = entries.iter().any(|e| e.read_truncated);
    let total_len = section_lens
        .iter()
        .copied()
        .sum::<usize>()
        .saturating_add(entries.len().saturating_sub(1).saturating_mul(sep_len));

    if !any_read_truncated && max_bytes.is_none_or(|cap| total_len <= cap) {
        let mut body = String::with_capacity(total_len);
        for (idx, (entry, header)) in entries.iter().zip(&headers).enumerate() {
            if idx > 0 {
                body.push_str("\n\n");
            }
            body.push_str(header);
            body.push_str(&entry.contents);
        }
        let all_files = entries.iter().map(|e| e.path.clone()).collect();
        return (body, all_files, false);
    }

    let Some(max_bytes) = max_bytes else {
        let mut body =
            String::with_capacity(total_len.saturating_add(CONTEXT_TRUNCATED_MARKER.len()));
        for (idx, (entry, header)) in entries.iter().zip(&headers).enumerate() {
            if idx > 0 {
                body.push_str("\n\n");
            }
            body.push_str(header);
            body.push_str(&entry.contents);
        }
        body.push_str(CONTEXT_TRUNCATED_MARKER);
        let all_files = entries.iter().map(|e| e.path.clone()).collect();
        return (body, all_files, true);
    };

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
    let user_idx = entries
        .first()
        .and_then(|entry| entry.is_user.then_some(0usize));
    let first_ancestor_idx = usize::from(user_idx.is_some());
    let ancestor_count = entries.len().saturating_sub(first_ancestor_idx);
    let nearest_idx = (ancestor_count > 0).then(|| entries.len() - 1);

    // `(original_idx, byte_limit)` selections without cloning full file contents.
    let mut chosen: Vec<(usize, usize)> = Vec::new();
    let mut remaining = content_budget;

    match (user_idx, nearest_idx) {
        (Some(u_idx), Some(n_idx)) => {
            let u_len = section_lens[u_idx];
            let n_len = section_lens[n_idx];
            let pair_len = u_len.saturating_add(sep_len).saturating_add(n_len);
            if pair_len <= remaining {
                chosen.push((u_idx, u_len));
                chosen.push((n_idx, n_len));
                remaining -= pair_len;
                for idx in (first_ancestor_idx..n_idx).rev() {
                    let needed = sep_len.saturating_add(section_lens[idx]);
                    if needed <= remaining {
                        chosen.push((idx, section_lens[idx]));
                        remaining -= needed;
                    } else if remaining > sep_len.saturating_add(headers[idx].len()) {
                        chosen.push((idx, remaining - sep_len));
                        break;
                    } else {
                        break;
                    }
                }
            } else {
                let available = remaining.saturating_sub(sep_len);
                let half = available / 2;
                let (u_budget, n_budget) = if u_len <= half {
                    (u_len, available.saturating_sub(u_len))
                } else if n_len <= half {
                    (available.saturating_sub(n_len), n_len)
                } else {
                    (half, available.saturating_sub(half))
                };
                if u_budget > 0 {
                    chosen.push((u_idx, u_budget));
                }
                if n_budget > 0 {
                    chosen.push((n_idx, n_budget));
                }
            }
        }
        (Some(u_idx), None) => {
            let limit = section_lens[u_idx].min(remaining);
            if limit > 0 {
                chosen.push((u_idx, limit));
            }
        }
        (None, Some(n_idx)) => {
            for idx in (0..=n_idx).rev() {
                let sep = if chosen.is_empty() { 0 } else { sep_len };
                let needed = sep.saturating_add(section_lens[idx]);
                if needed <= remaining {
                    chosen.push((idx, section_lens[idx]));
                    remaining -= needed;
                } else if chosen.is_empty() {
                    if remaining > 0 {
                        chosen.push((idx, remaining));
                    }
                    break;
                } else if remaining > sep.saturating_add(headers[idx].len()) {
                    chosen.push((idx, remaining - sep));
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
    chosen.sort_by_key(|(idx, _)| *idx);
    let mut files = Vec::with_capacity(chosen.len());
    let mut body = String::with_capacity(max_bytes);
    for (idx, limit) in chosen {
        let mut piece = String::new();
        if write_sliced_section(&mut piece, &headers[idx], &entries[idx].contents, limit) {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&piece);
            files.push(entries[idx].path.clone());
        }
    }
    body.push_str(CONTEXT_TRUNCATED_MARKER);
    (body, files, true)
}

fn load_merged_ancestors(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    file_name: &str,
    include_workspace: bool,
    max_bytes: Option<usize>,
) -> Vec<LoadedFile> {
    let mut loaded = Vec::new();
    let mut seen: HashSet<FileIdentity> = HashSet::new();
    if let Some(config_dir) = user_config_dir
        && let Some((path, file, identity)) = open_regular_file_nofollow(config_dir, file_name)
        && let Some((contents, read_truncated)) = read_bounded_utf8(file, max_bytes)
    {
        seen.insert(identity);
        loaded.push(LoadedFile {
            path,
            contents,
            is_user: true,
            read_truncated,
        });
    }
    if include_workspace {
        // Outermost ancestor first so closer, more specific files read last.
        let ancestors: Vec<&Path> = workspace.ancestors().collect();
        for dir in ancestors.into_iter().rev() {
            let Some((path, file, identity)) = open_regular_file_nofollow(dir, file_name) else {
                continue;
            };
            if !seen.insert(identity) {
                continue;
            }
            let Some((contents, read_truncated)) = read_bounded_utf8(file, max_bytes) else {
                continue;
            };
            loaded.push(LoadedFile {
                path,
                contents,
                is_user: false,
                read_truncated,
            });
        }
    }
    loaded
}

fn load_nearest(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    file_name: &str,
    include_workspace: bool,
    max_bytes: Option<usize>,
) -> Option<LoadedFile> {
    if include_workspace {
        for dir in workspace.ancestors() {
            if let Some((path, file, _)) = open_regular_file_nofollow(dir, file_name)
                && let Some((contents, read_truncated)) = read_bounded_utf8(file, max_bytes)
            {
                return Some(LoadedFile {
                    path,
                    contents,
                    is_user: false,
                    read_truncated,
                });
            }
        }
    }
    let config_dir = user_config_dir?;
    let (path, file, _) = open_regular_file_nofollow(config_dir, file_name)?;
    let (contents, read_truncated) = read_bounded_utf8(file, max_bytes)?;
    Some(LoadedFile {
        path,
        contents,
        is_user: true,
        read_truncated,
    })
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
            let entries = load_merged_ancestors(
                workspace,
                user_config_dir,
                &entry.file_name,
                include_workspace,
                entry.max_bytes,
            );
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
            let loaded = load_nearest(
                workspace,
                user_config_dir,
                &entry.file_name,
                include_workspace,
                entry.max_bytes,
            )?;
            let (body, truncated) =
                truncate_body(loaded.contents, entry.max_bytes, loaded.read_truncated);
            Some(LoadedContextSection {
                id: entry.id.clone(),
                title: entry.title.clone(),
                body,
                files: vec![loaded.path],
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
