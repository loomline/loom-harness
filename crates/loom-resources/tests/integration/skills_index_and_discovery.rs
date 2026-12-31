//! Regression tests for skill description normalization and control-character
//! rejection, fair S0 metadata degradation and hard budget caps,
//! `ResourceLoadOptions::metadata_budget_bytes` honoring, per-`(scope, kind)`
//! include filters, root trust-gating before canonical deduplication, silent
//! skipping of empty subdirectories, and error/diagnostic channel parity.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ErrorKind, LoomError};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    DEFAULT_SKILLS_METADATA_MAX_BYTES, DefaultResourceLoader, DefaultSkillIndexRenderer,
    DiscoveredResources, MAX_SKILL_DESCRIPTION_LEN, PromptContribution, ResourceDiagnosticCode,
    ResourceDiscoveryContext, ResourceDiscoveryHook, ResourceFilterSet, ResourceKind,
    ResourceLoadOptions, ResourceLoader, ResourceScope, ResourceSet, ResourceSource, Skill,
    SkillContribution, SkillDirSpec, SkillIndexRenderer, SkillOrigin, SkillOriginScope,
    SkillsMetadataRender, ThemeContribution, apply_discovery_hooks,
    load_package_resources_with_themes, load_resources, load_resources_with_options,
    normalize_skill_description,
};
use serde_json::json;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(root: &Path, dir: &str, name: &str, description: &str, body: &str) {
    write_file(
        &root.join(dir).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    );
}

#[test]
fn normalize_skill_description_trims_and_collapses_whitespace() {
    assert_eq!(
        normalize_skill_description("  Line one\n\tLine   two\r\n  Line three  "),
        "Line one Line two Line three"
    );
    assert_eq!(normalize_skill_description("   \n\r\t  "), "");
    assert_eq!(normalize_skill_description("single"), "single");
}

#[test]
fn description_rejects_control_chars_and_line_separators_and_checks_trimmed_len() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let skills = config.join("skills");
    fs::create_dir_all(&workspace).unwrap();

    // Valid: 1024-char trimmed description with YAML trailing newline and leading spaces.
    let exact_1024 = "d".repeat(MAX_SKILL_DESCRIPTION_LEN);
    write_file(
        &skills.join("trimmed-max/SKILL.md"),
        &format!("---\nname: trimmed-max\ndescription: |\n  {exact_1024}\n---\nbody\n"),
    );

    // Valid: multiline with \n, \r, \t (allowed in frontmatter, normalized in S0).
    write_file(
        &skills.join("multiline-ok/SKILL.md"),
        "---\nname: multiline-ok\ndescription: \"Line one\\n\\tLine   two\\r\\nLine three\"\n---\nbody\n",
    );

    // Invalid: ASCII BEL, ESC, U+2028, U+2029.
    write_file(
        &skills.join("bad-bel/SKILL.md"),
        "---\nname: bad-bel\ndescription: \"Bad \\u0007 bell\"\n---\nbody\n",
    );
    write_file(
        &skills.join("bad-esc/SKILL.md"),
        "---\nname: bad-esc\ndescription: \"Bad \\u001b esc\"\n---\nbody\n",
    );
    write_file(
        &skills.join("bad-u2028/SKILL.md"),
        "---\nname: bad-u2028\ndescription: \"Line\\u2028sep\"\n---\nbody\n",
    );
    write_file(
        &skills.join("bad-u2029/SKILL.md"),
        "---\nname: bad-u2029\ndescription: \"Para\\u2029sep\"\n---\nbody\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);

    assert!(
        set.skill("trimmed-max").is_some(),
        "trimmed 1024-char description with trailing newline should pass: {:?}",
        set.errors
    );
    let multi = set
        .skill("multiline-ok")
        .expect("multiline description should load");
    // Raw description preserved.
    assert!(multi.description.contains('\n'));
    // S0 index entry must be strictly single-line with collapsed whitespace.
    let metadata = set.skills_metadata_body().expect("metadata body");
    let multi_line = metadata
        .lines()
        .find(|line| line.starts_with("- multiline-ok:"))
        .expect("multiline-ok entry in S0");
    assert!(
        multi_line.contains("- multiline-ok: Line one Line two Line three (directory: "),
        "expected normalized single-line S0 entry, got: {multi_line}"
    );
    assert!(
        !metadata.contains("\tLine"),
        "S0 must not leak raw tabs/newlines from description: {metadata}"
    );

    for bad in ["bad-bel", "bad-esc", "bad-u2028", "bad-u2029"] {
        assert!(
            set.skill(bad).is_none(),
            "{bad} must be rejected: {:?}",
            set.skills
        );
        assert!(
            set.errors
                .iter()
                .any(|err| err.path.ends_with(format!("{bad}/SKILL.md"))),
            "missing error for {bad}: {:?}",
            set.errors
        );
    }
}

