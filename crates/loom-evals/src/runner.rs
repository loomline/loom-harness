use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::{AgentEndReason, AgentEvent};
use loom_core::hooks::Hook;
use loom_core::message::{ContentBlock, Role};
use loom_core::middleware::Middleware;
use loom_core::permission::{PermissionMode, PermissionPolicy};
use loom_core::projector::RequestProjector;
use loom_core::prompt::{PromptSection, SystemPrompt};
use loom_core::provider::ModelProvider;
use loom_core::tool::Tool;
use loom_testing::ScriptedProvider;

use crate::assertions::{EvalReportCollector, EvalTranscript, evaluate_transcript_assertions};
use crate::error::EvalError;
use crate::scenario::Scenario;
use crate::tools::builtin_tools;

/// Hook that wraps the scenario's [`ScriptedProvider`] before the agent runs;
/// implementations should delegate to it so request counting stays accurate.
pub type ProviderSetup = Arc<dyn Fn(Arc<ScriptedProvider>) -> Arc<dyn ModelProvider> + Send + Sync>;

/// Host-supplied execution environment for scenarios. The default reproduces
/// the standalone `loom-eval` runner: builtin `echo`/`fail` tools,
/// `eval-model`, bypass permission mode, no host system context, and the
/// scripted provider unwrapped.
#[derive(Clone)]
pub struct ScenarioHost {
    pub model: String,
    pub tools: Vec<Arc<dyn Tool>>,
    pub permission_mode: PermissionMode,
    pub permission_policy: Option<Arc<dyn PermissionPolicy>>,
    /// System prompt sections prepended before any scenario `system_prompt`.
    pub system_context: Vec<PromptSection>,
    pub provider_setup: Option<ProviderSetup>,
    pub hooks: Vec<Arc<dyn Hook>>,
    pub middlewares: Vec<Arc<dyn Middleware>>,
    pub request_projector: Option<Arc<dyn RequestProjector>>,
    pub context_report_collector: Option<Arc<EvalReportCollector>>,
}

impl Default for ScenarioHost {
    fn default() -> Self {
        Self {
            model: "eval-model".to_string(),
            tools: builtin_tools(),
            permission_mode: PermissionMode::new(PermissionMode::BYPASS),
            permission_policy: None,
            system_context: Vec::new(),
            provider_setup: None,
            hooks: Vec::new(),
            middlewares: Vec::new(),
            request_projector: None,
            context_report_collector: None,
        }
    }
}

impl ScenarioHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools = tools.into_iter().collect();
        self
    }

    pub fn with_permission_mode(mut self, permission_mode: PermissionMode) -> Self {
        self.permission_mode = permission_mode;
        self
    }

    pub fn with_permission_policy(mut self, policy: Arc<dyn PermissionPolicy>) -> Self {
        self.permission_policy = Some(policy);
        self
    }

    pub fn with_system_context(
        mut self,
        sections: impl IntoIterator<Item = PromptSection>,
    ) -> Self {
        self.system_context = sections.into_iter().collect();
        self
    }

    pub fn with_provider_setup(mut self, setup: ProviderSetup) -> Self {
        self.provider_setup = Some(setup);
        self
    }

    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn with_middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn with_request_projector(mut self, projector: Arc<dyn RequestProjector>) -> Self {
        self.request_projector = Some(projector);
        self
    }

    pub fn with_context_report_collector(mut self, collector: Arc<EvalReportCollector>) -> Self {
        self.context_report_collector = Some(collector);
        self
    }
}

/// Outcome of running one scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioResult {
    pub name: String,
    pub passed: bool,
    /// Human-readable assertion failures; empty when `passed` is true.
    pub failures: Vec<String>,
}

impl ScenarioResult {
    fn failed(name: impl Into<String>, failure: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            passed: false,
            failures: vec![failure.into()],
        }
    }
}

/// Run one in-memory scenario with the default standalone host.
pub async fn run_scenario(scenario: &Scenario) -> ScenarioResult {
    run_scenario_with(scenario, &ScenarioHost::default()).await
}

