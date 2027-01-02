//! Regression tests for explicit skill root specifications, pure ancestor
//! root collection, and versioned skill directory layouts.

use std::fs;
use std::path::{Path, PathBuf};

use loom_layout::WorkspaceLayout;
use loom_resources::{
    ResourceDiagnosticCode, ResourceDiagnosticSeverity, ResourceLoadOptions, SkillOriginScope,
    SkillRootSpec, collect_ancestor_skill_roots, load_resources_with_options,
};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(dir: &Path, name: Option<&str>, description: &str, body: &str) {
    let name_line = name.map(|n| format!("name: {n}\n")).unwrap_or_default();
    write_file(
        &dir.join("SKILL.md"),
        &format!("---\n{name_line}description: {description}\n---\n{body}\n"),
    );
}

#[test]
fn explicit_skill_root_precedence_and_ancestor_ordering() {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    let middle = repo.join("packages");
    let workspace = middle.join("app");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    // Pure ancestor helper returns empty when workspace equals, escapes, or boundary is empty.
    assert!(
        collect_ancestor_skill_roots(
            &repo,
            &repo,
            &["legacy-skills", "shared-skills"],
            SkillOriginScope::Project,
            100,
            true,
        )
        .is_empty()
    );
    assert!(
        collect_ancestor_skill_roots(
            dir.path(),
            &repo,
            &["shared-skills"],
            SkillOriginScope::Project,
            100,
            true,
        )
        .is_empty()
    );
    assert!(
        collect_ancestor_skill_roots(
            &workspace,
            Path::new(""),
            &["shared-skills"],
            SkillOriginScope::Project,
            100,
            true,
        )
        .is_empty(),
        "empty boundary_root must return empty rather than walking to filesystem root"
    );
    assert!(
        collect_ancestor_skill_roots(
            &repo.join("packages/../../outside"),
            &repo,
            &["shared-skills"],
            SkillOriginScope::Project,
            100,
            true,
        )
        .is_empty(),
        "lexical ParentDir escape out of boundary_root must return empty"
    );
    assert!(
        collect_ancestor_skill_roots(
            &repo.join("packages/.."),
            &repo,
            &["shared-skills"],
            SkillOriginScope::Project,
            100,
            true,
        )
        .is_empty(),
        "workspace lexically normalizing to boundary_root must return empty"
    );

    // Ancestor roots walk strictly outermost -> innermost, excluding workspace itself,
    // preserving subdir order with monotonically increasing precedence.
    let subdirs = ["legacy-skills", "shared-skills", "local-skills"];
    let ancestors = collect_ancestor_skill_roots(
        &workspace,
        &repo,
        &subdirs,
        SkillOriginScope::Project,
        100,
        true,
    );
    assert_eq!(ancestors.len(), 6);
    let expected_paths = vec![
        repo.join("legacy-skills"),
        repo.join("shared-skills"),
        repo.join("local-skills"),
        middle.join("legacy-skills"),
        middle.join("shared-skills"),
        middle.join("local-skills"),
    ];
    let actual_paths: Vec<PathBuf> = ancestors.iter().map(|s| s.path.clone()).collect();
    assert_eq!(actual_paths, expected_paths);
    let precedences: Vec<u32> = ancestors.iter().map(|s| s.precedence).collect();
    assert_eq!(precedences, vec![100, 101, 102, 103, 104, 105]);
    assert!(ancestors.iter().all(|s| s.requires_project_trust));
    assert!(
        ancestors
            .iter()
            .all(|s| s.origin_scope == SkillOriginScope::Project)
    );

    // Populate skills across outer ancestor, inner ancestor, and workspace local layout.
    write_skill(
        &repo.join("legacy-skills/layered"),
        Some("layered"),
        "repo-legacy",
        "b0",
    );
    write_skill(
        &repo.join("shared-skills/layered"),
        Some("layered"),
        "repo-shared",
        "b1",
    );
    write_skill(
        &middle.join("legacy-skills/layered"),
        Some("layered"),
        "middle-legacy",
        "b2",
    );
    write_skill(
        &repo.join("shared-skills/only-root"),
        Some("only-root"),
        "from-repo-root",
        "r",
    );
    write_skill(
        &workspace.join(".state/skills/layered"),
        Some("layered"),
        "workspace-local",
        "local",
    );

    // Explicit high-precedence root registered BEFORE a lower-precedence root still wins.
    let explicit_high = dir.path().join("explicit-high");
    let explicit_low = dir.path().join("explicit-low");
    write_skill(&explicit_high.join("prio"), Some("prio"), "high-wins", "h");
    write_skill(&explicit_low.join("prio"), Some("prio"), "low-loses", "l");

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let options = ResourceLoadOptions::new()
        .with_skill_roots(ancestors)
        .with_skill_root(SkillRootSpec::flat(
            &explicit_high,
            SkillOriginScope::User,
            50,
            false,
        ))
        .with_skill_root(SkillRootSpec::flat(
            &explicit_low,
            SkillOriginScope::User,
            10,
            false,
        ));

    let trusted = load_resources_with_options(&layout, true, &options);
    assert_eq!(
        trusted.skill("layered").unwrap().description,
        "workspace-local"
    );
    assert_eq!(
        trusted.skill("only-root").unwrap().description,
        "from-repo-root"
    );
    assert_eq!(trusted.skill("prio").unwrap().description, "high-wins");

    // Removing workspace local lets inner ancestor win over outer ancestor.
    fs::remove_dir_all(workspace.join(".state/skills/layered")).unwrap();
    let without_local = load_resources_with_options(&layout, true, &options);
    assert_eq!(
        without_local.skill("layered").unwrap().description,
        "middle-legacy"
    );

    // Untrusted skips all project ancestor roots with UntrustedSkipped diagnostics.
    let untrusted = load_resources_with_options(&layout, false, &options);
    assert!(untrusted.skill("layered").is_none());
    assert!(untrusted.skill("only-root").is_none());
    assert_eq!(untrusted.skill("prio").unwrap().description, "high-wins");
    assert!(
        untrusted
            .diagnostics
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::UntrustedSkipped)
    );
}

