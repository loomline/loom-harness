use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_layout::WorkspaceLayout;
use loom_resources::{
    PromptTemplate, ResourceError, ResourceSet, ResourceSource, Skill, SkillBodySource,
    SkillOrigin, SkillOriginScope, load_resources,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "loom-resources-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn write_bytes(&self, relative: &str, content: &[u8]) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

fn layout(temp: &TempDir) -> WorkspaceLayout {
    WorkspaceLayout::new(temp.path().join("ws"), ".loom")
        .with_config_dir(temp.path().join("config"))
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn skill_file(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}")
}

#[test]
fn loads_skill_with_quoted_frontmatter_and_trimmed_body() {
    let temp = TempDir::new("quoted");
    temp.write(
        "config/skills/alpha/SKILL.md",
        "---\nname: \"alpha\"\ndescription: 'Alpha description'\n# comment\n\n---\nBody first line\nBody second line\n\n",
    );

    let set = load_resources(&layout(&temp), false);
    assert!(set.errors.is_empty(), "unexpected errors: {:?}", set.errors);
    assert_eq!(set.skills.len(), 1);
    let skill = &set.skills[0];
    assert_eq!(skill.name, "alpha");
    assert_eq!(skill.description, "Alpha description");
    assert_eq!(
        skill.read_body_sync().unwrap(),
        "Body first line\nBody second line"
    );
    assert_eq!(skill.source(), ResourceSource::User);
    assert_eq!(
        skill.path(),
        fs::canonicalize(temp.path().join("config/skills/alpha/SKILL.md")).unwrap()
    );
    assert_eq!(set.skill("alpha"), Some(skill));
    assert_eq!(set.skill("missing"), None);
    assert!(!set.is_empty());
}

#[test]
fn malformed_skills_are_collected_while_valid_ones_load() {
    let temp = TempDir::new("malformed");
    temp.write(
        "config/skills/good/SKILL.md",
        &skill_file("good", "Good skill", "Good body"),
    );
    temp.write(
        "config/skills/no-close/SKILL.md",
        "---\nname: no-close\ndescription: Missing close\n",
    );
    temp.write(
        "config/skills/no-description/SKILL.md",
        "---\nname: no-description\n---\nbody",
    );
    temp.write(
        "config/skills/Bad_Dir_Name/SKILL.md",
        "---\ndescription: Invalid defaulted dir name\n---\nbody",
    );
    temp.write(
        "config/skills/empty-description/SKILL.md",
        "---\nname: empty-description\ndescription: \"\"\n---\nbody",
    );
    temp.write("config/skills/missing-file/.keep", "");
    temp.write(
        "config/skills/bad-name-space/SKILL.md",
        &skill_file("has space", "Bad name", "body"),
    );
    temp.write(
        "config/skills/bad-name-slash/SKILL.md",
        &skill_file("a/b", "Bad name", "body"),
    );
    temp.write(
        "config/skills/bad-name-backslash/SKILL.md",
        &skill_file("a\\b", "Bad name", "body"),
    );
    temp.write(
        "config/skills/malformed/SKILL.md",
        "---\nnot a field\n---\nbody",
    );
    temp.write_bytes("config/skills/non-utf8/SKILL.md", &[0xff, 0xfe, 0x00]);
    temp.write(
        "config/skills/no-frontmatter/SKILL.md",
        "# Just markdown\nbody",
    );

    let set = load_resources(&layout(&temp), false);
    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["good"]);
    // `missing-file` without `SKILL.md` is silently skipped in ordinary directory scans.
    assert_eq!(set.errors.len(), 10, "errors: {:?}", set.errors);
    assert!(
        !set.errors
            .iter()
            .any(|err| err.path.ends_with("missing-file/SKILL.md")),
        "ordinary subdir without SKILL.md must be silently skipped: {:?}",
        set.errors
    );

    let error_for = |suffix: &str| -> &ResourceError {
        set.errors
            .iter()
            .find(|err| err.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("no error ending with {suffix}: {:?}", set.errors))
    };
    assert!(error_for("no-close/SKILL.md").message.contains("closing"));
    assert!(
        error_for("no-description/SKILL.md")
            .message
            .contains("description")
    );
    assert!(error_for("Bad_Dir_Name/SKILL.md").message.contains("name"));
    assert!(
        error_for("empty-description/SKILL.md")
            .message
            .contains("empty")
    );
    for dir in ["bad-name-space", "bad-name-slash", "bad-name-backslash"] {
        let err = error_for(&format!("{dir}/SKILL.md"));
        assert!(
            err.message.contains("invalid skill name"),
            "unexpected message for {dir}: {}",
            err.message
        );
    }
    assert!(
        error_for("malformed/SKILL.md")
            .message
            .contains("malformed")
    );
    assert!(
        error_for("non-utf8/SKILL.md")
            .message
            .contains("failed to read")
    );
    assert!(
        error_for("no-frontmatter/SKILL.md")
            .message
            .contains("missing frontmatter")
    );
}

