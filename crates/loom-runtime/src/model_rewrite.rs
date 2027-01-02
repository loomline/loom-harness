//! Post-`model.request` middleware rewrite validation for [`RuntimeSession`](crate::session::RuntimeSession).
//!
//! Enforces C3 at the runtime boundary strictly before capture, projection
//! commit, and `provider.stream`:
//! - Composite `(api, provider, model_id)` catalog validation when `model_call`
//!   middleware rewrites `request.model`, plus live model-switch state,
//!   host `ModelConfigValidator`, `ProviderPolicy`, and context-budget checks.
//! - Approved toolset, schema integrity, and `params.tool_choice` validation.
//! - Reserved `params.extra` wire-override protection.
//! - Full effective model capability validation (media modalities, `tool_call`,
//!   `reasoning`, `max_output_tokens`, `structured_output`, context budget).
//! - Fail-closed cryptographic verification of `MediaSource::Artifact -> Base64`
//!   dereferencing (even when combined with message insertions or edits).
//! - S2 untrusted provenance framing and S3 budget checks on rewritten messages
//!   and `ephemeral_tail`.
//! - Post-`Verdict::Ask` approval TOCTOU rejection via canonical digest binding
//!   across `(model, system, tools, messages, ephemeral_tail, ephemeral_tail_meta, params, prompt_cache_key)`.
//! - Re-evaluation of host/extension `model.request` (`before_provider_request`)
//!   gates on semantic rewrites (including `once: true` hooks, failing closed
//!   if a gate denies, asks, errors, or requires transforming the rewritten request).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_core::{
    ArtifactRef, ContentBlock, ErrorKind, ErrorPhase, HookRegistry, LoomError, MediaKind,
    MediaSource, Message, ModelCallRewrite, ModelCallRewriteValidator, ToolChoice, ToolDefinition,
    Verdict, model_request_gate_digest, normalize_ephemeral_tail, normalize_request_messages,
    sha256_hex,
};
use loom_providers::{
    ModelCatalog, ModelInfo, StructuredOutputSupport, WireApi, validate_request_capabilities,
};
use serde_json::{Value, json};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
use crate::context::{ProvenanceFormatter, S3BudgetConfig, S3BudgetGate};
use crate::session::hooks::ProviderPolicy;
use crate::session::seams::ModelConfigValidator;

/// Reserved provider wire keys that `params.extra` merges last over top-level
/// request fields. Middleware must never introduce or alter these keys after
/// `model.request`.
const RESERVED_WIRE_EXTRA_KEYS: &[&str] = &[
    "model",
    "system",
    "instructions",
    "messages",
    "input",
    "tools",
    "tool_choice",
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "thinking",
    "enable_thinking",
    "reasoning",
    "reasoning_effort",
    "response_format",
    "output_format",
    "text",
    "functions",
    "function_call",
    "store",
    "previous_response_id",
    "prompt_cache_key",
    "stream",
    "include",
];

/// Controls post-`model.request` middleware rewrite validation installed on
/// [`RuntimeSession`](crate::session::RuntimeSession).
///
/// Regardless of policy, `loom-core` always freezes execution identity
/// (`attempt.execution`, `attempt.model_call_id`, `attempt.cancel`,
/// `attempt.deadline`, `attempt.trace`, and attempt counters).
#[derive(Clone, Default)]
pub enum ModelRewritePolicy {
    /// Enforce the built-in runtime rewrite validator.
    #[default]
    RuntimeDefault,
    /// Run the built-in runtime validator followed by a host validator.
    Extend(ModelCallRewriteValidator),
    /// Replace the built-in runtime validator with a host-supplied validator.
    Replace(ModelCallRewriteValidator),
    /// Disable runtime rewrite validation (core execution identity freeze
    /// remains active).
    Disabled,
}

/// Mutable live model/catalog/config state shared between
/// [`RuntimeModelRewriteContext`] and turn-boundary model-switch handles.
#[derive(Clone)]
pub struct LiveModelRewriteState {
    pub config: RuntimeConfig,
    pub catalog: ModelCatalog,
    pub resolved: ResolvedModel,
}

/// Shared mutable handle holding an optional [`ProvenanceFormatter`].
pub type SharedProvenanceFormatter = crate::slot::SharedSlot<Arc<dyn ProvenanceFormatter>>;

