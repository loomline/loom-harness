use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use loom_resources::{
    BundleManifestOptions, ResourceSource, SkillBodySource, SkillOriginScope,
    build_bundle_manifest, load_package_resources, load_package_resources_with_integrity,
};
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

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in digest.as_ref() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[test]
fn load_package_resources_with_integrity_binds_hashes_and_fails_closed_on_missing_entry() {
    let dir = tempdir().unwrap();
    let pkg = dir.path();
    let deploy_md = skill_md("deploy", "Deploy skill", "Deploy body.");
    let guide_txt = "Guide text.\n";
    let direct_md = skill_md("direct", "Direct skill", "Direct body.");
    let empty_bundle_md = skill_md("clean", "Clean skill", "Clean body.");

    write(pkg, "skills/deploy/SKILL.md", &deploy_md);
    write(pkg, "skills/deploy/references/guide.md", guide_txt);
    write(pkg, "skills/direct.md", &direct_md);
    write(pkg, "skills/clean/SKILL.md", &empty_bundle_md);

    let mut hashes = BTreeMap::new();
    hashes.insert(
        "skills/deploy/SKILL.md".to_string(),
        sha256_hex(deploy_md.as_bytes()),
    );
    hashes.insert(
        "skills/deploy/references/guide.md".to_string(),
        sha256_hex(guide_txt.as_bytes()),
    );
    hashes.insert(
        "skills/direct.md".to_string(),
        sha256_hex(direct_md.as_bytes()),
    );
    hashes.insert(
        "skills/clean/SKILL.md".to_string(),
        sha256_hex(empty_bundle_md.as_bytes()),
    );

    let set = load_package_resources_with_integrity(
        pkg,
        &[
            "skills/deploy".to_string(),
            "skills/direct.md".to_string(),
            "skills/clean".to_string(),
        ],
        &[],
        &[],
        SkillOriginScope::UserPackage,
        Some("test-pack"),
        Some(&hashes),
    );
    assert!(set.errors.is_empty(), "{:?}", set.errors);

    let deploy = set.skill("deploy").expect("deploy skill");
    match &deploy.body_source {
        SkillBodySource::File { integrity, .. } => {
            let integrity = integrity.as_ref().expect("bound integrity");
            assert_eq!(integrity.file_sha256, sha256_hex(deploy_md.as_bytes()));
            let bundle = integrity.bundle_files.as_ref().expect("bundle map");
            assert_eq!(
                bundle.get("references/guide.md").map(String::as_str),
                Some(sha256_hex(guide_txt.as_bytes()).as_str())
            );
        }
        other => panic!("expected file body source, got {other:?}"),
    }

    let direct = set.skill("direct").expect("direct skill");
    match &direct.body_source {
        SkillBodySource::File { integrity, .. } => {
            let integrity = integrity.as_ref().expect("bound integrity");
            assert_eq!(integrity.file_sha256, sha256_hex(direct_md.as_bytes()));
            assert!(integrity.bundle_files.is_none());
        }
        other => panic!("expected file body source, got {other:?}"),
    }

    // Even when a directory-backed skill had no references/ at load time,
    // adding a file under references/ later must fail bundle integrity verification.
    let clean = set.skill("clean").expect("clean skill");
    write(pkg, "skills/clean/references/injected.md", "Injected\n");
    let err = build_bundle_manifest(clean, &BundleManifestOptions::default()).unwrap_err();
    assert!(
        err.to_string().contains("integrity check failed"),
        "adding unexpected bundle file must fail closed: {err}"
    );

    // Missing entry in file_hashes must fail closed with a diagnostic error.
    let incomplete_hashes = BTreeMap::new();
    let failed = load_package_resources_with_integrity(
        pkg,
        &["skills/deploy".to_string()],
        &[],
        &[],
        SkillOriginScope::UserPackage,
        Some("test-pack"),
        Some(&incomplete_hashes),
    );
    assert!(failed.skills.is_empty());
    assert!(
        failed
            .errors
            .iter()
            .any(|err| err.message.contains("missing entry")),
        "{:?}",
        failed.errors
    );

    // Tampering with SKILL.md frontmatter before load must fail closed at load
    // time so the tampered skill never enters ResourceSet.skills or S0.
    let tampered_md = skill_md("deploy", "Tampered frontmatter description", "Deploy body.");
    write(pkg, "skills/deploy/SKILL.md", &tampered_md);
    let tampered_load = load_package_resources_with_integrity(
        pkg,
        &["skills/deploy".to_string()],
        &[],
        &[],
        SkillOriginScope::UserPackage,
        Some("test-pack"),
        Some(&hashes),
    );
    assert!(
        tampered_load.skills.is_empty(),
        "tampered SKILL.md frontmatter must never enter ResourceSet.skills: {:?}",
        tampered_load.skills
    );
    assert!(
        tampered_load
            .errors
            .iter()
            .any(|err| err.message.contains("integrity check failed")),
        "{:?}",
        tampered_load.errors
    );
}

#[test]
fn oversized_bundled_prompt_and_theme_fail_closed() {
    use loom_resources::load_package_resources_with_themes;

    const MAX_BUNDLED_BYTES: usize = 1024 * 1024;
    let dir = tempdir().unwrap();
    let pkg = dir.path();
    let big_prompt = "p".repeat(MAX_BUNDLED_BYTES + 1);
    let big_theme = format!("{{\"accent\":\"{}\"}}", "t".repeat(MAX_BUNDLED_BYTES));
    write(pkg, "prompts/huge.md", &big_prompt);
    write(pkg, "themes/huge.json", &big_theme);
    write(pkg, "prompts/small.md", "ok prompt");
    write(pkg, "themes/small.json", r##"{"accent":"#123456"}"##);

    let set = load_package_resources_with_themes(
        pkg,
        &[],
        &[
            "prompts/huge.md".to_string(),
            "prompts/small.md".to_string(),
        ],
        &[
            "themes/huge.json".to_string(),
            "themes/small.json".to_string(),
        ],
        ResourceSource::User,
    );

    assert!(set.template("huge").is_none());
    assert!(set.theme("huge").is_none());
    assert!(set.template("small").is_some());
    assert!(set.theme("small").is_some());
    assert!(
        set.errors
            .iter()
            .any(|err| err.path.ends_with("prompts/huge.md")
                && err.message.contains("exceeds maximum size")),
        "{:?}",
        set.errors
    );
    assert!(
        set.errors
            .iter()
            .any(|err| err.path.ends_with("themes/huge.json")
                && err.message.contains("exceeds maximum size")),
        "{:?}",
        set.errors
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_bundled_theme() {
    use std::os::unix::fs::symlink;

    use loom_resources::load_package_resources_with_themes;

    let dir = tempdir().unwrap();
    let pkg = dir.path();
    let outside_theme = dir.path().join("outside.json");
    fs::write(&outside_theme, r##"{"accent":"#abcdef"}"##).unwrap();
    fs::create_dir_all(pkg.join("themes")).unwrap();
    symlink(&outside_theme, pkg.join("themes/linked.json")).unwrap();

    let set = load_package_resources_with_themes(
        pkg,
        &[],
        &[],
        &["themes/linked.json".to_string()],
        ResourceSource::Project,
    );

    assert!(set.themes.is_empty());
    assert_eq!(set.errors.len(), 1, "{:?}", set.errors);
    assert!(
        set.errors[0].message.contains("symbolic links"),
        "{:?}",
        set.errors
    );
}