#[test]
fn user_and_project_resources_merge_with_project_precedence_and_sorting() {
    let temp = TempDir::new("precedence");
    temp.write(
        "config/skills/zeta/SKILL.md",
        &skill_file("zeta", "User zeta", "zeta body"),
    );
    temp.write(
        "config/skills/shared/SKILL.md",
        &skill_file("shared", "User shared", "user shared body"),
    );
    temp.write("config/prompts/prompt-b.md", "user prompt b {{value}}");
    temp.write("config/prompts/common.md", "user common");

    temp.write(
        "ws/.loom/skills/alpha/SKILL.md",
        &skill_file("alpha", "Project alpha", "alpha body"),
    );
    temp.write(
        "ws/.loom/skills/shared/SKILL.md",
        &skill_file("shared", "Project shared", "project shared body"),
    );
    temp.write(
        "ws/.loom/prompts/prompt-a.md",
        "---\ndescription: Project prompt a\n---\nproject prompt a",
    );
    temp.write("ws/.loom/prompts/common.md", "project common");

    let set = load_resources(&layout(&temp), true);
    assert!(set.errors.is_empty(), "unexpected errors: {:?}", set.errors);

    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "shared", "zeta"]);

    let shared = set.skill("shared").unwrap();
    assert_eq!(shared.description, "Project shared");
    assert_eq!(shared.read_body_sync().unwrap(), "project shared body");
    assert_eq!(shared.source(), ResourceSource::Project);
    assert_eq!(
        shared.path(),
        fs::canonicalize(temp.path().join("ws/.loom/skills/shared/SKILL.md")).unwrap()
    );

    let zeta = set.skill("zeta").unwrap();
    assert_eq!(zeta.source(), ResourceSource::User);
    let alpha = set.skill("alpha").unwrap();
    assert_eq!(alpha.source(), ResourceSource::Project);

    let template_names: Vec<&str> = set.templates.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(template_names, vec!["common", "prompt-a", "prompt-b"]);
    let common = set.template("common").unwrap();
    assert_eq!(common.body, "project common");
    assert_eq!(common.source, ResourceSource::Project);
    assert_eq!(common.description, None);
    assert_eq!(
        set.template("prompt-a").unwrap().description.as_deref(),
        Some("Project prompt a")
    );
    assert_eq!(
        set.template("prompt-b").unwrap().source,
        ResourceSource::User
    );
    assert_eq!(set.template("missing"), None);
}

#[test]
fn untrusted_project_resources_are_skipped_entirely() {
    let temp = TempDir::new("untrusted");
    temp.write(
        "config/skills/user-skill/SKILL.md",
        &skill_file("user-skill", "User skill", "body"),
    );
    temp.write(
        "ws/.loom/skills/project-skill/SKILL.md",
        &skill_file("project-skill", "Project skill", "body"),
    );
    temp.write("ws/.loom/skills/broken/SKILL.md", "---\nname: broken\n");
    temp.write("ws/.loom/prompts/project-prompt.md", "project prompt");

    let set = load_resources(&layout(&temp), false);
    assert!(set.errors.is_empty(), "unexpected errors: {:?}", set.errors);
    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["user-skill"]);
    assert!(set.templates.is_empty());
    assert!(set.skill("project-skill").is_none());
    assert!(set.template("project-prompt").is_none());
}