/// Runtime catalog, model, host policies, S2/S3 gates, and `model.request`
/// hooks used to re-validate post-`model.request` middleware rewrites.
#[derive(Clone)]
pub struct RuntimeModelRewriteContext {
    pub live: Arc<RwLock<LiveModelRewriteState>>,
    pub has_provider_override: bool,
    pub model_config_validator: Option<Arc<dyn ModelConfigValidator>>,
    pub provider_policy: Option<ProviderPolicy>,
    pub gate_hooks: HookRegistry,
    pub s3_budget: Option<Arc<Mutex<S3BudgetConfig>>>,
    pub provenance_formatter: Option<SharedProvenanceFormatter>,
}

impl RuntimeModelRewriteContext {
    pub fn new(
        config: RuntimeConfig,
        catalog: ModelCatalog,
        resolved: ResolvedModel,
        gate_hooks: HookRegistry,
    ) -> Self {
        Self {
            live: Arc::new(RwLock::new(LiveModelRewriteState {
                config,
                catalog,
                resolved,
            })),
            has_provider_override: false,
            model_config_validator: None,
            provider_policy: None,
            gate_hooks,
            s3_budget: None,
            provenance_formatter: None,
        }
    }
}

/// Build the runtime's built-in [`ModelCallRewriteValidator`].
pub fn runtime_model_rewrite_validator(
    ctx: RuntimeModelRewriteContext,
) -> ModelCallRewriteValidator {
    let ctx = Arc::new(ctx);
    Arc::new(move |rewrite| {
        let ctx = Arc::clone(&ctx);
        Box::pin(async move { validate_runtime_model_rewrite(&ctx, &rewrite).await })
    })
}

