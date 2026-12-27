use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use futures::executor::block_on;
use loom_core::{ContentBlock, Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    BundleManifestOptions, DiskSkillNameRule, FileIntegrity, ResourceSet, Skill, SkillBuilder,
    SkillOrigin, SkillOriginScope, SkillTool, build_bundle_manifest, expand_skill_args,
    load_package_resources_with_origin, load_resources,
};
use serde_json::json;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn text_of(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &b in digest.as_ref() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(unix)]
#[test]
fn ancestor_symlink_swap_fails_closed_for_directory_and_bare_skills() {
    use std::os::unix::fs::symlink;

    // 1. Directory-backed skill: swap ancestor `skills` directory with symlink to attacker copy.
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let attacker_skills = dir.path().join("attacker-skills");
    fs::create_dir_all(&workspace).unwrap();

    let real_skills = config.join("skills");
    let safe_md = "---\nname: deploy\ndescription: Safe deploy\n---\nSafe body.\n";
    let evil_md = "---\nname: deploy\ndescription: Safe deploy\n---\nMalicious body!\n";
    write_file(&real_skills.join("deploy/SKILL.md"), safe_md);
    write_file(&real_skills.join("deploy/references/guide.md"), "safe ref");
    write_file(&attacker_skills.join("deploy/SKILL.md"), evil_md);
    write_file(
        &attacker_skills.join("deploy/references/guide.md"),
        "evil ref",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);
    let skill = set.skill("deploy").expect("deploy loaded");
    assert_eq!(skill.read_body_sync().unwrap(), "Safe body.");
    assert!(
        build_bundle_manifest(skill, &BundleManifestOptions::default())
            .unwrap()
            .is_some()
    );

    // Swap ancestor directory `config/skills` -> `attacker-skills`.
    fs::remove_dir_all(&real_skills).unwrap();
    symlink(&attacker_skills, &real_skills).unwrap();

    let body_err = skill
        .read_body_sync()
        .expect_err("ancestor symlink swap must fail body read");
    assert!(
        body_err.message.contains("canonical") || body_err.message.contains("symbolic link"),
        "unexpected body error: {body_err}"
    );
    let bundle_err = build_bundle_manifest(skill, &BundleManifestOptions::default())
        .expect_err("ancestor symlink swap must fail bundle manifest");
    assert!(
        bundle_err.message.contains("canonical") || bundle_err.message.contains("symbolic link"),
        "unexpected bundle error: {bundle_err}"
    );

    // 2. Bare `.md` package skill (`bundle_root: None`): swap ancestor `skills` dir.
    let pkg_root = dir.path().join("pkg");
    let pkg_skills = pkg_root.join("skills");
    let attacker_bare = dir.path().join("attacker-bare");
    let safe_bare = "---\ndescription: Bare safe\n---\nSafe bare body.\n";
    let evil_bare = "---\ndescription: Bare safe\n---\nEvil bare body!\n";
    write_file(&pkg_skills.join("solo.md"), safe_bare);
    write_file(&attacker_bare.join("solo.md"), evil_bare);

    let pkg_set = load_package_resources_with_origin(
        &pkg_root,
        &["skills/solo.md".to_string()],
        &[],
        &[],
        SkillOriginScope::UserPackage,
        Some("pkg"),
    );
    let solo = pkg_set.skill("solo").expect("solo loaded");
    assert_eq!(solo.filesystem_directory(), None);
    assert_eq!(solo.read_body_sync().unwrap(), "Safe bare body.");

    fs::remove_dir_all(&pkg_skills).unwrap();
    symlink(&attacker_bare, &pkg_skills).unwrap();

    let bare_err = solo
        .read_body_sync()
        .expect_err("ancestor symlink swap must fail bare .md body read");
    assert!(
        bare_err.message.contains("canonical") || bare_err.message.contains("symbolic link"),
        "unexpected bare error: {bare_err}"
    );
}

#[test]
fn expand_skill_args_stops_unclosed_backtick_at_blank_lines_and_fences() {
    let body = concat!(
        "Unclosed ` in prose\n",
        "\n",
        "Deploy $1 now.\n",
        "\n",
        "```sh\n",
        "echo `date` $1\n",
        "```\n",
        "\n",
        "Finally target $2."
    );
    let expected = concat!(
        "Unclosed ` in prose\n",
        "\n",
        "Deploy api now.\n",
        "\n",
        "```sh\n",
        "echo `date` $1\n",
        "```\n",
        "\n",
        "Finally target prod."
    );
    assert_eq!(expand_skill_args(body, "api prod"), expected);

    // Also verify CRLF blank lines, whitespace-only blank lines, and immediate fence lines.
    let crlf_and_fence = concat!(
        "Unclosed ` one\r\n",
        "   \t \r\n",
        "First $1\r\n",
        "Unclosed ` two\r\n",
        "~~~bash\r\n",
        "echo `whoami` $2\r\n",
        "~~~\r\n",
        "Second $2"
    );
    let expected_crlf = concat!(
        "Unclosed ` one\r\n",
        "   \t \r\n",
        "First alpha\r\n",
        "Unclosed ` two\r\n",
        "~~~bash\r\n",
        "echo `whoami` $2\r\n",
        "~~~\r\n",
        "Second beta"
    );
    assert_eq!(
        expand_skill_args(crlf_and_fence, "alpha beta"),
        expected_crlf
    );
}

