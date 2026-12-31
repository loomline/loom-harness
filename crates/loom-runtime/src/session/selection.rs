//! Model and thinking selection hook adapter for runtime sessions.
//!
//! Core hooks registered on a session are filtered by selection phase, bridged
//! to the provider selection contract, validated against the catalog, and
//! applied to the runtime config and resolved model before a rebuild.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ErrorPhase, HookRegistry, LoomError, ModelSelectionAction, ModelSelectionContext,
};
use loom_providers::{
    ModelCatalog, ModelSelection, ModelSelectionDecision, ModelSelectionHook,
    run_model_selection_hooks, validate_model_selection,
};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;

struct HookSelectionAdapter {
    hook: Arc<dyn loom_core::Hook>,
    thinking: bool,
}

#[async_trait]
impl ModelSelectionHook for HookSelectionAdapter {
    async fn select(
        &self,
        selection: &mut ModelSelection,
    ) -> Result<ModelSelectionDecision, LoomError> {
        let mut context = ModelSelectionContext {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            params: selection.params.clone(),
            trigger: selection.trigger.clone(),
        };
        let ctx = loom_core::ReadonlyContext::default();
        let action = if self.thinking {
            self.hook.thinking_select(&ctx, &mut context).await?
        } else {
            self.hook.model_select(&ctx, &mut context).await?
        };
        match action {
            ModelSelectionAction::Continue => {
                let provider = (context.provider != selection.provider).then_some(context.provider);
                let params = (context.params != selection.params).then_some(context.params);
                if provider.is_none() && params.is_none() && context.model == selection.model {
                    return Ok(ModelSelectionDecision::Continue);
                }
                Ok(ModelSelectionDecision::Replace {
                    provider,
                    model: context.model,
                    params,
                })
            }
            ModelSelectionAction::Replace {
                provider,
                model,
                params,
            } => Ok(ModelSelectionDecision::Replace {
                provider,
                model: model.unwrap_or(context.model),
                params,
            }),
            ModelSelectionAction::Reject(reason) => Ok(ModelSelectionDecision::Reject(reason)),
        }
    }
}

fn hooks_for_phase(registry: &HookRegistry, thinking: bool) -> Vec<Arc<dyn ModelSelectionHook>> {
    registry
        .hooks()
        .iter()
        .filter(|hook| hook.has_model_selection_hook(thinking))
        .cloned()
        .map(|hook| {
            Arc::new(HookSelectionAdapter { hook, thinking }) as Arc<dyn ModelSelectionHook>
        })
        .collect()
}

async fn run_selection_hooks(
    registry: &HookRegistry,
    catalog: &ModelCatalog,
    resolved: &ResolvedModel,
    trigger: Option<String>,
) -> Result<ModelSelection, LoomError> {
    let mut selection = ModelSelection {
        provider: resolved.provider.clone(),
        model: resolved.model.clone(),
        params: resolved.params.clone(),
        trigger,
    };
    let model_hooks = hooks_for_phase(registry, false);
    if !model_hooks.is_empty() {
        run_model_selection_hooks(catalog, &model_hooks, &mut selection).await?;
    }
    let thinking_hooks = hooks_for_phase(registry, true);
    if !thinking_hooks.is_empty() {
        run_model_selection_hooks(catalog, &thinking_hooks, &mut selection).await?;
    }
    Ok(selection)
}

/// Apply a selection result to candidate config and resolved state. Returns
/// whether model, provider, or params changed.
pub(crate) fn apply_selection(
    config: &mut RuntimeConfig,
    catalog: &ModelCatalog,
    resolved: &mut ResolvedModel,
    selection: ModelSelection,
    base_url_env_key: Option<&str>,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<bool, LoomError> {
    let changed = selection.provider != resolved.provider
        || selection.model != resolved.model
        || selection.params != resolved.params;
    if !changed {
        return Ok(false);
    }
    validate_model_selection(catalog, &selection)?;
    let info = crate::catalog::lookup_model_for_provider(
        config,
        catalog,
        &selection.provider,
        &selection.model,
    )
    .cloned()
    .ok_or_else(|| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "selected model `{}` is not in the model catalog",
                selection.model
            ),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
    })?;
    let target_changed =
        selection.provider != resolved.provider || selection.model != resolved.model;
    let base_url = if target_changed {
        base_url_env_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .and_then(env)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| config.base_url.clone().filter(|url| !url.trim().is_empty()))
    } else {
        resolved.base_url.clone()
    };
    let mut params = selection.params;
    if params.max_tokens.is_none()
        && crate::catalog::is_anthropic_messages_provider(config, &selection.provider)
    {
        let max_output = info.effective_capabilities().max_output_tokens;
        if max_output > 0 {
            params.max_tokens = Some(u32::try_from(max_output).unwrap_or(u32::MAX));
        }
    }
    config.model = Some(selection.model.clone());
    config.provider = Some(selection.provider.clone());
    resolved.model = selection.model;
    resolved.provider = selection.provider;
    resolved.base_url = base_url;
    resolved.params = params;
    resolved.info = info;
    Ok(true)
}

/// Per-call context shared across synchronous and asynchronous selection hook runs.
pub(crate) struct SelectionContext<'a> {
    pub(crate) trigger: Option<String>,
    pub(crate) base_url_env_key: Option<&'a str>,
    pub(crate) env: &'a (dyn Fn(&str) -> Option<String> + Sync),
}

/// Run selection hooks synchronously, as used during construction and model
/// switches.
pub(crate) fn apply_selection_hooks_sync(
    registry: &HookRegistry,
    catalog: &ModelCatalog,
    config: &mut RuntimeConfig,
    resolved: &mut ResolvedModel,
    context: SelectionContext<'_>,
) -> Result<bool, LoomError> {
    let selection = futures::executor::block_on(run_selection_hooks(
        registry,
        catalog,
        resolved,
        context.trigger,
    ))?;
    apply_selection(
        config,
        catalog,
        resolved,
        selection,
        context.base_url_env_key,
        context.env,
    )
}

/// Run selection hooks on the caller task, as used before each turn.
pub(crate) async fn apply_selection_hooks_async(
    registry: &HookRegistry,
    catalog: &ModelCatalog,
    config: &mut RuntimeConfig,
    resolved: &mut ResolvedModel,
    context: SelectionContext<'_>,
) -> Result<bool, LoomError> {
    let selection = run_selection_hooks(registry, catalog, resolved, context.trigger).await?;
    apply_selection(
        config,
        catalog,
        resolved,
        selection,
        context.base_url_env_key,
        context.env,
    )
}
