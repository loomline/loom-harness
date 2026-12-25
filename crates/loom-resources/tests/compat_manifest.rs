//! Regression tests for incremental JSON discovery manifests, inheritance
//! DAGs, confinement, symlink rejection, scoped excludes, and startup vs
//! strict reload failure policies.

use std::fs;
use std::path::Path;

use loom_layout::WorkspaceLayout;
use loom_resources::{
    DefaultResourceLoader, MAX_MANIFEST_ENTRIES, MAX_MANIFEST_FILE_BYTES,
    MAX_MANIFEST_INHERIT_DEPTH, MAX_MANIFEST_SCAN_DEPTH, ManifestSpec, ResourceDiagnosticCode,
    ResourceDiagnosticSeverity, ResourceLoadOptions, ResourceLoadRequest, ResourceLoader,
    load_resources_with_options,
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
fn manifest_incremental_entries_layouts_and_bounded_scan_depth() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_skill(
        &config.join("skills/standard"),
        Some("standard"),
        "from-standard-dir",
        "std",
    );

    let flat_root = dir.path().join("manifest-flat");
    write_skill(&flat_root.join("d1"), Some("d1"), "depth-1", "1");
    write_skill(
        &flat_root.join("a/b/c/d4"),
        Some("d4"),
        "depth-4-allowed",
        "4",
    );
    write_skill(
        &flat_root.join("a/b/c/d/d5"),
        Some("d5"),
        "depth-5-too-deep",
        "5",
    );

    let direct_skill = dir.path().join("direct-skill");
    write_skill(&direct_skill, Some("direct-skill"), "direct-entry", "dir");

    let versioned_root = dir.path().join("manifest-versioned");
    write_skill(
        &versioned_root.join("release/1.5.0"),
        None,
        "versioned-entry",
        "rel",
    );

    let manifest_path = dir.path().join("skills.json");
    write_file(
        &manifest_path,
        &serde_json::json!({
            "entries": [
                "manifest-flat",
                "direct-skill",
                {
                    "path": "manifest-versioned",
                    "layout": "versioned",
                    "channel": "stable"
                }
            ]
        })
        .to_string(),
    );

    assert_eq!(MAX_MANIFEST_SCAN_DEPTH, 4);
    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let missing_manifest = dir.path().join("optional-missing.json");
    let options = ResourceLoadOptions::new()
        .with_manifest(ManifestSpec::user(&manifest_path, 4_000, None))
        .with_manifest(ManifestSpec::user(&missing_manifest, 4_001, None));

    let set = DefaultResourceLoader::with_options(options)
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect("valid manifest and missing optional manifest should succeed");

    assert!(set.errors.is_empty(), "{:?}", set.errors);
    assert_eq!(
        set.skill("standard").unwrap().description,
        "from-standard-dir"
    );
    assert_eq!(set.skill("d1").unwrap().description, "depth-1");
    assert_eq!(set.skill("d4").unwrap().description, "depth-4-allowed");
    assert!(set.skill("d5").is_none());
    assert_eq!(
        set.skill("direct-skill").unwrap().description,
        "direct-entry"
    );
    assert_eq!(set.skill("release").unwrap().description, "versioned-entry");
}