#[test]
fn missing_directories_are_not_errors() {
    let temp = TempDir::new("missing");
    let set = load_resources(&layout(&temp), true);
    assert_eq!(set, ResourceSet::default());
    assert!(set.errors.is_empty());
    assert!(set.is_empty());
    assert!(set.skills_metadata_body().is_none());
    assert!(set.skill("anything").is_none());
    assert!(set.template("anything").is_none());
}

#[test]
fn templates_load_with_optional_frontmatter_and_render() {
    let temp = TempDir::new("templates");
    temp.write(
        "config/prompts/greet.md",
        "Hello, {{name}}! {{missing}} remains.",
    );
    temp.write(
        "config/prompts/with-meta.md",
        "---\ndescription: \"Used for reviews\"\n---\nReview {{target}} and {{target}}.\n",
    );
    temp.write("config/prompts/bad.md", "---\ndescription: broken\n");
    temp.write("config/prompts/notes.txt", "not a template");
    fs::create_dir_all(temp.path().join("config/prompts/dir.md")).unwrap();

    let set = load_resources(&layout(&temp), false);
    let names: Vec<&str> = set.templates.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["greet", "with-meta"]);
    assert_eq!(set.errors.len(), 1, "errors: {:?}", set.errors);
    assert!(set.errors[0].path.ends_with("bad.md"));
    assert!(set.errors[0].message.contains("closing"));

    let greet = set.template("greet").unwrap();
    assert_eq!(greet.description, None);
    assert_eq!(greet.source, ResourceSource::User);
    assert_eq!(greet.path, temp.path().join("config/prompts/greet.md"));

    let mut values = BTreeMap::new();
    values.insert("name".to_string(), "Ada".to_string());
    values.insert("target".to_string(), "crate".to_string());
    assert_eq!(greet.render(&values), "Hello, Ada! {{missing}} remains.");

    let with_meta = set.template("with-meta").unwrap();
    assert_eq!(with_meta.description.as_deref(), Some("Used for reviews"));
    assert_eq!(with_meta.render(&values), "Review crate and crate.");
    assert_eq!(with_meta.body, "Review {{target}} and {{target}}.");

    let empty = BTreeMap::new();
    assert_eq!(
        greet.render(&empty),
        "Hello, {{name}}! {{missing}} remains."
    );
}

#[test]
fn template_render_handles_unclosed_placeholder() {
    let template = PromptTemplate {
        name: "raw".to_string(),
        description: None,
        body: "start {{unclosed".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("raw.md"),
        filter_scope: None,
    };
    let values = BTreeMap::new();
    assert_eq!(template.render(&values), "start {{unclosed");
}

#[test]
fn template_render_args_substitutes_positionals_and_defaults() {
    let template = PromptTemplate {
        name: "greet".to_string(),
        description: None,
        body: "Hello $1 and ${2} from ${3:-the team}: ${4:-fallback}".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("greet.md"),
        filter_scope: None,
    };

    assert_eq!(
        template.render_args("Ada Lovelace Grace"),
        "Hello Ada and Lovelace from Grace: fallback"
    );
    assert_eq!(
        template.render_args("Ada Lovelace Grace Extra"),
        "Hello Ada and Lovelace from Grace: Extra"
    );
    assert_eq!(
        template.render_args(""),
        "Hello  and  from the team: fallback"
    );
    assert_eq!(
        template.render_args("only"),
        "Hello only and  from the team: fallback"
    );
}

