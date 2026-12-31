use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ContentBlock, LoomError, Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    DefaultResourceLoader, DiscoveredResources, MAX_SKILL_COMPATIBILITY_LEN, MAX_SKILL_EXTRA_BYTES,
    MAX_SKILL_EXTRA_KEYS, MAX_SKILL_FRONTMATTER_BYTES, MAX_SKILL_METADATA_BYTES,
    MAX_SKILL_METADATA_ENTRIES, ResourceDiagnosticCode, ResourceDiagnosticSeverity,
    ResourceDiscoveryContext, ResourceDiscoveryHook, ResourceFilterSet, ResourceLoadOptions,
    ResourceLoader, ResourceScope, ResourceSet, ResourceSource, Skill, SkillBodyProvider,
    SkillBodySource, SkillContribution, SkillDirSpec, SkillOrigin, SkillOriginScope, SkillTool,
    WARN_SKILL_BODY_BYTES, WARN_SKILL_BODY_LINES, apply_discovery_hooks,
    load_package_resources_with_origin, load_resources, load_resources_with_options,
};
use serde_json::json;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn frontmatter_exceeding_size_cap_is_rejected_while_large_body_streams_with_warning() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    // Frontmatter larger than 64 KiB must be rejected.
    let huge_pad = "x".repeat(MAX_SKILL_FRONTMATTER_BYTES + 128);
    write_file(
        &config.join("skills/huge-fm/SKILL.md"),
        &format!("---\nname: huge-fm\ndescription: ok\n# {huge_pad}\n---\nbody\n"),
    );

    // Body exceeding 24,000 bytes must still load AND emit a BodyTooLarge warning.
    let big_bytes_body = "b".repeat(WARN_SKILL_BODY_BYTES + 50);
    write_file(
        &config.join("skills/big-bytes/SKILL.md"),
        &format!("---\nname: big-bytes\ndescription: Big byte body\n---\n{big_bytes_body}\n"),
    );

    // Body exceeding 500 lines (even when under 24,000 bytes) emits a BodyTooLarge warning.
    let many_lines_body = "line\n".repeat(WARN_SKILL_BODY_LINES + 5);
    write_file(
        &config.join("skills/many-lines/SKILL.md"),
        &format!("---\nname: many-lines\ndescription: Many line body\n---\n{many_lines_body}"),
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);

    assert!(set.skill("huge-fm").is_none());
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("huge-fm/SKILL.md") && e.message.contains("exceeds maximum")),
        "{:?}",
        set.errors
    );

    let big = set.skill("big-bytes").expect("big-bytes should load");
    assert!(matches!(big.body_source, SkillBodySource::File { .. }));
    assert_eq!(big.read_body_sync().unwrap().len(), big_bytes_body.len());

    // Body is NOT retained in memory: modifying the body on disk is observed on next read.
    write_file(
        &config.join("skills/big-bytes/SKILL.md"),
        "---\nname: big-bytes\ndescription: Big byte body\n---\nupdated body\n",
    );
    assert_eq!(big.read_body_sync().unwrap(), "updated body");

    assert!(set.skill("many-lines").is_some());
    let body_warnings: Vec<_> = set
        .diagnostics
        .iter()
        .filter(|d| {
            d.code == ResourceDiagnosticCode::BodyTooLarge
                && d.severity == ResourceDiagnosticSeverity::Warning
        })
        .collect();
    assert_eq!(body_warnings.len(), 2, "{body_warnings:?}");
}