#[test]
fn manifest_inherits_chain_diamond_precedence_cycle_and_depth_limits() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // 1. Valid 4-hop inheritance chain (m0 -> m1 -> m2 -> m3 -> m4) with child override.
    assert_eq!(MAX_MANIFEST_INHERIT_DEPTH, 4);
    write_skill(
        &dir.path().join("base-skills/shared"),
        Some("shared"),
        "from-m4-base",
        "base",
    );
    write_skill(
        &dir.path().join("child-skills/shared"),
        Some("shared"),
        "from-m0-child",
        "child",
    );
    write_skill(
        &dir.path().join("base-skills/base-only"),
        Some("base-only"),
        "from-m4",
        "b",
    );
    write_file(
        &dir.path().join("m4.json"),
        r#"{"entries": ["base-skills"]}"#,
    );
    write_file(&dir.path().join("m3.json"), r#"{"inherits": ["m4.json"]}"#);
    write_file(&dir.path().join("m2.json"), r#"{"inherits": ["m3.json"]}"#);
    write_file(&dir.path().join("m1.json"), r#"{"inherits": ["m2.json"]}"#);
    write_file(
        &dir.path().join("m0.json"),
        r#"{"inherits": ["m1.json"], "entries": ["child-skills"]}"#,
    );

    let ok_set = DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_manifest(ManifestSpec::user(
            dir.path().join("m0.json"),
            4_000,
            None,
        )),
    )
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect("depth 4 inheritance must succeed");
    assert_eq!(ok_set.skill("shared").unwrap().description, "from-m0-child");
    assert_eq!(ok_set.skill("base-only").unwrap().description, "from-m4");

    // 2. Diamond inheritance (A -> [B, C], B -> [D], C -> [D]):
    // B overrides D's `foo`; C re-inheriting D must NOT let D override B, and D's
    // entries must not be double-counted toward MAX_MANIFEST_ENTRIES.
    write_skill(
        &dir.path().join("diamond-d/foo"),
        Some("foo"),
        "from-base-d",
        "d",
    );
    write_skill(
        &dir.path().join("diamond-b/foo"),
        Some("foo"),
        "from-child-b",
        "b",
    );
    let mut d_entries = vec!["diamond-d".to_string()];
    for i in 0..80 {
        let p = dir.path().join(format!("d-pad-{i}"));
        fs::create_dir_all(&p).unwrap();
        d_entries.push(format!("d-pad-{i}"));
    }
    write_file(
        &dir.path().join("diamond-d.json"),
        &serde_json::json!({ "entries": d_entries }).to_string(),
    );
    write_file(
        &dir.path().join("diamond-b.json"),
        r#"{"inherits": ["diamond-d.json"], "entries": ["diamond-b"]}"#,
    );
    write_file(
        &dir.path().join("diamond-c.json"),
        r#"{"inherits": ["diamond-d.json"]}"#,
    );
    write_file(
        &dir.path().join("diamond-a.json"),
        r#"{"inherits": ["diamond-b.json", "diamond-c.json"]}"#,
    );

    let diamond_set =
        DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
            ManifestSpec::user(dir.path().join("diamond-a.json"), 4_000, None),
        ))
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect(
            "diamond DAG must deduplicate visited manifests without double-counting 81 entries",
        );
    assert_eq!(
        diamond_set.skill("foo").unwrap().description,
        "from-child-b",
        "diamond re-inheritance of base D through C must not invert B > D precedence"
    );

    // 3. Depth 5 inheritance must be rejected and error message names the failing nested file.
    write_file(
        &dir.path().join("too-deep.json"),
        r#"{"inherits": ["m0.json"]}"#,
    );
    let deep_err = DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
        ManifestSpec::user(dir.path().join("too-deep.json"), 4_000, None),
    ))
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect_err("depth > 4 must fail");
    assert!(deep_err.message.contains("depth"), "{deep_err}");
    assert!(
        deep_err.message.contains("m4.json"),
        "nested manifest error should identify failing inherited file: {deep_err}"
    );

    // 4. Self-cycle and indirect cycle rejected.
    write_file(
        &dir.path().join("self-cycle.json"),
        r#"{"inherits": ["self-cycle.json"]}"#,
    );
    let self_err = DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
        ManifestSpec::user(dir.path().join("self-cycle.json"), 4_000, None),
    ))
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect_err("self-cyclic inherits must fail");
    assert!(self_err.message.contains("cycle"), "{self_err}");

    write_file(
        &dir.path().join("cycle-a.json"),
        r#"{"inherits": ["cycle-b.json"]}"#,
    );
    write_file(
        &dir.path().join("cycle-b.json"),
        r#"{"inherits": ["cycle-a.json"]}"#,
    );
    let cycle_err = DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
        ManifestSpec::user(dir.path().join("cycle-a.json"), 4_000, None),
    ))
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect_err("cyclic inherits must fail");
    assert!(cycle_err.message.contains("cycle"), "{cycle_err}");
}