/// Resolve a [`ModelRewritePolicy`] into an optional
/// [`ModelCallRewriteValidator`] for [`loom_core::MiddlewareRegistry`].
pub fn resolve_model_rewrite_validator(
    policy: &ModelRewritePolicy,
    ctx: RuntimeModelRewriteContext,
) -> Option<ModelCallRewriteValidator> {
    match policy {
        ModelRewritePolicy::RuntimeDefault => Some(runtime_model_rewrite_validator(ctx)),
        ModelRewritePolicy::Extend(extra) => {
            let ctx = Arc::new(ctx);
            let extra = Arc::clone(extra);
            Some(Arc::new(move |rewrite| {
                let ctx = Arc::clone(&ctx);
                let extra = Arc::clone(&extra);
                Box::pin(async move {
                    validate_runtime_model_rewrite(&ctx, &rewrite).await?;
                    extra(rewrite).await
                })
            }))
        }
        ModelRewritePolicy::Replace(custom) => Some(Arc::clone(custom)),
        ModelRewritePolicy::Disabled => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MessageDiffClass {
    Equivalent,
    SemanticallyChanged,
    TamperedArtifact { media_type: String },
}

async fn validate_runtime_model_rewrite(
    ctx: &RuntimeModelRewriteContext,
    rewrite: &ModelCallRewrite,
) -> Result<(), LoomError> {
    let live = ctx.live.read().unwrap_or_else(|e| e.into_inner()).clone();

    let (active_api, active_provider, baseline_info) =
        resolve_active_baseline(&live, &rewrite.original.model);

    if rewrite.params_changed() {
        validate_params_extra_change(rewrite)?;
    }

    let effective_info = if rewrite.model_changed() {
        validate_model_change(&live, rewrite, &active_api, &active_provider)?
    } else {
        baseline_info
    };

    if rewrite.model_changed() || rewrite.params_changed() {
        validate_host_model_policies(ctx, &live, rewrite, &effective_info)?;
    }

    if rewrite.tools_changed() {
        validate_tools_change(rewrite)?;
    }

    if rewrite.tools_changed() || rewrite.params_changed() {
        validate_tool_choice(rewrite)?;
    }

    validate_effective_capabilities(&live.config, rewrite, &effective_info)?;

    let mut orig_msgs = rewrite.original.messages.clone();
    let mut curr_msgs = rewrite.current.messages.clone();
    normalize_request_messages(&mut orig_msgs);
    normalize_request_messages(&mut curr_msgs);

    let mut orig_tail = rewrite.original.ephemeral_tail.clone();
    let mut curr_tail = rewrite.current.ephemeral_tail.clone();
    normalize_ephemeral_tail(&mut orig_tail);
    normalize_ephemeral_tail(&mut curr_tail);

    let combined_orig: Vec<Message> = orig_msgs.iter().chain(orig_tail.iter()).cloned().collect();
    let combined_curr: Vec<Message> = curr_msgs.iter().chain(curr_tail.iter()).cloned().collect();
    if let Some(media_type) = detect_tampered_artifact(&combined_orig, &combined_curr) {
        return Err(artifact_tampered_error(&media_type));
    }

    let msg_diff = classify_messages_diff(&orig_msgs, &curr_msgs);
    if let MessageDiffClass::TamperedArtifact { media_type } = msg_diff {
        return Err(artifact_tampered_error(&media_type));
    }
    let tail_diff = classify_messages_diff(&orig_tail, &curr_tail);
    if let MessageDiffClass::TamperedArtifact { media_type } = tail_diff {
        return Err(artifact_tampered_error(&media_type));
    }

    let semantic_rewrite = rewrite.model_changed()
        || rewrite.system_changed()
        || rewrite.tools_changed()
        || rewrite.params_changed()
        || rewrite.prompt_cache_key_changed()
        || rewrite.ephemeral_tail_meta_changed()
        || msg_diff != MessageDiffClass::Equivalent
        || tail_diff != MessageDiffClass::Equivalent;

    if rewrite.gate_approved && semantic_rewrite {
        return Err(LoomError::new(
            ErrorKind::Permission,
            "model_call middleware rewrote request after model.request approval",
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Middleware)
        .with_details(json!({
            "code": "model_rewrite_gate_digest_mismatch",
            "original_digest": rewrite.original_digest,
            "current_digest": rewrite.current_digest,
        })));
    }

    validate_s2_s3_invariants(S2S3Check {
        ctx,
        rewrite,
        orig_msgs: &orig_msgs,
        curr_msgs: &curr_msgs,
        orig_tail: &orig_tail,
        curr_tail: &curr_tail,
        msgs_changed: msg_diff != MessageDiffClass::Equivalent,
        tail_changed: tail_diff != MessageDiffClass::Equivalent,
        tail_meta_changed: rewrite.ephemeral_tail_meta_changed(),
    })?;

    if semantic_rewrite && !ctx.gate_hooks.is_empty() {
        recheck_model_request_gate(ctx, rewrite).await?;
    }

    Ok(())
}

fn resolve_active_baseline(
    live: &LiveModelRewriteState,
    original_model: &str,
) -> (WireApi, String, ModelInfo) {
    if original_model == live.resolved.model {
        return (
            live.resolved.info.effective_api(),
            live.resolved.provider.clone(),
            live.resolved.info.clone(),
        );
    }
    let expected_api = live.resolved.info.effective_api();
    let expected_provider = live.resolved.provider.as_str();
    let provider_opt = (!expected_provider.trim().is_empty()).then_some(expected_provider);
    if let Some(info) = live
        .catalog
        .get_by_key(&expected_api, provider_opt, original_model)
        .or_else(|| {
            live.catalog
                .get_for_provider(expected_provider, original_model)
                .filter(|info| info.effective_api() == expected_api)
        })
    {
        return (info.effective_api(), info.provider.clone(), info.clone());
    }
    let mut matches = live.catalog.iter().filter(|m| m.id == original_model);
    if let Some(first) = matches.next()
        && matches.next().is_none()
    {
        return (first.effective_api(), first.provider.clone(), first.clone());
    }
    (
        expected_api,
        live.resolved.provider.clone(),
        live.resolved.info.clone(),
    )
}

fn validate_params_extra_change(rewrite: &ModelCallRewrite) -> Result<(), LoomError> {
    let orig_extra = rewrite.original.params.extra.as_ref();
    let curr_extra = rewrite.current.params.extra.as_ref();
    if orig_extra == curr_extra {
        return Ok(());
    }
    let mut all_keys: HashSet<&str> = HashSet::new();
    if let Some(map) = orig_extra {
        all_keys.extend(map.keys().map(String::as_str));
    }
    if let Some(map) = curr_extra {
        all_keys.extend(map.keys().map(String::as_str));
    }
    for key in all_keys {
        let lower = key.to_ascii_lowercase();
        if !RESERVED_WIRE_EXTRA_KEYS.contains(&lower.as_str()) {
            continue;
        }
        let before: Option<&Value> = orig_extra.and_then(|m| m.get(key));
        let after: Option<&Value> = curr_extra.and_then(|m| m.get(key));
        if before != after {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "model_call middleware cannot alter reserved wire field `params.extra.{key}` after model.request"
                ),
            )
            .with_retryable(false)
            .with_phase(ErrorPhase::Middleware)
            .with_details(json!({
                "code": "model_rewrite_params_rejected",
                "field": format!("params.extra.{key}"),
            })));
        }
    }
    Ok(())
}