#[test]
fn flat_directory_name_defaults_to_dir_and_rejects_mismatched_explicit_name() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    // Omitting `name` defaults to directory name.
    write_file(
        &config.join("skills/auto-named/SKILL.md"),
        "---\ndescription: Uses parent directory name\n---\nauto body\n",
    );
    // Explicit name matching directory succeeds.
    write_file(
        &config.join("skills/matched/SKILL.md"),
        "---\nname: matched\ndescription: Matches parent directory\n---\nmatched body\n",
    );
    // Explicit name differing from directory name is rejected.
    write_file(
        &config.join("skills/dir-a/SKILL.md"),
        "---\nname: dir-b\ndescription: Mismatched name\n---\nbody\n",
    );
    // Invalid directory name with omitted `name` is rejected.
    write_file(
        &config.join("skills/Invalid_Dir/SKILL.md"),
        "---\ndescription: Invalid defaulted name\n---\nbody\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);

    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["auto-named", "matched"]);
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("dir-a/SKILL.md") && e.message.contains("does not match")),
        "{:?}",
        set.errors
    );
    assert!(
        set.errors
            .iter()
            .any(|e| e.path.ends_with("Invalid_Dir/SKILL.md")
                && e.message.contains("invalid skill name")),
        "{:?}",
        set.errors
    );
}

#[test]
fn bare_package_markdown_defaults_to_stem_allows_explicit_name_and_has_no_bundle_root() {
    let dir = tempdir().unwrap();
    let pkg = dir.path();

    write_file(
        &pkg.join("skills/stem-skill.md"),
        "---\ndescription: Stem defaulted\n---\nstem body\n",
    );
    write_file(
        &pkg.join("skills/raw.md"),
        "---\nname: explicit-bare\ndescription: Explicit bare name\n---\nbare body\n",
    );
    write_file(
        &pkg.join("skills/dir-skill/SKILL.md"),
        "---\ndescription: Directory skill\n---\ndir body\n",
    );

    let set = load_package_resources_with_origin(
        pkg,
        &[
            "skills/stem-skill.md".to_string(),
            "skills/raw.md".to_string(),
            "skills/dir-skill".to_string(),
        ],
        &[],
        &[],
        SkillOriginScope::UserPackage,
        Some("demo-pkg"),
    );
    assert!(set.errors.is_empty(), "{:?}", set.errors);

    let stem = set.skill("stem-skill").expect("stem-skill");
    assert_eq!(stem.origin.scope, SkillOriginScope::UserPackage);
    assert_eq!(stem.origin.provider_id.as_deref(), Some("demo-pkg"));
    assert_eq!(stem.filesystem_directory(), None);
    let expanded_stem = stem.expand("");
    assert_eq!(expanded_stem, "stem body");

    let bare = set.skill("explicit-bare").expect("explicit-bare");
    assert_eq!(bare.filesystem_directory(), None);
    assert_eq!(bare.read_body_sync().unwrap(), "bare body");

    let dir_skill = set.skill("dir-skill").expect("dir-skill");
    assert_eq!(
        dir_skill.filesystem_directory(),
        Some(
            fs::canonicalize(pkg.join("skills/dir-skill"))
                .unwrap()
                .as_path()
        )
    );
    assert!(dir_skill.expand("").contains("Skill directory:"));
}

#[test]
fn frontmatter_preserves_license_compatibility_metadata_extra_and_invocation_flags() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config.join("skills/full-meta/SKILL.md"),
        r#"---
name: full-meta
description: Full metadata skill
license: Apache-2.0
compatibility: Requires git >= 2.30
disable-slash-command: true
allowed-tools:
  - read
  - grep
metadata:
  owner: platform
  version: 1.5
  experimental: true
  rank: 42
custom-tag: alpha
nested-extra:
  z: 1
  a: 2
