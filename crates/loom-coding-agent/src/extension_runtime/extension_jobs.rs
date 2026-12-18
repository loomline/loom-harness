//! Auxiliary tool-less model completion jobs owned by the extension runtime.

use std::sync::Arc;

use futures::StreamExt;
use loom_core::ModelEvent;
use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, ModelParams, ModelProvider, ModelRequest,
};
use loom_ext::{ExtensionEvent, Generation, ModelCompleteRequest, ModelJobStatus};
use loom_subagent::RolloutBudget;

use super::{ExtensionRuntime, lock};

/// Model selection and provider context copied into each job at submission.
#[derive(Clone)]
pub(crate) struct ModelRuntimeContext {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub params: ModelParams,
    pub max_output_tokens: Option<u32>,
    pub budget: Option<Arc<RolloutBudget>>,
}

pub(super) struct JobEntry {
    pub extension_id: String,
    pub generation: Generation,
    pub cancel: CancellationToken,
}

enum JobOutcome {
    Completed(Message),
    Failed(LoomError),
    Cancelled,
}

pub(super) fn submit(
    runtime: &ExtensionRuntime,
    extension_id: &str,
    generation: Generation,
    request: ModelCompleteRequest,
) -> Result<String, LoomError> {
    runtime.validate_loaded_for_job(extension_id, generation)?;
    if request.purpose.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "model completion purpose must not be empty",
        ));
    }
    if request.messages.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "model completion messages must not be empty",
        ));
    }
    if let Some(max_tokens) = request.max_tokens {
        if max_tokens == 0 {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "model completion max_tokens must be greater than zero",
            ));
        }
        if let Some(limit) = runtime
            .model_context()
            .and_then(|ctx| ctx.max_output_tokens)
            && max_tokens > limit
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "model completion max_tokens {max_tokens} exceeds effective max_output_tokens {limit}"
                ),
            ));
        }
    }
    let context = runtime.model_context().ok_or_else(|| {
        LoomError::new(
            ErrorKind::Config,
            "no model context is configured for extension model jobs",
        )
    })?;
    let job_id = format!(
        "job-{}",
        runtime
            .inner
            .next_job_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    );
    let cancel = CancellationToken::new();
    lock(&runtime.inner.jobs).insert(
        job_id.clone(),
        JobEntry {
            extension_id: extension_id.to_string(),
            generation,
            cancel: cancel.clone(),
        },
    );
    let timeout = runtime.inner.settings.model_job_timeout();
    let runtime_clone = runtime.clone();
    let extension_owned = extension_id.to_string();
    let job_owned = job_id.clone();
    let purpose = request.purpose.clone();
    runtime.spawn(async move {
        let mut params = context.params.clone();
        if let Some(max_tokens) = request.max_tokens {
            params.max_tokens = Some(max_tokens);
        }
        let model_request = ModelRequest {
            model: context.model.clone(),
            system: request.system.clone(),
            messages: request.messages.clone(),
            tools: Vec::new(),
            params,
            cancel: cancel.clone(),
        };
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => JobOutcome::Cancelled,
            result = tokio::time::timeout(timeout, collect_completion(context.provider.clone(), model_request)) => {
                match result {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        cancel.cancel();
                        JobOutcome::Failed(LoomError::new(
                            ErrorKind::Timeout,
                            format!("model job timed out after {}ms", timeout.as_millis()),
                        ))
                    }
                }
            }
        };
        let (status, result, error) = match outcome {
            JobOutcome::Completed(message) => {
                if let Some(usage) = message.usage.as_ref() {
                    let session_id = runtime_clone.session_id();
                    let _ = loom_session::record_usage(
                        runtime_clone.store_handle().as_ref(),
                        &session_id,
                        usage,
                        Some(&context.model),
                    );
                    if let Some(budget) = context.budget.as_ref() {
                        budget.record_usage(usage);
                    }
                }
                (ModelJobStatus::Completed, Some(message), None)
            }
            JobOutcome::Failed(error) => (ModelJobStatus::Failed, None, Some(error)),
            JobOutcome::Cancelled => (ModelJobStatus::Cancelled, None, None),
        };
        lock(&runtime_clone.inner.jobs).remove(&job_owned);
        runtime_clone.emit(ExtensionEvent::ModelComplete {
            job_id: job_owned,
            purpose,
            status,
            result,
            error,
        });
        let _ = extension_owned;
    });
    Ok(job_id)
}

async fn collect_completion(provider: Arc<dyn ModelProvider>, request: ModelRequest) -> JobOutcome {
    let mut stream = provider.stream(request);
    while let Some(event) = stream.next().await {
        match event {
            ModelEvent::Message(message) => return JobOutcome::Completed(message),
            ModelEvent::Error(error) => return JobOutcome::Failed(error),
            _ => {}
        }
    }
    JobOutcome::Failed(LoomError::new(
        ErrorKind::Upstream,
        "model job stream ended without a terminal message",
    ))
}

pub(super) fn cancel(
    runtime: &ExtensionRuntime,
    extension_id: &str,
    generation: Generation,
    job_id: &str,
) -> Result<bool, LoomError> {
    runtime.validate_loaded_for_job(extension_id, generation)?;
    let removed = {
        let mut jobs = lock(&runtime.inner.jobs);
        match jobs.get(job_id) {
            Some(entry) if entry.extension_id == extension_id && entry.generation == generation => {
                jobs.remove(job_id)
            }
            _ => None,
        }
    };
    if let Some(entry) = removed {
        entry.cancel.cancel();
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(super) fn cancel_all(runtime: &ExtensionRuntime) {
    let entries: Vec<JobEntry> = {
        let mut jobs = lock(&runtime.inner.jobs);
        jobs.drain().map(|(_, entry)| entry).collect()
    };
    for entry in entries {
        entry.cancel.cancel();
    }
}
