//! Conformance helpers ensuring [`Tool`] decorator wrappers forward every
//! metadata, capability, and downcast method without silent drift.

use std::any::Any;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, ReplaySafety, ResultCompactability, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use serde_json::{Value, json};

/// Every delegatable method name on [`Tool`], excluding `spec` (which is
/// derived from `self.*`) and `execute`.
pub const ALL_DELEGATED_TOOL_METHODS: &[&str] = &[
    "name",
    "description",
    "parameters",
    "timeout",
    "execution_mode",
    "scope",
    "exposure",
    "namespace",
    "default_active",
    "annotations",
    "result_compactability",
    "is_read_only",
    "is_concurrency_safe",
    "replay_safety",
    "as_any",
];

/// Probe [`Tool`] that returns a non-default value for every single metadata,
/// capability, and downcast method so missing delegations fail immediately.
#[derive(Debug, Clone)]
pub struct FullMetadataProbeTool {
    name: String,
    probe_token: u64,
}

impl Default for FullMetadataProbeTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FullMetadataProbeTool {
    pub fn new() -> Self {
        Self::named("probe_full_meta")
    }

    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            probe_token: 0x5EED_CAFE_u64,
        }
    }

    pub fn with_probe_token(mut self, token: u64) -> Self {
        self.probe_token = token;
        self
    }

    pub fn probe_token(&self) -> u64 {
        self.probe_token
    }
}

#[async_trait]
impl Tool for FullMetadataProbeTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "probe tool with non-default metadata on every method"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "msg": { "type": "string" }
            },
            "required": ["msg"]
        })
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(42))
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn scope(&self) -> ToolScope {
        ToolScope::Main
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn namespace(&self) -> Option<&str> {
        Some("probe.ns")
    }

    /// Deliberately `true` even though `exposure()` is `Deferred` (default is
    /// `false` for `Deferred`), so a wrapper falling back to the trait default
    /// fails this check.
    fn default_active(&self) -> bool {
        true
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            destructive_hint: true,
            idempotent_hint: true,
            open_world_hint: true,
            file_edit_hint: true,
            shell_command_arg: Some("cmd".to_string()),
            workdir_arg: Some("cwd".to_string()),
            path_arg: Some("target".to_string()),
        }
    }

    /// Contradicts `annotations.read_only_hint == true` so tests catch wrappers
    /// that drop `result_compactability()` and fall back to `Default`.
    fn result_compactability(&self) -> ResultCompactability {
        ResultCompactability::Protected
    }

    /// Matches `annotations.read_only_hint` so extension ABI read-only
    /// consistency validation accepts this probe directly.
    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn replay_safety(&self) -> ReplaySafety {
        ReplaySafety::ReplaySafe {
            idempotency_key: "probe-idem-key-1".to_string(),
        }
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("probe:{args}"))
    }
}

/// Asserts that `wrapped` delegates every [`Tool`] metadata, capability, and
/// downcast method to `inner`, and that `wrapped.spec()` matches `wrapped.*`.
pub fn assert_tool_delegates_all(inner: &FullMetadataProbeTool, wrapped: &dyn Tool) {
    assert_tool_delegates_all_except(inner, wrapped, &[]);
}