---
body text
"#,
    );

    // Invalid metadata / license / compatibility / extra caps.
    write_file(
        &config.join("skills/empty-license/SKILL.md"),
        "---\ndescription: ok\nlicense: \"   \"\n---\nbody\n",
    );
    write_file(
        &config.join("skills/long-compat/SKILL.md"),
        &format!(
            "---\ndescription: ok\ncompatibility: \"{}\"\n---\nbody\n",
            "c".repeat(MAX_SKILL_COMPATIBILITY_LEN + 1)
        ),
    );
    write_file(
        &config.join("skills/null-meta/SKILL.md"),
        "---\ndescription: ok\nmetadata:\n  key: null\n---\nbody\n",
    );
    write_file(
        &config.join("skills/nested-meta/SKILL.md"),
        "---\ndescription: ok\nmetadata:\n  nested:\n    a: b\n---\nbody\n",
    );
    write_file(
        &config.join("skills/seq-meta/SKILL.md"),
        "---\ndescription: ok\nmetadata:\n  items:\n    - one\n---\nbody\n",
    );
    let too_many_meta: String = (0..=MAX_SKILL_METADATA_ENTRIES)
        .map(|i| format!("  k{i}: v{i}\n"))
        .collect();
    write_file(
        &config.join("skills/many-meta/SKILL.md"),
        &format!("---\ndescription: ok\nmetadata:\n{too_many_meta}---\nbody\n"),
    );
    write_file(
        &config.join("skills/huge-meta/SKILL.md"),
        &format!(
            "---\ndescription: ok\nmetadata:\n  big: \"{}\"\n---\nbody\n",
            "m".repeat(MAX_SKILL_METADATA_BYTES)
        ),
    );
    let too_many_extra: String = (0..=MAX_SKILL_EXTRA_KEYS)
        .map(|i| format!("extra_{i}: {i}\n"))
        .collect();
    write_file(
        &config.join("skills/many-extra/SKILL.md"),
        &format!("---\ndescription: ok\n{too_many_extra}---\nbody\n"),
    );
    write_file(
        &config.join("skills/huge-extra/SKILL.md"),
        &format!(
            "---\ndescription: ok\nbig_extra: \"{}\"\n---\nbody\n",
            "e".repeat(MAX_SKILL_EXTRA_BYTES)
        ),
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);

    assert_eq!(set.skills.len(), 1, "{:?}", set.skills);
    let skill = set.skill("full-meta").unwrap();
    assert_eq!(skill.license.as_deref(), Some("Apache-2.0"));
    assert_eq!(skill.compatibility.as_deref(), Some("Requires git >= 2.30"));
    assert!(skill.disable_slash_command);
    assert!(!skill.disable_model_invocation);
    assert_eq!(
        skill.metadata,
        BTreeMap::from([
            ("experimental".to_string(), "true".to_string()),
            ("owner".to_string(), "platform".to_string()),
            ("rank".to_string(), "42".to_string()),
            ("version".to_string(), "1.5".to_string()),
        ])
    );
    assert_eq!(
        skill.extra.get("custom-tag"),
        Some(&serde_json::json!("alpha"))
    );
    assert_eq!(
        skill.extra.get("nested-extra"),
        Some(&serde_json::json!({"a": 2, "z": 1}))
    );
    assert_eq!(set.errors.len(), 9, "{:?}", set.errors);
}

#[test]
fn disabling_both_model_and_slash_invocation_emits_no_entry_point_warning() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config.join("skills/unreachable/SKILL.md"),
        "---\ndescription: Unreachable\ndisable-model-invocation: true\ndisable-slash-command: true\n---\nbody\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);
    assert!(set.errors.is_empty(), "{:?}", set.errors);
    let skill = set.skill("unreachable").expect("skill still builds");
    assert!(skill.disable_model_invocation);
    assert!(skill.disable_slash_command);
    assert!(set.diagnostics.iter().any(|d| {
        d.code == ResourceDiagnosticCode::NoEntryPoint
            && d.severity == ResourceDiagnosticSeverity::Warning
            && d.name.as_deref() == Some("unreachable")
    }));
}

