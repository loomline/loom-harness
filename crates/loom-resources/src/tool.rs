use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::{Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args};

use crate::builder::sha256_hex;
use crate::resources::ResourceSet;

/// Default single-load cap for expanded skill bodies returned by [`SkillTool`].
pub const DEFAULT_SKILL_BODY_MAX_BYTES: usize = 8 * 1024;

fn truncate_utf8_at_byte_cap(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug, Clone)]
pub struct SkillTool {
    set: Arc<ResourceSet>,
    description: String,
    parameters: Value,
    deduplicate: bool,
    max_body_bytes: usize,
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
            max_body_bytes: DEFAULT_SKILL_BODY_MAX_BYTES,
            loaded_digests: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Enable or disable per-session content-digest deduplication (enabled by
    /// default).
    pub fn with_deduplication(mut self, enabled: bool) -> Self {
        self.deduplicate = enabled;
        self
    }

    /// Override the single-load body cap (defaults to
    /// [`DEFAULT_SKILL_BODY_MAX_BYTES`]).
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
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
                let expanded = match skill.expand_async(args.args.as_deref().unwrap_or("")).await {
                    Ok(expanded) => expanded,
                    Err(err) => return ToolResult::error(err.to_string()),
                };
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
                if expanded.len() > self.max_body_bytes {
                    let total_bytes = expanded.len();
                    let head = truncate_utf8_at_byte_cap(&expanded, self.max_body_bytes);
                    let notice = match skill.filesystem_directory() {
                        Some(dir) => format!(
                            "\n\n[truncated: skill body exceeded {} bytes (total {total_bytes} bytes); read full files under `{}` with paged tools]",
                            self.max_body_bytes,
                            dir.display()
                        ),
                        None => format!(
                            "\n\n[truncated: skill body exceeded {} bytes (total {total_bytes} bytes)]",
                            self.max_body_bytes
                        ),
                    };
                    ToolResult::text(format!("{head}{notice}"))
                } else {
                    ToolResult::text(expanded)
                }
            }
            None => ToolResult::error(format!("unknown skill: {}", args.name)),
        }
    }
}
