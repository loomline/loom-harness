use std::fs;

use loom_core::{PromptSection, SystemPrompt};
use loom_runtime::{
    ContextFileEntry, ContextFilePolicy, DEFAULT_CONTEXT_MAX_BYTES, PromptParts, build_prompt,
    load_context_files, load_context_sections,
};
use tempfile::tempdir;

fn write(path: &std::path::Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn merged_ancestors_respect_trust_order_and_user_first() {
    let dir = tempdir().unwrap();
    let config = dir.path().join("config");
    let repo = dir.path().join("repo");
    let workspace = repo.join("sub");
    fs::create_dir_all(&workspace).unwrap();
    write(&config.join("INSTR.md"), "user");
    write(&dir.path().join("INSTR.md"), "outer");
    write(&repo.join("INSTR.md"), "mid");
    write(&workspace.join("INSTR.md"), "near");

    let policy = ContextFilePolicy::new([ContextFileEntry::merged_ancestors(
        "instr",
        "Instructions",
        "INSTR.md",
    )
    .require_trust(true)]);

    let untrusted = load_context_files(&workspace, Some(&config), false, &policy);
    let section = untrusted.section("instr").unwrap();
    assert_eq!(section.files, vec![config.join("INSTR.md")]);
    assert_eq!(
        section.body,
        format!("# {}\nuser", config.join("INSTR.md").display())
    );
    assert!(!section.truncated);

    let trusted = load_context_files(&workspace, Some(&config), true, &policy);
    let section = trusted.section("instr").unwrap();
    assert_eq!(
        section.files,
        vec![
            config.join("INSTR.md"),
            dir.path().join("INSTR.md"),
            repo.join("INSTR.md"),
            workspace.join("INSTR.md"),
        ]
    );
    let body = &section.body;
    let positions = ["user", "outer", "mid", "near"].map(|needle| body.find(needle).unwrap());
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(body.contains(&format!(
        "# {}\nouter",
        dir.path().join("INSTR.md").display()
    )));
}

#[test]
fn merged_ancestors_deduplicate_by_canonical_path() {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    let workspace = repo.join("sub");
    fs::create_dir_all(&workspace).unwrap();
    write(&repo.join("INSTR.md"), "shared");

    let policy = ContextFilePolicy::new([ContextFileEntry::merged_ancestors(
        "instr",
        "Instructions",
        "INSTR.md",
    )]);
    let loaded = load_context_files(&workspace, Some(&repo), true, &policy);
    let section = loaded.section("instr").unwrap();
    assert_eq!(section.files.len(), 1);
    assert_eq!(section.body.matches("shared").count(), 1);
}

#[test]
fn nearest_prefers_workspace_when_trusted_and_user_when_untrusted() {
    let dir = tempdir().unwrap();
    let config = dir.path().join("config");
    let workspace = dir.path().join("repo");
    fs::create_dir_all(&workspace).unwrap();
    write(&config.join("SYS.md"), "user-sys");
    write(&dir.path().join("SYS.md"), "parent-sys");
    write(&workspace.join("SYS.md"), "workspace-sys");

    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("sys", "System", "SYS.md").require_trust(true)
    ]);
    let trusted = load_context_files(&workspace, Some(&config), true, &policy);
    let section = trusted.section("sys").unwrap();
    assert_eq!(section.body, "workspace-sys");
    assert_eq!(section.files, vec![workspace.join("SYS.md")]);

    fs::remove_file(workspace.join("SYS.md")).unwrap();
    let trusted = load_context_files(&workspace, Some(&config), true, &policy);
    assert_eq!(trusted.section("sys").unwrap().body, "parent-sys");

    fs::remove_file(dir.path().join("SYS.md")).unwrap();
    let trusted = load_context_files(&workspace, Some(&config), true, &policy);
    assert_eq!(trusted.section("sys").unwrap().body, "user-sys");

    write(&workspace.join("SYS.md"), "workspace-sys");
    let untrusted = load_context_files(&workspace, Some(&config), false, &policy);
    assert_eq!(untrusted.section("sys").unwrap().body, "user-sys");
}

#[test]
fn missing_files_and_empty_policy_produce_no_sections() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let policy = ContextFilePolicy::new([
        ContextFileEntry::merged_ancestors("a", "A", "MISSING.md"),
        ContextFileEntry::nearest("b", "B", "ALSO-MISSING.md"),
    ]);
    let loaded = load_context_files(&workspace, None, true, &policy);
    assert!(loaded.is_empty());
    assert!(load_context_sections(&workspace, None, true, &policy).is_empty());
}

