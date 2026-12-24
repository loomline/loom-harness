//! Skills runtime configuration, strategy seams, and `SkillTool` / S0 index
//! assembly helpers for [`RuntimeSession`](super::RuntimeSession).

use std::sync::Arc;

use async_trait::async_trait;
use loom_compaction::CompactionHandler;
use loom_core::{CancellationToken, CompactionTrigger, LoomError, Message, PromptSection, Tool};
use loom_resources::{
    BundleManifestOptions, DEFAULT_MAX_SKILL_FILE_BYTES, DEFAULT_SKILL_BODY_MAX_BYTES, ResourceSet,
    Skill, SkillBodyReader, SkillLoadCache, SkillTool, SkillsMetadataRender,
    VerifiedSkillBodyReader,
};

use crate::prompt::PromptParts;

use super::RuntimeSession;

/// Runtime configuration controlling skill discovery, `SkillTool`
/// auto-registration, S0 `# Skills` prompt injection, body paging and file
/// size caps, Level 3 bundle manifests, and per-session deduplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsRuntimeConfig {
    pub enabled: bool,
    pub auto_register_tool: bool,
    /// Injects the `# Skills` section into `RuntimeHooks::prompt_parts` when
    /// no custom `prompt_assembler` is installed. Hosts that install a custom
    /// `prompt_assembler` receive the pre-rendered, tool-gated index in
    /// [`PromptContext::skills_metadata_body`](super::PromptContext::skills_metadata_body)
    /// and consume it directly.
    pub auto_inject_prompt: bool,
    pub body_page_bytes: usize,
    pub bundle_options: BundleManifestOptions,
    pub max_file_bytes: usize,
    pub deduplicate: bool,
}

impl Default for SkillsRuntimeConfig {
    fn default() -> Self {
        Self::enabled()
    }
}

impl SkillsRuntimeConfig {
    /// Default configuration with skills, `SkillTool` auto-registration,
    /// S0 `# Skills` prompt injection, and session deduplication enabled.
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            auto_register_tool: true,
            auto_inject_prompt: true,
            body_page_bytes: DEFAULT_SKILL_BODY_MAX_BYTES,
            bundle_options: BundleManifestOptions::default(),
            max_file_bytes: DEFAULT_MAX_SKILL_FILE_BYTES,
            deduplicate: true,
        }
    }

    /// Completely disables skills: skips disk skill loading, omits
    /// `SkillTool`, omits `# Skills` from S0, omits `/skill:*` commands, and
    /// omits skill metadata truncation diagnostics.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            auto_register_tool: false,
            auto_inject_prompt: false,
            ..Self::enabled()
        }
    }

    pub fn with_body_page_bytes(mut self, bytes: usize) -> Self {
        self.body_page_bytes = bytes;
        self
    }

    pub fn with_bundle_options(mut self, options: BundleManifestOptions) -> Self {
        self.bundle_options = options;
        self
    }

    pub fn with_max_file_bytes(mut self, bytes: usize) -> Self {
        self.max_file_bytes = bytes;
        self
    }

    pub fn with_deduplication(mut self, deduplicate: bool) -> Self {
        self.deduplicate = deduplicate;
        self
    }

    pub fn with_auto_register_tool(mut self, auto_register: bool) -> Self {
        self.auto_register_tool = auto_register;
        self
    }

    pub fn with_auto_inject_prompt(mut self, auto_inject: bool) -> Self {
        self.auto_inject_prompt = auto_inject;
        self
    }
}

/// Construct a [`SkillTool`] wired with the runtime's [`SkillsRuntimeConfig`],
/// shared [`SkillLoadCache`], and optional [`SkillBodyReader`] strategy.
pub fn build_skill_tool(
    resources: Arc<ResourceSet>,
    config: &SkillsRuntimeConfig,
    cache: Arc<dyn SkillLoadCache>,
    body_reader: Option<Arc<dyn SkillBodyReader>>,
) -> SkillTool {
    let mut tool = SkillTool::new(resources)
        .with_cache(cache)
        .with_max_body_bytes(config.body_page_bytes)
        .with_bundle_options(config.bundle_options)
        .with_max_file_bytes(config.max_file_bytes)
        .with_deduplication(config.deduplicate);
    if let Some(reader) = body_reader {
        tool = tool.with_body_reader(reader);
    }
    tool
}

