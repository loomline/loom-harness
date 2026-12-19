use std::sync::{Arc, Mutex};

use loom_core::{ContentBlock, ErrorKind, LoomError, Message, Role};
use loom_ext::*;
use serde_json::json;

mod support;
use support::*;

fn context_with(
    id: &str,
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
) -> ExtensionContext {
    let manifest = manifest_with_requires(id, requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::new()).unwrap();
    ExtensionContext::new(ExtensionId::new(id), generation, grant, clock)
}

fn job_info(job_id: &str) -> JobInfo {
    JobInfo {
        job_id: job_id.to_string(),
        extension_id: "ext".to_string(),
        generation: Generation::new(1),
        session_id: "s1".to_string(),
        branch: Some("main".to_string()),
        purpose: "goal.verifier".to_string(),
        idempotency_key: Some("idem".to_string()),
        status: JobStatus::Completed,
        result: Some(Message::new(
            Role::Assistant,
            vec![ContentBlock::text("ok")],
        )),
        error: None,
    }
}

#[test]
fn job_status_and_info_serde() {
    assert_eq!(serde_json::to_value(JobStatus::Started).unwrap(), "started");
    assert_eq!(
        serde_json::to_value(JobStatus::Completed).unwrap(),
        "completed"
    );
    assert_eq!(serde_json::to_value(JobStatus::Failed).unwrap(), "failed");
    assert_eq!(
        serde_json::to_value(JobStatus::Cancelled).unwrap(),
        "cancelled"
    );

    let info = job_info("job-1");
    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(value["job_id"], "job-1");
    assert_eq!(value["extension_id"], "ext");
    assert_eq!(value["generation"], 1);
    assert_eq!(value["session_id"], "s1");
    assert_eq!(value["branch"], "main");
    assert_eq!(value["purpose"], "goal.verifier");
    assert_eq!(value["idempotency_key"], "idem");
    assert_eq!(value["status"], "completed");
    let decoded: JobInfo = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, info);

    let minimal: JobInfo = serde_json::from_value(json!({
        "job_id": "job-2",
        "extension_id": "ext",
        "generation": 2,
        "session_id": "s2",
        "purpose": "verify",
        "status": "failed"
    }))
    .unwrap();
    assert_eq!(minimal.branch, None);
    assert_eq!(minimal.idempotency_key, None);
    assert_eq!(minimal.result, None);
    assert_eq!(minimal.error, None);
    assert_eq!(minimal.status, JobStatus::Failed);
    let value = serde_json::to_value(&minimal).unwrap();
    assert!(value.get("branch").is_none());
    assert!(value.get("idempotency_key").is_none());
    assert!(value.get("result").is_none());
    assert!(value.get("error").is_none());

    let mut with_error = minimal;
    with_error.status = JobStatus::Failed;
    with_error.error = Some(LoomError::new(ErrorKind::Internal, "boom"));
    let roundtrip: JobInfo =
        serde_json::from_value(serde_json::to_value(&with_error).unwrap()).unwrap();
    assert_eq!(roundtrip.error.unwrap().message, "boom");
}

#[test]
fn model_complete_request_idempotency_key_serde() {
    let request = ModelCompleteRequest {
        purpose: "verify".to_string(),
        system: None,
        messages: Vec::new(),
        max_tokens: None,
        idempotency_key: Some("key-1".to_string()),
    };
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["idempotency_key"], "key-1");
    let decoded: ModelCompleteRequest = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, request);

    let without_key: ModelCompleteRequest = serde_json::from_value(json!({
        "purpose": "verify",
        "messages": []
    }))
    .unwrap();
    assert_eq!(without_key.idempotency_key, None);
    let serialized = serde_json::to_value(&without_key).unwrap();
    assert!(serialized.get("idempotency_key").is_none());
}

struct DefaultJobSink;

impl ModelJobSink for DefaultJobSink {
    fn submit_model_complete(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        Ok("default".to_string())
    }