#[test]
fn policy_preserves_entry_order_and_converts_prompt_sections() {
    let dir = tempdir().unwrap();
    write(&dir.path().join("ONE.md"), "one");
    write(&dir.path().join("TWO.md"), "two");
    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("first", "First", "ONE.md"),
        ContextFileEntry::nearest("second", "Second", "TWO.md"),
    ]);
    let loaded = load_context_files(dir.path(), None, true, &policy);
    let ids: Vec<&str> = loaded.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["first", "second"]);
    let sections = loaded.prompt_sections();
    assert_eq!(sections[0], PromptSection::new("first", "First", "one"));
    assert_eq!(sections[1], PromptSection::new("second", "Second", "two"));
    assert_eq!(loaded.into_prompt_sections(), sections);
}

#[test]
fn size_cap_truncates_on_character_boundary_and_sets_flag() {
    let dir = tempdir().unwrap();
    write(
        &dir.path().join("LIMIT.md"),
        "abcdefghijklmnopqrstuvwxyz0123456789",
    );
    // Strict byte cap including the 20-byte `\n[context truncated]` marker:
    // 24 bytes = 4 content bytes + 20 marker bytes.
    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("limit", "Limit", "LIMIT.md").with_max_bytes(24)
    ]);
    let section = load_context_files(dir.path(), None, true, &policy)
        .sections
        .remove(0);
    assert!(section.truncated);
    assert_eq!(section.body, "abcd\n[context truncated]");
    assert!(section.body.len() <= 24);

    // Even a cap smaller than the marker itself never exceeds `max_bytes`.
    let tiny = ContextFilePolicy::new([
        ContextFileEntry::nearest("limit", "Limit", "LIMIT.md").with_max_bytes(4)
    ]);
    let section = load_context_files(dir.path(), None, true, &tiny)
        .sections
        .remove(0);
    assert!(section.truncated);
    assert!(section.body.len() <= 4);

    write(&dir.path().join("LIMIT.md"), "abcdefghij");
    let exact = ContextFilePolicy::new([
        ContextFileEntry::nearest("limit", "Limit", "LIMIT.md").with_max_bytes(10)
    ]);
    let section = load_context_files(dir.path(), None, true, &exact)
        .sections
        .remove(0);
    assert!(!section.truncated);
    assert_eq!(section.body, "abcdefghij");

    // 12 * 2 = 24 bytes of 2-byte UTF-8 chars; cap 23 leaves 3 content bytes,
    // which must floor to a char boundary (2 bytes = "é") + 20-byte marker.
    write(&dir.path().join("LIMIT.md"), &"é".repeat(12));
    let multi = ContextFilePolicy::new([
        ContextFileEntry::nearest("limit", "Limit", "LIMIT.md").with_max_bytes(23)
    ]);
    let section = load_context_files(dir.path(), None, true, &multi)
        .sections
        .remove(0);
    assert!(section.truncated);
    assert_eq!(section.body, "é\n[context truncated]");
    assert!(section.body.len() <= 23);

    let unlimited =
        ContextFilePolicy::new([
            ContextFileEntry::nearest("limit", "Limit", "LIMIT.md").without_max_bytes()
        ]);
    let section = load_context_files(dir.path(), None, true, &unlimited)
        .sections
        .remove(0);
    assert!(!section.truncated);
    assert_eq!(section.body, "é".repeat(12));

    let defaults = ContextFileEntry::nearest("limit", "Limit", "LIMIT.md");
    assert_eq!(defaults.max_bytes, Some(DEFAULT_CONTEXT_MAX_BYTES));
}

#[test]
fn non_regular_candidates_are_skipped() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    fs::create_dir_all(&workspace).unwrap();
    // A directory named like the context file must not be read.
    fs::create_dir_all(workspace.join("DIR.md")).unwrap();
    write(&dir.path().join("DIR.md"), "parent");
    let policy = ContextFilePolicy::new([ContextFileEntry::nearest("dir", "Dir", "DIR.md")]);
    let loaded = load_context_files(&workspace, None, true, &policy);
    assert_eq!(loaded.section("dir").unwrap().body, "parent");
    let merged_policy =
        ContextFilePolicy::new([ContextFileEntry::merged_ancestors("dir", "Dir", "DIR.md")]);
    let loaded = load_context_files(&workspace, None, true, &merged_policy);
    assert_eq!(loaded.section("dir").unwrap().files.len(), 1);
}

