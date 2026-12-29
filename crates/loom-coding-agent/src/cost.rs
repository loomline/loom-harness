use loom_core::{LoomError, Usage};
use loom_providers::ModelCatalog;
use loom_session::{Session, usage_totals};

/// Aggregated token usage and estimated cost for one model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCost {
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    /// `None` when the catalog has no pricing for the model.
    pub cost_usd: Option<f64>,
}

/// Per-model cost breakdown for a session's current path.
#[derive(Debug, Clone, PartialEq)]
pub struct CostReport {
    pub models: Vec<ModelCost>,
    pub total_usd: f64,
    /// True when at least one usage entry had catalog pricing.
    pub priced: bool,
}

pub(crate) fn cost_report_for_provider(
    catalog: &ModelCatalog,
    provider: Option<&str>,
    session: &Session,
) -> Result<CostReport, LoomError> {
    let totals = usage_totals(session)?;
    let mut models = Vec::with_capacity(totals.len());
    let mut total_usd = 0.0;
    let mut priced = false;
    for total in totals {
        let usage = Usage {
            input_tokens: total.input_tokens,
            output_tokens: total.output_tokens,
            cache_read_input_tokens: Some(total.cache_read_input_tokens),
            cache_creation_input_tokens: Some(total.cache_creation_input_tokens),
            cache_creation_5m_input_tokens: total.cache_creation_5m_input_tokens,
            cache_creation_1h_input_tokens: total.cache_creation_1h_input_tokens,
            budget_units: None,
            reasoning_tokens: total.reasoning_tokens,
        };
        let cost_usd = total
            .model
            .as_deref()
            .and_then(|model| {
                provider
                    .and_then(|provider| catalog.get_for_provider(provider, model))
                    .or_else(|| catalog.get(model))
            })
            .and_then(|info| info.effective_capabilities().estimate_cost(&usage));
        if let Some(cost) = cost_usd {
            total_usd += cost;
            priced = true;
        }
        models.push(ModelCost {
            model: total.model,
            input_tokens: total.input_tokens,
            output_tokens: total.output_tokens,
            cache_read_input_tokens: total.cache_read_input_tokens,
            cache_creation_input_tokens: total.cache_creation_input_tokens,
            cost_usd,
        });
    }
    Ok(CostReport {
        models,
        total_usd,
        priced,
    })
}
