//! Optional lightweight dirty-flag watcher for skill directories and JSON
//! discovery manifests.
//!
//! Only started when `[resources] watcher_enabled = true` (user-layer only;
//! default `false`). The background task periodically computes a bounded
//! metadata fingerprint (directory entries, file sizes, and mtimes) and sets
//! the shared `AtomicBool` dirty flag when changes occur without ever mutating
//! `RuntimeSession`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use loom_core::CancellationToken;
use loom_layout::WorkspaceLayout;
use loom_resources::ResourceLoadOptions;

/// Default polling interval for the optional skills dirty-flag watcher.
pub(crate) const DEFAULT_SKILLS_WATCHER_INTERVAL: Duration = Duration::from_secs(2);

const MAX_WATCH_DEPTH: usize = 4;
const MAX_WATCH_ENTRIES: usize = 2_048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryStamp {
    is_file: bool,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
}

type Fingerprint = BTreeMap<PathBuf, EntryStamp>;

/// Handle owning a running optional skills dirty-flag watcher task.
///
/// Cancels the watcher automatically on drop so dropping `CodingHostSession`
/// stops background polling cleanly.
pub(crate) struct SkillsWatcherHandle {
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl SkillsWatcherHandle {
    /// Cancel the watcher and await task termination.
    #[cfg(test)]
    pub(crate) async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for SkillsWatcherHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Collect all skill root directories and manifest file paths watched for a
/// coding session layout and resolved [`ResourceLoadOptions`], respecting
/// project trust so untrusted project roots are never stat'd or watched.
pub(crate) fn watched_skill_paths(
    layout: &WorkspaceLayout,
    options: &ResourceLoadOptions,
    project_trusted: bool,
) -> Vec<PathBuf> {
    if !options.load_skills {
        return Vec::new();
    }
    let mut unique = BTreeSet::new();
    if options.include_agents_skills
        && let Some(dir) = &options.user_agents_skills_dir
    {
        unique.insert(dir.clone());
    }
    if let Some(dir) = layout.user_skills_dir() {
        unique.insert(dir);
    }
    if project_trusted {
        if options.include_agents_skills {
            unique.insert(layout.workspace_root().join(".agents").join("skills"));
        }
        unique.insert(layout.skills_dir());
    }
    for spec in &options.extra_skill_dirs {
        if spec.requires_trust && !project_trusted {
            continue;
        }
        unique.insert(spec.path.clone());
    }
    for spec in &options.skill_roots {
        if spec.requires_project_trust && !project_trusted {
            continue;
        }
        unique.insert(spec.path.clone());
    }
    for manifest in &options.manifests {
        if manifest.requires_project_trust && !project_trusted {
            continue;
        }
        unique.insert(manifest.path.clone());
    }
    unique.into_iter().collect()
}

/// Spawn a lightweight metadata-polling task when a Tokio runtime is active.
///
/// Computes the baseline fingerprint synchronously before returning so edits
/// performed immediately after startup trigger the dirty flag on the next tick.
pub(crate) fn try_spawn_skills_watcher(
    roots: Vec<PathBuf>,
    dirty_flag: Arc<AtomicBool>,
    cancel: CancellationToken,
    poll_interval: Duration,
) -> Option<SkillsWatcherHandle> {
    if roots.is_empty() {
        return None;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("skipping skills watcher startup: no active tokio runtime");
        return None;
    };

    let mut baseline = compute_fingerprint(&roots);
    let task_cancel = cancel.clone();
    let task = handle.spawn(async move {
        let mut interval = tokio::time::interval(poll_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so we wait one full interval before
        // rescanning after the synchronous baseline above.
        interval.tick().await;

        loop {
            tokio::select! {
                _ = task_cancel.cancelled() => break,
                _ = interval.tick() => {
                    if task_cancel.is_cancelled() {
                        break;
                    }
                    let roots_clone = roots.clone();
                    let next = tokio::task::spawn_blocking(move || compute_fingerprint(&roots_clone))
                        .await
                        .ok();
                    if task_cancel.is_cancelled() {
                        break;
                    }
                    if let Some(current) = next
                        && current != baseline
                    {
                        baseline = current;
                        dirty_flag.store(true, Ordering::Release);
                    }
                }
            }
        }
    });

    Some(SkillsWatcherHandle {
        cancel,
        task: Some(task),
    })
}

fn stamp_from_meta(meta: &fs::Metadata) -> EntryStamp {
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| (dur.as_secs(), dur.subsec_nanos()))
        .unwrap_or((0, 0));
    EntryStamp {
        is_file: meta.is_file(),
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
    }
}

fn is_ignored_dir(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(".git" | "node_modules" | "target" | "__pycache__")
    )
}

fn is_watched_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    name.eq_ignore_ascii_case("SKILL.md")
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn compute_fingerprint(roots: &[PathBuf]) -> Fingerprint {
    compute_fingerprint_with_limit(roots, MAX_WATCH_ENTRIES).0
}

fn compute_fingerprint_with_limit(roots: &[PathBuf], max_entries: usize) -> (Fingerprint, usize) {
    let mut out = BTreeMap::new();
    let mut visited = 0usize;
    for root in roots {
        if visited >= max_entries {
            break;
        }
        visited += 1;
        let Ok(meta) = fs::symlink_metadata(root) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            out.insert(root.clone(), stamp_from_meta(&meta));
        } else if meta.is_dir() {
            walk_dir(root, 0, max_entries, &mut visited, &mut out);
        }
    }
    (out, visited)
}