#[test]
fn template_render_args_preserves_unknown_placeholders_and_text() {
    let template = PromptTemplate {
        name: "raw".to_string(),
        description: None,
        body: "keep $0 ${0} $ ${x} {{name}} and $1!".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("raw.md"),
        filter_scope: None,
    };
    assert_eq!(
        template.render_args("arg"),
        "keep $0 ${0} $ ${x} {{name}} and arg!"
    );

    let unclosed = PromptTemplate {
        name: "unclosed".to_string(),
        description: None,
        body: "a ${1 b $".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("unclosed.md"),
        filter_scope: None,
    };
    assert_eq!(unclosed.render_args("x"), "a ${1 b $");
}

#[test]
fn template_render_args_supports_braced_multi_digit_and_single_digit_bare() {
    let multi = PromptTemplate {
        name: "multi".to_string(),
        description: None,
        body: "${10} ${11:-default} ${12:-fallback} [$10] [$1] $10".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("multi.md"),
        filter_scope: None,
    };
    let args = "a b c d e f g h i tenth eleventh";
    assert_eq!(
        multi.render_args(args),
        "tenth eleventh fallback [a0] [a] a0"
    );

    let missing = PromptTemplate {
        name: "missing".to_string(),
        description: None,
        body: "[${10}] [${11:-default}] [$10] [$1] $10".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("missing.md"),
        filter_scope: None,
    };
    assert_eq!(
        missing.render_args("only"),
        "[] [default] [only0] [only] only0"
    );

    let huge = PromptTemplate {
        name: "huge".to_string(),
        description: None,
        body: "keep ${999999999999999999999999999999} and ${10}".to_string(),
        source: ResourceSource::User,
        path: PathBuf::from("huge.md"),
        filter_scope: None,
    };
    assert_eq!(
        huge.render_args(
            &(1..=10)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        ),
        "keep ${999999999999999999999999999999} and 10"
    );
}

#[test]
fn skills_metadata_body_is_deterministic() {
    let empty = ResourceSet::default();
    assert_eq!(empty.skills_metadata_body(), None);

    let set = ResourceSet {
        skills: vec![
            Skill {
                name: "beta".to_string(),
                description: "Beta desc".to_string(),
                license: None,
                compatibility: None,
                metadata: BTreeMap::new(),
                allowed_tools: None,
                extra: BTreeMap::new(),
                disable_model_invocation: false,
                disable_slash_command: false,
                origin: SkillOrigin::file(SkillOriginScope::Project, "beta/SKILL.md"),
                body_source: SkillBodySource::File {
                    skill_md: PathBuf::from("beta/SKILL.md"),
                    bundle_root: Some(PathBuf::from("beta")),
                    frontmatter_digest: String::new(),
                    integrity: None,
                },
            },
            Skill {
                name: "alpha".to_string(),
                description: "Alpha desc".to_string(),
                license: None,
                compatibility: None,
                metadata: BTreeMap::new(),
                allowed_tools: None,
                extra: BTreeMap::new(),
                disable_model_invocation: false,
                disable_slash_command: false,
                origin: SkillOrigin::file(SkillOriginScope::User, "alpha/SKILL.md"),
                body_source: SkillBodySource::File {
                    skill_md: PathBuf::from("alpha/SKILL.md"),
                    bundle_root: Some(PathBuf::from("alpha")),
                    frontmatter_digest: String::new(),
                    integrity: None,
                },
            },
        ],
        templates: Vec::new(),
        themes: Vec::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
        ..ResourceSet::default()
    };
    assert_eq!(
        set.skills_metadata_body(),
        Some(
            "Resolve relative paths in a skill against that skill's directory (the parent of SKILL.md); use absolute paths in tool calls.\n\n- alpha: Alpha desc (directory: alpha)\n- beta: Beta desc (directory: beta)"
                .to_string()
        )
    );

    let temp = TempDir::new("metadata");
    temp.write(
        "config/skills/alpha/SKILL.md",
        &skill_file("alpha", "Alpha desc", "alpha"),
    );
    temp.write(
        "config/skills/beta/SKILL.md",
        &skill_file("beta", "Beta desc", "beta"),
    );
    let loaded = load_resources(&layout(&temp), false);
    assert_eq!(
        loaded.skills_metadata_body(),
        Some(format!(
            "Resolve relative paths in a skill against that skill's directory (the parent of SKILL.md); use absolute paths in tool calls.\n\n- alpha: Alpha desc (directory: {})\n- beta: Beta desc (directory: {})",
            fs::canonicalize(temp.path().join("config/skills/alpha"))
                .unwrap()
                .display(),
            fs::canonicalize(temp.path().join("config/skills/beta"))
                .unwrap()
                .display()
        ))
    );
}

