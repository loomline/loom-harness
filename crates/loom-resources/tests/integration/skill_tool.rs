use std::sync::Arc;

use futures::executor::block_on;
use loom_core::cancellation::CancellationToken;
use loom_core::message::{ContentBlock, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    ResourceSet, Skill, SkillOrigin, SkillOriginScope, SkillTool, load_resources,
};
use serde_json::{Value, json};

fn sample_set() -> Arc<ResourceSet> {
    Arc::new(ResourceSet {
        skills: vec![
            Skill::inline(
                "alpha",
                "Alpha does things",
                "Alpha body\nline two",
                SkillOrigin::inline(SkillOriginScope::User, "alpha"),
            ),
            Skill::inline(
                "beta",
                "Beta does things",
                "Beta body",
                SkillOrigin::inline(SkillOriginScope::Project, "beta"),
            ),
        ],
        templates: Vec::new(),
        themes: Vec::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
        ..ResourceSet::default()
    })
}

fn ctx() -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: "skill".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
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
            },
            "args": {
                "type": "string",
                "description": "Optional arguments for the skill"
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional UTF-8 byte offset into the expanded skill body for paging"
            },
            "refresh": {
                "type": "boolean",
                "description": "Bypass the session deduplication cache and reload the skill page"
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
    assert!(!output.contains("Skill directory:"), "{output}");

    let result = block_on(tool.execute(json!({"name": "beta"}), ctx()));
    assert!(!result.is_error);
    let output = text(&result);
    assert!(output.contains("Beta body"), "{output}");
    assert!(!output.contains("Skill directory:"), "{output}");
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
    let expected_dir = std::fs::canonicalize(&skill_dir)
        .unwrap()
        .display()
        .to_string();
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
    let mut manual = Skill::inline(
        "manual",
        "Manual only",
        "Secret body",
        SkillOrigin::inline(SkillOriginScope::User, "manual"),
    );
    manual.disable_model_invocation = true;
    let set = Arc::new(ResourceSet {
        skills: vec![manual],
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

#[test]
fn execute_deduplicates_identical_skill_loads_by_content_digest() {
    let tool = SkillTool::new(sample_set());
    let first = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(!first.is_error);
    let first_text = text(&first);
    assert!(first_text.contains("Alpha body\nline two"), "{first_text}");

    let second = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(!second.is_error);
    let second_text = text(&second);
    assert!(
        second_text.starts_with("[skill `alpha` already loaded in this session (sha256:"),
        "expected compact digest reference, got: {second_text}"
    );
    assert!(
        second_text.contains("offset=0"),
        "deduplicated output should include offset: {second_text}"
    );
    assert!(
        second_text.contains("refresh: true"),
        "deduplicated output should include refresh recovery hint: {second_text}"
    );
    assert!(
        second_text
            .contains("refer to the earlier skill output instead of repeating the full body"),
        "unexpected deduplicated output: {second_text}"
    );
    assert!(
        !second_text.contains("Alpha body"),
        "deduplicated output must not repeat full body: {second_text}"
    );

    // Unrelated skill still returns its full body on first load.
    let beta = block_on(tool.execute(json!({"name": "beta"}), ctx()));
    assert!(!beta.is_error);
    assert!(text(&beta).contains("Beta body"));
}

#[test]
fn execute_returns_full_body_for_different_args_then_deduplicates_repeat() {
    let tool = SkillTool::new(sample_set());

    let no_args = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(!no_args.is_error);
    assert!(text(&no_args).contains("Alpha body\nline two"));

    let with_args_first = block_on(tool.execute(
        json!({"name": "alpha", "args": "src/lib.rs --strict"}),
        ctx(),
    ));
    assert!(!with_args_first.is_error);
    let first_body = text(&with_args_first);
    assert!(first_body.contains("Alpha body\nline two"), "{first_body}");
    assert!(
        first_body.contains("Arguments:\nsrc/lib.rs --strict"),
        "{first_body}"
    );

    let with_args_second = block_on(tool.execute(
        json!({"name": "alpha", "args": "src/lib.rs --strict"}),
        ctx(),
    ));
    assert!(!with_args_second.is_error);
    let second_body = text(&with_args_second);
    assert!(
        second_body.starts_with("[skill `alpha` already loaded in this session (sha256:"),
        "expected compact digest reference for repeated args, got: {second_body}"
    );
    assert!(!second_body.contains("Alpha body"));

    // A different args string produces a different expanded body and loads in full.
    let other_args = block_on(tool.execute(json!({"name": "alpha", "args": "src/main.rs"}), ctx()));
    assert!(!other_args.is_error);
    assert!(text(&other_args).contains("Arguments:\nsrc/main.rs"));
}

#[test]
fn execute_respects_disable_deduplication_and_clear_loaded_cache() {
    let no_dedupe = SkillTool::new(sample_set()).with_deduplication(false);
    let first = block_on(no_dedupe.execute(json!({"name": "alpha"}), ctx()));
    let second = block_on(no_dedupe.execute(json!({"name": "alpha"}), ctx()));
    assert!(!first.is_error);
    assert!(!second.is_error);
    assert_eq!(text(&first), text(&second));
    assert!(text(&second).contains("Alpha body\nline two"));

    let tool = SkillTool::new(sample_set());
    let first = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(text(&first).contains("Alpha body\nline two"));
    let second = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(text(&second).starts_with("[skill `alpha` already loaded in this session (sha256:"));

    tool.clear_loaded_cache();
    let after_clear = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(!after_clear.is_error);
    assert_eq!(text(&after_clear), text(&first));

    let after_clear_repeat = block_on(tool.execute(json!({"name": "alpha"}), ctx()));
    assert!(
        text(&after_clear_repeat)
            .starts_with("[skill `alpha` already loaded in this session (sha256:")
    );
}