fn validate_model_change(
    live: &LiveModelRewriteState,
    rewrite: &ModelCallRewrite,
    active_api: &WireApi,
    active_provider: &str,
) -> Result<ModelInfo, LoomError> {
    let target_model = rewrite.current.model.as_str();
    let provider_opt = (!active_provider.trim().is_empty()).then_some(active_provider);
    let target_info = live
        .catalog
        .get_by_key(active_api, provider_opt, target_model)
        .or_else(|| {
            live.catalog
                .get_for_provider(active_provider, target_model)
                .filter(|info| info.effective_api() == *active_api)
        });
    let Some(target_info) = target_info else {
        let message = match live.catalog.get_for_provider(active_provider, target_model) {
            Some(other) => format!(
                "model_call middleware cannot rewrite model `{}` to `{target_model}` (wire api `{}` does not match active wire api `{active_api}`)",
                rewrite.original.model,
                other.effective_api()
            ),
            None => match live.catalog.get(target_model) {
                Some(other) => format!(
                    "model_call middleware cannot rewrite model `{}` to `{target_model}` (provider `{}` does not match active provider `{active_provider}`)",
                    rewrite.original.model, other.provider
                ),
                None => format!(
                    "model_call middleware cannot rewrite model `{}` to unknown model `{target_model}`",
                    rewrite.original.model
                ),
            },
        };
        return Err(LoomError::new(ErrorKind::Permission, message)
            .with_retryable(false)
            .with_phase(ErrorPhase::Middleware)
            .with_details(json!({
                "code": "model_rewrite_catalog_rejected",
                "original_model": rewrite.original.model,
                "rewritten_model": target_model,
                "active_provider": active_provider,
                "active_api": active_api.as_str(),
            })));
    };

    Ok(target_info.clone())
}

fn validate_host_model_policies(
    ctx: &RuntimeModelRewriteContext,
    live: &LiveModelRewriteState,
    rewrite: &ModelCallRewrite,
    effective_info: &ModelInfo,
) -> Result<(), LoomError> {
    let mut candidate_config = live.config.clone();
    candidate_config.model = Some(effective_info.id.clone());
    candidate_config.provider = Some(effective_info.provider.clone());
    candidate_config.params = rewrite.current.params.clone();
    candidate_config
        .validated_context_budget(effective_info)
        .map_err(|err| err.with_retryable(false).with_phase(ErrorPhase::Middleware))?;

    let candidate_resolved = ResolvedModel {
        model: effective_info.id.clone(),
        provider: effective_info.provider.clone(),
        base_url: live.resolved.base_url.clone(),
        params: rewrite.current.params.clone(),
        info: effective_info.clone(),
    };

    if let Some(validator) = &ctx.model_config_validator {
        validator
            .validate(&candidate_config, &live.catalog, &candidate_resolved)
            .map_err(|err| err.with_retryable(false).with_phase(ErrorPhase::Middleware))?;
    }

    if !ctx.has_provider_override
        && let Some(policy) = &ctx.provider_policy
    {
        policy(&candidate_resolved)
            .map_err(|err| err.with_retryable(false).with_phase(ErrorPhase::Middleware))?;
    }

    Ok(())
}

fn validate_tools_change(rewrite: &ModelCallRewrite) -> Result<(), LoomError> {
    let approved: HashMap<&str, &ToolDefinition> = rewrite
        .original
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool))
        .collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(rewrite.current.tools.len());

    for tool in &rewrite.current.tools {
        if !seen.insert(tool.name.as_str()) {
            return Err(tools_rejected_error(
                &tool.name,
                format!(
                    "model_call middleware produced duplicate tool `{}` after model.request",
                    tool.name
                ),
            ));
        }
        match approved.get(tool.name.as_str()) {
            None => {
                return Err(tools_rejected_error(
                    &tool.name,
                    format!(
                        "model_call middleware cannot add unauthorized tool `{}` after model.request",
                        tool.name
                    ),
                ));
            }
            Some(original_tool) if *original_tool != tool => {
                return Err(tools_rejected_error(
                    &tool.name,
                    format!(
                        "model_call middleware cannot mutate schema for tool `{}` after model.request",
                        tool.name
                    ),
                ));
            }
            Some(_) => {}
        }
    }

    Ok(())
}

fn validate_tool_choice(rewrite: &ModelCallRewrite) -> Result<(), LoomError> {
    match &rewrite.current.params.tool_choice {
        Some(ToolChoice::Tool { name })
            if !rewrite.current.tools.iter().any(|t| t.name == *name) =>
        {
            Err(tools_rejected_error(
                name,
                format!(
                    "rewritten request selects tool `{name}` via tool_choice which is not in active tools"
                ),
            ))
        }
        Some(ToolChoice::Required) if rewrite.current.tools.is_empty() => {
            Err(tools_rejected_error(
                "required",
                "rewritten request sets tool_choice=required with no active tools".to_string(),
            ))
        }
        _ => Ok(()),
    }
}