/// Asserts that `wrapped` delegates every [`Tool`] metadata, capability, and
/// downcast method except those listed in `skipped`, and that `wrapped.spec()`
/// matches `wrapped.*` (catching wrappers that naively forward `self.inner.spec()`
/// when overriding `name`, `timeout`, or other metadata).
pub fn assert_tool_delegates_all_except(
    inner: &FullMetadataProbeTool,
    wrapped: &dyn Tool,
    skipped: &[&str],
) {
    for &method in skipped {
        assert!(
            ALL_DELEGATED_TOOL_METHODS.contains(&method),
            "unknown method `{method}` in assert_tool_delegates_all_except skip list"
        );
    }

    let check = |name: &str| !skipped.contains(&name);

    if check("name") {
        assert_eq!(wrapped.name(), inner.name(), "Tool::name not delegated");
    }
    if check("description") {
        assert_eq!(
            wrapped.description(),
            inner.description(),
            "Tool::description not delegated"
        );
    }
    if check("parameters") {
        assert_eq!(
            wrapped.parameters(),
            inner.parameters(),
            "Tool::parameters not delegated"
        );
    }
    if check("timeout") {
        assert_eq!(
            wrapped.timeout(),
            inner.timeout(),
            "Tool::timeout not delegated"
        );
    }
    if check("execution_mode") {
        assert_eq!(
            wrapped.execution_mode(),
            inner.execution_mode(),
            "Tool::execution_mode not delegated"
        );
    }
    if check("scope") {
        assert_eq!(wrapped.scope(), inner.scope(), "Tool::scope not delegated");
    }
    if check("exposure") {
        assert_eq!(
            wrapped.exposure(),
            inner.exposure(),
            "Tool::exposure not delegated"
        );
    }
    if check("namespace") {
        assert_eq!(
            wrapped.namespace(),
            inner.namespace(),
            "Tool::namespace not delegated"
        );
    }
    if check("default_active") {
        assert_eq!(
            wrapped.default_active(),
            inner.default_active(),
            "Tool::default_active not delegated"
        );
    }
    if check("annotations") {
        assert_eq!(
            wrapped.annotations(),
            inner.annotations(),
            "Tool::annotations not delegated"
        );
    }
    if check("result_compactability") {
        assert_eq!(
            wrapped.result_compactability(),
            inner.result_compactability(),
            "Tool::result_compactability not delegated"
        );
    }
    if check("is_read_only") {
        assert_eq!(
            wrapped.is_read_only(),
            inner.is_read_only(),
            "Tool::is_read_only not delegated"
        );
    }
    if check("is_concurrency_safe") {
        assert_eq!(
            wrapped.is_concurrency_safe(),
            inner.is_concurrency_safe(),
            "Tool::is_concurrency_safe not delegated"
        );
    }
    if check("replay_safety") {
        assert_eq!(
            wrapped.replay_safety(),
            inner.replay_safety(),
            "Tool::replay_safety not delegated"
        );
    }
    if check("as_any") {
        let downcast = wrapped
            .as_any()
            .and_then(|any| any.downcast_ref::<FullMetadataProbeTool>())
            .expect("Tool::as_any not delegated to inner FullMetadataProbeTool");
        assert_eq!(
            downcast.probe_token(),
            inner.probe_token(),
            "Tool::as_any downcasted to unexpected FullMetadataProbeTool instance"
        );
    }

    let spec = wrapped.spec();
    assert_eq!(
        spec.name,
        wrapped.name(),
        "Tool::spec().name drifted from wrapped.name()"
    );
    assert_eq!(
        spec.description,
        wrapped.description(),
        "Tool::spec().description drifted from wrapped.description()"
    );
    assert_eq!(
        spec.parameters,
        wrapped.parameters(),
        "Tool::spec().parameters drifted from wrapped.parameters()"
    );
    assert_eq!(
        spec.timeout,
        wrapped.timeout(),
        "Tool::spec().timeout drifted from wrapped.timeout()"
    );
    assert_eq!(
        spec.execution_mode,
        wrapped.execution_mode(),
        "Tool::spec().execution_mode drifted from wrapped.execution_mode()"
    );
    assert_eq!(
        spec.exposure,
        wrapped.exposure(),
        "Tool::spec().exposure drifted from wrapped.exposure()"
    );
    assert_eq!(
        spec.namespace.as_deref(),
        wrapped.namespace(),
        "Tool::spec().namespace drifted from wrapped.namespace()"
    );
    assert_eq!(
        spec.default_active,
        wrapped.default_active(),
        "Tool::spec().default_active drifted from wrapped.default_active()"
    );
    assert_eq!(
        spec.annotations,
        wrapped.annotations(),
        "Tool::spec().annotations drifted from wrapped.annotations()"
    );
    assert_eq!(
        spec.result_compactability,
        wrapped.result_compactability(),
        "Tool::spec().result_compactability drifted from wrapped.result_compactability()"
    );
    if check("result_compactability") {
        assert!(
            !spec.is_result_compactable(),
            "Protected result_compactability must override read_only_hint == true in spec()"
        );
    }
}
