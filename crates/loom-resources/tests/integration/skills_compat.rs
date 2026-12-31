use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::LoomError;
use loom_layout::WorkspaceLayout;
use loom_resources::{
    DEFAULT_SKILLS_METADATA_MAX_BYTES, DefaultResourceLoader, DiscoveredResources,
    ResourceDiagnostic, ResourceDiagnosticCode, ResourceDiagnosticSeverity,
    ResourceDiscoveryContext, ResourceDiscoveryHook, ResourceFilterSet, ResourceKind,
    ResourceLoadOptions, ResourceLoader, ResourceSource, Skill, SkillBodySource, SkillContribution,
    SkillDirSpec, SkillOrigin, SkillOriginScope, apply_discovery_hooks, load_package_resources,
    load_resources_with_options,
};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_skill(root: &Path, dir: &str, name: &str, description: &str, extra: &str, body: &str) {
    write_file(
        &root.join(dir).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n{extra}---\n{body}\n"),
    );
}

#[test]
fn yaml_frontmatter_supports_multiline_escapes_unknown_fields_and_strict_bool() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config.join("skills/rich/SKILL.md"),
        "---\r\nname: \"rich\"\r\ndescription: |\r\n  Line one\r\n  Line two\r\nallowed-tools:\r\n  - read\r\n  - grep\r\nmetadata:\r\n  owner: platform # inline comment\r\ndisable-model-invocation: true\r\n---\r\nBody text\r\n",
    );
    write_file(
        &config.join("skills/bad-bool-str/SKILL.md"),
        "---\nname: bad-bool-str\ndescription: Bad bool\ndisable-model-invocation: \"yes\"\n---\nbody\n",
    );
    write_file(
        &config.join("skills/bad-bool-int/SKILL.md"),
        "---\nname: bad-bool-int\ndescription: Bad bool\ndisable-model-invocation: 1\n---\nbody\n",
    );
    write_file(
        &config.join("skills/bad-colon/SKILL.md"),
        "---\nname: bad:colon\ndescription: Colon name\n---\nbody\n",
    );
    write_file(&config.join("skills/empty-fm/SKILL.md"), "---\n---\nbody\n");
    write_file(
        &config.join("skills/list-root/SKILL.md"),
        "---\n- a\n- b\n---\nbody\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources_with_options(&layout, false, &ResourceLoadOptions::default());

    assert_eq!(set.skills.len(), 1);
    let rich = set.skill("rich").unwrap();
    assert_eq!(rich.description, "Line one\nLine two\n");
    assert!(rich.disable_model_invocation);
    assert_eq!(rich.read_body_sync().unwrap(), "Body text");
    assert!(!set.has_model_invocable_skills());
    assert_eq!(set.skills_metadata_body(), None);

    assert_eq!(set.errors.len(), 5, "{:?}", set.errors);
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("bad-bool-str/SKILL.md") && e.message.contains("boolean"))
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("bad-bool-int/SKILL.md") && e.message.contains("boolean"))
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("bad-colon/SKILL.md") && e.message.contains("`:`"))
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("empty-fm/SKILL.md") && e.message.contains("description"))
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("list-root/SKILL.md") && e.message.contains("mapping"))
    );
}