#[test]
fn frontmatter_digest_is_deterministic_and_sensitive_to_metadata_changes() {
    let dir = tempdir().unwrap();
    let ws1 = dir.path().join("ws1");
    let cfg1 = dir.path().join("cfg1");
    let cfg2 = dir.path().join("cfg2");
    let cfg3 = dir.path().join("cfg3");
    fs::create_dir_all(&ws1).unwrap();

    // Same metadata, different YAML key order and different body -> identical digest.
    write_file(
        &cfg1.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: Desc\nlicense: MIT\nmetadata:\n  b: 2\n  a: 1\n---\nBody one\n",
    );
    write_file(
        &cfg2.join("skills/alpha/SKILL.md"),
        "---\nlicense: MIT\nmetadata:\n  a: 1\n  b: 2\ndescription: Desc\nname: alpha\n---\nCompletely different body\n",
    );
    // Changing invocation flag changes digest.
    write_file(
        &cfg3.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: Desc\nlicense: MIT\ndisable-slash-command: true\nmetadata:\n  a: 1\n  b: 2\n---\nBody one\n",
    );

    let d1 = load_resources(
        &WorkspaceLayout::new(&ws1, ".s").with_config_dir(&cfg1),
        false,
    )
    .skill("alpha")
    .unwrap()
    .frontmatter_digest();
    let d2 = load_resources(
        &WorkspaceLayout::new(&ws1, ".s").with_config_dir(&cfg2),
        false,
    )
    .skill("alpha")
    .unwrap()
    .frontmatter_digest();
    let d3 = load_resources(
        &WorkspaceLayout::new(&ws1, ".s").with_config_dir(&cfg3),
        false,
    )
    .skill("alpha")
    .unwrap()
    .frontmatter_digest();

    assert_eq!(d1.len(), 64);
    assert_eq!(d1, d2);
    assert_ne!(d1, d3);
}

struct RemoteBodyProvider(String);

#[async_trait]
impl SkillBodyProvider for RemoteBodyProvider {
    async fn read_body(&self) -> Result<String, LoomError> {
        Ok(self.0.clone())
    }
}

#[test]
fn custom_skill_body_provider_serves_body_through_skill_tool() {
    let provider: Arc<dyn SkillBodyProvider> =
        Arc::new(RemoteBodyProvider("Remote body content.".to_string()));
    let custom_skill = Skill {
        name: "remote-guide".to_string(),
        description: "Served from custom provider".to_string(),
        license: None,
        compatibility: None,
        metadata: BTreeMap::new(),
        allowed_tools: None,
        extra: BTreeMap::new(),
        disable_model_invocation: false,
        disable_slash_command: false,
        origin: SkillOrigin::provider(SkillOriginScope::Custom, "remote-store", "remote-guide"),
        body_source: SkillBodySource::Custom(provider),
    };
    assert_eq!(custom_skill.filesystem_directory(), None);
    assert!(custom_skill.read_body_sync().is_err());

    let set = Arc::new(ResourceSet {
        skills: vec![custom_skill],
        ..ResourceSet::default()
    });
    let tool = SkillTool::new(set);
    let result = block_on(tool.execute(json!({"name": "remote-guide"}), ToolContext::default()));
    assert!(!result.is_error);
    let text: String = result
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Remote body content.");
}

