use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::{Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args};

use crate::resources::ResourceSet;

#[derive(Debug, Clone)]
pub struct SkillTool {
    set: Arc<ResourceSet>,
    description: String,
    parameters: Value,
}

impl SkillTool {
    pub fn new(set: Arc<ResourceSet>) -> Self {
        let description = if set.has_model_invocable_skills() {
            String::from(
                "Load the full body of an available skill by name. Refer to the Skills section in the system prompt for available skills and directories.",
            )
        } else {
            String::from(
                "Load the full body of an available skill by name. No model-invocable skills are available.",
            )
        };
        let parameters = json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Skill name"
                }
            },
            "required": ["name"]
        });
        Self {
            set,
            description,
            parameters,
        }
    }
}

#[derive(Deserialize)]
struct SkillArgs {
    name: String,
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args: SkillArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        match self.set.skill(&args.name) {
            Some(skill) if skill.disable_model_invocation => ToolResult::error(format!(
                "skill `{}` has disable-model-invocation set and cannot be invoked by the model; use /skill:{}",
                skill.name, skill.name
            )),
            Some(skill) => ToolResult::text(skill.expand("")),
            None => ToolResult::error(format!("unknown skill: {}", args.name)),
        }
    }
}
