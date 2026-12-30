use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::middleware::{MiddlewareContext, Next};
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, Message, MessageProvenance,
    Middleware, ModelEvent, ModelRequest, ModelStream, RequestContext,
};
use loom_subagent::RolloutBudget;

/// Provenance `source` and `dedupe_key` for S3 rollout budget reminders.
pub const BUDGET_REMINDER_SOURCE: &str = "coding_agent:rollout_budget";
/// Provenance `kind` for S3 rollout budget reminders.
pub const BUDGET_REMINDER_KIND: &str = "budget_reminder";
/// S3 priority above generic extension context (`50`) and loop guard (`65`),
/// strictly below plan (`80`), error evidence (`90`), and goal (`100`).
pub const BUDGET_REMINDER_PRIORITY: u8 = 75;

/// Pre-call rollout budget enforcement. Exhaustion refuses the request before
/// hitting the provider. Volatile remaining-token reminders live in
/// [`BudgetRequestContextHook`] (S3 `ephemeral_tail`) so S2 `request.messages`
/// stays strictly append-only. Usage recording and post-response exhaustion
/// checks run through [`BudgetUsageHook`].
pub struct BudgetMiddleware {
    budget: Arc<RolloutBudget>,
}

impl BudgetMiddleware {
    pub fn new(budget: Arc<RolloutBudget>) -> Self {
        Self { budget }
    }
}

#[async_trait]
impl Middleware for BudgetMiddleware {
    fn name(&self) -> &str {
        "budget"
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        if let Err(error) = self.budget.check_exhausted() {
            return futures::stream::once(async move { ModelEvent::Error(error) }).boxed();
        }
        match next.call(request).await {
            Ok(stream) => stream,
            Err(error) => futures::stream::once(async move { ModelEvent::Error(error) }).boxed(),
        }
    }
}

/// Request-only S3 context contributor that emits a trusted budget reminder
/// when the shared [`RolloutBudget`] crosses a configured remaining-token
/// threshold. Emitting into S3 (`ephemeral_tail`) instead of S2
/// (`request.messages`) prevents `PrefixDiverged` epoch switches and keeps the
/// reminder subject to `S3BudgetGate`.
pub struct BudgetRequestContextHook {
    budget: Arc<RolloutBudget>,
}

impl BudgetRequestContextHook {
    pub fn new(budget: Arc<RolloutBudget>) -> Self {
        Self { budget }
    }

    fn reminder_text(remaining: u64) -> String {
        format!(
            "<rollout_budget> You have {remaining} weighted tokens left in the shared session token budget. </rollout_budget>"
        )
    }
}

#[async_trait]
impl Hook for BudgetRequestContextHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        if self.budget.reminder_at_remaining().is_none() {
            return Ok(Vec::new());
        }
        // The threshold decides whether to remind; the text reports the
        // current remaining amount so it stays accurate after compaction.
        let remaining = self.budget.remaining_tokens().floor() as u64;
        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text(Self::reminder_text(remaining))],
                MessageProvenance {
                    source: BUDGET_REMINDER_SOURCE.to_string(),
                    trust: ContextTrust::Trusted,
                    kind: BUDGET_REMINDER_KIND.to_string(),
                },
            )
            .with_priority(BUDGET_REMINDER_PRIORITY)
            .with_dedupe_key(BUDGET_REMINDER_SOURCE),
        ])
    }
}

/// Post-response hook that charges assistant message usage against the shared
/// [`RolloutBudget`] and halts the run cleanly when exhausted.
pub struct BudgetUsageHook {
    budget: Arc<RolloutBudget>,
}

impl BudgetUsageHook {
    pub fn new(budget: Arc<RolloutBudget>) -> Self {
        Self { budget }
    }
}

#[async_trait]
impl Hook for BudgetUsageHook {
    async fn after_provider_response(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        if let Some(usage) = &message.usage {
            self.budget.record_usage(usage);
        }
        self.budget.check_exhausted()
    }
}
