//! Active-turn interruption guard and detached task spawner.

use loom_core::{AgentEndReason, CancellationToken};

use super::ExtensionRuntime;

/// RAII guard that clears active-turn state and records interruption on cancel.
pub(crate) struct TurnActiveGuard {
    runtime: ExtensionRuntime,
    cancel: CancellationToken,
    interrupted: bool,
    finished: bool,
}

impl TurnActiveGuard {
    pub(super) fn new(runtime: ExtensionRuntime, cancel: CancellationToken) -> Self {
        Self {
            runtime,
            cancel,
            interrupted: false,
            finished: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_interrupted(&mut self) {
        self.interrupted = true;
    }

    pub(crate) fn end_reason(&mut self, reason: Option<&AgentEndReason>) {
        if matches!(reason, Some(AgentEndReason::Cancelled)) || self.cancel.is_cancelled() {
            self.interrupted = true;
        }
    }

    pub(crate) fn finish(mut self) {
        self.finished = true;
        let interrupted = self.interrupted || self.cancel.is_cancelled();
        self.runtime.finish_turn(interrupted);
    }
}

impl Drop for TurnActiveGuard {
    fn drop(&mut self) {
        if !self.finished {
            let interrupted = self.interrupted || self.cancel.is_cancelled();
            self.runtime.finish_turn(interrupted);
        }
    }
}

/// Job task execution entry point used by the job module.
pub(crate) fn spawn_detached<F>(future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(future);
        return;
    }
    std::thread::spawn(move || {
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
        {
            runtime.block_on(future);
        }
    });
}