    fn cancel_job(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _job_id: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[test]
fn model_job_sink_queries_default_to_empty() {
    let sink = DefaultJobSink;
    assert_eq!(
        sink.job_status("ext", Generation::new(1), "job-1").unwrap(),
        None
    );
    assert!(
        sink.list_jobs("ext", Generation::new(1))
            .unwrap()
            .is_empty()
    );
}

struct QueryableJobSink {
    submitted: Mutex<Vec<(String, Generation, ModelCompleteRequest)>>,
    infos: Mutex<Vec<JobInfo>>,
    calls: Mutex<Vec<String>>,
}

impl QueryableJobSink {
    fn new(infos: Vec<JobInfo>) -> Arc<Self> {
        Arc::new(Self {
            submitted: Mutex::new(Vec::new()),
            infos: Mutex::new(infos),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl ModelJobSink for QueryableJobSink {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        self.submitted
            .lock()
            .unwrap()
            .push((extension_id.to_string(), generation, request));
        Ok("job-new".to_string())
    }

    fn cancel_job(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _job_id: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn job_status(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<Option<JobInfo>, LoomError> {
        self.calls.lock().unwrap().push(format!(
            "status:{extension_id}:g{}:{job_id}",
            generation.get()
        ));
        Ok(self
            .infos
            .lock()
            .unwrap()
            .iter()
            .find(|info| info.job_id == job_id)
            .cloned())
    }

    fn list_jobs(
        &self,
        extension_id: &str,
        generation: Generation,
    ) -> Result<Vec<JobInfo>, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("list:{extension_id}:g{}", generation.get()));
        Ok(self.infos.lock().unwrap().clone())
    }
}

#[test]
fn context_job_status_and_list_jobs_gate_validate_and_forward() {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let info = job_info("job-1");
    let sink = QueryableJobSink::new(vec![info.clone()]);

    let denied = context_with("ext", Generation::new(1), clock.clone(), &[])
        .with_model_job_sink(sink.clone());
    assert_eq!(
        denied.job_status("job-1").unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(denied.list_jobs().unwrap_err().kind, ErrorKind::Permission);

    let no_sink = context_with("ext", Generation::new(1), clock.clone(), &[MODEL_CALL]);
    for error in [
        no_sink.job_status("job-1").unwrap_err(),
        no_sink.list_jobs().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("no model job sink"),
            "{}",
            error.message
        );
    }

    let allowed = context_with("ext", Generation::new(1), clock.clone(), &[MODEL_CALL])
        .with_model_job_sink(sink.clone());
    assert_eq!(allowed.job_status("job-1").unwrap(), Some(info.clone()));
    assert_eq!(allowed.job_status("job-missing").unwrap(), None);
    assert_eq!(
        allowed.job_status("").unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    assert_eq!(allowed.list_jobs().unwrap(), vec![info]);
    assert_eq!(
        sink.calls.lock().unwrap().as_slice(),
        [
            "status:ext:g1:job-1",
            "status:ext:g1:job-missing",
            "list:ext:g1",
        ]
    );

    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let stale = context_with("ext", Generation::new(1), clock.clone(), &[MODEL_CALL])
        .with_model_job_sink(sink.clone());
    let _next = clock.begin_generation();
    for error in [
        stale.job_status("job-1").unwrap_err(),
        stale.list_jobs().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
}

#[test]
fn context_model_complete_forwards_idempotency_key() {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let sink = QueryableJobSink::new(Vec::new());
    let context = context_with("goal", Generation::new(1), clock, &[MODEL_CALL])
        .with_model_job_sink(sink.clone());
    let request = ModelCompleteRequest {
        purpose: "goal.verifier".to_string(),
        system: None,
        messages: Vec::new(),
        max_tokens: None,
        idempotency_key: Some("verify-1".to_string()),
    };
    assert_eq!(context.model_complete(request.clone()).unwrap(), "job-new");
    let submitted = sink.submitted.lock().unwrap();
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].0, "goal");
    assert_eq!(submitted[0].1, Generation::new(1));
    assert_eq!(submitted[0].2.idempotency_key.as_deref(), Some("verify-1"));
    assert_eq!(submitted[0].2, request);
}

#[test]
fn host_attaches_model_job_sink_for_job_queries() {
    let info = job_info("job-9");
    let sink = QueryableJobSink::new(vec![info.clone()]);
    let host = ExtensionHost::default().with_model_job_sink(sink.clone());
    let mut builder = host.begin_generation();
    {
        let api = builder
            .begin_extension("ext", manifest_with_requires("ext", &[MODEL_CALL]))
            .unwrap();
        assert_eq!(
            api.context().job_status("job-9").unwrap(),
            Some(info.clone())
        );
        assert_eq!(api.context().list_jobs().unwrap(), vec![info]);
    }
    let _snapshot = builder.finish();
}
