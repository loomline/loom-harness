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

#[tokio::test]
async fn scoped_job_service_namespaces_job_ids_by_extension_within_same_session() {
    let service = ScopedJobService::new();
    let scope = AbiExecutionScope::root("sess-shared");

    let id_a = service
        .submit_model_job(
            &scope,
            "ext-a",
            1,
            json!({ "job_id": "shared-id", "owner": "a" }),
        )
        .await
        .expect("ext-a should register shared-id");
    let id_b = service
        .submit_model_job(
            &scope,
            "ext-b",
            1,
            json!({ "job_id": "shared-id", "owner": "b" }),
        )
        .await
        .expect("ext-b must not collide with ext-a's job_id");
    assert_eq!(id_a, "shared-id");
    assert_eq!(id_b, "shared-id");

    let rec_a = service
        .get_record_for("sess-shared", "ext-a", "shared-id")
        .unwrap();
    let rec_b = service
        .get_record_for("sess-shared", "ext-b", "shared-id")
        .unwrap();
    assert_eq!(rec_a.request["owner"], json!("a"));
    assert_eq!(rec_b.request["owner"], json!("b"));

    // Cancelling ext-b's job must leave ext-a's job active.
    service
        .cancel_job(&scope, "ext-b", "shared-id")
        .await
        .unwrap();
    assert!(
        service
            .get_record_for("sess-shared", "ext-a", "shared-id")
            .unwrap()
            .status
            .is_active()
    );
    assert!(
        !service
            .get_record_for("sess-shared", "ext-b", "shared-id")
            .unwrap()
            .status
            .is_active()
    );
}

#[tokio::test]
async fn cancel_job_with_failing_on_cancelled_stays_cancelled_and_idle() {
    struct FailingCancelExecutor;

    #[async_trait]
    impl JobExecutor for FailingCancelExecutor {
        async fn run(
            &self,
            _record: JobRecord,
            cancel: CancellationToken,
        ) -> Result<Value, String> {
            cancel.cancelled().await;
            Err("cancelled".to_string())
        }

        fn on_cancelled(&self, _record: &JobRecord) -> Result<(), loom_ext::abi::ServiceError> {
            Err(loom_ext::abi::ServiceError::Internal(
                "simulated persistence failure".to_string(),
            ))
        }
    }

    let service = Arc::new(ScopedJobService::new());
    service.set_executor(Arc::new(FailingCancelExecutor));
    let admission = Arc::new(loom_ext_host::DefaultInputAdmissionService::new());
    admission.set_job_service(Arc::clone(&service));

    let scope = AbiExecutionScope::root("sess-cancel-fail");
    let job_id = service
        .submit_model_job(&scope, "ext-a", 1, json!({ "prompt": "wait" }))
        .await
        .expect("submit succeeds");
    assert_eq!(service.active_job_count(&scope.session_id), 1);

    let err = service
        .cancel_job(&scope, "ext-a", &job_id)
        .await
        .expect_err("persistence error should still be reported");
    assert!(err.to_string().contains("simulated persistence failure"));

    let record = service
        .get_record_for(&scope.session_id, "ext-a", &job_id)
        .expect("job record present");
    assert!(
        !record.status.is_active(),
        "cancelled job must not revert to active status: {:?}",
        record.status
    );
    assert_eq!(service.active_job_count(&scope.session_id), 0);
    assert!(
        admission
            .wait_for_idle(&scope.session_id, Duration::from_secs(1))
            .await,
        "session must become idle immediately when cancel_job fails in on_cancelled"
    );
}