#[test]
fn disk_precedence_is_symmetric_across_user_and_project_tiers() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let user_agents = dir.path().join("home/.agents/skills");
    let user_extra = dir.path().join("user-extra");
    let project_extra = dir.path().join("project-extra");
    fs::create_dir_all(&workspace).unwrap();

    // User tier: user_agents < user_layout < user_extra
    write_file(
        &user_agents.join("u-tier/SKILL.md"),
        "---\ndescription: from-user-agents\n---\nua\n",
    );
    write_file(
        &config.join("skills/u-tier/SKILL.md"),
        "---\ndescription: from-user-layout\n---\nul\n",
    );
    write_file(
        &user_agents.join("u-extra-win/SKILL.md"),
        "---\ndescription: from-user-agents\n---\nua\n",
    );
    write_file(
        &config.join("skills/u-extra-win/SKILL.md"),
        "---\ndescription: from-user-layout\n---\nul\n",
    );
    write_file(
        &user_extra.join("u-extra-win/SKILL.md"),
        "---\ndescription: from-user-extra\n---\nue\n",
    );

    // Project tier: project_agents < project_layout < project_extra
    write_file(
        &workspace.join(".agents/skills/p-tier/SKILL.md"),
        "---\ndescription: from-project-agents\n---\npa\n",
    );
    write_file(
        &workspace.join(".state/skills/p-tier/SKILL.md"),
        "---\ndescription: from-project-layout\n---\npl\n",
    );
    write_file(
        &workspace.join(".agents/skills/p-extra-win/SKILL.md"),
        "---\ndescription: from-project-agents\n---\npa\n",
    );
    write_file(
        &workspace.join(".state/skills/p-extra-win/SKILL.md"),
        "---\ndescription: from-project-layout\n---\npl\n",
    );
    write_file(
        &project_extra.join("p-extra-win/SKILL.md"),
        "---\ndescription: from-project-extra\n---\npe\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let options = ResourceLoadOptions::new()
        .with_agents_skills(true)
        .with_user_agents_skills_dir(&user_agents)
        .with_extra_skill_dir(SkillDirSpec::new(&user_extra, ResourceSource::User, false))
        .with_extra_skill_dir(SkillDirSpec::new(
            &project_extra,
            ResourceSource::Project,
            true,
        ));
    let set = load_resources_with_options(&layout, true, &options);

    assert_eq!(set.skill("u-tier").unwrap().description, "from-user-layout");
    assert_eq!(
        set.skill("u-extra-win").unwrap().description,
        "from-user-extra"
    );
    assert_eq!(
        set.skill("p-tier").unwrap().description,
        "from-project-layout"
    );
    assert_eq!(
        set.skill("p-extra-win").unwrap().description,
        "from-project-extra"
    );
}

struct ExtHook;

#[async_trait]
impl ResourceDiscoveryHook for ExtHook {
    fn provider_id(&self) -> Option<&str> {
        Some("ext-hook")
    }

    async fn discover(
        &self,
        _context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        Ok(DiscoveredResources {
            skills: vec![SkillContribution {
                name: "shared".to_string(),
                description: "from-ext".to_string(),
                body: "ext body".to_string(),
                ..SkillContribution::default()
            }],
            ..DiscoveredResources::default()
        })
    }
}

#[test]
fn filter_before_override_falls_back_to_lower_precedence_skill_on_disk_and_hooks() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    write_file(
        &config.join("skills/shared/SKILL.md"),
        "---\ndescription: from-user\n---\nuser body\n",
    );
    write_file(
        &workspace.join(".state/skills/shared/SKILL.md"),
        "---\ndescription: from-project\n---\nproject body\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);

    // Filtering out the higher-precedence project skill lets the same-name user skill fall back.
    let drop_project = ResourceFilterSet::parse(["-project:skills/shared"]).unwrap();
    let loader = DefaultResourceLoader::new();
    let set = loader.load_with_filters(&layout, true, &drop_project);
    let shared = set
        .skill("shared")
        .expect("user skill must survive when project override is filtered out");
    assert_eq!(shared.origin.scope, SkillOriginScope::User);
    assert_eq!(shared.description, "from-user");
    assert!(
        !set.diagnostics
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::Collision),
        "filtered-out project skill must not emit collision: {:?}",
        set.diagnostics
    );

    // Filtering out an extension hook override lets the base user skill fall back.
    let drop_ext = ResourceFilterSet::parse(["-extension:skills/shared"]).unwrap();
    let hooks: Vec<Arc<dyn ResourceDiscoveryHook>> = vec![Arc::new(ExtHook)];
    let ctx = ResourceDiscoveryContext {
        workspace: PathBuf::from(&workspace),
        config_dir: PathBuf::from(&config),
        project_trusted: true,
    };
    let merged = block_on(apply_discovery_hooks(set, &hooks, &ctx, &drop_ext));
    let survived = merged
        .skill("shared")
        .expect("user skill must survive when extension override is filtered out");
    assert_eq!(survived.origin.scope, SkillOriginScope::User);
    assert_eq!(survived.description, "from-user");
}