#[test]
fn s0_metadata_enforces_hard_cap_and_omits_guidance_for_inline_only_skills() {
    // 1. Inline-only skills omit `(directory: ...)` and `SKILL_PATH_GUIDANCE`.
    let inline_set = ResourceSet {
        skills: vec![
            Skill::inline(
                "zeta",
                "Zeta\n  inline",
                "z",
                SkillOrigin::inline(SkillOriginScope::Extension, "ext-z"),
            ),
            Skill::inline(
                "alpha",
                "Alpha inline",
                "a",
                SkillOrigin::inline(SkillOriginScope::Extension, "ext-a"),
            ),
        ],
        ..ResourceSet::default()
    };
    let rendered = inline_set.render_skills_metadata(None);
    assert_eq!(rendered.included_count, 2);
    assert_eq!(rendered.degraded_count, 0);
    assert_eq!(rendered.omitted_count, 0);
    let body = rendered.body.expect("inline metadata body");
    assert!(
        !body.contains("Resolve relative paths"),
        "inline-only set must omit SKILL_PATH_GUIDANCE: {body}"
    );
    assert!(
        !body.contains("(directory:"),
        "inline skills must omit directory suffix: {body}"
    );
    assert_eq!(body, "- alpha: Alpha inline\n- zeta: Zeta inline");

    // 2. Hard cap: `Some(0)` and tiny budgets never exceed `budget`.
    let zero = inline_set.render_skills_metadata(Some(0));
    assert_eq!(zero.body, None);
    assert_eq!(zero.included_count, 0);
    assert_eq!(zero.degraded_count, 0);
    assert_eq!(zero.omitted_count, 2);
    assert_eq!(zero.total_bytes, 0);

    let tiny = inline_set.render_skills_metadata(Some(10));
    assert_eq!(tiny.body, None);
    assert_eq!(tiny.included_count, 0);
    assert_eq!(tiny.degraded_count, 0);
    assert_eq!(tiny.omitted_count, 2);
    assert_eq!(tiny.total_bytes, 0);
}

#[test]
fn load_options_metadata_budget_bytes_is_honored_and_preserved_across_hooks() {
    assert_eq!(
        ResourceSet::default().metadata_budget_bytes,
        Some(DEFAULT_SKILLS_METADATA_MAX_BYTES)
    );

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    for i in 0..5 {
        write_skill(
            &config.join("skills"),
            &format!("skill-{i}"),
            &format!("skill-{i}"),
            &format!("Skill description number {i} {}", "x".repeat(80)),
            "body",
        );
    }
    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // Budget Some(0) must produce None from `skills_metadata_body()`.
    let zero_set = load_resources_with_options(
        &layout,
        false,
        &ResourceLoadOptions::new().with_metadata_budget_bytes(Some(0)),
    );
    assert_eq!(zero_set.metadata_budget_bytes, Some(0));
    assert_eq!(zero_set.skills_metadata_body(), None);
    let zero_render = zero_set.render_skills_metadata_default();
    assert_eq!(zero_render.omitted_count, 5);
    assert_eq!(zero_render.total_bytes, 0);

    // Small budget must cap `skills_metadata_body()` length to <= budget
    // and survive `apply_discovery_hooks`.
    let small_budget = 260;
    let capped_set = load_resources_with_options(
        &layout,
        false,
        &ResourceLoadOptions::new().with_metadata_budget_bytes(Some(small_budget)),
    );
    assert_eq!(capped_set.metadata_budget_bytes, Some(small_budget));
    let render = capped_set.render_skills_metadata_default();
    assert!(render.degraded_count > 0 || render.omitted_count > 0);
    let body = capped_set.skills_metadata_body().expect("capped body");
    assert!(
        body.len() <= small_budget,
        "skills_metadata_body ignored metadata_budget_bytes: {} > {small_budget}\n{body}",
        body.len()
    );

    let ctx = ResourceDiscoveryContext {
        workspace: workspace.clone(),
        config_dir: config.clone(),
        project_trusted: false,
    };
    let after_hooks = block_on(apply_discovery_hooks(
        capped_set,
        &[],
        &ctx,
        &ResourceFilterSet::default(),
    ));
    assert_eq!(after_hooks.metadata_budget_bytes, Some(small_budget));
    assert_eq!(
        after_hooks.skills_metadata_body().as_deref(),
        Some(body.as_str())
    );
}