#[test]
fn resource_source_serde_round_trip() {
    assert_eq!(
        serde_json::to_string(&ResourceSource::User).unwrap(),
        "\"user\""
    );
    assert_eq!(
        serde_json::to_string(&ResourceSource::Project).unwrap(),
        "\"project\""
    );
    let user: ResourceSource = serde_json::from_str("\"user\"").unwrap();
    assert_eq!(user, ResourceSource::User);
    let project: ResourceSource = serde_json::from_str("\"project\"").unwrap();
    assert_eq!(project, ResourceSource::Project);
}

#[test]
fn resource_error_display_formats_path_and_message() {
    let error = ResourceError::new("a/b.md", "boom");
    assert_eq!(error.path, PathBuf::from("a/b.md"));
    assert_eq!(error.message(), "boom");
    assert_eq!(error.to_string(), "a/b.md: boom");
}

#[cfg(unix)]
#[test]
fn symlinked_top_level_resource_directories_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new("symlink-dir");
    temp.write(
        "outside/skills/secret/SKILL.md",
        &skill_file("secret", "Secret skill", "outside body"),
    );
    temp.write("outside/prompts/secret.md", "outside template");
    temp.write(
        "outside/project-skills/secret/SKILL.md",
        &skill_file("project-secret", "Secret skill", "outside body"),
    );
    fs::create_dir_all(temp.path().join("config")).unwrap();
    symlink(
        temp.path().join("outside/skills"),
        temp.path().join("config/skills"),
    )
    .unwrap();
    symlink(
        temp.path().join("outside/prompts"),
        temp.path().join("config/prompts"),
    )
    .unwrap();
    fs::create_dir_all(temp.path().join("ws/.loom")).unwrap();
    symlink(
        temp.path().join("outside/project-skills"),
        temp.path().join("ws/.loom/skills"),
    )
    .unwrap();
    symlink(
        temp.path().join("outside/prompts"),
        temp.path().join("ws/.loom/prompts"),
    )
    .unwrap();

    let set = load_resources(&layout(&temp), true);
    assert!(set.skills.is_empty(), "skills: {:?}", set.skills);
    assert!(set.templates.is_empty(), "templates: {:?}", set.templates);
    for suffix in [
        "config/skills",
        "config/prompts",
        "ws/.loom/skills",
        "ws/.loom/prompts",
    ] {
        let error = set
            .errors
            .iter()
            .find(|err| err.path.ends_with(suffix))
            .unwrap_or_else(|| {
                panic!(
                    "missing symlink directory error for {suffix}: {:?}",
                    set.errors
                )
            });
        assert!(
            error.message.contains("symbolic links are not allowed"),
            "{suffix}: {}",
            error.message
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinks_in_resource_directories_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new("symlink");
    temp.write(
        "outside/SKILL.md",
        &skill_file("outside", "Outside skill", "secret body"),
    );
    temp.write(
        "outside/template.md",
        "---\ndescription: Outside template\n---\nsecret template",
    );
    fs::create_dir_all(temp.path().join("config/skills")).unwrap();
    symlink(
        temp.path().join("outside"),
        temp.path().join("config/skills/linked-dir"),
    )
    .unwrap();

    temp.write(
        "config/skills/direct/SKILL.md",
        &skill_file("direct", "Direct skill", "ok body"),
    );
    // Replace SKILL.md with a symlink to an outside file.
    fs::remove_file(temp.path().join("config/skills/direct/SKILL.md")).unwrap();
    symlink(
        temp.path().join("outside/SKILL.md"),
        temp.path().join("config/skills/direct/SKILL.md"),
    )
    .unwrap();

    fs::create_dir_all(temp.path().join("config/prompts")).unwrap();
    symlink(
        temp.path().join("outside/template.md"),
        temp.path().join("config/prompts/linked.md"),
    )
    .unwrap();

    let set = load_resources(&layout(&temp), false);
    assert!(set.skills.is_empty(), "skills: {:?}", set.skills);
    assert!(set.templates.is_empty(), "templates: {:?}", set.templates);
    assert!(
        set.errors
            .iter()
            .any(|e| e.message.contains("symbolic links are not allowed")),
        "errors: {:?}",
        set.errors
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.message.contains("SKILL.md must not be a symbolic link")),
        "errors: {:?}",
        set.errors
    );
}