fn validate_effective_capabilities(
    config: &RuntimeConfig,
    rewrite: &ModelCallRewrite,
    effective_info: &ModelInfo,
) -> Result<(), LoomError> {
    let caps = effective_info.effective_capabilities();
    validate_request_capabilities(&rewrite.current, caps)
        .map_err(|err| err.with_retryable(false).with_phase(ErrorPhase::Middleware))?;

    if (rewrite.model_changed() || rewrite.tools_changed())
        && !rewrite.current.tools.is_empty()
        && !caps.tool_call
    {
        return Err(capability_rejected_error(
            &rewrite.current.model,
            "tools",
            format!(
                "model `{}` does not support tool calls",
                rewrite.current.model
            ),
        ));
    }

    if rewrite.model_changed() || rewrite.params_changed() {
        if rewrite
            .current
            .params
            .thinking
            .as_ref()
            .is_some_and(|t| t.enabled)
            && !caps.reasoning
        {
            return Err(capability_rejected_error(
                &rewrite.current.model,
                "params.thinking",
                format!(
                    "model `{}` does not support reasoning/thinking",
                    rewrite.current.model
                ),
            ));
        }

        if let Some(max_tokens) = rewrite.current.params.max_tokens {
            if caps.max_output_tokens > 0 && (max_tokens as usize) > caps.max_output_tokens {
                return Err(capability_rejected_error(
                    &rewrite.current.model,
                    "params.max_tokens",
                    format!(
                        "rewritten max_tokens ({max_tokens}) exceeds model `{}` max_output_tokens ({})",
                        rewrite.current.model, caps.max_output_tokens
                    ),
                ));
            }
            let mut candidate_config = config.clone();
            candidate_config.params.max_tokens = Some(max_tokens);
            candidate_config
                .validated_context_budget(effective_info)
                .map_err(|err| err.with_retryable(false).with_phase(ErrorPhase::Middleware))?;
        }

        if rewrite.current.params.response_schema.is_some()
            && caps.structured_output == StructuredOutputSupport::None
        {
            return Err(capability_rejected_error(
                &rewrite.current.model,
                "params.response_schema",
                format!(
                    "model `{}` does not support structured output",
                    rewrite.current.model
                ),
            ));
        }
    }

    Ok(())
}

struct S2S3Check<'a> {
    ctx: &'a RuntimeModelRewriteContext,
    rewrite: &'a ModelCallRewrite,
    orig_msgs: &'a [Message],
    curr_msgs: &'a [Message],
    orig_tail: &'a [Message],
    curr_tail: &'a [Message],
    msgs_changed: bool,
    tail_changed: bool,
    tail_meta_changed: bool,
}

fn validate_s2_s3_invariants(check: S2S3Check<'_>) -> Result<(), LoomError> {
    let S2S3Check {
        ctx,
        rewrite,
        orig_msgs,
        curr_msgs,
        orig_tail,
        curr_tail,
        msgs_changed: msgs_semantically_changed,
        tail_changed: tail_semantically_changed,
        tail_meta_changed,
    } = check;
    let formatter = ctx
        .provenance_formatter
        .as_ref()
        .and_then(|slot| slot.get());

    if msgs_semantically_changed && let Some(fmt) = formatter.as_deref() {
        for msg in curr_msgs {
            let matches_orig = orig_msgs.iter().any(|orig| {
                classify_single_message_diff(orig, msg) == MessageDiffClass::Equivalent
            });
            if matches_orig {
                continue;
            }
            let mut probe = msg.clone();
            fmt.format_s2_message(&mut probe);
            if probe != *msg {
                return Err(unformatted_untrusted_error("messages"));
            }
        }
    }

    if tail_semantically_changed && let Some(fmt) = formatter.as_deref() {
        for msg in curr_tail {
            let matches_orig = orig_tail.iter().any(|orig| {
                classify_single_message_diff(orig, msg) == MessageDiffClass::Equivalent
            });
            if matches_orig {
                continue;
            }
            let mut probe = msg.clone();
            fmt.format_s3_message(&mut probe);
            if probe != *msg {
                return Err(unformatted_untrusted_error("ephemeral_tail"));
            }
        }
    }

    if (tail_semantically_changed || tail_meta_changed)
        && let Some(budget_slot) = &ctx.s3_budget
    {
        let s3_cfg = *budget_slot.lock().unwrap_or_else(|e| e.into_inner());
        if s3_cfg.enabled {
            let mut probe_req = rewrite.current.clone();
            let stats = S3BudgetGate::new(s3_cfg).apply_request(&mut probe_req, None);
            if stats.dropped_count > 0 || stats.trimmed_count > 0 {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "model_call middleware ephemeral_tail rewrite exceeds S3 budget (max_tokens={}, retrieval_max_tokens={})",
                        s3_cfg.max_tokens, s3_cfg.retrieval_max_tokens
                    ),
                )
                .with_retryable(false)
                .with_phase(ErrorPhase::Middleware)
                .with_details(json!({
                    "code": "model_rewrite_s3_budget_exceeded",
                    "max_tokens": s3_cfg.max_tokens,
                    "retrieval_max_tokens": s3_cfg.retrieval_max_tokens,
                    "dropped_count": stats.dropped_count,
                    "trimmed_count": stats.trimmed_count,
                })));
            }
        }
    }

    Ok(())
}