#[test]
fn versioned_layout_channel_priority_and_custom_channel() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let versioned_root = dir.path().join("versioned");
    fs::create_dir_all(&workspace).unwrap();

    write_skill(
        &versioned_root.join("deploy/9.0.0"),
        Some("deploy"),
        "from-semver",
        "semver body",
    );
    write_skill(
        &versioned_root.join("deploy/stable"),
        None,
        "from-stable-channel",
        "stable body",
    );
    write_skill(
        &versioned_root.join("deploy/canary"),
        Some("deploy"),
        "from-canary-channel",
        "canary body",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    let stable_opts = ResourceLoadOptions::new().with_skill_root(SkillRootSpec::versioned(
        &versioned_root,
        SkillOriginScope::User,
        10,
        false,
        "stable",
    ));
    let stable_set = load_resources_with_options(&layout, false, &stable_opts);
    let deploy = stable_set.skill("deploy").expect("deploy skill");
    assert_eq!(deploy.description, "from-stable-channel");
    assert_eq!(
        deploy.filesystem_directory(),
        Some(
            fs::canonicalize(versioned_root.join("deploy/stable"))
                .unwrap()
                .as_path()
        )
    );

    let canary_opts = ResourceLoadOptions::new().with_skill_root(SkillRootSpec::versioned(
        &versioned_root,
        SkillOriginScope::User,
        10,
        false,
        "canary",
    ));
    let canary_set = load_resources_with_options(&layout, false, &canary_opts);
    let deploy_canary = canary_set.skill("deploy").expect("deploy canary skill");
    assert_eq!(deploy_canary.description, "from-canary-channel");
    assert_eq!(
        deploy_canary.filesystem_directory(),
        Some(
            fs::canonicalize(versioned_root.join("deploy/canary"))
                .unwrap()
                .as_path()
        )
    );
}