/// Run one in-memory scenario with a host-supplied execution environment and
/// evaluate its expectations.
pub async fn run_scenario_with(scenario: &Scenario, host: &ScenarioHost) -> ScenarioResult {
    let responses = match scenario.to_scripted_responses() {
        Ok(responses) => responses,
        Err(error) => return ScenarioResult::failed(scenario.name.clone(), error.to_string()),
    };

    let provider = Arc::new(ScriptedProvider::new(responses));
    let provider_dyn: Arc<dyn ModelProvider> = match &host.provider_setup {
        Some(setup) => setup(provider.clone()),
        None => provider.clone(),
    };

    let mut builder = Agent::builder(provider_dyn, host.model.clone())
        .tools(host.tools.clone())
        .permission_mode(host.permission_mode.clone());
    if let Some(policy) = &host.permission_policy {
        builder = builder.permission_policy(policy.clone());
    }
    if !host.system_context.is_empty() || scenario.system_prompt.is_some() {
        let mut prompt = SystemPrompt::new();
        for section in &host.system_context {
            prompt.push(section.clone());
        }
        if let Some(system_prompt) = &scenario.system_prompt {
            prompt.push(PromptSection::new(
                "system",
                "System",
                system_prompt.clone(),
            ));
        }
        builder = builder.system_prompt(prompt);
    }
    if let Some(max_turns) = scenario.max_turns {
        builder = builder.max_turns(max_turns);
    }
    for hook in &host.hooks {
        builder = builder.hook(hook.clone());
    }
    for middleware in &host.middlewares {
        builder = builder.middleware(middleware.clone());
    }
    if let Some(projector) = &host.request_projector {
        builder = builder.projector(projector.clone());
    }
    let agent = builder.build();

    let report_start = host
        .context_report_collector
        .as_ref()
        .map_or(0, |collector| collector.len());

    let cancel = CancellationToken::new();
    let (mut stream, _steer) = match agent.start(Vec::new(), scenario.prompt.clone(), cancel) {
        Ok(pair) => pair,
        Err(error) => return ScenarioResult::failed(scenario.name.clone(), error.to_string()),
    };

    let mut end_reason: Option<AgentEndReason> = None;
    let mut final_text = String::new();
    let mut tool_calls: Vec<String> = Vec::new();
    let mut tool_error_count = 0usize;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                // A tool-call-only assistant message must not erase text from
                // an earlier assistant turn; keep the last non-empty text.
                if !text.is_empty() {
                    final_text = text;
                }
            }
            AgentEvent::ToolExecutionStart { tool_name, .. } => tool_calls.push(tool_name),
            AgentEvent::ToolExecutionEnd { is_error, .. } => {
                if is_error {
                    tool_error_count += 1;
                }
            }
            AgentEvent::AgentEnd { reason } => end_reason = Some(reason),
            _ => {}
        }
    }

    let requests = provider.requests();
    let request_count = requests.len();
    let mut failures = Vec::new();
    let expect = &scenario.expect;

    if let Some(expected) = &expect.end_reason {
        match &end_reason {
            Some(actual) if actual == expected => {}
            Some(actual) => failures.push(format!(
                "end_reason: expected {}, got {}",
                end_reason_name(expected),
                end_reason_name(actual)
            )),
            None => failures.push(format!(
                "end_reason: expected {}, got none",
                end_reason_name(expected)
            )),
        }
    }
    if let Some(expected) = &expect.final_text_equals
        && final_text != *expected
    {
        failures.push(format!(
            "final_text_equals: expected {expected:?}, got {final_text:?}"
        ));
    }
    if let Some(needles) = &expect.final_text_contains {
        for needle in needles {
            if !final_text.contains(needle) {
                failures.push(format!(
                    "final_text_contains: expected final text to contain {needle:?}, got {final_text:?}"
                ));
            }
        }
    }
    if let Some(expected) = &expect.tool_calls
        && *expected != tool_calls
    {
        failures.push(format!(
            "tool_calls: expected {expected:?}, got {tool_calls:?}"
        ));
    }
    if let Some(expected) = expect.tool_error_count
        && tool_error_count != expected
    {
        failures.push(format!(
            "tool_error_count: expected {expected}, got {tool_error_count}"
        ));
    }
    if let Some(expected) = expect.request_count
        && request_count != expected
    {
        failures.push(format!(
            "request_count: expected {expected}, got {request_count}"
        ));
    }
    let reports = host
        .context_report_collector
        .as_ref()
        .map(|collector| collector.reports_since(report_start))
        .unwrap_or_default();
    let transcript = EvalTranscript { requests, reports };
    failures.extend(evaluate_transcript_assertions(&transcript, expect));

    ScenarioResult {
        name: scenario.name.clone(),
        passed: failures.is_empty(),
        failures,
    }
}

fn end_reason_name(reason: &AgentEndReason) -> &'static str {
    match reason {
        AgentEndReason::Completed => "completed",
        AgentEndReason::Cancelled => "cancelled",
        AgentEndReason::Error => "error",
        AgentEndReason::MaxTurns => "max_turns",
        AgentEndReason::Suspended => "suspended",
    }
}

/// Run every scenario file reachable from `paths`.
///
/// File paths run as-is; directory paths are searched recursively for `*.toml`
/// files in sorted order. Load/read errors become failed [`ScenarioResult`]s so
/// callers can report them alongside assertion failures.
pub async fn run_paths(paths: &[PathBuf]) -> Vec<ScenarioResult> {
    run_paths_with(paths, &ScenarioHost::default()).await
}

/// Run every scenario file reachable from `paths` with a host-supplied
/// execution environment.
pub async fn run_paths_with(paths: &[PathBuf], host: &ScenarioHost) -> Vec<ScenarioResult> {
    let mut results = Vec::new();
    for path in paths {
        match collect_toml_files(path) {
            Ok(files) => {
                for file in files {
                    match crate::scenario::load_scenario(&file) {
                        Ok(scenario) => results.push(run_scenario_with(&scenario, host).await),
                        Err(error) => results.push(ScenarioResult::failed(
                            file.display().to_string(),
                            error.to_string(),
                        )),
                    }
                }
            }
            Err(error) => results.push(ScenarioResult::failed(
                path.display().to_string(),
                error.to_string(),
            )),
        }
    }
    results
}

/// Collect `*.toml` files from a file or directory path (recursive, sorted).
/// Explicit file paths run as-is regardless of extension; symbolic links are
/// rejected so explicit arguments behave like directory traversal.
pub fn collect_toml_files(path: &Path) -> Result<Vec<PathBuf>, EvalError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| EvalError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(EvalError::Invalid {
            path: Some(path.to_path_buf()),
            message: "symbolic links are not supported for eval scenario paths".to_string(),
        });
    }
    if metadata.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !metadata.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    collect_dir(path, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), EvalError> {
    let io_error = |source| EvalError::Io {
        path: dir.to_path_buf(),
        source,
    };
    let entries = std::fs::read_dir(dir).map_err(io_error)?;
    let mut entries: Vec<_> = entries
        .map(|entry| entry.map_err(io_error))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type().map_err(io_error)?;
        if file_type.is_dir() {
            collect_dir(&path, out)?;
        } else if file_type.is_file() && is_toml(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_toml(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"))
}