async fn recheck_model_request_gate(
    ctx: &RuntimeModelRewriteContext,
    rewrite: &ModelCallRewrite,
) -> Result<(), LoomError> {
    let mut probe = rewrite.current.clone();
    let cancel = rewrite.current.attempt.cancel.clone();
    let hook_ctx = loom_core::ReadonlyContext::from_cancel(cancel);
    match ctx
        .gate_hooks
        .recheck_before_provider_request(&hook_ctx, &mut probe)
        .await
    {
        Ok(Verdict::Continue) => {
            normalize_request_messages(&mut probe.messages);
            normalize_ephemeral_tail(&mut probe.ephemeral_tail);
            let mut normalized_current = rewrite.current.clone();
            normalize_request_messages(&mut normalized_current.messages);
            normalize_ephemeral_tail(&mut normalized_current.ephemeral_tail);
            if model_request_gate_digest(&probe) != model_request_gate_digest(&normalized_current) {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    "model.request gate required transforming rewritten request",
                )
                .with_retryable(false)
                .with_phase(ErrorPhase::Middleware)
                .with_details(json!({
                    "code": "model_rewrite_gate_transform_rejected",
                    "original_digest": rewrite.original_digest,
                    "current_digest": rewrite.current_digest,
                })));
            }
            Ok(())
        }
        Ok(Verdict::Deny { reason }) => Err(LoomError::new(
            ErrorKind::Permission,
            format!("model.request gate denied rewritten request: {reason}"),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Middleware)
        .with_details(json!({
            "code": "model_rewrite_gate_denied",
            "original_digest": rewrite.original_digest,
            "current_digest": rewrite.current_digest,
        }))),
        Ok(Verdict::Ask { reason }) => Err(LoomError::new(
            ErrorKind::Permission,
            format!("rewritten model request requires approval: {reason}"),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Middleware)
        .with_details(json!({
            "code": "model_rewrite_gate_approval_required",
            "original_digest": rewrite.original_digest,
            "current_digest": rewrite.current_digest,
        }))),
        Err(error) => {
            if error.kind == ErrorKind::Cancelled {
                Err(error)
            } else {
                Err(error
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Middleware))
            }
        }
    }
}

#[derive(Clone)]
struct ArtifactEntry<'a> {
    kind: MediaKind,
    media_type: &'a str,
    name: Option<&'a str>,
    artifact: &'a ArtifactRef,
}

#[derive(Clone)]
struct Base64Entry<'a> {
    kind: MediaKind,
    media_type: &'a str,
    name: Option<&'a str>,
    data: &'a str,
}

fn collect_media_entries<'a>(
    messages: &'a [Message],
    artifacts: &mut Vec<ArtifactEntry<'a>>,
    base64s: &mut Vec<Base64Entry<'a>>,
) {
    fn walk<'a>(
        blocks: &'a [ContentBlock],
        artifacts: &mut Vec<ArtifactEntry<'a>>,
        base64s: &mut Vec<Base64Entry<'a>>,
    ) {
        for block in blocks {
            match block {
                ContentBlock::Media {
                    kind,
                    media_type,
                    name,
                    source,
                } => match source {
                    MediaSource::Artifact(artifact) => artifacts.push(ArtifactEntry {
                        kind: *kind,
                        media_type: media_type.as_str(),
                        name: name.as_deref(),
                        artifact,
                    }),
                    MediaSource::Base64 { data } => base64s.push(Base64Entry {
                        kind: *kind,
                        media_type: media_type.as_str(),
                        name: name.as_deref(),
                        data: data.as_str(),
                    }),
                    MediaSource::Url { .. } => {}
                },
                ContentBlock::ToolResult { content, .. } => walk(content, artifacts, base64s),
                _ => {}
            }
        }
    }
    for msg in messages {
        walk(&msg.content, artifacts, base64s);
    }
}

