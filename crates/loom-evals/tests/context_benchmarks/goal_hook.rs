use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, RequestContext,
};

pub(crate) struct GoalS3Hook {
    objective: &'static str,
    step_counter: AtomicUsize,
}

impl GoalS3Hook {
    pub(crate) fn new(objective: &'static str) -> Self {
        Self {
            objective,
            step_counter: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Hook for GoalS3Hook {
    async fn request_context(
        &self,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let step = self.step_counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text(format!(
                    "Objective: {}\nNext step: execute step {step}",
                    self.objective
                ))],
                MessageProvenance {
                    source: "ext:goal".to_string(),
                    trust: ContextTrust::Trusted,
                    kind: "goal".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_GOAL)
            .with_dedupe_key("goal:active"),
        ])
    }
}
