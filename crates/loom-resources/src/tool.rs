use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::{
    ContentBlock, ErrorKind, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args,
};

use crate::body::{
    DEFAULT_MAX_SKILL_FILE_BYTES, DEFAULT_SKILL_BODY_MAX_BYTES, SkillBodyReader, expand_skill_args,
    paginate_utf8, read_verified_skill_body,
};
use crate::builder::sha256_hex;
use crate::bundle::{BundleManifestOptions, build_bundle_manifest};
use crate::cache::{BoundedSkillLoadCache, SkillCacheKey, SkillLoadCache};
use crate::model::SKILL_PATH_GUIDANCE;
use crate::resources::ResourceSet;
use crate::snapshot::ResourceSnapshotHandle;

const SKILL_TOOL_DESCRIPTION: &str = "Load the full body of an available skill by name. Refer to the Skills section in the system prompt for available skills and directories.";
const EMPTY_SKILL_TOOL_DESCRIPTION: &str =
    "Load the full body of an available skill by name. No model-invocable skills are available.";

#[derive(Clone)]
pub struct SkillTool {
    snapshot: ResourceSnapshotHandle,
    description: String,
    parameters: Value,
    deduplicate: bool,
    max_body_bytes: usize,
    max_file_bytes: usize,
    bundle_options: BundleManifestOptions,
    cache: Arc<dyn SkillLoadCache>,
    body_reader: Option<Arc<dyn SkillBodyReader>>,
}

impl fmt::Debug for SkillTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SkillTool")
            .field("snapshot_generation", &self.snapshot.generation())
            .field("deduplicate", &self.deduplicate)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_file_bytes", &self.max_file_bytes)
            .field("bundle_options", &self.bundle_options)
            .field("cache_len", &self.cache.len())
            .field("custom_body_reader", &self.body_reader.is_some())
            .finish()
    }
}

fn skill_tool_parameters() -> Value {
    json!({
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
    })
}

impl SkillTool {
    pub fn new(set: Arc<ResourceSet>) -> Self {
        let description = if set.has_model_invocable_skills() {
            SKILL_TOOL_DESCRIPTION.to_string()
        } else {
            EMPTY_SKILL_TOOL_DESCRIPTION.to_string()
        };
        Self::with_snapshot_and_description(
            ResourceSnapshotHandle::from_resource_set(set),
            description,
        )
    }

    /// Construct a [`SkillTool`] bound to a live [`ResourceSnapshotHandle`].
    ///
    /// Uses an immutable description so `Tool::description()` stays constant
    /// across atomic snapshot swaps while lookups observe the latest snapshot.
    pub fn from_snapshot_handle(handle: ResourceSnapshotHandle) -> Self {
        Self::with_snapshot_and_description(handle, SKILL_TOOL_DESCRIPTION.to_string())
    }

    fn with_snapshot_and_description(
        snapshot: ResourceSnapshotHandle,
        description: String,
    ) -> Self {
        Self {
            snapshot,
            description,
            parameters: skill_tool_parameters(),
            deduplicate: true,
            max_body_bytes: DEFAULT_SKILL_BODY_MAX_BYTES,
            max_file_bytes: DEFAULT_MAX_SKILL_FILE_BYTES,
            bundle_options: BundleManifestOptions::default(),
            cache: Arc::new(BoundedSkillLoadCache::new()),
            body_reader: None,
        }
    }

    /// Access the live [`ResourceSnapshotHandle`] read on each execution.
    pub fn snapshot_handle(&self) -> &ResourceSnapshotHandle {
        &self.snapshot
    }

    /// Inject a shared or custom [`SkillLoadCache`] implementation.
    pub fn with_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Inject a custom [`SkillBodyReader`] strategy for reading and verifying
    /// skill bodies.
    pub fn with_body_reader(mut self, reader: Arc<dyn SkillBodyReader>) -> Self {
        self.body_reader = Some(reader);
        self
    }

    /// Enable or disable per-session content-digest deduplication (enabled by
    /// default).
    pub fn with_deduplication(mut self, enabled: bool) -> Self {
        self.deduplicate = enabled;
        self
    }

    /// Override the single-page body cap (defaults to
    /// [`DEFAULT_SKILL_BODY_MAX_BYTES`]).
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    /// Override the Level 3 bundle manifest limits (defaults to
    /// [`BundleManifestOptions::default`]).
    pub fn with_bundle_options(mut self, options: BundleManifestOptions) -> Self {
        self.bundle_options = options;
        self
    }

    /// Override the hard maximum file size read for file-backed skills
    /// (defaults to [`DEFAULT_MAX_SKILL_FILE_BYTES`]).
    pub fn with_max_file_bytes(mut self, max_file_bytes: usize) -> Self {
        self.max_file_bytes = max_file_bytes;
        self
    }

    /// Reset the session deduplication cache so subsequent loads return the
    /// full skill page again.
    pub fn clear_loaded_cache(&self) {
        self.cache.clear();
    }

    /// Access the configured [`SkillLoadCache`].
    pub fn cache(&self) -> &Arc<dyn SkillLoadCache> {
        &self.cache
    }
}