#[test]
fn scoped_filters_match_package_and_bundled_origins_end_to_end() {
    let mut set = ResourceSet {
        skills: vec![
            Skill::inline(
                "builtin-skill",
                "Builtin",
                "b",
                SkillOrigin::inline(SkillOriginScope::Builtin, "builtin"),
            ),
            Skill::inline(
                "user-skill",
                "User",
                "u",
                SkillOrigin::inline(SkillOriginScope::User, "user"),
            ),
            Skill::inline(
                "user-pkg-skill",
                "User pkg",
                "up",
                SkillOrigin::inline(SkillOriginScope::UserPackage, "pkg-u")
                    .with_provider_id("pkg-u"),
            ),
            Skill::inline(
                "proj-skill",
                "Proj",
                "p",
                SkillOrigin::inline(SkillOriginScope::Project, "proj"),
            ),
            Skill::inline(
                "proj-pkg-skill",
                "Proj pkg",
                "pp",
                SkillOrigin::inline(SkillOriginScope::ProjectPackage, "pkg-p")
                    .with_provider_id("pkg-p"),
            ),
        ],
        ..ResourceSet::default()
    };

    let filter = ResourceFilterSet::parse(["-package:*", "-bundled:*"]).unwrap();
    filter.apply(&mut set, ResourceScope::All);
    let names: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["user-skill", "proj-skill"]);
}

#[test]
fn virtual_resources_rejects_malicious_keys_and_enforces_entry_and_byte_caps() {
    use loom_resources::{
        InlineSkillInput, MAX_VIRTUAL_RESOURCE_BYTES, MAX_VIRTUAL_RESOURCE_ENTRIES, SkillBuilder,
    };

    assert_eq!(MAX_VIRTUAL_RESOURCE_ENTRIES, 64);
    assert_eq!(MAX_VIRTUAL_RESOURCE_BYTES, 64 * 1024);

    let bad_keys = [
        "",
        "   ",
        "/etc/passwd",
        "\\windows\\system32",
        "..",
        "../secret.md",
        "references/../secret.md",
        "references\\..\\secret.md",
        ".",
        "references/bad\nname.md",
        "references/bad\rname.md",
        "references/bad\0name.md",
        "references/bad\tname.md",
    ];

    for bad_key in bad_keys {
        let mut vr = BTreeMap::new();
        vr.insert(bad_key.to_string(), "content".to_string());

        let inline_res = SkillBuilder::from_inline(
            InlineSkillInput {
                name: "bad-vr".to_string(),
                description: "Bad virtual resource".to_string(),
                body: "body".to_string(),
                virtual_resources: vr.clone(),
                ..InlineSkillInput::default()
            },
            SkillOrigin::inline(SkillOriginScope::Extension, "ext"),
        );
        assert!(
            inline_res.is_err(),
            "from_inline must reject virtual_resources key {bad_key:?}"
        );

        let struct_res = SkillBuilder::from_structured_metadata(
            "bad-vr".to_string(),
            "body".to_string(),
            json!({
                "description": "Bad virtual resource",
                "virtual_resources": { bad_key: "content" }
            }),
            BTreeMap::new(),
            SkillOrigin::inline(SkillOriginScope::Extension, "ext"),
        );
        assert!(
            struct_res.is_err(),
            "from_structured_metadata must reject virtual_resources key {bad_key:?}"
        );
    }

    // Too many entries (> MAX_VIRTUAL_RESOURCE_ENTRIES) rejected in both paths.
    let mut too_many = BTreeMap::new();
    for i in 0..=MAX_VIRTUAL_RESOURCE_ENTRIES {
        too_many.insert(format!("references/file-{i}.md"), "x".to_string());
    }
    assert!(
        SkillBuilder::from_inline(
            InlineSkillInput {
                name: "many-vr".to_string(),
                description: "Too many".to_string(),
                body: "body".to_string(),
                virtual_resources: too_many.clone(),
                ..InlineSkillInput::default()
            },
            SkillOrigin::inline(SkillOriginScope::Extension, "ext"),
        )
        .is_err()
    );
    assert!(
        SkillBuilder::from_structured_metadata(
            "many-vr".to_string(),
            "body".to_string(),
            json!({"description": "Too many"}),
            too_many,
            SkillOrigin::inline(SkillOriginScope::Extension, "ext"),
        )
        .is_err()
    );

    // Total bytes exceeding MAX_VIRTUAL_RESOURCE_BYTES rejected in both paths.
    let mut too_big = BTreeMap::new();
    too_big.insert(
        "references/big.md".to_string(),
        "a".repeat(MAX_VIRTUAL_RESOURCE_BYTES),
    );
    assert!(
        SkillBuilder::from_inline(
            InlineSkillInput {
                name: "big-vr".to_string(),
                description: "Too big".to_string(),
                body: "body".to_string(),
                virtual_resources: too_big.clone(),
                ..InlineSkillInput::default()
            },
            SkillOrigin::inline(SkillOriginScope::Extension, "ext"),
        )
        .is_err()
    );
    assert!(
        SkillBuilder::from_structured_metadata(
            "big-vr".to_string(),
            "body".to_string(),
            json!({"description": "Too big"}),
            too_big,
            SkillOrigin::inline(SkillOriginScope::Extension, "ext"),
        )
        .is_err()
    );
}