#[test]
fn manifest_enforces_entry_count_size_wildcards_symlinks_and_missing_parent_traversal() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // 1. > MAX_MANIFEST_ENTRIES (128) rejected.
    assert_eq!(MAX_MANIFEST_ENTRIES, 128);
    let many: Vec<String> = (0..=MAX_MANIFEST_ENTRIES)
        .map(|i| format!("dir-{i}"))
        .collect();
    let many_path = dir.path().join("many.json");
    write_file(
        &many_path,
        &serde_json::json!({ "entries": many }).to_string(),
    );
    let many_err = DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_manifest(ManifestSpec::user(&many_path, 4_000, None)),
    )
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect_err("> 128 entries must be rejected");
    assert!(
        many_err.message.contains("128") || many_err.message.contains("entries"),
        "{many_err}"
    );

    // 2. Oversized manifest (> MAX_MANIFEST_FILE_BYTES) rejected.
    assert_eq!(MAX_MANIFEST_FILE_BYTES, 256 * 1024);
    let huge_path = dir.path().join("huge.json");
    let padding = " ".repeat(MAX_MANIFEST_FILE_BYTES + 64);
    write_file(&huge_path, &format!("{{\"entries\":[]}}{padding}"));
    let huge_err = DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_manifest(ManifestSpec::user(&huge_path, 4_000, None)),
    )
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect_err("oversized manifest must be rejected");
    assert!(huge_err.message.contains("size"), "{huge_err}");

    // 3. Wildcards in entries or inherits rejected.
    for (idx, body) in [
        r#"{"entries": ["skills/*"]}"#,
        r#"{"entries": ["skills/a?"]}"#,
        r#"{"entries": ["skills/[ab]"]}"#,
        r#"{"inherits": ["*.json"]}"#,
    ]
    .iter()
    .enumerate()
    {
        let p = dir.path().join(format!("wild-{idx}.json"));
        write_file(&p, body);
        let err = DefaultResourceLoader::with_options(
            ResourceLoadOptions::new().with_manifest(ManifestSpec::user(&p, 4_000, None)),
        )
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect_err("wildcards must be rejected");
        assert!(err.message.contains("wildcard"), "{err}");
    }

    // 4. `nonexistent/../regular_file` must still reject target-type mismatch!
    write_file(&dir.path().join("regular_file"), "not a directory");
    let bad_file_traversal = dir.path().join("bad-file-traversal.json");
    write_file(
        &bad_file_traversal,
        r#"{"entries": ["nonexistent/../regular_file"]}"#,
    );
    let file_err = DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_manifest(ManifestSpec::user(
            &bad_file_traversal,
            4_000,
            None,
        )),
    )
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect_err("nonexistent/../regular_file must not bypass target-type check");
    assert!(file_err.message.contains("directory"), "{file_err}");

    // 5. Symlinked manifest, entry, inherit, and `nonexistent/../evil_link/skills` rejected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_manifest = dir.path().join("real-manifest.json");
        write_file(&real_manifest, r#"{"entries": []}"#);
        let linked_manifest = dir.path().join("linked-manifest.json");
        symlink(&real_manifest, &linked_manifest).unwrap();
        let err = DefaultResourceLoader::with_options(
            ResourceLoadOptions::new().with_manifest(ManifestSpec::user(
                &linked_manifest,
                4_000,
                None,
            )),
        )
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect_err("symlinked manifest must be rejected");
        assert!(err.message.contains("symbolic link"), "{err}");

        let target_skills = dir.path().join("real-skills");
        write_skill(&target_skills.join("s"), Some("s"), "desc", "body");
        let linked_entry = dir.path().join("linked-skills");
        symlink(&target_skills, &linked_entry).unwrap();
        let with_link_entry = dir.path().join("with-link-entry.json");
        write_file(&with_link_entry, r#"{"entries": ["linked-skills"]}"#);
        let err = DefaultResourceLoader::with_options(
            ResourceLoadOptions::new().with_manifest(ManifestSpec::user(
                &with_link_entry,
                4_000,
                None,
            )),
        )
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect_err("symlinked manifest entry must be rejected");
        assert!(err.message.contains("symbolic link"), "{err}");

        let with_link_inherit = dir.path().join("with-link-inherit.json");
        write_file(
            &with_link_inherit,
            r#"{"inherits": ["linked-manifest.json"]}"#,
        );
        let err = DefaultResourceLoader::with_options(
            ResourceLoadOptions::new().with_manifest(ManifestSpec::user(
                &with_link_inherit,
                4_000,
                None,
            )),
        )
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect_err("symlinked manifest inherit must be rejected");
        assert!(err.message.contains("symbolic link"), "{err}");

        let evil_parent = dir.path().join("evil_target");
        write_skill(&evil_parent.join("skills/pwn"), Some("pwn"), "bad", "body");
        symlink(&evil_parent, dir.path().join("evil_link")).unwrap();
        let bypass_manifest = dir.path().join("bypass-symlink.json");
        write_file(
            &bypass_manifest,
            r#"{"entries": ["nonexistent/../evil_link/skills"]}"#,
        );
        let err = DefaultResourceLoader::with_options(
            ResourceLoadOptions::new().with_manifest(ManifestSpec::user(
                &bypass_manifest,
                4_000,
                None,
            )),
        )
        .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
        .expect_err("nonexistent/../evil_link/skills must not bypass symlink check");
        assert!(err.message.contains("symbolic link"), "{err}");
    }
}