#[test]
fn filter_include_on_user_skills_does_not_drop_user_prompts_or_themes() {
    let filter = ResourceFilterSet::parse(["+user:skills/alpha"]).unwrap();
    assert!(filter.allows(ResourceKind::Skill, "alpha", ResourceScope::User));
    assert!(!filter.allows(ResourceKind::Skill, "beta", ResourceScope::User));
    // User prompts and themes must survive `+user:skills/alpha`.
    assert!(filter.allows(ResourceKind::Prompt, "review", ResourceScope::User));
    assert!(filter.allows(ResourceKind::Theme, "midnight", ResourceScope::User));

    // Bare include pattern (no kind prefix) applies to all kinds in that scope.
    let bare = ResourceFilterSet::parse(["+user:alpha*"]).unwrap();
    assert!(bare.allows(ResourceKind::Skill, "alpha", ResourceScope::User));
    assert!(!bare.allows(ResourceKind::Prompt, "review", ResourceScope::User));
    assert!(bare.allows(ResourceKind::Prompt, "alpha-prompt", ResourceScope::User));
    assert!(!bare.allows(ResourceKind::Theme, "midnight", ResourceScope::User));
}

#[test]
fn trust_gate_runs_before_dedup_highest_precedence_wins_and_paths_are_canonical() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let shared_root = dir.path().join("shared-skills");
    let mid_root = dir.path().join("mid-skills");
    fs::create_dir_all(&workspace).unwrap();

    write_skill(&shared_root, "dup", "dup", "from-shared", "body-shared");
    write_skill(&mid_root, "dup", "dup", "from-mid", "body-mid");

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // 1. Untrusted project root sharing the same canonical path as a user root
    // must NOT suppress the user root when `project_trusted == false`.
    let options_trust_conflict = ResourceLoadOptions::new()
        .with_extra_skill_dir(SkillDirSpec::new(&shared_root, ResourceSource::User, false))
        .with_extra_skill_dir(SkillDirSpec::new(
            &shared_root,
            ResourceSource::Project,
            true,
        ));
    let untrusted = load_resources_with_options(&layout, false, &options_trust_conflict);
    let skill = untrusted
        .skill("dup")
        .expect("user root must survive untrusted project root on same path");
    assert_eq!(skill.source(), ResourceSource::User);
    assert_eq!(skill.description, "from-shared");

    // 2. When trusted, duplicate canonical root keeps the HIGHEST-precedence spec:
    // shared_root (User, low) < mid_root (User, mid) < shared_root (Project, high).
    // Highest precedence for `shared_root` is Project (above `mid_root`), so `dup`
    // must come from `shared_root` with `ResourceSource::Project`.
    let options_high_wins = ResourceLoadOptions::new()
        .with_extra_skill_dir(SkillDirSpec::new(&shared_root, ResourceSource::User, false))
        .with_extra_skill_dir(SkillDirSpec::new(&mid_root, ResourceSource::User, false))
        .with_extra_skill_dir(SkillDirSpec::new(
            &shared_root,
            ResourceSource::Project,
            true,
        ));
    let trusted = load_resources_with_options(&layout, true, &options_high_wins);
    let winner = trusted.skill("dup").expect("dup skill");
    assert_eq!(winner.source(), ResourceSource::Project);
    assert_eq!(winner.description, "from-shared");
    assert_eq!(
        winner.path(),
        fs::canonicalize(shared_root.join("dup/SKILL.md")).unwrap()
    );

    // 3. Relative root path still yields canonical absolute path in S0.
    let relative_root = shared_root.join("../shared-skills");
    let rel_set = load_resources_with_options(
        &layout,
        false,
        &ResourceLoadOptions::new().with_extra_skill_dir(SkillDirSpec::new(
            relative_root,
            ResourceSource::User,
            false,
        )),
    );
    let loaded = rel_set.skill("dup").expect("relative root skill");
    assert!(
        loaded.path().is_absolute() && !loaded.path().to_string_lossy().contains(".."),
        "expected canonical absolute path, got: {}",
        loaded.path().display()
    );
    assert_eq!(
        loaded.path(),
        fs::canonicalize(shared_root.join("dup/SKILL.md")).unwrap()
    );
}