fn walk_dir(
    dir: &Path,
    depth: usize,
    max_entries: usize,
    visited: &mut usize,
    out: &mut Fingerprint,
) {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return;
    }
    out.insert(dir.to_path_buf(), stamp_from_meta(&dir_meta));

    if depth >= MAX_WATCH_DEPTH || *visited >= max_entries {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    // Sort directory entries deterministically by name before applying the
    // inspected-entry cap so truncation never depends on filesystem iteration
    // order across polls.
    let mut entries: Vec<(std::ffi::OsString, PathBuf)> = read_dir
        .flatten()
        .map(|entry| (entry.file_name(), entry.path()))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    for (file_name, path) in entries {
        if *visited >= max_entries {
            break;
        }
        *visited += 1;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            if is_watched_file(&path) {
                out.insert(path, stamp_from_meta(&meta));
            }
        } else if meta.is_dir() && !is_ignored_dir(&file_name) {
            walk_dir(&path, depth + 1, max_entries, visited, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn skills_watcher_marks_dirty_on_skill_md_change_and_stops_on_cancel() {
        let dir = tempdir().unwrap();
        let skills_root = dir.path().join("skills");
        let skill_md = skills_root.join("alpha").join("SKILL.md");
        fs::create_dir_all(skill_md.parent().unwrap()).unwrap();
        fs::write(
            &skill_md,
            "---\nname: alpha\ndescription: Initial\n---\nBODY 1\n",
        )
        .unwrap();

        let dirty = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let handle = try_spawn_skills_watcher(
            vec![skills_root.clone()],
            Arc::clone(&dirty),
            cancel.clone(),
            Duration::from_millis(20),
        )
        .expect("watcher should start inside tokio runtime");

        assert!(!dirty.load(Ordering::Acquire));

        // Modify SKILL.md with a longer body so both file size and mtime change.
        fs::write(
            &skill_md,
            "---\nname: alpha\ndescription: Updated description text\n---\nBODY 2 WITH MORE CONTENT\n",
        )
        .unwrap();

        let observed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if dirty.load(Ordering::Acquire) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            observed,
            "watcher must set dirty_flag after SKILL.md modification"
        );

        // Cancel and await shutdown cleanly.
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("watcher task must stop promptly on cancellation");

        // Subsequent edits after cancellation must not flip dirty_flag back on.
        dirty.store(false, Ordering::Release);
        fs::write(
            &skill_md,
            "---\nname: alpha\ndescription: Third edit after shutdown\n---\nBODY 3 LONGER STILL\n",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !dirty.load(Ordering::Acquire),
            "stopped watcher must not set dirty_flag after cancellation"
        );
    }

    #[test]
    fn watched_skill_paths_excludes_untrusted_project_roots_and_includes_when_trusted() {
        use loom_resources::{
            ManifestSpec, ResourceSource, SkillDirSpec, SkillOriginScope, SkillRootSpec,
        };

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("config");
        let user_agents = dir.path().join("home-agents-skills");
        let user_extra = dir.path().join("user-extra");
        let proj_extra = workspace.join("proj-extra");
        let user_ver = dir.path().join("user-ver");
        let proj_ver = workspace.join("proj-ver");
        let user_manifest = config_dir.join("user-manifest.json");
        let proj_manifest = workspace.join("proj-manifest.json");

        let layout = WorkspaceLayout::new(&workspace, ".loom").with_config_dir(&config_dir);
        let options = ResourceLoadOptions::new()
            .with_agents_skills(true)
            .with_user_agents_skills_dir(&user_agents)
            .with_extra_skill_dir(SkillDirSpec::new(&user_extra, ResourceSource::User, false))
            .with_extra_skill_dir(SkillDirSpec::new(
                &proj_extra,
                ResourceSource::Project,
                true,
            ))
            .with_skill_root(SkillRootSpec::versioned(
                &user_ver,
                SkillOriginScope::User,
                3_500,
                false,
                "stable",
            ))
            .with_skill_root(SkillRootSpec::versioned(
                &proj_ver,
                SkillOriginScope::Project,
                3_500,
                true,
                "stable",
            ))
            .with_manifest(ManifestSpec::user(&user_manifest, 4_000, None))
            .with_manifest(ManifestSpec::project(&proj_manifest, 4_000, &workspace));

        let untrusted = watched_skill_paths(&layout, &options, false);
        assert!(untrusted.contains(&config_dir.join("skills")));
        assert!(untrusted.contains(&user_agents));
        assert!(untrusted.contains(&user_extra));
        assert!(untrusted.contains(&user_ver));
        assert!(untrusted.contains(&user_manifest));
        assert!(!untrusted.contains(&workspace.join(".loom").join("skills")));
        assert!(!untrusted.contains(&workspace.join(".agents").join("skills")));
        assert!(!untrusted.contains(&proj_extra));
        assert!(!untrusted.contains(&proj_ver));
        assert!(!untrusted.contains(&proj_manifest));

        let trusted = watched_skill_paths(&layout, &options, true);
        assert!(trusted.contains(&config_dir.join("skills")));
        assert!(trusted.contains(&user_agents));
        assert!(trusted.contains(&user_extra));
        assert!(trusted.contains(&user_ver));
        assert!(trusted.contains(&user_manifest));
        assert!(trusted.contains(&workspace.join(".loom").join("skills")));
        assert!(trusted.contains(&workspace.join(".agents").join("skills")));
        assert!(trusted.contains(&proj_extra));
        assert!(trusted.contains(&proj_ver));
        assert!(trusted.contains(&proj_manifest));
    }

    #[test]
    fn compute_fingerprint_bounds_inspected_entries_deterministically() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("skills");
        let assets = root.join("alpha").join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(root.join("alpha").join("SKILL.md"), "---\n---\nbody\n").unwrap();
        for idx in 0..40 {
            fs::write(assets.join(format!("blob-{idx:03}.bin")), b"x").unwrap();
        }

        let (fp1, visited1) = compute_fingerprint_with_limit(std::slice::from_ref(&root), 10);
        let (fp2, visited2) = compute_fingerprint_with_limit(std::slice::from_ref(&root), 10);
        assert_eq!(visited1, 10, "must stop inspecting once cap is reached");
        assert_eq!(visited2, 10);
        assert_eq!(
            fp1, fp2,
            "sorted traversal must produce identical bounded fingerprints across polls"
        );
    }
}