#[test]
fn versioned_layout_semver_selection_and_package_identity() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let root = dir.path().join("versioned");
    fs::create_dir_all(&workspace).unwrap();

    // 1. Stable versions beat prereleases even when prerelease has a higher major version.
    write_skill(&root.join("analyzer/1.2.0"), None, "ver-1-2-0", "body");
    write_skill(&root.join("analyzer/1.10.0"), None, "ver-1-10-0", "body");
    write_skill(
        &root.join("analyzer/2.0.0-alpha.1"),
        None,
        "ver-2-0-0-alpha",
        "body",
    );
    write_file(&root.join("analyzer/docs/README.md"), "helper");
    write_file(&root.join(".hidden/1.0.0/SKILL.md"), "ignored");
    write_file(&root.join("_internal/1.0.0/SKILL.md"), "ignored");
    fs::create_dir_all(root.join("empty-package")).unwrap();

    // 2. When only prereleases exist, the highest prerelease wins.
    write_skill(
        &root.join("preview-tool/1.0.0-beta.1"),
        None,
        "pre-low",
        "body",
    );
    write_skill(
        &root.join("preview-tool/2.0.0-alpha.1"),
        None,
        "pre-mid",
        "body",
    );
    write_skill(
        &root.join("preview-tool/2.0.0-rc.1"),
        None,
        "pre-high",
        "body",
    );

    // 3. Explicit name equal to version directory (not package name) must be rejected.
    write_skill(
        &root.join("mismatch-pkg/1.0.0"),
        Some("1.0.0"),
        "bad name",
        "body",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let options = ResourceLoadOptions::new().with_skill_root(SkillRootSpec::versioned(
        &root,
        SkillOriginScope::User,
        10,
        false,
        "stable",
    ));
    let set = load_resources_with_options(&layout, false, &options);

    assert_eq!(set.skills.len(), 2, "{:?}", set.skills);

    let analyzer = set.skill("analyzer").expect("analyzer skill");
    assert_eq!(analyzer.description, "ver-1-10-0");
    assert_eq!(
        analyzer.filesystem_directory(),
        Some(
            fs::canonicalize(root.join("analyzer/1.10.0"))
                .unwrap()
                .as_path()
        )
    );

    let preview = set.skill("preview-tool").expect("preview-tool skill");
    assert_eq!(preview.description, "pre-high");
    assert_eq!(
        preview.filesystem_directory(),
        Some(
            fs::canonicalize(root.join("preview-tool/2.0.0-rc.1"))
                .unwrap()
                .as_path()
        )
    );

    assert!(set.skill("mismatch-pkg").is_none());
    assert!(set.skill("1.0.0").is_none());
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("mismatch-pkg/1.0.0/SKILL.md")),
        "expected name mismatch error: {:?}",
        set.errors
    );
    assert!(
        !set.diagnostics
            .iter()
            .any(|d| d.path.to_string_lossy().contains("empty-package")),
        "empty non-versioned package dir should be silently skipped: {:?}",
        set.diagnostics
    );
}

#[test]
fn versioned_layout_fails_closed_on_broken_symlink_or_non_dir_highest_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let root = dir.path().join("versioned");
    fs::create_dir_all(&workspace).unwrap();

    // 1. Highest SemVer has invalid frontmatter -> must NOT fall back to valid 1.0.0.
    write_skill(
        &root.join("broken-latest/1.0.0"),
        Some("broken-latest"),
        "old-good",
        "body",
    );
    write_file(
        &root.join("broken-latest/2.0.0/SKILL.md"),
        "---\nname: [invalid yaml\n---\nbody\n",
    );

    // 2. Highest SemVer directory is missing SKILL.md -> must NOT fall back to 1.0.0.
    write_skill(
        &root.join("missing-latest/1.0.0"),
        Some("missing-latest"),
        "old-good",
        "body",
    );
    fs::create_dir_all(root.join("missing-latest/2.0.0")).unwrap();

    // 3. Broken `stable/` channel directory -> fails closed, must NOT fall back to 1.0.0.
    write_skill(
        &root.join("broken-channel/1.0.0"),
        Some("broken-channel"),
        "old-good",
        "body",
    );
    write_file(
        &root.join("broken-channel/stable/SKILL.md"),
        "---\nname: wrong-name\ndescription: mismatch\n---\nbody\n",
    );

    // 4. Highest SemVer is a regular file (not a directory) -> fails closed, must NOT fall back.
    write_skill(
        &root.join("file-latest/1.0.0"),
        Some("file-latest"),
        "old-good",
        "body",
    );
    write_file(&root.join("file-latest/2.0.0"), "not a directory");

    // 5. Symlinked channel directory and symlinked highest SemVer -> both fail closed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        write_skill(
            &root.join("symlink-channel/1.0.0"),
            Some("symlink-channel"),
            "old-good",
            "body",
        );
        symlink(
            root.join("symlink-channel/1.0.0"),
            root.join("symlink-channel/stable"),
        )
        .unwrap();

        let outside = dir.path().join("outside-target");
        write_skill(&outside, Some("symlink-latest"), "outside", "body");
        write_skill(
            &root.join("symlink-latest/1.0.0"),
            Some("symlink-latest"),
            "old-good",
            "body",
        );
        symlink(&outside, root.join("symlink-latest/2.0.0")).unwrap();
    }

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let options = ResourceLoadOptions::new().with_skill_root(SkillRootSpec::versioned(
        &root,
        SkillOriginScope::User,
        10,
        false,
        "stable",
    ));
    let set = load_resources_with_options(&layout, false, &options);

    assert!(set.skill("broken-latest").is_none());
    assert!(set.skill("missing-latest").is_none());
    assert!(set.skill("broken-channel").is_none());
    assert!(
        set.skill("file-latest").is_none(),
        "regular file at highest SemVer 2.0.0 must fail closed without falling back to 1.0.0"
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("file-latest/2.0.0") && e.message.contains("not a directory")),
        "{:?}",
        set.errors
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("broken-channel/stable/SKILL.md"))
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("broken-latest/2.0.0/SKILL.md"))
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("missing-latest/2.0.0/SKILL.md"))
    );
    assert!(set.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::MissingSkillFile
            && d.severity == ResourceDiagnosticSeverity::Error
            && d.path.ends_with("missing-latest/2.0.0/SKILL.md")
    }));

    #[cfg(unix)]
    {
        assert!(set.skill("symlink-channel").is_none());
        assert!(set.errors.iter().any(|e| {
            e.path.ends_with("symlink-channel/stable") && e.message.contains("symbolic link")
        }));
        assert!(
            set.skill("symlink-latest").is_none(),
            "symlink at highest SemVer 2.0.0 must fail closed without falling back to 1.0.0"
        );
        assert!(set.errors.iter().any(|e| {
            e.path.ends_with("symlink-latest/2.0.0") && e.message.contains("symbolic link")
        }));
    }
}

