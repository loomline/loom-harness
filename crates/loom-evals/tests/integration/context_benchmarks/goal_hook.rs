use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, MessageProvenance, RequestContext,
};

pub(crate) struct GoalS3Hook {
    objective: &'static str,
    blocker: Option<&'static str>,
    step_counter: AtomicUsize,
}

impl GoalS3Hook {
    pub(crate) fn new(objective: &'static str) -> Self {
        Self {
            objective,
            blocker: None,
            step_counter: AtomicUsize::new(0),
        }
    }

    pub(crate) fn with_blocker(mut self, blocker: &'static str) -> Self {
        self.blocker = Some(blocker);
        self
    }
}

#[async_trait]
impl Hook for GoalS3Hook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let step = self.step_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let mut items = vec![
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
        ];
        if let Some(blocker) = self.blocker {
            items.push(
                ContextItem::new(
                    vec![ContentBlock::text(format!("Blocker: {blocker}"))],
                    MessageProvenance {
                        source: "ext:goal".to_string(),
                        trust: ContextTrust::Trusted,
                        kind: "blocker".to_string(),
                    },
                )
                .with_priority(ContextItem::PRIORITY_GOAL)
                .with_dedupe_key("goal:blocker"),
            );
        }
        Ok(items)
    }
}
