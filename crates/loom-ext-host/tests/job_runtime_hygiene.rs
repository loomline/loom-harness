use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::CancellationToken;
use loom_ext::abi::{AbiExecutionScope, JobService};
use loom_ext_host::services::jobs::{JobExecutor, JobRecord, ScopedJobService};
use serde_json::{Value, json};

struct CountingExecutor {
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl JobExecutor for CountingExecutor {
    async fn run(&self, record: JobRecord, _cancel: CancellationToken) -> Result<Value, String> {
        self.runs.fetch_add(1, Ordering::AcqRel);
        Ok(json!({ "job_id": record.job_id }))
    }
}

#[tokio::test]
async fn scoped_job_service_reuses_single_fallback_worker_and_drops_cleanly_in_async_context() {
    let service = Arc::new(ScopedJobService::new());
    let runs = Arc::new(AtomicUsize::new(0));
    service.set_executor(Arc::new(CountingExecutor {
        runs: Arc::clone(&runs),
    }));
    let scope = AbiExecutionScope::root("sess-jobs");

    for _ in 0..5 {
        service
            .submit_model_job(&scope, "ext-a", 1, json!({ "prompt": "hi" }))
            .await
            .expect("job submission without runtime_handle should succeed");
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while runs.load(Ordering::Acquire) < 5 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(runs.load(Ordering::Acquire), 5);

    // Dropping the last Arc inside a Tokio runtime must not panic.
    drop(service);
}
