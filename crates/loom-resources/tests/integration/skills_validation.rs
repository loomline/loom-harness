//! Validation and paging proofs for `loom-resources`:
//! - `SKILL.md` frontmatter validation (`name`, `description`, `allowed-tools`
//!   metadata-only),
//! - symlink rejection,
//! - UTF-8-safe 24,000-byte single-page body paging with tail footer,
//! - project trust gating and session deduplication.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use futures::executor::block_on;
use loom_core::{ContentBlock, Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    DEFAULT_SKILL_BODY_MAX_BYTES, MAX_SKILL_DESCRIPTION_LEN, MAX_SKILL_NAME_LEN, SkillTool,
    load_resources,
};
use serde_json::json;
use tempfile::tempdir;

fn content_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn write_skill(root: &Path, dir_name: &str, content: &str) {
    let dir = root.join(dir_name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), content).unwrap();
}

#[test]
fn skill_frontmatter_validation_enforces_name_and_description_rules() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let skills = config.join("skills");
    fs::create_dir_all(&workspace).unwrap();

    // Valid skill with allowed-tools list metadata.
    write_skill(
        &skills,
        "valid-skill-1",
        "---\nname: valid-skill-1\ndescription: Valid skill\nallowed-tools:\n  - read\n  - grep\n---\nbody\n",
    );
    // Valid skill with max-length name (64) and description (1024) + string allowed-tools.
    let max_name = "a".repeat(MAX_SKILL_NAME_LEN);
    let max_desc = "d".repeat(MAX_SKILL_DESCRIPTION_LEN);
    write_skill(
        &skills,
        &max_name,
        &format!(
            "---\nname: {max_name}\ndescription: {max_desc}\nallowed-tools: read search\n---\nbody\n"
        ),
    );

    // Invalid names and descriptions.
    let too_long_name = "a".repeat(MAX_SKILL_NAME_LEN + 1);
    let too_long_desc = "d".repeat(MAX_SKILL_DESCRIPTION_LEN + 1);
    write_skill(
        &skills,
        "too-long-name",
        &format!("---\nname: {too_long_name}\ndescription: ok\n---\nbody\n"),
    );
    write_skill(
        &skills,
        "uppercase",
        "---\nname: BadName\ndescription: ok\n---\nbody\n",
    );
    write_skill(
        &skills,
        "leading-hyphen",
        "---\nname: -bad\ndescription: ok\n---\nbody\n",
    );
    write_skill(
        &skills,
        "trailing-hyphen",
        "---\nname: bad-\ndescription: ok\n---\nbody\n",
    );
    write_skill(
        &skills,
        "double-hyphen",
        "---\nname: bad--name\ndescription: ok\n---\nbody\n",
    );
    write_skill(
        &skills,
        "missing-desc",
        "---\nname: missing-desc\n---\nbody\n",
    );
    write_skill(
        &skills,
        "too-long-desc",
        &format!("---\nname: too-long-desc\ndescription: {too_long_desc}\n---\nbody\n"),
    );

    let set = load_resources(
        &WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config),
        false,
    );
    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec![max_name.as_str(), "valid-skill-1"]);
    assert_eq!(set.errors.len(), 7, "{:?}", set.errors);

    // `allowed-tools` is parsed strictly as metadata.
    let valid = set.skill("valid-skill-1").unwrap();
    assert_eq!(
        valid.allowed_tools,
        Some(vec!["read".to_string(), "grep".to_string()])
    );
    let max_valid = set.skill(&max_name).unwrap();
    assert_eq!(
        max_valid.allowed_tools,
        Some(vec!["read".to_string(), "search".to_string()])
    );
}

#[cfg(unix)]
#[test]
fn symlinked_skill_dirs_and_files_are_rejected() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let outside = dir.path().join("outside");
    let skills = config.join("skills");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&skills).unwrap();

    fs::write(
        outside.join("SKILL.md"),
        "---\nname: escaped\ndescription: Escaped\n---\nsecret\n",
    )
    .unwrap();
    symlink(&outside, skills.join("link-dir")).unwrap();

    let file_dir = skills.join("link-file");
    fs::create_dir_all(&file_dir).unwrap();
    symlink(outside.join("SKILL.md"), file_dir.join("SKILL.md")).unwrap();

    let set = load_resources(
        &WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config),
        false,
    );
    assert!(set.skills.is_empty(), "{:?}", set.skills);
    assert_eq!(set.errors.len(), 2, "{:?}", set.errors);
}

#[test]
fn skill_tool_enforces_utf8_safe_body_paging_and_deduplicates() {
    assert_eq!(DEFAULT_SKILL_BODY_MAX_BYTES, 24_000);

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let skills = config.join("skills");
    fs::create_dir_all(&workspace).unwrap();

    // Multibyte UTF-8 characters (4 bytes each) past the default 24,000-byte page cap.
    let big_body = "🚀".repeat(7000);
    write_skill(
        &skills,
        "big-utf8",
        &format!("---\nname: big-utf8\ndescription: Big UTF-8 skill\n---\n{big_body}\n"),
    );

    let set = Arc::new(load_resources(
        &WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config),
        false,
    ));
    let tool = SkillTool::new(Arc::clone(&set));
    let first = block_on(tool.execute(json!({"name": "big-utf8"}), ToolContext::default()));
    assert!(!first.is_error);
    let output = content_text(&first.content);
    let expected_dir = fs::canonicalize(skills.join("big-utf8"))
        .unwrap()
        .display()
        .to_string();
    assert!(
        output.contains(&expected_dir),
        "header must point to skill directory: {output}"
    );
    assert!(
        output.contains("[skill page: bytes 0..24000 of 28000; next_offset=24000;"),
        "tail paging footer missing or incorrect: {output}"
    );

    // Custom cap splitting right inside a multibyte char snaps to valid UTF-8 boundary.
    let small_cap = SkillTool::new(set).with_max_body_bytes(197);
    let capped = block_on(small_cap.execute(json!({"name": "big-utf8"}), ToolContext::default()));
    assert!(!capped.is_error);
    let capped_text = content_text(&capped.content);
    assert!(
        capped_text.contains("[skill page: bytes 0..196 of 28000; next_offset=196;"),
        "{capped_text}"
    );

    // Second invocation of page 0 with identical content deduplicates.
    let second = block_on(tool.execute(json!({"name": "big-utf8"}), ToolContext::default()));
    assert!(!second.is_error);
    assert!(content_text(&second.content).contains("already loaded in this session"));

    // Requesting page 1 via `offset` succeeds without deduplicating against page 0.
    let page_two = block_on(tool.execute(
        json!({"name": "big-utf8", "offset": 24_000}),
        ToolContext::default(),
    ));
    assert!(!page_two.is_error);
    let page_two_text = content_text(&page_two.content);
    assert!(
        page_two_text.contains("[skill page: bytes 24000..28000 of 28000 (end);"),
        "{page_two_text}"
    );
}

#[test]
fn project_skills_require_trust_project() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    write_skill(
        &config.join("skills"),
        "user-skill",
        "---\nname: user-skill\ndescription: User skill\n---\nuser body\n",
    );
    write_skill(
        &workspace.join(".state/skills"),
        "proj-skill",
        "---\nname: proj-skill\ndescription: Project skill\n---\nproject body\n",
    );
    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    let untrusted = load_resources(&layout, false);
    assert!(untrusted.skill("user-skill").is_some());
    assert!(untrusted.skill("proj-skill").is_none());

    let trusted = load_resources(&layout, true);
    assert!(trusted.skill("user-skill").is_some());
    assert!(trusted.skill("proj-skill").is_some());
}
