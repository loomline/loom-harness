use std::fs;
use std::path::Path;
use std::sync::Arc;

use futures::executor::block_on;
use loom_core::{ContentBlock, ErrorKind, LoomError, Tool, ToolContext, ToolResult};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    DefaultResourceLoader, DefaultSkillIndexRenderer, PromptTemplate, ResourceDiagnostic,
    ResourceDiagnosticCode, ResourceError, ResourceFilterSet, ResourceKind, ResourceLoadRequest,
    ResourceLoader, ResourceSet, ResourceSnapshot, ResourceSnapshotHandle, ResourceSource, Skill,
    SkillOrigin, SkillOriginScope, SkillTool, Theme,
};
use serde_json::json;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn inline_skill(name: &str, description: &str, body: &str) -> Skill {
    Skill::inline(
        name,
        description,
        body,
        SkillOrigin::inline(SkillOriginScope::User, name),
    )
}

#[test]
fn snapshot_from_resources_computes_index_digest_truncation_and_disabled_gate() {
    let mut set = ResourceSet {
        skills: vec![
            inline_skill("alpha", "Alpha description text", "Alpha body"),
            inline_skill("beta", "Beta description text", "Beta body"),
        ],
        ..ResourceSet::default()
    };
    set.errors.push(ResourceError::new(
        "prompts/broken.md",
        "unrepresented error",
    ));
    let resources = Arc::new(set);

    let full = ResourceSnapshot::from_resources(
        1,
        1,
        Arc::clone(&resources),
        &DefaultSkillIndexRenderer,
        None,
        true,
    );
    assert_eq!(full.generation, 1);
    assert_eq!(full.command_generation, 1);
    assert!(full.has_model_invocable_skills);
    assert_eq!(full.rendered_model_index.included_count, 2);
    assert_eq!(full.rendered_model_index.degraded_count, 0);
    assert_eq!(full.rendered_model_index.omitted_count, 0);
    assert_eq!(full.model_index_digest.len(), 64);
    assert!(
        !full
            .diagnostics
            .iter()
            .any(|diag| diag.code == ResourceDiagnosticCode::MetadataTruncated)
    );
    assert!(
        full.diagnostics
            .iter()
            .any(|diag| diag.message == "unrepresented error"),
        "unrepresented ResourceError must surface in snapshot diagnostics: {:?}",
        full.diagnostics
    );

    // Finite tight budget triggers degradation/omission and records MetadataTruncated.
    let truncated = ResourceSnapshot::from_resources(
        2,
        2,
        Arc::clone(&resources),
        &DefaultSkillIndexRenderer,
        Some(16),
        true,
    );
    assert!(
        truncated.rendered_model_index.degraded_count > 0
            || truncated.rendered_model_index.omitted_count > 0
    );
    assert_ne!(truncated.model_index_digest, full.model_index_digest);
    assert!(
        truncated
            .diagnostics
            .iter()
            .any(|diag| diag.code == ResourceDiagnosticCode::MetadataTruncated),
        "expected MetadataTruncated diagnostic: {:?}",
        truncated.diagnostics
    );

    // Disabled skills produce empty index, false invocable flag, empty-string digest,
    // and no MetadataTruncated diagnostic even under a tiny budget.
    let disabled = ResourceSnapshot::from_resources(
        3,
        3,
        Arc::clone(&resources),
        &DefaultSkillIndexRenderer,
        Some(1),
        false,
    );
    assert!(!disabled.has_model_invocable_skills);
    assert_eq!(disabled.rendered_model_index.body, None);
    assert_eq!(disabled.rendered_model_index.total_bytes, 0);
    assert_eq!(
        disabled.model_index_digest,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert!(
        !disabled
            .diagnostics
            .iter()
            .any(|diag| diag.code == ResourceDiagnosticCode::MetadataTruncated)
    );
}

#[test]
fn skill_tool_from_snapshot_handle_observes_live_snapshot_swaps() {
    let initial_set = Arc::new(ResourceSet {
        skills: vec![inline_skill("alpha", "First skill", "Alpha body")],
        ..ResourceSet::default()
    });
    let handle = ResourceSnapshotHandle::from_resource_set(initial_set);
    assert_eq!(handle.generation(), 1);

    let tool = SkillTool::from_snapshot_handle(handle.clone());
    let initial_description = tool.description().to_string();
    assert!(initial_description.contains("Skills section"));

    let res = block_on(tool.execute(json!({"name": "alpha"}), ToolContext::default()));
    assert!(!res.is_error, "{:?}", res.content);
    assert!(text(&res).contains("Alpha body"));

    let missing_before = block_on(tool.execute(json!({"name": "beta"}), ToolContext::default()));
    assert!(missing_before.is_error);
    assert_eq!(text(&missing_before), "unknown skill: beta");

    // Atomically swap snapshot: remove `alpha`, add `beta`.
    let next_set = Arc::new(ResourceSet {
        skills: vec![inline_skill("beta", "Second skill", "Beta body")],
        ..ResourceSet::default()
    });
    let next_snapshot = Arc::new(ResourceSnapshot::from_resources(
        2,
        2,
        next_set,
        &DefaultSkillIndexRenderer,
        None,
        true,
    ));
    let previous = handle.swap(next_snapshot);
    assert_eq!(previous.generation, 1);
    assert_eq!(handle.generation(), 2);

    // Description stays immutable across swaps while lookups reflect the new snapshot.
    assert_eq!(tool.description(), initial_description);

    let beta_after = block_on(tool.execute(json!({"name": "beta"}), ToolContext::default()));
    assert!(!beta_after.is_error, "{:?}", beta_after.content);
    assert!(text(&beta_after).contains("Beta body"));

    let alpha_after = block_on(tool.execute(json!({"name": "alpha"}), ToolContext::default()));
    assert!(alpha_after.is_error);
    assert_eq!(text(&alpha_after), "unknown skill: alpha");
}

#[test]
fn default_resource_loader_load_request_skips_disk_scans_for_disabled_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    // Valid resources plus intentionally broken files for each kind.
    write_file(
        &config.join("skills/good-skill/SKILL.md"),
        "---\nname: good-skill\ndescription: Good skill\n---\nBody\n",
    );
    write_file(
        &config.join("skills/bad-skill/SKILL.md"),
        "---\nname: [broken yaml\n---\nBody\n",
    );
    write_file(&config.join("prompts/good.md"), "Hello $1");
    write_file(
        &config.join("prompts/bad.md"),
        "---\ndescription: [broken yaml\n---\nBody\n",
    );
    write_file(&config.join("themes/good.json"), r#"{"name": "good"}"#);
    write_file(&config.join("themes/bad.json"), "{not valid json");

    let layout = WorkspaceLayout::new(&workspace, ".loom").with_config_dir(&config);
    let loader = DefaultResourceLoader::new();

    // Only prompts enabled: skills and themes must not be scanned or produce errors.
    let prompts_only_req = ResourceLoadRequest::new(&layout, false)
        .with_load_skills(false)
        .with_load_prompts(true)
        .with_load_themes(false);
    let prompts_only = loader.load_request(&prompts_only_req).unwrap();
    assert!(prompts_only.skills.is_empty());
    assert!(prompts_only.themes.is_empty());
    assert_eq!(prompts_only.templates.len(), 1);
    assert!(
        prompts_only
            .diagnostics
            .iter()
            .all(|d| d.kind == Some(ResourceKind::Prompt)),
        "disabled kinds must produce zero diagnostics: {:?}",
        prompts_only.diagnostics
    );

    // Only themes enabled: skills and prompts must not be scanned or produce errors.
    let themes_only_req = ResourceLoadRequest::new(&layout, false)
        .with_load_skills(false)
        .with_load_prompts(false)
        .with_load_themes(true);
    let themes_only = loader.load_request(&themes_only_req).unwrap();
    assert!(themes_only.skills.is_empty());
    assert!(themes_only.templates.is_empty());
    assert_eq!(themes_only.themes.len(), 1);
    assert!(
        themes_only
            .diagnostics
            .iter()
            .all(|d| d.kind == Some(ResourceKind::Theme)),
        "disabled kinds must produce zero diagnostics: {:?}",
        themes_only.diagnostics
    );

    // Filters passed on ResourceLoadRequest apply cleanly.
    let filters = ResourceFilterSet::parse(["!good-skill"]).unwrap();
    let filtered_req = ResourceLoadRequest::new(&layout, false)
        .with_filters(&filters)
        .with_load_prompts(false)
        .with_load_themes(false);
    let filtered = loader.load_request(&filtered_req).unwrap();
    assert!(filtered.skills.is_empty());
}

struct LegacyStaticLoader;

impl ResourceLoader for LegacyStaticLoader {
    fn load(&self, _layout: &WorkspaceLayout, _project_trusted: bool) -> ResourceSet {
        let mut set = ResourceSet {
            skills: vec![inline_skill("s", "Skill", "Body")],
            templates: vec![PromptTemplate {
                name: "p".to_string(),
                description: None,
                body: "Prompt".to_string(),
                source: ResourceSource::User,
                path: "prompts/p.md".into(),
                filter_scope: None,
            }],
            themes: vec![Theme {
                name: "t".to_string(),
                description: None,
                data: json!({}),
                source: ResourceSource::User,
                path: "themes/t.json".into(),
                filter_scope: None,
            }],
            ..ResourceSet::default()
        };
        set.errors
            .push(ResourceError::new("prompts/bad.md", "bad prompt"));
        set.diagnostics.push(ResourceDiagnostic::parse_error(
            ResourceKind::Prompt,
            Some("bad".to_string()),
            "prompts/bad.md",
            "bad prompt",
        ));
        set.errors
            .push(ResourceError::new("themes/bad.json", "bad theme"));
        set.diagnostics.push(ResourceDiagnostic::parse_error(
            ResourceKind::Theme,
            Some("bad".to_string()),
            "themes/bad.json",
            "bad theme",
        ));
        set
    }
}

struct FailingLoader;

impl ResourceLoader for FailingLoader {
    fn load(&self, _layout: &WorkspaceLayout, _project_trusted: bool) -> ResourceSet {
        ResourceSet::default()
    }

    fn load_request(&self, _request: &ResourceLoadRequest<'_>) -> Result<ResourceSet, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "fatal resource manifest failure",
        ))
    }
}

#[test]
fn trait_default_load_request_strips_disabled_kinds_and_supports_fallible_override() {
    let dir = tempfile::tempdir().unwrap();
    let layout = WorkspaceLayout::new(dir.path(), ".loom");

    let legacy = LegacyStaticLoader;
    let req = ResourceLoadRequest::new(&layout, false)
        .with_load_skills(true)
        .with_load_prompts(false)
        .with_load_themes(false);
    let loaded = legacy.load_request(&req).unwrap();
    assert_eq!(loaded.skills.len(), 1);
    assert!(loaded.templates.is_empty());
    assert!(loaded.themes.is_empty());
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let failing = FailingLoader;
    let err = failing
        .load_request(&ResourceLoadRequest::new(&layout, false))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("fatal resource manifest failure"));
}