#[test]
fn manifest_tilde_expansion_and_project_confinement() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    let workspace = repo.join("sub");
    let config = dir.path().join("config");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&workspace).unwrap();
    write_skill(
        &home.join("my-skills/home-skill"),
        Some("home-skill"),
        "from-home",
        "h",
    );
    write_skill(
        &repo.join("shared-skills/in-repo"),
        Some("in-repo"),
        "confined-ok",
        "r",
    );
    write_skill(
        &outside.join("escaped"),
        Some("escaped"),
        "outside-repo",
        "o",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // 1. User manifest allows `~/...` expansion.
    let user_manifest = config.join("skills.json");
    write_file(&user_manifest, r#"{"entries": ["~/my-skills"]}"#);
    let user_set = DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
        ManifestSpec::user(&user_manifest, 4_000, Some(home.clone())),
    ))
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect("user manifest tilde expansion should succeed");
    assert_eq!(
        user_set.skill("home-skill").unwrap().description,
        "from-home"
    );

    // 2. Project manifest allows in-bounds relative path (`../shared-skills`).
    let proj_ok = workspace.join("skills.json");
    write_file(&proj_ok, r#"{"entries": ["../shared-skills"]}"#);
    let proj_set = DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_manifest(ManifestSpec::project(&proj_ok, 4_000, &repo)),
    )
    .load_request(&ResourceLoadRequest::new(&layout, true).with_strict_manifests(true))
    .expect("confined in-bounds relative entry should succeed");
    assert_eq!(
        proj_set.skill("in-repo").unwrap().description,
        "confined-ok"
    );

    // Untrusted project manifest is skipped without error.
    let untrusted = DefaultResourceLoader::with_options(
        ResourceLoadOptions::new().with_manifest(ManifestSpec::project(&proj_ok, 4_000, &repo)),
    )
    .load_request(&ResourceLoadRequest::new(&layout, false).with_strict_manifests(true))
    .expect("untrusted project manifest should be skipped without failing reload");
    assert!(untrusted.skill("in-repo").is_none());
    assert!(
        untrusted
            .diagnostics
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::UntrustedSkipped)
    );

    // 3. Project manifest rejects `~/...`, absolute paths, and escaping `entries`/`inherits`.
    let outside_manifest = outside.join("other.json");
    write_file(&outside_manifest, r#"{"entries": []}"#);
    let bad_cases = [
        r#"{"entries": ["~/my-skills"]}"#.to_string(),
        serde_json::json!({ "entries": [outside.to_string_lossy()] }).to_string(),
        r#"{"entries": ["../../outside"]}"#.to_string(),
        r#"{"inherits": ["../../outside/other.json"]}"#.to_string(),
        serde_json::json!({ "inherits": [outside_manifest.to_string_lossy()] }).to_string(),
    ];
    for (idx, content) in bad_cases.iter().enumerate() {
        let p = workspace.join(format!("bad-{idx}.json"));
        write_file(&p, content);
        let mut spec = ManifestSpec::project(&p, 4_000, &repo);
        spec.home_dir = Some(home.clone());
        let res =
            DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(spec))
                .load_request(&ResourceLoadRequest::new(&layout, true).with_strict_manifests(true));
        assert!(
            res.is_err(),
            "project manifest case {idx} ({content}) must be rejected"
        );
    }

    // 4. Confined root manifest must fail closed on interior symlink even with
    // mismatched canonical/uncanonical boundary prefix, and on an outside symlink
    // pointing into the repository.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let canonical_repo = fs::canonicalize(&repo).unwrap();
        let real_sub = repo.join("real-sub");
        write_file(&real_sub.join("skills.json"), r#"{"entries": []}"#);
        symlink(&real_sub, repo.join("sym-sub")).unwrap();

        // Mismatched prefix: `confinement_root` is canonical while `manifest_path`
        // uses non-canonical prefix (or vice versa) with interior symlink `sym-sub`.
        let via_interior_link = repo.join("sym-sub/skills.json");
        let err = DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
            ManifestSpec::project(&via_interior_link, 4_000, &canonical_repo),
        ))
        .load_request(&ResourceLoadRequest::new(&layout, true).with_strict_manifests(true))
        .expect_err("interior symlink parent must be rejected even when strip_prefix misses");
        assert!(err.message.contains("symbolic link"), "{err}");

        // Outside symlink pointing directly into the repository.
        let outside_link_into_repo = outside.join("link-to-repo");
        symlink(&canonical_repo, &outside_link_into_repo).unwrap();
        let manifest_via_outside_link = outside_link_into_repo.join("real-sub/skills.json");
        let err = DefaultResourceLoader::with_options(ResourceLoadOptions::new().with_manifest(
            ManifestSpec::project(&manifest_via_outside_link, 4_000, &canonical_repo),
        ))
        .load_request(&ResourceLoadRequest::new(&layout, true).with_strict_manifests(true))
        .expect_err("outside symlink pointing into repo must be rejected");
        assert!(err.message.contains("symbolic link"), "{err}");
    }
}