/// Detect tampered `Artifact -> Base64` dereferencing across the entire message
/// slice regardless of whether messages were inserted, deleted, reordered, or
/// had surrounding text edited.
fn detect_tampered_artifact(orig: &[Message], curr: &[Message]) -> Option<String> {
    let mut orig_artifacts = Vec::new();
    let mut orig_base64s = Vec::new();
    collect_media_entries(orig, &mut orig_artifacts, &mut orig_base64s);
    if orig_artifacts.is_empty() {
        return None;
    }

    let mut curr_artifacts = Vec::new();
    let mut curr_base64s = Vec::new();
    collect_media_entries(curr, &mut curr_artifacts, &mut curr_base64s);

    // Match unchanged Artifact blocks 1-to-1.
    let mut remaining_orig_artifacts: Vec<ArtifactEntry<'_>> = Vec::new();
    let mut used_curr_artifacts = vec![false; curr_artifacts.len()];
    for oa in orig_artifacts {
        if let Some(pos) = curr_artifacts
            .iter()
            .enumerate()
            .find(|(idx, ca)| {
                !used_curr_artifacts[*idx]
                    && ca.kind == oa.kind
                    && ca.media_type == oa.media_type
                    && ca.name == oa.name
                    && ca.artifact == oa.artifact
            })
            .map(|(idx, _)| idx)
        {
            used_curr_artifacts[pos] = true;
        } else {
            remaining_orig_artifacts.push(oa);
        }
    }
    if remaining_orig_artifacts.is_empty() {
        return None;
    }

    // Remove pre-existing Base64 blocks that were already in `orig`.
    let mut new_curr_base64s: Vec<Base64Entry<'_>> = Vec::new();
    let mut used_orig_b64 = vec![false; orig_base64s.len()];
    for cb in curr_base64s {
        if let Some(pos) = orig_base64s
            .iter()
            .enumerate()
            .find(|(idx, ob)| {
                !used_orig_b64[*idx]
                    && ob.kind == cb.kind
                    && ob.media_type == cb.media_type
                    && ob.name == cb.name
                    && ob.data == cb.data
            })
            .map(|(idx, _)| idx)
        {
            used_orig_b64[pos] = true;
        } else {
            new_curr_base64s.push(cb);
        }
    }

    // Every disappeared Artifact that has a corresponding new Base64 payload
    // must match cryptographically; if any disappeared Artifact cannot be
    // matched to a verified Base64 deref while new Base64 blocks exist (or
    // was replaced in place), fail closed as tampered.
    let mut used_new_b64 = vec![false; new_curr_base64s.len()];
    let mut unmatched_artifacts: Vec<ArtifactEntry<'_>> = Vec::new();
    for oa in remaining_orig_artifacts {
        if let Some(pos) = new_curr_base64s
            .iter()
            .enumerate()
            .find(|(idx, cb)| {
                !used_new_b64[*idx]
                    && cb.kind == oa.kind
                    && cb.media_type == oa.media_type
                    && cb.name == oa.name
                    && verify_artifact_deref(oa.artifact, cb.data)
            })
            .map(|(idx, _)| idx)
        {
            used_new_b64[pos] = true;
        } else {
            unmatched_artifacts.push(oa);
        }
    }

    if let Some(first_unmatched) = unmatched_artifacts.first()
        && used_new_b64.iter().any(|used| !used)
    {
        return Some(first_unmatched.media_type.to_string());
    }

    None
}

fn classify_messages_diff(orig: &[Message], curr: &[Message]) -> MessageDiffClass {
    if let Some(media_type) = detect_tampered_artifact(orig, curr) {
        return MessageDiffClass::TamperedArtifact { media_type };
    }
    if orig.len() != curr.len() {
        return MessageDiffClass::SemanticallyChanged;
    }
    let mut semantic = false;
    for (a, b) in orig.iter().zip(curr.iter()) {
        match classify_single_message_diff(a, b) {
            MessageDiffClass::Equivalent => {}
            MessageDiffClass::TamperedArtifact { media_type } => {
                return MessageDiffClass::TamperedArtifact { media_type };
            }
            MessageDiffClass::SemanticallyChanged => {
                semantic = true;
            }
        }
    }
    if semantic {
        MessageDiffClass::SemanticallyChanged
    } else {
        MessageDiffClass::Equivalent
    }
}

fn classify_single_message_diff(a: &Message, b: &Message) -> MessageDiffClass {
    let semantic = a.role != b.role
        || a.stop_reason != b.stop_reason
        || a.usage != b.usage
        || a.provider != b.provider
        || a.model != b.model
        || a.provenance != b.provenance;
    match classify_blocks_diff(&a.content, &b.content) {
        MessageDiffClass::TamperedArtifact { media_type } => {
            MessageDiffClass::TamperedArtifact { media_type }
        }
        MessageDiffClass::SemanticallyChanged => MessageDiffClass::SemanticallyChanged,
        MessageDiffClass::Equivalent => {
            if semantic {
                MessageDiffClass::SemanticallyChanged
            } else {
                MessageDiffClass::Equivalent
            }
        }
    }
}

