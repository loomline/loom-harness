//! Skills runtime configuration, strategy seams, and `SkillTool` / S0 index
//! assembly helpers for [`RuntimeSession`](super::RuntimeSession).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_compaction::CompactionHandler;
use loom_core::{CancellationToken, CompactionTrigger, LoomError, Message, PromptSection, Tool};
use loom_resources::{
    BundleManifestOptions, DEFAULT_MAX_SKILL_FILE_BYTES, DEFAULT_SKILL_BODY_MAX_BYTES, ResourceSet,
    ResourceSnapshot, ResourceSnapshotHandle, Skill, SkillBodyReader, SkillLoadCache, SkillTool,
    SkillsMetadataRender, VerifiedSkillBodyReader,
};

use crate::context::{ContextReport, ContextReportObserver, EpochSwitchReason};
use crate::prompt::PromptParts;

use super::RuntimeSession;

/// Policy controlling when [`RuntimeSession`] automatically reloads resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResourceReloadPolicy {
    /// Reload resources only when explicitly requested via
    /// [`RuntimeSession::reload_resources`] or `resource/reload`.
    #[default]
    Manual,
    /// Automatically reload resources at the start of each user turn. Failures
    /// retain the previous snapshot, record a warning diagnostic, and allow
    /// the turn to continue.
    BeforeTurn,
}

/// Runtime configuration controlling skill discovery, `SkillTool`
/// auto-registration, S0 `# Skills` prompt injection, body paging and file
/// size caps, Level 3 bundle manifests, per-session deduplication, and
/// automatic reload policy.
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
    pub reload_policy: ResourceReloadPolicy,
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
            reload_policy: ResourceReloadPolicy::Manual,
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

    pub fn with_reload_policy(mut self, policy: ResourceReloadPolicy) -> Self {
        self.reload_policy = policy;
        self
    }
}