#[cfg(unix)]
#[test]
fn allow_symlinks_controls_nested_flat_and_versioned_skill_directories() {
    use std::os::unix::fs::symlink;

    use loom_resources::ManifestSpec;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    // Manifest flat root with symlinked intermediate directory.
    let outside_nested_group = dir.path().join("outside-nested-group");
    write_skill(
        &outside_nested_group.join("leaf-skill"),
        Some("leaf-skill"),
        "nested-via-symlink",
        "body",
    );
    let flat_root = dir.path().join("flat-manifest-root");
    fs::create_dir_all(flat_root.join("category")).unwrap();
    symlink(
        &outside_nested_group,
        flat_root.join("category/linked-group"),
    )
    .unwrap();
    let manifest_path = dir.path().join("skills.json");
    write_file(
        &manifest_path,
        &serde_json::json!({ "entries": ["flat-manifest-root"] }).to_string(),
    );

    // Versioned root with symlinked package, channel, and SemVer directories.
    let versioned_root = dir.path().join("versioned-symlinks");
    fs::create_dir_all(&versioned_root).unwrap();

    let outside_pkg = dir.path().join("outside-pkg");
    write_skill(
        &outside_pkg.join("1.0.0"),
        Some("linked-pkg"),
        "pkg-via-symlink",
        "body",
    );
    symlink(&outside_pkg, versioned_root.join("linked-pkg")).unwrap();

    let outside_chan = dir.path().join("outside-chan");
    write_skill(&outside_chan, Some("chan-pkg"), "chan-via-symlink", "body");
    fs::create_dir_all(versioned_root.join("chan-pkg")).unwrap();
    symlink(&outside_chan, versioned_root.join("chan-pkg/stable")).unwrap();

    let outside_ver = dir.path().join("outside-ver");
    write_skill(&outside_ver, Some("ver-pkg"), "ver-via-symlink", "body");
    write_skill(
        &versioned_root.join("ver-pkg/1.0.0"),
        Some("ver-pkg"),
        "old-version",
        "body",
    );
    symlink(&outside_ver, versioned_root.join("ver-pkg/2.0.0")).unwrap();

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let base_options = ResourceLoadOptions::new()
        .with_manifest(ManifestSpec::user(&manifest_path, 4_000, None))
        .with_skill_root(SkillRootSpec::versioned(
            &versioned_root,
            SkillOriginScope::User,
            10,
            false,
            "stable",
        ));

    // Default (`allow_symlinks = false`) rejects every symlinked directory.
    let rejected = load_resources_with_options(&layout, false, &base_options);
    assert!(rejected.skill("leaf-skill").is_none());
    assert!(rejected.skill("linked-pkg").is_none());
    assert!(rejected.skill("chan-pkg").is_none());
    assert!(rejected.skill("ver-pkg").is_none());
    assert!(
        rejected
            .errors
            .iter()
            .any(|e| e.message.contains("symbolic link")),
        "{:?}",
        rejected.errors
    );

    // Explicit `allow_symlinks = true` loads all nested flat and versioned symlinks cleanly.
    let allowed =
        load_resources_with_options(&layout, false, &base_options.with_allow_symlinks(true));
    assert!(allowed.errors.is_empty(), "{:?}", allowed.errors);
    assert_eq!(
        allowed.skill("leaf-skill").unwrap().description,
        "nested-via-symlink"
    );
    assert_eq!(
        allowed.skill("linked-pkg").unwrap().description,
        "pkg-via-symlink"
    );
    assert_eq!(
        allowed.skill("chan-pkg").unwrap().description,
        "chan-via-symlink"
    );
    assert_eq!(
        allowed.skill("ver-pkg").unwrap().description,
        "ver-via-symlink"
    );
}