#[test]
fn from_inline_matches_frontmatter_metadata_extra_and_allowed_tools_normalization() {
    use loom_resources::{InlineSkillInput, SkillBuilder};

    // Blank metadata key must be rejected just like YAML/JSON paths.
    let mut blank_meta = BTreeMap::new();
    blank_meta.insert("   ".to_string(), "val".to_string());
    assert!(
        SkillBuilder::from_inline(
            InlineSkillInput {
                name: "blank-meta".to_string(),
                description: "Desc".to_string(),
                body: "body".to_string(),
                metadata: blank_meta,
                ..InlineSkillInput::default()
            },
            SkillOrigin::inline(SkillOriginScope::User, "blank-meta"),
        )
        .is_err()
    );

    // `allowed_tools` entries are trimmed, empty strings dropped, and all-empty collapses to None.
    let built_trimmed = SkillBuilder::from_inline(
        InlineSkillInput {
            name: "norm-tools".to_string(),
            description: "Desc".to_string(),
            body: "body".to_string(),
            allowed_tools: Some(vec![
                "  read  ".to_string(),
                "   ".to_string(),
                "".to_string(),
                "grep".to_string(),
            ]),
            ..InlineSkillInput::default()
        },
        SkillOrigin::inline(SkillOriginScope::User, "norm-tools"),
    )
    .unwrap();
    assert_eq!(
        built_trimmed.skill.allowed_tools,
        Some(vec!["read".to_string(), "grep".to_string()])
    );

    let built_empty = SkillBuilder::from_inline(
        InlineSkillInput {
            name: "empty-tools".to_string(),
            description: "Desc".to_string(),
            body: "body".to_string(),
            allowed_tools: Some(vec!["   ".to_string(), "".to_string()]),
            ..InlineSkillInput::default()
        },
        SkillOrigin::inline(SkillOriginScope::User, "empty-tools"),
    )
    .unwrap();
    assert_eq!(built_empty.skill.allowed_tools, None);

    // Nested JSON objects in `input.extra` are canonicalized deterministically.
    let mut obj_a = serde_json::Map::new();
    obj_a.insert("z".to_string(), json!(1));
    obj_a.insert("a".to_string(), json!(2));
    let mut extra_a = BTreeMap::new();
    extra_a.insert("nested".to_string(), serde_json::Value::Object(obj_a));

    let built_a = SkillBuilder::from_inline(
        InlineSkillInput {
            name: "extra-canon".to_string(),
            description: "Desc".to_string(),
            body: "body".to_string(),
            extra: extra_a,
            ..InlineSkillInput::default()
        },
        SkillOrigin::inline(SkillOriginScope::User, "extra-canon"),
    )
    .unwrap();
    let keys: Vec<&str> = built_a.skill.extra["nested"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, vec!["a", "z"]);
}
