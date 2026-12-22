use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::middleware::ModelCallNext;
use loom_core::{LoomError, Message, Middleware, ModelEvent, ModelRequest, ModelStream};
use loom_subagent::RolloutBudget;

/// Request-only reminder injection and rollout budget enforcement. Reminders
/// are recomputed from remaining tokens on each request and never persisted.
/// Usage is charged in `after_assistant_message` so the final assistant message
/// and its `EntryKind::Usage` entry are persisted before exhaustion halts the
/// run (skipping any tool calls on that final message).
pub struct BudgetMiddleware {
    budget: Arc<RolloutBudget>,
}

impl BudgetMiddleware {
    pub fn new(budget: Arc<RolloutBudget>) -> Self {
        Self { budget }
    }

    fn reminder_message(threshold: u64) -> Message {
        Message::user(format!(
            "<rollout_budget> You have {threshold} weighted tokens left in the shared session token budget. </rollout_budget>"
        ))
    }
}

#[async_trait]
impl Middleware for BudgetMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        if let Err(error) = self.budget.check_exhausted() {
            return futures::stream::once(async move { ModelEvent::Error(error) }).boxed();
        }
        if self.budget.reminder_at_remaining().is_some() {
            // The threshold decides whether to remind; the message reports the
            // current remaining amount so it stays accurate after compaction.
            let remaining = self.budget.remaining_tokens().floor() as u64;
            request.messages.push(Self::reminder_message(remaining));
        }
        next(request).await
    }

    async fn after_assistant_message(&self, message: &Message) -> Result<(), LoomError> {
        if let Some(usage) = &message.usage {
            self.budget.record_usage(usage);
        }
        self.budget.check_exhausted()
    }
}