#[derive(Deserialize)]
struct SkillArgs {
    name: String,
    #[serde(default)]
    args: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    refresh: bool,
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

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "skill load cancelled");
        }
        let args: SkillArgs = match parse_tool_args(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let snapshot = self.snapshot.current();
        let Some(skill) = snapshot.resources.skill(&args.name) else {
            return ToolResult::error(format!("unknown skill: {}", args.name));
        };
        if skill.disable_model_invocation {
            return ToolResult::error(format!(
                "skill `{}` has disable-model-invocation set and cannot be invoked by the model; use /skill:{}",
                skill.name, skill.name
            ));
        }

        let body = match &self.body_reader {
            Some(reader) => reader.read_verified_body(skill).await,
            None => read_verified_skill_body(skill, self.max_file_bytes).await,
        };
        if ctx.is_cancelled() {
            return ToolResult::error_kind(ErrorKind::Cancelled, "skill load cancelled");
        }
        let body = match body {
            Ok(body) => body,
            Err(err) => return ToolResult::error(err.to_string()),
        };

        let raw_args = args.args.as_deref().unwrap_or("");
        let has_args = !raw_args.trim().is_empty();
        let expanded = expand_skill_args(&body, raw_args);
        if self.max_body_bytes == 0 && !expanded.is_empty() {
            return ToolResult::error("skill page budget is 0 bytes; cannot return skill body");
        }
        let expanded_digest = sha256_hex(expanded.as_bytes());
        let requested_offset = args.offset.unwrap_or(0);
        let page = paginate_utf8(&expanded, requested_offset, self.max_body_bytes);

        let key = SkillCacheKey::new(
            skill.name.clone(),
            expanded_digest,
            page.snapped_offset,
            self.max_body_bytes,
        );
        let short_digest = &key.expanded_digest[..12];
        if self.deduplicate && !args.refresh && self.cache.contains(&key) {
            return ToolResult::text(format!(
                "[skill `{}` already loaded in this session (sha256:{short_digest}, offset={}); refer to the earlier skill output instead of repeating the full body, or call with refresh: true to reload]",
                skill.name, page.snapped_offset
            ));
        }

        let bundle_manifest = if page.snapped_offset == 0 {
            match build_bundle_manifest(skill, &self.bundle_options) {
                Ok(manifest) => manifest,
                Err(err) => return ToolResult::error(err.to_string()),
            }
        } else {
            None
        };

        // Strict layout order ensures OutputBudgetMiddleware head+tail
        // truncation always preserves the paging footer on the very last line:
        // (1) directory header (directory-backed skills only)
        // (2) body page slice
        // (3) bounded bundle manifest and warnings (offset == 0 only)
        // (4) paging footer (very last line when paged or offset > 0)
        let mut output = String::new();
        if let Some(dir) = skill.filesystem_directory() {
            output.push_str(&format!(
                "Skill directory: {}\n{}\n\n",
                dir.display(),
                SKILL_PATH_GUIDANCE
            ));
        }
        output.push_str(page.slice);
        if let Some(manifest) = bundle_manifest {
            for warning in &manifest.warnings {
                tracing::warn!(
                    skill = %skill.name,
                    warning = %warning,
                    "skill bundle manifest warning"
                );
            }
            if !manifest.body.is_empty() {
                if !output.is_empty() {
                    output.push_str("\n\n");
                }
                output.push_str("Bundle resources:\n");
                output.push_str(&manifest.body);
            }
            if !manifest.warnings.is_empty() {
                if !output.is_empty() {
                    output.push_str("\n\n");
                }
                let count = manifest.warnings.len();
                if count == 1 {
                    output.push_str(&format!("Bundle warning: {}", manifest.warnings[0]));
                } else {
                    output.push_str(&format!(
                        "Bundle warnings ({count}): {} (+{} more)",
                        manifest.warnings[0],
                        count - 1
                    ));
                }
            }
        }
        if let Some(next) = page.next_offset {
            let args_hint = if has_args { "; pass the same args" } else { "" };
            output.push_str(&format!(
                "\n\n[skill page: bytes {}..{} of {}; next_offset={next}; sha256:{short_digest}; call skill(name=\"{}\", offset={next}) for next page{args_hint}]",
                page.snapped_offset, page.end_offset, page.total_bytes, skill.name
            ));
        } else if page.snapped_offset > 0 {
            output.push_str(&format!(
                "\n\n[skill page: bytes {}..{} of {} (end); sha256:{short_digest}]",
                page.snapped_offset, page.end_offset, page.total_bytes
            ));
        }

        let result_content = vec![ContentBlock::text(output)];
        if self.deduplicate {
            let cache = Arc::clone(&self.cache);
            let expected_content = result_content.clone();
            let key_for_commit = key.clone();
            let deferred = ctx.on_result_delivered(move |final_result| {
                // Only mark the skill page as visible in context when the final
                // post-middleware, post-`after_tool_call` result delivered the
                // unmodified, untruncated body without errors.
                if !final_result.is_error && final_result.content == expected_content {
                    cache.record(key_for_commit);
                }
            });
            if !deferred && !ctx.is_cancelled() {
                self.cache.record(key);
            }
        }
        ToolResult {
            content: result_content,
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        }
    }
}
