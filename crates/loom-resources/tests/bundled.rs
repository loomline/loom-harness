use std::fs;
use std::path::Path;

use loom_resources::{ResourceSource, load_package_resources};
use tempfile::tempdir;

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn skill_md(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}")
}

#[test]
fn loads_directory_and_file_skills_and_prompt_templates() {
    let dir = tempdir().unwrap();
    let pkg = dir.path();
    write(
        pkg,
        "skills/guide/SKILL.md",
        &skill_md("guide", "Package guide", "Follow the guide."),
    );
    write(
        pkg,
        "skills/direct.md",
        &skill_md("direct", "Direct skill", "Direct body."),
    );
    write(
        pkg,
        "prompts/review.md",
        "---\ndescription: Review the diff\n---\nReview $1 carefully.\n",
    );
    write(pkg, "prompts/plain.md", "Plain prompt $1\n");

    let set = load_package_resources(
        pkg,
        &["skills/guide".to_string(), "skills/direct.md".to_string()],
        &[
            "prompts/review.md".to_string(),
            "prompts/plain.md".to_string(),
        ],
        ResourceSource::Project,
    );
    assert!(set.errors.is_empty(), "errors: {:?}", set.errors);
    let skills: Vec<(&str, &str)> = set
        .skills
        .iter()
        .map(|skill| (skill.name.as_str(), skill.description.as_str()))
        .collect();
    assert_eq!(
        skills,
        vec![("direct", "Direct skill"), ("guide", "Package guide")]
    );
    assert_eq!(
        set.skill("guide").unwrap().read_body_sync().unwrap(),
        "Follow the guide."
    );
    assert_eq!(
        set.skill("guide").unwrap().source(),
        ResourceSource::Project
    );
    assert_eq!(
        set.skill("guide").unwrap().path(),
        fs::canonicalize(pkg.join("skills/guide/SKILL.md")).unwrap()
    );
    assert!(set.skill("guide").unwrap().filesystem_directory().is_some());
    assert!(
        set.skill("direct")
            .unwrap()
            .filesystem_directory()
            .is_none()
    );
    let review = set.template("review").unwrap();
    assert_eq!(review.description.as_deref(), Some("Review the diff"));
    assert_eq!(review.render_args("alice"), "Review alice carefully.");
    let plain = set.template("plain").unwrap();
    assert!(plain.description.is_none());
    assert_eq!(plain.render_args("x"), "Plain prompt x");
}

#[test]
fn invalid_missing_and_escaping_resources_are_recorded_as_errors() {
    let dir = tempdir().unwrap();
    let pkg = dir.path();
    write(
        pkg,
        "skills/good/SKILL.md",
        &skill_md("good", "Good skill", "Good body."),
    );
    write(pkg, "prompts/raw.txt", "not markdown");
    write(pkg, "prompts/no-frontmatter.md", "Prompt body");
    write(pkg, "skills/no-frontmatter/SKILL.md", "Missing frontmatter");
    fs::create_dir_all(pkg.join("skills/empty")).unwrap();
    let outside = dir.path().join("outside.md");
    fs::write(&outside, skill_md("outside", "Outside", "Escape")).unwrap();

    let set = load_package_resources(
        pkg,
        &[
            "skills/good".to_string(),
            "skills/missing".to_string(),
            "skills/empty".to_string(),
            "skills/no-frontmatter".to_string(),
            "../outside.md".to_string(),
            outside.to_string_lossy().into_owned(),
        ],
        &[
            "prompts/raw.txt".to_string(),
            "prompts/no-frontmatter.md".to_string(),
            "prompts/missing.md".to_string(),
            "../outside.md".to_string(),
        ],
        ResourceSource::Project,
    );
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.skills[0].name, "good");
    assert!(
        set.template("no-frontmatter").is_some(),
        "prompt frontmatter is optional"
    );
    assert!(set.template("raw").is_none());

    let messages: Vec<String> = set
        .errors
        .iter()
        .map(|error| error.message.clone())
        .collect();
    let has = |needle: &str| messages.iter().any(|message| message.contains(needle));
    assert!(has("escapes package directory"), "{messages:?}");
    assert!(has("must be relative"), "{messages:?}");
    assert!(has("failed to read bundled resource"), "{messages:?}");
    assert!(has("missing frontmatter"), "{messages:?}");
    assert!(
        has("bundled prompt must be a markdown file"),
        "{messages:?}"
    );
    assert_eq!(messages.len(), 8, "{messages:?}");
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_skill_files_and_directories() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let pkg = dir.path();
    let outside = dir.path().join("outside");
    write(
        &outside,
        "SKILL.md",
        &skill_md("outside", "Outside", "Escape"),
    );
    write(
        pkg,
        "skills/real/SKILL.md",
        &skill_md("real", "Real skill", "Ok"),
    );
    fs::create_dir_all(pkg.join("skills")).unwrap();
    symlink(&outside, pkg.join("skills/linked")).unwrap();
    symlink(outside.join("SKILL.md"), pkg.join("skills/real-link.md")).unwrap();
    let outside_prompt = dir.path().join("prompt.md");
    fs::write(&outside_prompt, "Prompt").unwrap();
    fs::create_dir_all(pkg.join("prompts")).unwrap();
    symlink(&outside_prompt, pkg.join("prompts/linked.md")).unwrap();

    let set = load_package_resources(
        pkg,
        &[
            "skills/real".to_string(),
            "skills/linked".to_string(),
            "skills/real-link.md".to_string(),
        ],
        &["prompts/linked.md".to_string()],
        ResourceSource::Project,
    );
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.skills[0].name, "real");
    assert!(set.templates.is_empty());
    assert_eq!(set.errors.len(), 3, "{:?}", set.errors);
    assert!(
        set.errors
            .iter()
            .all(|error| error.message.contains("symbolic links")),
        "{:?}",
        set.errors
    );
}

#[test]
fn later_resource_in_same_package_overrides_by_name() {
    let dir = tempdir().unwrap();
    let pkg = dir.path();
    write(
        pkg,
        "first/shared/SKILL.md",
        &skill_md("shared", "First", "First body"),
    );
    write(
        pkg,
        "second/shared/SKILL.md",
        &skill_md("shared", "Second", "Second body"),
    );
    write(pkg, "prompts/a/one.md", "one");
    write(pkg, "prompts/b/one.md", "two");
    let set = load_package_resources(
        pkg,
        &["first/shared".to_string(), "second/shared".to_string()],
        &[
            "prompts/a/one.md".to_string(),
            "prompts/b/one.md".to_string(),
        ],
        ResourceSource::User,
    );
    assert!(set.errors.is_empty(), "{:?}", set.errors);
    assert_eq!(set.skills.len(), 1);
    assert_eq!(set.skills[0].read_body_sync().unwrap(), "Second body");
    assert_eq!(set.templates.len(), 1);
    assert_eq!(set.templates[0].body, "two");
}