#[cfg(unix)]
#[test]
fn symlinked_files_are_ignored() {
    use std::os::unix::fs::symlink;
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("repo");
    fs::create_dir_all(&workspace).unwrap();
    let outside = dir.path().join("outside.md");
    write(&outside, "secret");
    symlink(&outside, workspace.join("LINK.md")).unwrap();
    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("link", "Link", "LINK.md"),
        ContextFileEntry::merged_ancestors("merged", "Merged", "LINK.md"),
    ]);
    let loaded = load_context_files(&workspace, None, true, &policy);
    assert!(loaded.is_empty());
}

#[test]
fn prompt_parts_assemble_in_deterministic_order() {
    let parts = PromptParts::new()
        .with_extra(PromptSection::new("extra-1", "Extra 1", "e1"))
        .with_guidelines(PromptSection::new("guidelines", "Guidelines", "g"))
        .with_context(PromptSection::new("ctx", "Context", "c"))
        .with_instruction(PromptSection::new("tools", "Tools", "t"))
        .with_environment(PromptSection::new("environment", "Environment", "env"))
        .with_role(PromptSection::new("role", "Role", "r"))
        .with_extra(PromptSection::new("extra-2", "Extra 2", "e2"));
    let prompt = build_prompt(&parts);
    let ids: Vec<&str> = prompt.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "role",
            "environment",
            "tools",
            "ctx",
            "guidelines",
            "extra-1",
            "extra-2"
        ]
    );
    assert_eq!(prompt.section("tools").unwrap().body, "t");
    assert_eq!(parts.build(), prompt);

    let mut mutable = PromptParts::default();
    mutable.push_instruction(PromptSection::new("i1", "I1", "a"));
    mutable.push_context(PromptSection::new("c1", "C1", "b"));
    mutable.push_extra(PromptSection::new("x1", "X1", "c"));
    let prompt = mutable.build();
    let ids: Vec<&str> = prompt.sections.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["i1", "c1", "x1"]);
}

#[test]
fn prompt_diff_tracks_changed_and_reordered_sections() {
    let base = PromptParts::new()
        .with_role(PromptSection::new("role", "Role", "r"))
        .with_instruction(PromptSection::new("tools", "Tools", "t1"))
        .with_extra(PromptSection::new("a", "A", "a"))
        .with_extra(PromptSection::new("b", "B", "b"));
    let prompt = base.build();
    let unchanged = base.build();
    let diff = prompt.diff(&unchanged);
    assert!(!diff.changed);
    assert!(diff.changed_sections.is_empty());

    let mut changed = base.clone();
    changed.instructions = vec![PromptSection::new("tools", "Tools", "t2")];
    let diff = prompt.diff(&changed.build());
    assert!(diff.changed);
    assert!(diff.changed_sections.contains(&"tools".to_string()));

    let mut reordered = base.clone();
    reordered.extra = vec![
        PromptSection::new("b", "B", "b"),
        PromptSection::new("a", "A", "a"),
    ];
    let diff = prompt.diff(&reordered.build());
    assert!(diff.changed);
}

#[test]
fn empty_parts_build_empty_prompt() {
    let prompt: SystemPrompt = PromptParts::default().build();
    assert!(prompt.is_empty());
    assert!(prompt.render().is_empty());
}

#[test]
fn sparse_huge_context_file_is_bounded_read_and_preserves_workspace_nearest_budget() {
    let dir = tempdir().unwrap();
    let outer = dir.path().join("outer");
    let workspace = outer.join("ws");
    fs::create_dir_all(&workspace).unwrap();

    // Create a 64 MiB sparse AGENTS.md in the outer ancestor.
    let sparse_path = outer.join("AGENTS.md");
    {
        use std::io::Write;
        let mut f = fs::File::create(&sparse_path).unwrap();
        f.write_all(b"OUTER_SPARSE_HEAD\n").unwrap();
        f.set_len(64 * 1024 * 1024).unwrap();
    }
    write(&workspace.join("AGENTS.md"), "WORKSPACE_NEAREST_RULE");

    let policy = ContextFilePolicy::new([ContextFileEntry::merged_ancestors(
        "context",
        "Context",
        "AGENTS.md",
    )
    .with_max_bytes(DEFAULT_CONTEXT_MAX_BYTES)]);
    let loaded = load_context_files(&workspace, None, false, &policy);
    let section = loaded.section("context").expect("context section");
    assert!(section.truncated);
    assert!(
        section.body.len() <= DEFAULT_CONTEXT_MAX_BYTES,
        "body length {} must be <= 32 KiB",
        section.body.len()
    );
    assert!(section.body.contains("WORKSPACE_NEAREST_RULE"));
    assert!(section.body.ends_with("\n[context truncated]"));
}