#[test]
fn agents_skills_precedence_trust_gating_dedup_and_helper_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let user_agents = dir.path().join("home/.agents/skills");
    let user_extra = dir.path().join("extra-user");
    let project_extra = dir.path().join("extra-project");
    let project_agents = workspace.join(".agents/skills");
    let project_layout = workspace.join(".state/skills");
    let user_layout = config.join("skills");

    write_skill(&user_agents, "shared", "shared", "user-agents", "", "u0");
    write_skill(&user_layout, "shared", "shared", "user-layout", "", "u1");
    write_skill(&user_extra, "shared", "shared", "user-extra", "", "u2");
    write_skill(
        &project_agents,
        "shared",
        "shared",
        "project-agents",
        "",
        "p0",
    );
    write_skill(
        &project_layout,
        "shared",
        "shared",
        "project-layout",
        "",
        "p1",
    );
    write_skill(
        &project_extra,
        "shared",
        "shared",
        "project-extra",
        "",
        "p2",
    );

    // Helper dirs starting with `.` or `_` must be ignored without errors.
    write_file(&project_agents.join(".git/config"), "ignored");
    write_file(&project_agents.join("_shared/README.md"), "ignored");
    // Ordinary subdir without SKILL.md is silently skipped (no error or diagnostic).
    fs::create_dir_all(project_agents.join("empty-helper")).unwrap();

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // Default options do NOT enable .agents/skills.
    let default_set = load_resources_with_options(&layout, true, &ResourceLoadOptions::default());
    assert_eq!(
        default_set.skill("shared").unwrap().description,
        "project-layout"
    );

    let options = ResourceLoadOptions::new()
        .with_agents_skills(true)
        .with_user_agents_skills_dir(&user_agents)
        // Duplicate canonical root must not produce self-collision.
        .with_extra_skill_dir(SkillDirSpec::new(&user_extra, ResourceSource::User, false))
        .with_extra_skill_dir(SkillDirSpec::new(
            user_extra.join("."),
            ResourceSource::User,
            false,
        ))
        .with_extra_skill_dir(SkillDirSpec::new(
            &project_extra,
            ResourceSource::Project,
            true,
        ));

    // Untrusted: skips project layout, project .agents/skills, and trusted extra dirs.
    let untrusted = DefaultResourceLoader::with_options(options.clone()).load(&layout, false);
    assert_eq!(untrusted.skill("shared").unwrap().description, "user-extra");
    assert!(
        untrusted.diagnostics.iter().any(|d| {
            d.code == ResourceDiagnosticCode::UntrustedSkipped
                && d.severity == ResourceDiagnosticSeverity::Info
                && d.path == project_agents
        }),
        "{:?}",
        untrusted.diagnostics
    );
    assert!(
        untrusted.diagnostics.iter().any(|d| {
            d.code == ResourceDiagnosticCode::UntrustedSkipped && d.path == project_extra
        }),
        "{:?}",
        untrusted.diagnostics
    );

    // Trusted: full symmetric precedence chain + 5 collisions for `shared`:
    // user-agents < user-layout < user-extra < project-agents < project-layout < project-extra.
    let trusted = DefaultResourceLoader::with_options(options).load(&layout, true);
    let shared = trusted.skill("shared").unwrap();
    let canonical_project_extra_skill =
        fs::canonicalize(project_extra.join("shared/SKILL.md")).unwrap();
    let canonical_project_layout_skill =
        fs::canonicalize(project_layout.join("shared/SKILL.md")).unwrap();
    assert_eq!(shared.description, "project-extra");
    assert_eq!(shared.path(), canonical_project_extra_skill);

    let collisions: Vec<&ResourceDiagnostic> = trusted
        .diagnostics
        .iter()
        .filter(|d| {
            d.code == ResourceDiagnosticCode::Collision && d.name.as_deref() == Some("shared")
        })
        .collect();
    assert_eq!(collisions.len(), 5, "{collisions:?}");
    assert!(collisions.iter().any(|d| {
        d.path == canonical_project_extra_skill
            && d.replaced_path.as_deref() == Some(canonical_project_layout_skill.as_path())
    }));
    assert!(
        !trusted
            .diagnostics
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::MissingSkillFile
                && d.path.ends_with("empty-helper/SKILL.md")),
        "ordinary empty subdir must be silently skipped: {:?}",
        trusted.diagnostics
    );
    assert!(trusted.errors.is_empty(), "{:?}", trusted.errors);
    assert!(
        !trusted
            .diagnostics
            .iter()
            .any(|d| d.path.to_string_lossy().contains(".git")
                || d.path.to_string_lossy().contains("_shared"))
    );

    // Reload determinism: identical diagnostics order.
    let again = load_resources_with_options(
        &layout,
        true,
        &ResourceLoadOptions::new()
            .with_agents_skills(true)
            .with_user_agents_skills_dir(&user_agents)
            .with_extra_skill_dir(SkillDirSpec::new(&user_extra, ResourceSource::User, false))
            .with_extra_skill_dir(SkillDirSpec::new(
                &project_extra,
                ResourceSource::Project,
                true,
            )),
    );
    assert_eq!(trusted, again);
}