/// Construct a [`SkillTool`] wired with a live [`ResourceSnapshotHandle`],
/// the runtime's [`SkillsRuntimeConfig`], shared [`SkillLoadCache`], and
/// optional [`SkillBodyReader`] strategy.
pub fn build_skill_tool_from_handle(
    snapshot: ResourceSnapshotHandle,
    config: &SkillsRuntimeConfig,
    cache: Arc<dyn SkillLoadCache>,
    body_reader: Option<Arc<dyn SkillBodyReader>>,
) -> SkillTool {
    let mut tool = SkillTool::from_snapshot_handle(snapshot)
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

/// Construct a [`SkillTool`] wired with a standalone [`ResourceSet`], the
/// runtime's [`SkillsRuntimeConfig`], shared [`SkillLoadCache`], and optional
/// [`SkillBodyReader`] strategy.
pub fn build_skill_tool(
    resources: Arc<ResourceSet>,
    config: &SkillsRuntimeConfig,
    cache: Arc<dyn SkillLoadCache>,
    body_reader: Option<Arc<dyn SkillBodyReader>>,
) -> SkillTool {
    build_skill_tool_from_handle(
        ResourceSnapshotHandle::from_resource_set(resources),
        config,
        cache,
        body_reader,
    )
}

/// Auto-register the built-in `"skill"` tool when skills and auto-registration
/// are enabled, at least one model-invocable skill exists in the candidate
/// snapshot, and host base tools did not already supply a tool named `"skill"`.
///
/// The registered [`SkillTool`] always binds to the live session
/// `live_snapshot` handle so future snapshot swaps take effect immediately.
pub(crate) fn maybe_auto_register_skill_tool(
    base_tools: &mut Vec<Arc<dyn Tool>>,
    live_snapshot: &ResourceSnapshotHandle,
    candidate_has_model_invocable_skills: bool,
    config: &SkillsRuntimeConfig,
    cache: &Arc<dyn SkillLoadCache>,
    body_reader: Option<&Arc<dyn SkillBodyReader>>,
) {
    if !config.enabled || !config.auto_register_tool {
        return;
    }
    if !candidate_has_model_invocable_skills {
        return;
    }
    if base_tools.iter().any(|tool| tool.name() == "skill") {
        return;
    }
    base_tools.push(Arc::new(build_skill_tool_from_handle(
        live_snapshot.clone(),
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

    /// Current immutable [`ResourceSnapshot`] for this session.
    pub fn resource_snapshot(&self) -> Arc<ResourceSnapshot> {
        self.resource_snapshot.current()
    }

    /// Live [`ResourceSnapshotHandle`] shared with `SkillTool` and host
    /// consumers so atomic snapshot swaps take effect immediately.
    pub fn resource_snapshot_handle(&self) -> ResourceSnapshotHandle {
        self.resource_snapshot.clone()
    }

    /// Atomically replace the active [`ResourceSnapshot`] and synchronize
    /// `self.resources`, returning the previous snapshot.
    pub fn swap_resource_snapshot(&mut self, next: Arc<ResourceSnapshot>) -> Arc<ResourceSnapshot> {
        self.resources = Arc::clone(&next.resources);
        let prev = self.resource_snapshot.swap(next);
        self.sync_commands_changed();
        prev
    }

    /// Build a candidate next-generation [`ResourceSnapshot`] from `resources`
    /// without mutating the live [`ResourceSnapshotHandle`].
    #[cfg_attr(not(feature = "extensions"), allow(dead_code))]
    pub(crate) fn build_next_resource_snapshot(
        &self,
        resources: Arc<ResourceSet>,
    ) -> Arc<ResourceSnapshot> {
        let current = self.resource_snapshot.current();
        let next_generation = current.generation.saturating_add(1);
        let next_command_generation = current.command_generation.saturating_add(1);
        let budget = self
            .hook_config
            .skills_metadata_max_bytes
            .unwrap_or(resources.metadata_budget_bytes);
        Arc::new(ResourceSnapshot::from_resources(
            next_generation,
            next_command_generation,
            resources,
            self.skill_index_renderer.as_ref(),
            budget,
            self.hook_config.skills_config.enabled,
        ))
    }

    /// Render the session's S0 skill metadata index using the configured
    /// [`loom_resources::SkillIndexRenderer`] and effective metadata budget.
    /// Returns an empty render when skills are disabled.
    pub fn render_skills_metadata(&self) -> SkillsMetadataRender {
        self.resource_snapshot().rendered_model_index.clone()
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

/// [`ContextReportObserver`] that automatically clears the session's
/// [`SkillLoadCache`] whenever context projection compacts, microcompacts,
/// switches branches, or erases earlier tool outputs from model visibility.
pub(crate) struct SkillCacheInvalidationObserver {
    cache: Arc<dyn SkillLoadCache>,
    last_observed: Mutex<(Option<u64>, usize)>,
}

impl SkillCacheInvalidationObserver {
    pub(crate) fn new(cache: Arc<dyn SkillLoadCache>) -> Self {
        Self {
            cache,
            last_observed: Mutex::new((None, 0)),
        }
    }
}

impl ContextReportObserver for SkillCacheInvalidationObserver {
    fn on_report(&self, report: &ContextReport) {
        let mut guard = self.last_observed.lock().unwrap_or_else(|e| e.into_inner());
        let (last_epoch, last_microcompacted) = *guard;

        let reason_invalidates = matches!(
            report.epoch_switch_reason,
            Some(
                EpochSwitchReason::DurableCompaction
                    | EpochSwitchReason::Microcompact
                    | EpochSwitchReason::BranchSwitch
                    | EpochSwitchReason::SecurityErasure
                    | EpochSwitchReason::PrefixDiverged
            )
        );
        // Microcompaction can also apply at the start of a non-Microcompact
        // epoch or expand intra-epoch overrides; avoid clearing on unchanged
        // frozen override replays within the same epoch.
        let new_microcompaction = report.microcompacted_count > 0
            && (last_epoch != Some(report.context_epoch)
                || report.microcompacted_count > last_microcompacted);

        *guard = (Some(report.context_epoch), report.microcompacted_count);
        drop(guard);

        if reason_invalidates || new_microcompaction {
            self.cache.clear();
        }
    }
}

/// Wraps a [`CompactionHandler`] so automatic mid-turn compaction clears the
/// session's [`SkillLoadCache`] whenever messages are compacted.
pub struct CacheClearingCompactionHandler {
    inner: Arc<dyn CompactionHandler>,
    cache: Arc<dyn SkillLoadCache>,
}

impl CacheClearingCompactionHandler {
    pub fn new(inner: Arc<dyn CompactionHandler>, cache: Arc<dyn SkillLoadCache>) -> Self {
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

    fn should_compact_threshold(&self, estimated_tokens: usize) -> bool {
        self.inner.should_compact_threshold(estimated_tokens)
    }
}