#[cfg(unix)]
#[test]
fn symlinked_intermediate_directory_and_leaf_context_files_are_rejected() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let outside = dir.path().join("outside");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    write(&outside.join("SECRET.md"), "OUTSIDE_SECRET");

    // 1. Leaf symlink pointing outside.
    symlink(outside.join("SECRET.md"), workspace.join("LEAF.md")).unwrap();
    // 2. Intermediate symlink directory inside multi-segment file_name.
    symlink(&outside, workspace.join("linked_dir")).unwrap();

    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("leaf", "Leaf", "LEAF.md"),
        ContextFileEntry::nearest("nested", "Nested", "linked_dir/SECRET.md"),
        ContextFileEntry::merged_ancestors("nested_merged", "NestedMerged", "linked_dir/SECRET.md"),
    ]);
    let loaded = load_context_files(&workspace, None, true, &policy);
    assert!(
        loaded.is_empty(),
        "symlinked leaf and intermediate symlinked dir must be rejected: {:?}",
        loaded.sections
    );
}

#[cfg(unix)]
#[test]
fn multi_level_relative_context_file_rejects_symlink_at_every_depth_and_deduplicates_inodes() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let outside = dir.path().join("outside");
    let repo = dir.path().join("repo");
    let workspace = repo.join("sub");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(workspace.join("a/b")).unwrap();
    fs::create_dir_all(repo.join("a/b")).unwrap();
    write(&outside.join("AGENTS.md"), "OUTSIDE_SECRET");
    write(&repo.join("a/b/AGENTS.md"), "REAL_REPO_RULE");

    // 1. Valid multi-level relative path works and deduplicates by inode when
    //    `user_config_dir` points at the same directory.
    let valid_policy = ContextFilePolicy::new([ContextFileEntry::merged_ancestors(
        "nested",
        "Nested",
        "a/b/AGENTS.md",
    )]);
    let loaded = load_context_files(&workspace, Some(&repo), true, &valid_policy);
    let section = loaded
        .section("nested")
        .expect("real multi-level file loaded");
    assert_eq!(section.files.len(), 1);
    assert_eq!(section.body.matches("REAL_REPO_RULE").count(), 1);

    // 2. Replace depth-2 directory (`workspace/a/b`) with symlink -> rejected.
    fs::remove_dir(workspace.join("a/b")).unwrap();
    symlink(&outside, workspace.join("a/b")).unwrap();
    let loaded2 = load_context_files(&workspace, None, true, &valid_policy);
    let sec2 = loaded2
        .section("nested")
        .expect("repo fallback still loads");
    assert!(!sec2.body.contains("OUTSIDE_SECRET"));
    assert_eq!(sec2.files, vec![repo.join("a/b/AGENTS.md")]);

    // 3. Replace depth-1 directory (`workspace/a`) with symlink -> rejected.
    fs::remove_file(workspace.join("a/b")).unwrap();
    fs::remove_dir(workspace.join("a")).unwrap();
    let outside_parent = dir.path().join("outside_parent");
    fs::create_dir_all(outside_parent.join("b")).unwrap();
    write(&outside_parent.join("b/AGENTS.md"), "OUTSIDE_PARENT_SECRET");
    symlink(&outside_parent, workspace.join("a")).unwrap();
    let loaded3 = load_context_files(&workspace, None, true, &valid_policy);
    let sec3 = loaded3
        .section("nested")
        .expect("repo fallback still loads");
    assert!(!sec3.body.contains("OUTSIDE_PARENT_SECRET"));
    assert_eq!(sec3.files, vec![repo.join("a/b/AGENTS.md")]);
}