#[test]
fn custom_state_dir_name_is_used_for_project_resources() {
    let temp = TempDir::new("custom-state");
    temp.write(
        "ws/.custom/skills/project-skill/SKILL.md",
        &skill_file("project-skill", "Project skill", "body"),
    );
    temp.write("ws/.custom/prompts/project-prompt.md", "project prompt");
    temp.write("ws/.custom/themes/project.toml", "name = \"project\"\n");

    let layout = WorkspaceLayout::new(temp.path().join("ws"), ".custom")
        .with_config_dir(temp.path().join("config"));
    let set = load_resources(&layout, true);
    assert!(set.errors.is_empty(), "unexpected errors: {:?}", set.errors);
    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["project-skill"]);
    assert_eq!(set.skills[0].source(), ResourceSource::Project);
    assert_eq!(
        set.skills[0].path(),
        fs::canonicalize(temp.path().join("ws/.custom/skills/project-skill/SKILL.md")).unwrap()
    );
    assert!(set.template("project-prompt").is_some());
    assert!(set.theme("project").is_some());
}

#[test]
fn skill_expand_includes_directory_guidance_and_verbatim_args() {
    let temp = TempDir::new("expand");
    temp.write(
        "config/skills/review/SKILL.md",
        &skill_file("review", "Review", "Check scripts/lint.sh."),
    );
    let set = load_resources(&layout(&temp), false);
    let skill = set.skill("review").unwrap();
    let expected_dir = fs::canonicalize(temp.path().join("config/skills/review")).unwrap();
    let no_args = skill.expand("   ");
    assert!(
        no_args.starts_with(&format!("Skill directory: {}\n", expected_dir.display())),
        "{no_args}"
    );
    assert!(no_args.contains("Resolve relative paths"));
    assert!(no_args.ends_with("\n\nCheck scripts/lint.sh."));
    assert!(!no_args.contains("Arguments:"));

    let with_args = skill.expand("  src/main.rs  --strict ");
    assert!(with_args.contains(&format!("Skill directory: {}\n", expected_dir.display())));
    assert!(with_args.contains("Check scripts/lint.sh."));
    assert!(
        with_args.ends_with("\n\nArguments:\n  src/main.rs  --strict "),
        "{with_args:?}"
    );
}

#[test]
fn oversized_template_and_theme_files_are_skipped_with_diagnostics() {
    let temp = TempDir::new("oversized");
    let oversized_template = "x".repeat(1024 * 1024 + 1);
    let oversized_theme = format!(
        "{{\"name\":\"big\",\"pad\":\"{}\"}}",
        "y".repeat(1024 * 1024)
    );
    temp.write("config/prompts/huge.md", &oversized_template);
    temp.write("config/prompts/ok.md", "small template");
    temp.write("config/themes/huge.json", &oversized_theme);
    temp.write("config/themes/ok.toml", "name = \"ok\"\n");

    let set = load_resources(&layout(&temp), false);
    assert!(set.template("huge").is_none());
    assert!(set.template("ok").is_some());
    assert!(set.theme("big").is_none());
    assert!(set.theme("ok").is_some());
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("huge.md") && e.message.contains("exceeds maximum size")),
        "errors: {:?}",
        set.errors
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("huge.json") && e.message.contains("exceeds maximum size")),
        "errors: {:?}",
        set.errors
    );
}