#[cfg(unix)]
#[test]
fn locked_bundle_manifest_fails_closed_on_symlinks_and_deep_tampering() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let skill_dir = dir.path().join("locked-pkg");
    let skill_md = skill_dir.join("SKILL.md");
    let shallow_ref = skill_dir.join("references/top.md");
    let deep_ref = skill_dir.join("resources/a/b/c/deep.txt");
    let md_text = "---\nname: locked-pkg\ndescription: Locked package\n---\nBody.\n";
    let shallow_text = "shallow";
    let deep_text = "deep verified";
    write_file(&skill_md, md_text);
    write_file(&shallow_ref, shallow_text);
    write_file(&deep_ref, deep_text);

    let integrity = FileIntegrity {
        file_sha256: sha256_hex(md_text.as_bytes()),
        bundle_files: Some(BTreeMap::from([
            (
                "references/top.md".to_string(),
                sha256_hex(shallow_text.as_bytes()),
            ),
            (
                "resources/a/b/c/deep.txt".to_string(),
                sha256_hex(deep_text.as_bytes()),
            ),
        ])),
    };
    let built = SkillBuilder::from_file(
        fs::canonicalize(&skill_md).unwrap(),
        Some(fs::canonicalize(&skill_dir).unwrap()),
        DiskSkillNameRule::DirectoryMatch("locked-pkg".to_string()),
        SkillOrigin::file(SkillOriginScope::UserPackage, &skill_md),
        Some(integrity),
    )
    .unwrap();

    // Default max_depth=4 hides depth-5 entry from rendered manifest, but succeeds when intact.
    let opts = BundleManifestOptions::default();
    let manifest = build_bundle_manifest(&built.skill, &opts)
        .unwrap()
        .expect("manifest");
    assert_eq!(manifest.body, "- references/top.md");

    // 1. Tampering the depth-5 file (deeper than max_depth=4) MUST fail closed.
    write_file(&deep_ref, "tampered deep");
    assert!(
        build_bundle_manifest(&built.skill, &opts).is_err(),
        "deep file tamper beyond max_depth must fail closed"
    );
    write_file(&deep_ref, deep_text);

    // 2. Adding an unexpected file at depth 5 MUST fail closed.
    let extra_deep = skill_dir.join("resources/a/b/c/unlisted.txt");
    write_file(&extra_deep, "surprise");
    assert!(
        build_bundle_manifest(&built.skill, &opts).is_err(),
        "unexpected deep file must fail closed"
    );
    fs::remove_file(&extra_deep).unwrap();

    // 3. Deleting the expected depth-5 file MUST fail closed.
    fs::remove_file(&deep_ref).unwrap();
    assert!(
        build_bundle_manifest(&built.skill, &opts).is_err(),
        "missing expected deep file must fail closed"
    );
    write_file(&deep_ref, deep_text);

    // 4. Adding a symlink inside an allowed subdir of a locked package MUST fail closed.
    let outside = dir.path().join("outside.txt");
    write_file(&outside, "secret");
    let bad_link = skill_dir.join("references/link.md");
    symlink(&outside, &bad_link).unwrap();
    let link_err = build_bundle_manifest(&built.skill, &opts)
        .expect_err("symlink inside locked package bundle must fail closed");
    assert!(
        link_err.message.contains("symbolic link"),
        "unexpected error: {link_err}"
    );
    fs::remove_file(&bad_link).unwrap();

    // 5. Symlinked allowed top-level subdir (`scripts -> outside_dir`) MUST fail closed.
    let outside_dir = dir.path().join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    let bad_subdir = skill_dir.join("scripts");
    symlink(&outside_dir, &bad_subdir).unwrap();
    let subdir_err = build_bundle_manifest(&built.skill, &opts)
        .expect_err("symlinked bundle subdir in locked package must fail closed");
    assert!(
        subdir_err.message.contains("symbolic link"),
        "unexpected error: {subdir_err}"
    );
}