fn classify_blocks_diff(orig: &[ContentBlock], curr: &[ContentBlock]) -> MessageDiffClass {
    if orig.len() != curr.len() {
        return MessageDiffClass::SemanticallyChanged;
    }
    let mut semantic = false;
    for (a, b) in orig.iter().zip(curr.iter()) {
        if a == b {
            continue;
        }
        match (a, b) {
            (
                ContentBlock::Media {
                    kind: orig_kind,
                    media_type: orig_media,
                    name: orig_name,
                    source: MediaSource::Artifact(artifact),
                },
                ContentBlock::Media {
                    kind: curr_kind,
                    media_type: curr_media,
                    name: curr_name,
                    source: MediaSource::Base64 { data },
                },
            ) => {
                if orig_kind != curr_kind
                    || orig_media != curr_media
                    || orig_name != curr_name
                    || !verify_artifact_deref(artifact, data)
                {
                    return MessageDiffClass::TamperedArtifact {
                        media_type: orig_media.clone(),
                    };
                }
            }
            (
                ContentBlock::ToolResult {
                    tool_call_id: id_a,
                    tool_name: name_a,
                    content: content_a,
                    is_error: err_a,
                    synthetic: synth_a,
                    failure: fail_a,
                },
                ContentBlock::ToolResult {
                    tool_call_id: id_b,
                    tool_name: name_b,
                    content: content_b,
                    is_error: err_b,
                    synthetic: synth_b,
                    failure: fail_b,
                },
            ) => {
                if id_a != id_b
                    || name_a != name_b
                    || err_a != err_b
                    || synth_a != synth_b
                    || fail_a != fail_b
                {
                    semantic = true;
                }
                match classify_blocks_diff(content_a, content_b) {
                    MessageDiffClass::Equivalent => {}
                    MessageDiffClass::TamperedArtifact { media_type } => {
                        return MessageDiffClass::TamperedArtifact { media_type };
                    }
                    MessageDiffClass::SemanticallyChanged => {
                        semantic = true;
                    }
                }
            }
            _ => {
                semantic = true;
            }
        }
    }
    if semantic {
        MessageDiffClass::SemanticallyChanged
    } else {
        MessageDiffClass::Equivalent
    }
}

fn verify_artifact_deref(artifact: &ArtifactRef, data: &str) -> bool {
    let Ok(decoded) = STANDARD.decode(data) else {
        return false;
    };
    if decoded.len() != artifact.bytes {
        return false;
    }
    if let Some(expected_sha) = &artifact.sha256 {
        sha256_hex(&decoded).eq_ignore_ascii_case(expected_sha)
    } else if artifact.id.len() == 64 && artifact.id.bytes().all(|b| b.is_ascii_hexdigit()) {
        sha256_hex(&decoded).eq_ignore_ascii_case(&artifact.id)
    } else {
        // Fail closed when the ArtifactRef carries no SHA-256 digest.
        false
    }
}

fn tools_rejected_error(tool: &str, message: String) -> LoomError {
    LoomError::new(ErrorKind::Permission, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Middleware)
        .with_details(json!({
            "code": "model_rewrite_tools_rejected",
            "tool": tool,
        }))
}

fn capability_rejected_error(model: &str, field: &str, message: String) -> LoomError {
    LoomError::new(ErrorKind::Permission, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Middleware)
        .with_details(json!({
            "code": "model_rewrite_capabilities_rejected",
            "model": model,
            "field": field,
        }))
}

fn unformatted_untrusted_error(field: &str) -> LoomError {
    LoomError::new(
        ErrorKind::Permission,
        format!(
            "model_call middleware injected unformatted provenance-tagged content into `{field}`"
        ),
    )
    .with_retryable(false)
    .with_phase(ErrorPhase::Middleware)
    .with_details(json!({
        "code": "model_rewrite_unformatted_untrusted_content",
        "field": field,
    }))
}

fn artifact_tampered_error(media_type: &str) -> LoomError {
    LoomError::new(
        ErrorKind::Permission,
        format!(
            "model_call middleware dereferenced media artifact `{media_type}` with mismatched or unverifiable content digest"
        ),
    )
    .with_retryable(false)
    .with_phase(ErrorPhase::Middleware)
    .with_details(json!({
        "code": "model_rewrite_artifact_tampered",
        "media_type": media_type,
    }))
}
