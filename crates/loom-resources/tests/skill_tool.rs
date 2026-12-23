use std::path::PathBuf;
use std::sync::Arc;

use futures::executor::block_on;
use loom_core::cancellation::CancellationToken;
use loom_core::message::{ContentBlock, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_resources::{ResourceSet, ResourceSource, Skill, SkillTool, load_resources};
use serde_json::{Value, json};

fn sample_set() -> Arc<ResourceSet> {
    Arc::new(ResourceSet {
        skills: vec![
            Skill {
                name: "alpha".to_string(),
                description: "Alpha does things".to_string(),
                body: "Alpha body\nline two".to_string(),
                source: ResourceSource::User,
                path: PathBuf::from("/nonexistent/alpha/SKILL.md"),
                disable_model_invocation: false,
            },
            Skill {
                name: "beta".to_string(),
                description: "Beta does things".to_string(),
                body: "Beta body".to_string(),
                source: ResourceSource::Project,
                path: PathBuf::from("/nonexistent/beta/SKILL.md"),
                disable_model_invocation: false,
            },
        ],
        templates: Vec::new(),
        themes: Vec::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
    })
}

fn ctx() -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: "skill".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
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

#[test]
fn skill_tool_exposes_name_description_and_schema() {
    let tool = SkillTool::new(sample_set());
    assert_eq!(tool.name(), "skill");
    let description = tool.description();
    assert!(
        description.contains("full body"),
        "unexpected description: {description}"
    );
    assert!(
        description.contains("Skills section"),
        "description should point to system prompt Skills section: {description}"
    );
    assert!(
        !description.contains("Alpha does things"),
        "description must not duplicate skill metadata: {description}"
    );
    assert!(
        !description.contains("Beta does things"),
        "description must not duplicate skill metadata: {description}"
    );

    let expected_schema = json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "Skill name"
            }
        },
        "required": ["name"]
    });
    assert_eq!(tool.parameters(), expected_schema);
    assert_eq!(tool.parameters(), expected_schema);

    let empty = SkillTool::new(Arc::new(ResourceSet::default()));
    assert!(
        empty
            .description()
            .contains("No model-invocable skills are available")
    );
}

#[test]
fn execute_returns_skill_body_from_in_memory_set() {
    let tool = SkillTool::new(sample_set());
    let result = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(!result.is_error);
    let output = text(&result);
    assert!(output.contains("Alpha body\nline two"), "{output}");
    assert!(output.contains("/nonexistent/alpha"), "{output}");
    assert!(output.contains("Resolve relative paths"), "{output}");

    let result = block_on(tool.execute(json!({"name": "beta"}), ctx()));
    assert!(!result.is_error);
    let output = text(&result);
    assert!(output.contains("Beta body"), "{output}");
    assert!(output.contains("/nonexistent/beta"), "{output}");
}

#[test]
fn skill_directory_appears_in_metadata_and_tool_result_with_body() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let skill_dir = config.join("skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nInspect the diff.\n",
    )
    .unwrap();
    let set = Arc::new(load_resources(
        &WorkspaceLayout::new(&workspace, ".loom").with_config_dir(&config),
        false,
    ));
    assert!(set.errors.is_empty(), "{:?}", set.errors);
    let expected_dir = skill_dir.display().to_string();
    let metadata = set.skills_metadata_body().expect("skills metadata");
    assert!(metadata.contains(&expected_dir), "{metadata}");
    assert!(metadata.contains("Resolve relative paths"), "{metadata}");

    let tool = SkillTool::new(set);
    assert!(!tool.description().contains(&expected_dir));
    let result = block_on(tool.execute(json!({"name": "review"}), ctx()));
    assert!(!result.is_error);
    let body = text(&result);
    assert!(body.contains(&expected_dir), "{body}");
    assert!(body.contains("Inspect the diff."), "{body}");
}

#[test]
fn execute_unknown_skill_is_an_error() {
    let tool = SkillTool::new(sample_set());
    let result = block_on(tool.execute(json!({"name": "missing"}), ctx()));
    assert!(result.is_error);
    assert_eq!(text(&result), "unknown skill: missing");
}

#[test]
fn execute_invalid_args_is_an_error() {
    let tool = SkillTool::new(sample_set());
    for args in [json!({}), json!({"skill": "alpha"}), json!({"name": 5})] {
        let args: Value = args;
        let result = block_on(tool.execute(args, ctx()));
        assert!(result.is_error, "expected error for args");
        assert!(
            text(&result).starts_with("invalid arguments:"),
            "unexpected message: {}",
            text(&result)
        );
    }
}

#[test]
fn execute_rejects_disable_model_invocation_skill() {
    let set = Arc::new(ResourceSet {
        skills: vec![Skill {
            name: "manual".to_string(),
            description: "Manual only".to_string(),
            body: "Secret body".to_string(),
            source: ResourceSource::User,
            path: PathBuf::from("/nonexistent/manual/SKILL.md"),
            disable_model_invocation: true,
        }],
        ..ResourceSet::default()
    });
    assert!(!set.has_model_invocable_skills());
    assert_eq!(set.skills_metadata_body(), None);
    let tool = SkillTool::new(set);
    assert!(
        tool.description()
            .contains("No model-invocable skills are available")
    );
    let result = block_on(tool.execute(json!({"name": "manual"}), ctx()));
    assert!(result.is_error);
    let msg = text(&result);
    assert!(msg.contains("disable-model-invocation"), "{msg}");
    assert!(msg.contains("/skill:manual"), "{msg}");
}