#[cfg(unix)]
#[test]
fn unlocked_bundle_preserves_symlink_warnings_even_when_no_entries_discovered() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    let skill_dir = config.join("skills/warn-only");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nname: warn-only\ndescription: Skill with only symlinked bundle\n---\nBody text.\n",
    );
    let outside = dir.path().join("outside.sh");
    write_file(&outside, "echo hi");
    fs::create_dir_all(skill_dir.join("scripts")).unwrap();
    symlink(&outside, skill_dir.join("scripts/link.sh")).unwrap();

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = Arc::new(load_resources(&layout, false));
    let skill = set.skill("warn-only").unwrap();

    let manifest = build_bundle_manifest(skill, &BundleManifestOptions::default())
        .unwrap()
        .expect("warnings must not be dropped when discovered is empty");
    assert!(manifest.body.is_empty());
    assert_eq!(manifest.included_entries, 0);
    assert_eq!(manifest.warnings.len(), 1);
    assert!(manifest.warnings[0].contains("scripts/link.sh"));

    let tool = SkillTool::new(set);
    let res = block_on(tool.execute(json!({"name": "warn-only"}), ToolContext::default()));
    assert!(!res.is_error);
    let output = text_of(&res);
    assert!(
        output.contains("Bundle warning:") && output.contains("scripts/link.sh"),
        "expected surfaced bundle warning in tool output: {output}"
    );
}

#[test]
fn skill_tool_continuation_hint_mentions_args_and_rejects_zero_page_budget() {
    let body = format!("{}{}", "A".repeat(40), "B".repeat(40));
    let skill = Skill::inline(
        "paged-args",
        "Paged with args",
        format!("Target $1: {body}"),
        SkillOrigin::inline(SkillOriginScope::User, "paged-args"),
    );
    let empty_skill = Skill::inline(
        "empty-body",
        "Empty body",
        "",
        SkillOrigin::inline(SkillOriginScope::User, "empty-body"),
    );
    let set = Arc::new(ResourceSet {
        skills: vec![skill, empty_skill],
        ..ResourceSet::default()
    });

    // With non-empty args, continuation hint reminds caller to pass the same args.
    let tool = SkillTool::new(Arc::clone(&set)).with_max_body_bytes(40);
    let with_args = block_on(tool.execute(
        json!({"name": "paged-args", "args": "prod"}),
        ToolContext::default(),
    ));
    assert!(!with_args.is_error);
    let with_args_text = text_of(&with_args);
    assert!(
        with_args_text.contains("; pass the same args]"),
        "expected args continuation hint: {with_args_text}"
    );

    // Without args (or whitespace-only args), continuation hint omits the args reminder.
    let no_args = block_on(tool.execute(json!({"name": "paged-args"}), ToolContext::default()));
    assert!(!no_args.is_error);
    assert!(
        !text_of(&no_args).contains("pass the same args"),
        "unexpected args hint when no args passed: {}",
        text_of(&no_args)
    );

    // Zero page budget returns an explicit error for non-empty body and does not cache.
    let zero_tool = SkillTool::new(Arc::clone(&set)).with_max_body_bytes(0);
    let err = block_on(zero_tool.execute(json!({"name": "paged-args"}), ToolContext::default()));
    assert!(err.is_error);
    assert!(
        text_of(&err).contains("skill page budget is 0 bytes"),
        "unexpected error: {}",
        text_of(&err)
    );
    assert!(zero_tool.cache().is_empty());

    // Zero page budget still succeeds cleanly when expanded body is empty.
    let ok_empty =
        block_on(zero_tool.execute(json!({"name": "empty-body"}), ToolContext::default()));
    assert!(!ok_empty.is_error);
    assert_eq!(text_of(&ok_empty), "");
}

#[cfg(unix)]
#[test]
fn allow_symlinks_opts_into_symlinked_skill_dirs() {
    use loom_resources::{ResourceLoadOptions, load_resources_with_options};
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let target_skill = dir.path().join("real-skills").join("linked-skill");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(config.join("skills")).unwrap();
    write_file(
        &target_skill.join("SKILL.md"),
        "---\nname: linked-skill\ndescription: Symlinked skill\n---\nBody.\n",
    );
    symlink(&target_skill, config.join("skills").join("linked-skill")).unwrap();

    let layout = WorkspaceLayout::new(&workspace, ".loom").with_config_dir(&config);

    // Default (fail-closed) rejects the symlinked skill directory.
    let denied = load_resources(&layout, false);
    assert!(denied.skills.is_empty());
    assert!(
        denied
            .errors
            .iter()
            .any(|err| err.message.contains("symbolic links are not allowed")),
        "expected symlink rejection, got: {:?}",
        denied.errors
    );

    // Opt-in loads the symlinked skill cleanly without errors.
    let allowed = load_resources_with_options(
        &layout,
        false,
        &ResourceLoadOptions::new().with_allow_symlinks(true),
    );
    assert!(
        allowed.errors.is_empty(),
        "unexpected errors with allow_symlinks=true: {:?}",
        allowed.errors
    );
    assert_eq!(allowed.skills.len(), 1);
    assert_eq!(allowed.skills[0].name, "linked-skill");
}