#[test]
fn ordinary_empty_subdirs_are_silently_skipped_while_bundled_keeps_missing_skill_file() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    write_skill(&config.join("skills"), "ok", "ok", "Valid skill", "body");
    fs::create_dir_all(config.join("skills/empty-helper")).unwrap();

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);
    assert!(
        set.errors.is_empty(),
        "empty subdir in ordinary scan must not error: {:?}",
        set.errors
    );
    assert!(
        !set.diagnostics
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::MissingSkillFile),
        "empty subdir in ordinary scan must not emit MissingSkillFile: {:?}",
        set.diagnostics
    );

    // Bundled package explicit root still emits MissingSkillFile.
    let pkg = dir.path().join("pkg");
    write_skill(&pkg.join("skills"), "good", "good", "Bundled skill", "body");
    fs::create_dir_all(pkg.join("skills/incomplete")).unwrap();
    let bundled = load_package_resources_with_themes(
        &pkg,
        &["skills".to_string()],
        &[],
        &[],
        ResourceSource::Project,
    );
    assert!(bundled.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::MissingSkillFile
            && d.path.ends_with("incomplete/SKILL.md")
    }));
}

struct FailingAndInvalidHook;

#[async_trait]
impl ResourceDiscoveryHook for FailingAndInvalidHook {
    async fn discover(
        &self,
        _context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        Ok(DiscoveredResources {
            skills: vec![SkillContribution {
                name: "Bad Name".to_string(),
                description: "desc".to_string(),
                body: "body".to_string(),
                ..SkillContribution::default()
            }],
            templates: vec![PromptContribution {
                name: "bad/prompt".to_string(),
                description: None,
                body: "body".to_string(),
            }],
            themes: vec![ThemeContribution {
                name: "bad theme".to_string(),
                description: None,
                data: json!({}),
            }],
        })
    }
}

struct ErrorHook;

#[async_trait]
impl ResourceDiscoveryHook for ErrorHook {
    async fn discover(
        &self,
        _context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        Err(LoomError::new(ErrorKind::Config, "hook boom"))
    }
}

#[test]
fn every_error_emits_matching_structured_diagnostic_across_all_loaders() {
    // 1. Bundled loader: missing, escaping, wrong extension errors all have diagnostics.
    let dir = tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    write_file(&pkg.join("prompts/raw.txt"), "not md");
    write_file(&pkg.join("themes/raw.txt"), "not theme");
    let bundled = load_package_resources_with_themes(
        &pkg,
        &["../escape".to_string(), "skills/missing".to_string()],
        &["prompts/raw.txt".to_string()],
        &["themes/raw.txt".to_string()],
        ResourceSource::Project,
    );
    assert!(!bundled.errors.is_empty());
    for err in &bundled.errors {
        assert!(
            bundled
                .diagnostics
                .iter()
                .any(|d| d.path == err.path && d.message == err.message),
            "bundled error missing matching diagnostic: {err:?}\ndiagnostics: {:?}",
            bundled.diagnostics
        );
    }

    // 2. Discovery hooks: hook error + invalid contributions all have diagnostics.
    let hooks: Vec<Arc<dyn ResourceDiscoveryHook>> =
        vec![Arc::new(ErrorHook), Arc::new(FailingAndInvalidHook)];
    let ctx = ResourceDiscoveryContext {
        workspace: PathBuf::from("/ws"),
        config_dir: PathBuf::from("/cfg"),
        project_trusted: true,
    };
    let discovered = block_on(apply_discovery_hooks(
        ResourceSet::default(),
        &hooks,
        &ctx,
        &ResourceFilterSet::default(),
    ));
    assert_eq!(discovered.errors.len(), 4, "{:?}", discovered.errors);
    for err in &discovered.errors {
        assert!(
            discovered
                .diagnostics
                .iter()
                .any(|d| d.path == err.path && d.message == err.message),
            "discovery error missing matching diagnostic: {err:?}\ndiagnostics: {:?}",
            discovered.diagnostics
        );
    }

    // 3. Disk loader symlink errors emit matching diagnostics.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let ws = dir.path().join("ws");
        let cfg = dir.path().join("cfg");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, cfg.join("skills")).unwrap();
        symlink(&outside, cfg.join("prompts")).unwrap();
        symlink(&outside, cfg.join("themes")).unwrap();
        let disk = load_resources(
            &WorkspaceLayout::new(&ws, ".state").with_config_dir(&cfg),
            false,
        );
        assert_eq!(disk.errors.len(), 3, "{:?}", disk.errors);
        for err in &disk.errors {
            assert!(
                disk.diagnostics
                    .iter()
                    .any(|d| d.path == err.path && d.message == err.message),
                "disk error missing matching diagnostic: {err:?}\ndiagnostics: {:?}",
                disk.diagnostics
            );
        }
    }
}

