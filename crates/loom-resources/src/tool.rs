use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::{Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args};

use crate::resources::ResourceSet;

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &byte in digest.as_ref() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[derive(Debug, Clone)]
pub struct SkillTool {
    set: Arc<ResourceSet>,
    description: String,
    parameters: Value,
    deduplicate: bool,
    loaded_digests: Arc<Mutex<HashSet<(String, String)>>>,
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
                },
                "args": {
                    "type": "string",
                    "description": "Optional arguments for the skill"
                }
            },
            "required": ["name"]
        });
        Self {
            set,
            description,
            parameters,
            deduplicate: true,
            loaded_digests: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Enable or disable per-session content-digest deduplication (enabled by
    /// default).
    pub fn with_deduplication(mut self, enabled: bool) -> Self {
        self.deduplicate = enabled;
        self
    }

    /// Reset the recorded `(skill_name, sha256)` cache for this session so
    /// subsequent loads return the full expanded skill body again.
    pub fn clear_loaded_cache(&self) {
        self.loaded_digests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

#[derive(Deserialize)]
struct SkillArgs {
    name: String,
    #[serde(default)]
    args: Option<String>,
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
            Some(skill) => {
                let expanded = skill.expand(args.args.as_deref().unwrap_or(""));
                if self.deduplicate {
                    let digest = sha256_hex(expanded.as_bytes());
                    let key = (skill.name.clone(), digest.clone());
                    let mut loaded = self
                        .loaded_digests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if !loaded.insert(key) {
                        return ToolResult::text(format!(
                            "[skill `{}` already loaded in this session (sha256:{}); refer to the earlier skill output instead of repeating the full body]",
                            skill.name,
                            &digest[..12]
                        ));
                    }
                }
                ToolResult::text(expanded)
            }
            None => ToolResult::error(format!("unknown skill: {}", args.name)),
        }
    }
}