/// Auto-register the built-in `"skill"` tool when skills and auto-registration
/// are enabled, at least one model-invocable skill exists, and host base tools
/// did not already supply a tool named `"skill"`.
pub(crate) fn maybe_auto_register_skill_tool(
    base_tools: &mut Vec<Arc<dyn Tool>>,
    resources: &Arc<ResourceSet>,
    config: &SkillsRuntimeConfig,
    cache: &Arc<dyn SkillLoadCache>,
    body_reader: Option<&Arc<dyn SkillBodyReader>>,
) {
    if !config.enabled || !config.auto_register_tool {
        return;
    }
    if !resources.has_model_invocable_skills() {
        return;
    }
    if base_tools.iter().any(|tool| tool.name() == "skill") {
        return;
    }
    base_tools.push(Arc::new(build_skill_tool(
        Arc::clone(resources),
        config,
        Arc::clone(cache),
        body_reader.cloned(),
    )));
}

pub(crate) fn prompt_parts_has_section(parts: &PromptParts, id: &str) -> bool {
    parts.role.as_ref().is_some_and(|section| section.id == id)
        || parts
            .environment
            .as_ref()
            .is_some_and(|section| section.id == id)
        || parts
            .guidelines
            .as_ref()
            .is_some_and(|section| section.id == id)
        || parts.instructions.iter().any(|section| section.id == id)
        || parts.context.iter().any(|section| section.id == id)
        || parts.extra.iter().any(|section| section.id == id)
}

/// Inject the `"skills"` S0 prompt section into `parts.instructions` when no
/// `"skills"` section is already present.
pub(crate) fn inject_skills_section(parts: &mut PromptParts, body: String) {
    if !prompt_parts_has_section(parts, "skills") {
        parts.push_instruction(PromptSection::new("skills", "Skills", body));
    }
}

impl RuntimeSession {
    /// Active [`SkillsRuntimeConfig`] for this session.
    pub fn skills_config(&self) -> &SkillsRuntimeConfig {
        &self.hook_config.skills_config
    }

    /// Session-scoped [`SkillLoadCache`] preserved across agent rebuilds.
    pub fn skill_load_cache(&self) -> &Arc<dyn SkillLoadCache> {
        &self.skill_load_cache
    }

    /// Render the session's S0 skill metadata index using the configured
    /// [`loom_resources::SkillIndexRenderer`] and effective metadata budget.
    /// Returns an empty render when skills are disabled.
    pub fn render_skills_metadata(&self) -> SkillsMetadataRender {
        if !self.hook_config.skills_config.enabled {
            return SkillsMetadataRender {
                body: None,
                included_count: 0,
                degraded_count: 0,
                omitted_count: 0,
                total_bytes: 0,
            };
        }
        self.skill_index_renderer
            .render(&self.resources.skills, self.skills_metadata_budget())
    }

    /// Expand a skill for slash-command invocation using the session's
    /// injected [`SkillBodyReader`] when present or the configured file-size
    /// cap otherwise.
    pub async fn expand_skill_for_command(
        &self,
        skill: &Skill,
        args: &str,
    ) -> Result<String, LoomError> {
        match &self.hook_config.skill_body_reader {
            Some(reader) => skill.expand_with_reader(args, reader.as_ref()).await,
            None => {
                let reader =
                    VerifiedSkillBodyReader::new(self.hook_config.skills_config.max_file_bytes);
                skill.expand_with_reader(args, &reader).await
            }
        }
    }
}

/// Wraps a [`CompactionHandler`] so automatic mid-turn compaction clears the
/// session's [`SkillLoadCache`] whenever messages are compacted.
pub(crate) struct CacheClearingCompactionHandler {
    inner: Arc<dyn CompactionHandler>,
    cache: Arc<dyn SkillLoadCache>,
}

impl CacheClearingCompactionHandler {
    pub(crate) fn new(inner: Arc<dyn CompactionHandler>, cache: Arc<dyn SkillLoadCache>) -> Self {
        Self { inner, cache }
    }
}

#[async_trait]
impl CompactionHandler for CacheClearingCompactionHandler {
    async fn compact(&self, trigger: CompactionTrigger) -> Result<Option<Vec<Message>>, LoomError> {
        let outcome = self.inner.compact(trigger).await?;
        if outcome.is_some() {
            self.cache.clear();
        }
        Ok(outcome)
    }

    async fn compact_with_cancel(
        &self,
        trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let outcome = self.inner.compact_with_cancel(trigger, cancel).await?;
        if outcome.is_some() {
            self.cache.clear();
        }
        Ok(outcome)
    }

    async fn compact_with_options_and_cancel(
        &self,
        trigger: CompactionTrigger,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let outcome = self
            .inner
            .compact_with_options_and_cancel(trigger, instructions, cancel)
            .await?;
        if outcome.is_some() {
            self.cache.clear();
        }
        Ok(outcome)
    }
}