#[test]
fn metadata_budget_truncates_on_whole_entry_boundaries_and_handles_utf8() {
    let mut set = loom_resources::ResourceSet::default();
    for i in 0..10 {
        let dir = PathBuf::from(format!("/skills/skill-{i}"));
        let skill_md = dir.join("SKILL.md");
        set.skills.push(Skill {
            name: format!("skill-{i}"),
            description: format!("Description with unicode café #{i} {}", "x".repeat(40)),
            license: None,
            compatibility: None,
            metadata: BTreeMap::new(),
            allowed_tools: None,
            extra: BTreeMap::new(),
            disable_model_invocation: i == 0,
            disable_slash_command: false,
            origin: SkillOrigin::file(SkillOriginScope::User, &skill_md),
            body_source: SkillBodySource::File {
                skill_md,
                bundle_root: Some(dir),
                frontmatter_digest: String::new(),
                integrity: None,
            },
        });
    }
    let full = set.render_skills_metadata(None);
    assert_eq!(full.included_count, 9);
    assert_eq!(full.degraded_count, 0);
    assert_eq!(full.omitted_count, 0);
    let body = full.body.unwrap();
    assert!(!body.contains("skill-0"));
    assert!(body.contains("skill-1"));
    assert!(body.contains("skill-9"));

    // Mid budget triggers fair degradation to name-only before omitting entries.
    let mid_budget = 450;
    let degraded = set.render_skills_metadata(Some(mid_budget));
    assert_eq!(degraded.included_count, 9);
    assert!(degraded.degraded_count > 0 && degraded.degraded_count <= 9);
    assert_eq!(degraded.omitted_count, 0);
    let d_body = degraded.body.unwrap();
    assert!(
        d_body.len() <= mid_budget,
        "len {} > {mid_budget}: {d_body}",
        d_body.len()
    );
    assert!(
        d_body.contains("shown as name-only due to metadata budget; use /skill:<name> to invoke")
    );
    assert_eq!(degraded.total_bytes, d_body.len());
    assert_eq!(DEFAULT_SKILLS_METADATA_MAX_BYTES, 16 * 1024);

    // Every included line is either an intact full entry or an intact name-only entry.
    for line in d_body.lines().filter(|l| l.starts_with("- skill-")) {
        assert!(
            line.ends_with(')') || !line.contains(':'),
            "truncated line: {line}"
        );
    }

    // Tighter budget forces omission after degrading all entries to name-only.
    let tight_budget = 140;
    let truncated = set.render_skills_metadata(Some(tight_budget));
    assert!(truncated.included_count > 0 && truncated.included_count < 9);
    assert_eq!(truncated.included_count + truncated.omitted_count, 9);
    assert_eq!(truncated.degraded_count, truncated.included_count);
    let t_body = truncated.body.unwrap();
    assert!(
        t_body.len() <= tight_budget,
        "len {} > {tight_budget}: {t_body}",
        t_body.len()
    );
    assert!(t_body.contains("omitted due to metadata budget; use /skill:<name> to invoke"));
    assert_eq!(truncated.total_bytes, t_body.len());
}

#[test]
fn package_skill_root_scans_subdirs_ignores_helpers_and_records_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    write_skill(
        &pkg,
        "skills/alpha",
        "alpha",
        "Alpha skill",
        "",
        "alpha body",
    );
    write_skill(&pkg, "skills/beta", "beta", "Beta skill", "", "beta body");
    write_file(
        &pkg.join("override.md"),
        "---\nname: alpha\ndescription: Alpha override\n---\nalpha v2\n",
    );
    write_file(&pkg.join("skills/.hidden/notes.md"), "ignore");
    write_file(&pkg.join("skills/_shared/util.md"), "ignore");
    fs::create_dir_all(pkg.join("skills/incomplete")).unwrap();

    let set = load_package_resources(
        &pkg,
        &["skills".to_string(), "override.md".to_string()],
        &[],
        ResourceSource::Extension,
    );
    assert_eq!(set.skills.len(), 2);
    assert_eq!(set.skill("alpha").unwrap().description, "Alpha override");
    assert_eq!(set.skill("beta").unwrap().description, "Beta skill");
    assert!(set.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::Collision
            && d.kind == Some(ResourceKind::Skill)
            && d.name.as_deref() == Some("alpha")
    }));
    assert!(set.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::MissingSkillFile
            && d.path.ends_with("incomplete/SKILL.md")
    }));
}

struct OverrideHook(String);

#[async_trait]
impl ResourceDiscoveryHook for OverrideHook {
    async fn discover(
        &self,
        _context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        Ok(DiscoveredResources {
            skills: vec![SkillContribution {
                name: "same".to_string(),
                description: self.0.clone(),
                body: self.0.clone(),
                disable_model_invocation: true,
                ..SkillContribution::default()
            }],
            ..DiscoveredResources::default()
        })
    }
}

#[test]
fn discovery_hooks_record_collision_diagnostics_and_disable_model_invocation() {
    let base = loom_resources::ResourceSet::default();
    let hooks: Vec<Arc<dyn ResourceDiscoveryHook>> = vec![
        Arc::new(OverrideHook("first".to_string())),
        Arc::new(OverrideHook("second".to_string())),
    ];
    let ctx = ResourceDiscoveryContext {
        workspace: PathBuf::from("/ws"),
        config_dir: PathBuf::from("/cfg"),
        project_trusted: true,
    };
    let result = block_on(apply_discovery_hooks(
        base,
        &hooks,
        &ctx,
        &ResourceFilterSet::default(),
    ));
    let skill = result.skill("same").unwrap();
    assert_eq!(skill.description, "second");
    assert!(skill.disable_model_invocation);
    assert!(result.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::Collision
            && d.severity == ResourceDiagnosticSeverity::Warning
            && d.name.as_deref() == Some("same")
    }));
}