#[test]
fn manifest_exclude_is_scoped_and_never_removes_user_skills() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_skill(
        &config.join("skills/user-only"),
        Some("user-only"),
        "user-desc",
        "u",
    );
    write_skill(
        &config.join("skills/shared"),
        Some("shared"),
        "user-shared",
        "u",
    );
    write_skill(
        &workspace.join(".state/skills/shared"),
        Some("shared"),
        "project-shared",
        "p",
    );
    write_skill(
        &workspace.join(".state/skills/project-only"),
        Some("project-only"),
        "project-desc",
        "p",
    );

    let proj_manifest = workspace.join("skills.json");
    write_file(
        &proj_manifest,
        r#"{"exclude": ["user-only", "shared", "project-only"]}"#,
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources_with_options(
        &layout,
        true,
        &ResourceLoadOptions::new().with_manifest(ManifestSpec::project(
            &proj_manifest,
            4_000,
            &workspace,
        )),
    );

    assert_eq!(set.skill("user-only").unwrap().description, "user-desc");
    assert_eq!(set.skill("shared").unwrap().description, "user-shared");
    assert!(set.skill("project-only").is_none());
}

#[test]
fn manifest_failure_policy_drops_bad_manifest_on_startup_and_errors_on_strict_reload() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_skill(
        &config.join("skills/std-user"),
        Some("std-user"),
        "standard-user",
        "u",
    );
    write_skill(
        &workspace.join(".state/skills/std-proj"),
        Some("std-proj"),
        "standard-project",
        "p",
    );
    write_skill(
        &dir.path().join("good-extra/from-good"),
        Some("from-good"),
        "valid-manifest",
        "g",
    );
    write_skill(
        &workspace.join("bad-extra/should-drop"),
        Some("should-drop"),
        "must-not-load",
        "b",
    );

    let good_manifest = dir.path().join("good.json");
    write_file(&good_manifest, r#"{"entries": ["good-extra"]}"#);

    let bad_manifest = workspace.join("bad.json");
    write_file(
        &bad_manifest,
        r#"{"entries": ["bad-extra", "skills/*"], "exclude": ["std-proj"]}"#,
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let options = ResourceLoadOptions::new()
        .with_manifest(ManifestSpec::user(&good_manifest, 4_000, None))
        .with_manifest(ManifestSpec::project(&bad_manifest, 4_000, &workspace));
    let loader = DefaultResourceLoader::with_options(options);

    let startup = loader
        .load_request(&ResourceLoadRequest::new(&layout, true).with_strict_manifests(false))
        .expect("startup load must succeed despite one bad manifest");
    assert_eq!(
        startup.skill("std-user").unwrap().description,
        "standard-user"
    );
    assert_eq!(
        startup.skill("std-proj").unwrap().description,
        "standard-project",
        "failed manifest must drop its exclude list"
    );
    assert_eq!(
        startup.skill("from-good").unwrap().description,
        "valid-manifest"
    );
    assert!(startup.skill("should-drop").is_none());
    assert!(!startup.errors.is_empty());
    assert!(
        startup
            .diagnostics
            .iter()
            .any(|d| d.severity == ResourceDiagnosticSeverity::Error && d.path == bad_manifest)
    );

    let reload_res =
        loader.load_request(&ResourceLoadRequest::new(&layout, true).with_strict_manifests(true));
    assert!(reload_res.is_err());

    let no_skills = loader
        .load_request(
            &ResourceLoadRequest::new(&layout, true)
                .with_load_skills(false)
                .with_strict_manifests(true),
        )
        .expect("load_skills=false must skip manifests completely");
    assert!(no_skills.skills.is_empty());
    assert!(no_skills.errors.is_empty());
}