struct CompactListRenderer;

impl SkillIndexRenderer for CompactListRenderer {
    fn render(&self, skills: &[Skill], _max_bytes: Option<usize>) -> SkillsMetadataRender {
        let names: Vec<&str> = skills
            .iter()
            .filter(|s| !s.disable_model_invocation)
            .map(|s| s.name.as_str())
            .collect();
        if names.is_empty() {
            return SkillsMetadataRender {
                body: None,
                included_count: 0,
                degraded_count: 0,
                omitted_count: 0,
                total_bytes: 0,
            };
        }
        let body = format!("CUSTOM: {}", names.join(", "));
        let total_bytes = body.len();
        SkillsMetadataRender {
            body: Some(body),
            included_count: names.len(),
            degraded_count: 0,
            omitted_count: 0,
            total_bytes,
        }
    }
}

#[test]
fn skill_index_renderer_strategy_supports_default_and_custom_implementations() {
    let skills = vec![
        Skill::inline(
            "alpha",
            "Alpha description",
            "alpha body",
            SkillOrigin::inline(SkillOriginScope::User, "alpha"),
        ),
        Skill::inline(
            "hidden",
            "Hidden description",
            "hidden body",
            SkillOrigin::inline(SkillOriginScope::User, "hidden"),
        ),
    ];
    let mut skills = skills;
    skills[1].disable_model_invocation = true;

    let default_renderer: Arc<dyn SkillIndexRenderer> = Arc::new(DefaultSkillIndexRenderer::new());
    let default_render = default_renderer.render(&skills, None);
    assert_eq!(default_render.included_count, 1);
    assert!(
        default_render
            .body
            .as_deref()
            .unwrap()
            .contains("- alpha: Alpha description")
    );

    let custom_renderer: Arc<dyn SkillIndexRenderer> = Arc::new(CompactListRenderer);
    let custom_render = custom_renderer.render(&skills, Some(10));
    assert_eq!(custom_render.body.as_deref(), Some("CUSTOM: alpha"));
    assert_eq!(custom_render.included_count, 1);
}

#[test]
fn load_skills_false_skips_disk_skill_scanning_while_loading_templates_and_themes() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    let cfg = dir.path().join("cfg");
    fs::create_dir_all(&ws).unwrap();

    // Write both a valid skill and an intentionally malformed SKILL.md that
    // would produce a parse error if scanned.
    write_skill(&cfg.join("skills"), "valid", "valid", "Valid skill", "body");
    write_file(
        &cfg.join("skills/broken/SKILL.md"),
        "---\nname: [not valid yaml\n---\nbody\n",
    );
    write_file(&cfg.join("prompts/hello.md"), "Hello prompt");
    write_file(
        &cfg.join("themes/nord.json"),
        r#"{"name": "nord", "accent": "blue"}"#,
    );

    let layout = WorkspaceLayout::new(&ws, ".state").with_config_dir(&cfg);
    let loader = DefaultResourceLoader::new();

    // Baseline with skills enabled: valid skill loads and broken SKILL.md errors.
    let enabled =
        loader.load_with_filters_and_skills(&layout, true, &ResourceFilterSet::default(), true);
    assert_eq!(enabled.skills.len(), 1);
    assert!(!enabled.errors.is_empty());

    // With load_skills = false: zero skills, zero skill errors/diagnostics,
    // and templates/themes still load cleanly.
    let disabled =
        loader.load_with_filters_and_skills(&layout, true, &ResourceFilterSet::default(), false);
    assert!(disabled.skills.is_empty());
    assert!(
        disabled.errors.is_empty(),
        "broken SKILL.md must not be parsed when load_skills=false: {:?}",
        disabled.errors
    );
    assert!(
        disabled.diagnostics.is_empty(),
        "no skill diagnostics expected when load_skills=false: {:?}",
        disabled.diagnostics
    );
    assert_eq!(disabled.templates.len(), 1);
    assert_eq!(disabled.themes.len(), 1);
}
