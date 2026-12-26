//! Model/thinking selection hook contracts.
//!
//! Hooks run in registration order and receive the currently selected model,
//! provider, params (including thinking configuration), and optional trigger.
//! A replacement is validated against the catalog before later hooks run; a
//! rejection stops the chain with an `InvalidRequest` error.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, LoomError, ModelParams};
use serde::{Deserialize, Serialize};

use crate::catalog::ModelCatalog;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub params: ModelParams,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ModelSelectionDecision {
    Continue,
    Replace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<ModelParams>,
    },
    Reject(String),
}

#[async_trait]
pub trait ModelSelectionHook: Send + Sync {
    async fn select(
        &self,
        selection: &mut ModelSelection,
    ) -> Result<ModelSelectionDecision, LoomError>;
}

/// Validate that a selection names a catalog model owned by its provider.
pub fn validate_model_selection(
    catalog: &ModelCatalog,
    selection: &ModelSelection,
) -> Result<(), LoomError> {
    let provider = selection.provider.trim();
    if provider.is_empty() {
        return Err(selection_error(
            "model selection provider must not be empty",
        ));
    }
    let model_id = selection.model.trim();
    if model_id.is_empty() {
        return Err(selection_error("model selection model must not be empty"));
    }
    if catalog
        .get_matching(None, Some(provider), model_id)
        .is_some()
    {
        return Ok(());
    }
    if let Some(model) = catalog.get(model_id) {
        return Err(selection_error(format!(
            "selected model `{model_id}` belongs to provider `{}`, not `{provider}`",
            model.provider
        )));
    }
    Err(selection_error(format!(
        "selected model `{model_id}` is not in the model catalog"
    )))
}

/// Run selection hooks in order. Replacements mutate the selection and are
/// validated immediately; rejections and hook errors stop the chain. The final
/// selection is validated even when every hook returns `Continue`.
pub async fn run_model_selection_hooks(
    catalog: &ModelCatalog,
    hooks: &[Arc<dyn ModelSelectionHook>],
    selection: &mut ModelSelection,
) -> Result<(), LoomError> {
    for hook in hooks {
        match hook.select(selection).await? {
            ModelSelectionDecision::Continue => {}
            ModelSelectionDecision::Replace {
                provider,
                model,
                params,
            } => {
                let mut candidate = selection.clone();
                if let Some(provider) = provider {
                    candidate.provider = provider.trim().to_string();
                }
                candidate.model = model.trim().to_string();
                if let Some(params) = params {
                    candidate.params = params;
                }
                validate_model_selection(catalog, &candidate)?;
                *selection = candidate;
            }
            ModelSelectionDecision::Reject(reason) => {
                return Err(selection_error(format!(
                    "model selection rejected: {reason}"
                )));
            }
        }
    }
    validate_model_selection(catalog, selection)
}

/// Ordered registry of model selection hooks.
#[derive(Clone, Default)]
pub struct ModelSelectionHookChain {
    hooks: Vec<Arc<dyn ModelSelectionHook>>,
}

impl ModelSelectionHookChain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, hook: Arc<dyn ModelSelectionHook>) {
        self.hooks.push(hook);
    }

    pub fn with_hook(mut self, hook: Arc<dyn ModelSelectionHook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn hooks(&self) -> &[Arc<dyn ModelSelectionHook>] {
        &self.hooks
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub async fn run(
        &self,
        catalog: &ModelCatalog,
        selection: &mut ModelSelection,
    ) -> Result<(), LoomError> {
        run_model_selection_hooks(catalog, &self.hooks, selection).await
    }
}

fn selection_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}
