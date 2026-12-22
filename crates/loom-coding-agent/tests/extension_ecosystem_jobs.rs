mod extension_ecosystem_common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use extension_ecosystem_common::{
    WAIT, assistant_text, empty_provider, make_workspace, run, session_with_provider, test_config,
    write_script,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream,
};
use loom_ext_host::JobStatus;
use loom_session::EntryKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobInfo {
    job_id: String,
    extension_id: String,
    generation: u64,
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<String>,
    status: JobStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<LoomError>,
}

const JOBS_EXT_SCRIPT: &str = r##"
local function split(s, sep)
  local out = {}
  if s == "" then return out end
  local start = 1
  while true do
    local i = string.find(s, sep, start, true)
    if not i then
      out[#out + 1] = string.sub(s, start)
      break
    end
    out[#out + 1] = string.sub(s, start, i - 1)
    start = i + 1
  end
  return out
end

local function build_spec(args)
  local parts = split(args, "|")
  local purpose = parts[1] or "work"
  local text = parts[5]
  if text == nil or text == "" then text = "JOB_PENDING " .. purpose end
  local req = {
    purpose = purpose,
    messages = {
      { role = "user", content = { { type = "text", text = text } } },
    },
  }
  if parts[2] and parts[2] ~= "" then req.idempotency_key = parts[2] end
  if parts[3] and parts[3] ~= "" then req.kind = parts[3] end
  if parts[4] and parts[4] ~= "" then req.type = parts[4] end
  return req
end

local function fmt(job)
  if not job then return "nil" end
  return table.concat({
    tostring(job.job_id),
    tostring(job.extension_id),
    tostring(job.generation),
    tostring(job.session_id),
    tostring(job.branch or ""),
    tostring(job.purpose),
    tostring(job.idempotency_key or ""),
    tostring(job.status),
    job.result and "result" or "no_result",
    job.error and tostring(job.error.kind) or "no_error",
  }, "|")
end

loom.register_command{
  name = "job_submit",
  description = "Submit an extension job",
  execute = function(args, ctx)
    local ok, value = pcall(function() return loom.jobs.submit(build_spec(args)) end)
    return ok and value or ("ERR:" .. tostring(value))
  end,
}
loom.register_command{
  name = "job_status",
  description = "Read job status",
  execute = function(args, ctx)
    return fmt(loom.jobs.status(args))
  end,
}
loom.register_command{
  name = "job_list",
  description = "List extension jobs",
  execute = function(args, ctx)
    local jobs = loom.jobs.list()
    local out = {}
    for _, job in ipairs(jobs) do out[#out + 1] = fmt(job) end
    return tostring(#jobs) .. "#" .. table.concat(out, ";")
  end,
}
loom.register_command{
  name = "job_cancel",
  description = "Cancel extension job",
  execute = function(args, ctx)
    return tostring(loom.jobs.cancel(args))
  end,
}
loom.register_command{
  name = "ctx_status",
  description = "Read job status through ctx",
  execute = function(args, ctx)
    return fmt(ctx.job_status(args))
  end,
}
loom.register_command{
  name = "ctx_list",
  description = "List jobs through ctx",
  execute = function(args, ctx)
    local jobs = ctx.list_jobs()
    local out = {}
    for _, job in ipairs(jobs) do
      out[#out + 1] = tostring(job.job_id) .. ":" .. tostring(job.status)
    end
    return tostring(#jobs) .. "|" .. table.concat(out, ";")
  end,
}
"##;

const JOBS_OTHER_SCRIPT: &str = r##"
loom.register_command{
  name = "other_submit",
  description = "Submit an extension job from another extension",
  execute = function(args, ctx)
    local ok, value = pcall(function()
      return loom.jobs.submit{
        purpose = "other",
        messages = {
          { role = "user", content = { { type = "text", text = "JOB_PENDING other" } } },
        },
      }
    end)
    return ok and value or ("ERR:" .. tostring(value))
  end,
}
loom.register_command{
  name = "other_status",
  description = "Read job status from another extension",
  execute = function(args, ctx)
    local job = loom.jobs.status(args)
    if not job then return "nil" end
    return tostring(job.job_id) .. ":" .. tostring(job.extension_id) .. ":" .. tostring(job.status)
  end,
}
loom.register_command{
  name = "other_list",
  description = "List jobs from another extension",
  execute = function(args, ctx)
    local jobs = loom.jobs.list()
    local out = {}
    for _, job in ipairs(jobs) do
      out[#out + 1] = tostring(job.job_id) .. ":" .. tostring(job.status)
    end
    return tostring(#jobs) .. "|" .. table.concat(out, ";")
  end,
}
loom.register_command{
  name = "other_cancel",
  description = "Cancel job from another extension",
  execute = function(args, ctx)
    return tostring(loom.jobs.cancel(args))
  end,
}
"##;

struct RoutedProvider {
    responses: Mutex<VecDeque<Vec<ModelEvent>>>,
    requests: Mutex<Vec<ModelRequest>>,
    pending: AtomicUsize,
}

impl RoutedProvider {
    fn new(responses: Vec<Vec<ModelEvent>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            pending: AtomicUsize::new(0),
        }
    }

    fn marker_count(&self, marker: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request_has_marker(request, marker))
            .count()
    }

    fn pending_count(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }
}

impl ModelProvider for RoutedProvider {
    fn name(&self) -> &str {
        "routed-test"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let complete = request_has_marker(&request, "JOB_COMPLETE");
        let fail = request_has_marker(&request, "JOB_FAIL");
        let pending = request_has_marker(&request, "JOB_PENDING");
        self.requests.lock().unwrap().push(request);
        if complete {
            return Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant_text("job answer"),
            )]));
        }
        if fail {
            return Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                LoomError::new(ErrorKind::Upstream, "job failed"),
            )]));
        }
        if pending {
            self.pending.fetch_add(1, Ordering::SeqCst);
            return Box::pin(futures::stream::pending());
        }
        let next = self.responses.lock().unwrap().pop_front();
        match next {
            Some(events) => Box::pin(futures::stream::iter(events)),
            None => Box::pin(futures::stream::pending()),
        }
    }
}

fn request_has_marker(request: &ModelRequest, marker: &str) -> bool {
    request
        .messages
        .iter()
        .any(|message| message_has_marker(message, marker))
}

fn message_has_marker(message: &Message, marker: &str) -> bool {
    message.content.iter().any(|block| match block {
        ContentBlock::Text { text } => text.contains(marker),
        _ => false,
    })
}

fn status_fields(output: &str) -> Vec<&str> {
    output.split('|').collect()
}

fn durable_job_records(session: &CodingSession) -> Vec<Value> {
    session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "loom:jobs" => Some(data),
            _ => None,
        })
        .collect()
}

fn durable_job_records_for_id(session: &CodingSession, job_id: &str) -> Vec<Value> {
    durable_job_records(session)
        .into_iter()
        .filter(|record| record["job_id"] == job_id)
        .collect()
}

fn durable_job_records_in_store(
    store: &dyn loom_session::SessionStore,
    session_id: &str,
) -> Vec<Value> {
    store
        .load(session_id)
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "loom:jobs" => Some(data),
            _ => None,
        })
        .collect()
}

fn append_durable_job(
    store: &dyn loom_session::SessionStore,
    session_id: &str,
    info: &JobInfo,
) -> String {
    let mut data = serde_json::to_value(info).unwrap();
    if data["status"] == "pending" {
        data["status"] = json!("started");
    }
    data.as_object_mut()
        .unwrap()
        .insert("record".to_string(), json!("job"));
    store
        .append(
            session_id,
            EntryKind::Custom {
                namespace: Some("loom:jobs".to_string()),
                data,
            },
        )
        .unwrap()
        .id
}

fn job_info(session_id: &str, job_id: &str, branch: Option<String>, status: JobStatus) -> JobInfo {
    JobInfo {
        job_id: job_id.to_string(),
        extension_id: "jobs_ext".to_string(),
        generation: 1,
        session_id: session_id.to_string(),
        branch,
        purpose: "recover".to_string(),
        idempotency_key: Some(format!("{job_id}-key")),
        status,
        result: None,
        error: None,
    }
}

async fn wait_pending(provider: &RoutedProvider, expected: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while provider.pending_count() < expected {
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "expected {expected} pending provider requests, saw {}",
                provider.pending_count()
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(provider.pending_count(), expected);
}

async fn wait_terminal_status(session: &mut CodingSession, job_id: &str) -> String {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let output = session.run_command("job_status", job_id).await.unwrap();
        let fields = status_fields(&output);
        if fields.first().copied() == Some("nil") {
            panic!("job {job_id} was not visible");
        }
        if fields.get(7).copied() != Some("started") {
            return output;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("job {job_id} did not reach a terminal state: {output}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn lua_jobs_submit_status_list_idempotency_and_visibility() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    write_script(&workspace, "jobs_other.lua", JOBS_OTHER_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(Vec::new()));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);
    let session_id = session.session_id().to_string();
    let generation = session.extension_infos().0.to_string();
    let initial_branch = session.load_session().unwrap().leaf.unwrap_or_default();

    assert_eq!(
        session
            .run_command("job_submit", "work| key-1 |")
            .await
            .unwrap(),
        "job-1"
    );
    wait_pending(&provider, 1).await;
    let output = session.run_command("job_status", "job-1").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields.len(), 10, "{output}");
    assert_eq!(fields[0], "job-1");
    assert_eq!(fields[1], "jobs_ext");
    assert_eq!(fields[2], generation);
    assert_eq!(fields[3], session_id);
    assert_eq!(fields[4], initial_branch);
    assert_eq!(fields[5], "work");
    assert_eq!(fields[6], "key-1");
    assert_eq!(fields[7], "started");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "no_error");

    assert_eq!(
        session
            .run_command("job_submit", "work| key-1 |")
            .await
            .unwrap(),
        "job-1"
    );
    assert_eq!(provider.pending_count(), 1);
    assert_eq!(durable_job_records(&session).len(), 1);
    let output = session
        .run_command("job_submit", "work|   |")
        .await
        .unwrap();
    assert!(output.starts_with("ERR:"), "{output}");
    assert!(output.contains("idempotency_key"), "{output}");

    assert_eq!(
        session
            .run_command("job_submit", "alias|k2|model_complete|")
            .await
            .unwrap(),
        "job-2"
    );
    assert_eq!(
        session
            .run_command("job_submit", "typed|k3||model_complete|")
            .await
            .unwrap(),
        "job-3"
    );
    wait_pending(&provider, 3).await;
    let output = session
        .run_command("job_submit", "bad|k4|shell|")
        .await
        .unwrap();
    assert!(output.starts_with("ERR:"), "{output}");
    assert!(output.contains("unsupported job kind"), "{output}");

    let output = session.run_command("ctx_status", "job-2").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[0], "job-2");
    assert_eq!(fields[7], "started");
    assert_eq!(
        session.run_command("ctx_list", "").await.unwrap(),
        "3|job-1:started;job-2:started;job-3:started"
    );

    assert_eq!(
        session.run_command("other_status", "job-1").await.unwrap(),
        "nil"
    );
    assert_eq!(session.run_command("other_list", "").await.unwrap(), "0|");
    assert_eq!(
        session.run_command("other_cancel", "job-1").await.unwrap(),
        "false"
    );
    assert_eq!(
        session.run_command("other_submit", "").await.unwrap(),
        "job-4"
    );
    wait_pending(&provider, 4).await;
    assert_eq!(
        session.run_command("other_list", "").await.unwrap(),
        "1|job-4:started"
    );
    assert_eq!(
        session.run_command("job_cancel", "job-4").await.unwrap(),
        "false",
        "another extension cannot cancel a job it does not own"
    );
    assert_eq!(
        session.run_command("other_cancel", "job-4").await.unwrap(),
        "true"
    );
    assert_eq!(
        session.run_command("other_list", "").await.unwrap(),
        "1|job-4:cancelled"
    );

    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "true"
    );
    let output = session.run_command("job_status", "job-1").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "no_error");
    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "false"
    );
    assert_eq!(
        session
            .run_command("job_submit", "work| key-1 |")
            .await
            .unwrap(),
        "job-1"
    );
    assert_eq!(provider.pending_count(), 4);
    assert_eq!(
        session.run_command("ctx_list", "").await.unwrap(),
        "3|job-1:cancelled;job-2:started;job-3:started"
    );

    let records = durable_job_records(&session);
    for record in &records {
        assert_eq!(record["record"], "job", "{record}");
    }
    let job1: Vec<Value> = records
        .into_iter()
        .filter(|record| record["job_id"] == "job-1")
        .collect();
    assert_eq!(job1.len(), 2, "{job1:?}");
    assert_eq!(job1[0]["status"], "started");
    assert_eq!(job1[0]["extension_id"], "jobs_ext");
    assert_eq!(job1[0]["session_id"], session_id);
    assert_eq!(job1[0]["idempotency_key"], "key-1");
    assert!(job1[0].get("result").is_none());
    assert!(job1[0].get("error").is_none());
    assert_eq!(job1[1]["status"], "cancelled");
    assert!(job1[1].get("result").is_none());
    assert!(job1[1].get("error").is_none());

    assert_eq!(
        session.run_command("job_cancel", "job-2").await.unwrap(),
        "true"
    );
    assert_eq!(
        session.run_command("job_cancel", "job-3").await.unwrap(),
        "true"
    );
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn completed_and_failed_jobs_update_durable_records_once() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(Vec::new()));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);

    assert_eq!(
        session
            .run_command("job_submit", "finish|ck|||JOB_COMPLETE")
            .await
            .unwrap(),
        "job-1"
    );
    let output = wait_terminal_status(&mut session, "job-1").await;
    let fields = status_fields(&output);
    assert_eq!(fields[7], "completed");
    assert_eq!(fields[8], "result");
    assert_eq!(fields[9], "no_error");
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "completed");
    assert_eq!(records[1]["record"], "job");
    assert!(records[1]["result"].is_object(), "{:?}", records[1]);
    assert!(records[1].get("error").is_none());

    assert_eq!(
        session
            .run_command("job_submit", "finish|ck|||JOB_COMPLETE")
            .await
            .unwrap(),
        "job-1"
    );
    assert_eq!(provider.marker_count("JOB_COMPLETE"), 1);
    assert_eq!(durable_job_records_for_id(&session, "job-1").len(), 2);

    assert_eq!(
        session
            .run_command("job_submit", "fail|fk|||JOB_FAIL")
            .await
            .unwrap(),
        "job-2"
    );
    let output = wait_terminal_status(&mut session, "job-2").await;
    let fields = status_fields(&output);
    assert_eq!(fields[7], "failed");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "upstream");
    let records = durable_job_records_for_id(&session, "job-2");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "failed");
    assert!(records[1].get("result").is_none());
    assert_eq!(records[1]["error"]["kind"], "upstream");
    assert_eq!(provider.marker_count("JOB_FAIL"), 1);

    let list = session.run_command("job_list", "").await.unwrap();
    let (count, entries) = list.split_once('#').unwrap();
    assert_eq!(count, "2", "{list}");
    let entries: Vec<&str> = entries.split(';').collect();
    assert!(entries[0].starts_with("job-1|jobs_ext|"), "{list}");
    assert!(entries[0].contains("|completed|result|"), "{list}");
    assert!(entries[1].starts_with("job-2|jobs_ext|"), "{list}");
    assert!(entries[1].contains("|failed|no_result|upstream"), "{list}");
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn resume_cancels_abandoned_jobs_and_hydrates_terminal_history() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let initial = session_with_provider(&workspace, test_config(), empty_provider());
    let session_id = initial.session_id().to_string();
    let store = initial.store();
    drop(initial);
    let branch = store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();

    let orphan = job_info(
        &session_id,
        "job-orphan",
        Some(branch.id.clone()),
        JobStatus::Pending,
    );
    append_durable_job(store.as_ref(), &session_id, &orphan);
    let malformed_entry = store
        .append(
            &session_id,
            EntryKind::Custom {
                namespace: Some("loom:jobs".to_string()),
                data: json!({"record": "job", "job_id": 7, "broken": true}),
            },
        )
        .unwrap();
    let done = JobInfo {
        status: JobStatus::Completed,
        result: Some(Message::assistant_text("done")),
        idempotency_key: None,
        ..job_info(
            &session_id,
            "job-done",
            Some(branch.id.clone()),
            JobStatus::Completed,
        )
    };
    append_durable_job(store.as_ref(), &session_id, &done);
    let cancelled = JobInfo {
        idempotency_key: None,
        ..job_info(
            &session_id,
            "job-cancelled",
            Some(branch.id.clone()),
            JobStatus::Cancelled,
        )
    };
    append_durable_job(store.as_ref(), &session_id, &cancelled);
    let failed = JobInfo {
        status: JobStatus::Failed,
        error: Some(LoomError::new(ErrorKind::Upstream, "boom")),
        idempotency_key: None,
        ..job_info(
            &session_id,
            "job-failed",
            Some(branch.id.clone()),
            JobStatus::Failed,
        )
    };
    append_durable_job(store.as_ref(), &session_id, &failed);
    assert!(
        store
            .load(&session_id)
            .unwrap()
            .entries
            .iter()
            .any(|entry| entry.id == malformed_entry.id),
        "malformed record stays in the session log"
    );
    let mut session = CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        &session_id,
        empty_provider(),
    )
    .unwrap();
    let orphan_records = durable_job_records_for_id(&session, "job-orphan");
    assert_eq!(orphan_records.len(), 2, "{orphan_records:?}");
    assert_eq!(orphan_records[0]["status"], "started");
    assert_eq!(orphan_records[1]["status"], "cancelled");
    // Recovery binds idempotency to the last non-job branch entry so a later
    // submit with the same key after resume still finds this record.
    assert_eq!(orphan_records[1]["branch"], branch.id);
    assert_eq!(orphan_records[1]["reason"], "resumed");
    assert!(orphan_records[1].get("result").is_none());
    assert!(orphan_records[1].get("error").is_none());

    let output = session
        .run_command("job_status", "job-orphan")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[8], "no_result");
    assert_eq!(fields[9], "no_error");
    let output = session.run_command("job_status", "job-done").await.unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "completed");
    assert_eq!(fields[8], "result");
    assert_eq!(fields[9], "no_error");
    let output = session
        .run_command("job_status", "job-failed")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "failed");
    assert_eq!(fields[9], "upstream");
    assert_eq!(
        session.run_command("job_status", "missing").await.unwrap(),
        "nil"
    );
    let list = session.run_command("job_list", "").await.unwrap();
    let (count, entries) = list.split_once('#').unwrap();
    assert_eq!(count, "4", "{list}");
    let ids: Vec<&str> = entries
        .split(';')
        .map(|entry| entry.split('|').next().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["job-cancelled", "job-done", "job-failed", "job-orphan"]
    );

    drop(session);
    let mut resumed = CodingSession::resume_with_provider(
        &workspace,
        test_config(),
        &session_id,
        empty_provider(),
    )
    .unwrap();
    assert_eq!(
        durable_job_records_for_id(&resumed, "job-orphan").len(),
        2,
        "repeated recovery must not append duplicate terminal records"
    );
    let output = resumed
        .run_command("job_status", "job-orphan")
        .await
        .unwrap();
    assert_eq!(status_fields(&output)[7], "cancelled");
    assert!(resumed.take_extension_errors().is_empty());
}

#[tokio::test]
async fn fork_cancels_pending_jobs_and_recovers_inherited_started_records() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(vec![
        assistant_text("first answer"),
        assistant_text("fork summary"),
    ]));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);
    assert_eq!(
        run(&mut session, "hello").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session.load_session().unwrap();
    let first_user =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::User)[0].clone();
    let first_assistant =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::Assistant)[0]
            .clone();

    assert_eq!(
        session
            .run_command("job_submit", "pending|pk|||JOB_PENDING")
            .await
            .unwrap(),
        "job-1"
    );
    wait_pending(&provider, 1).await;
    let parent_leaf = session.load_session().unwrap().leaf.unwrap();
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["branch"], first_assistant);

    let summary = session.fork(&first_user).await.unwrap();
    assert_eq!(summary.as_deref(), Some("fork summary"));
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["branch"], first_assistant);
    assert_eq!(
        session.run_command("job_status", "job-1").await.unwrap(),
        "nil",
        "jobs from branches outside the active path are hidden"
    );
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");
    assert_eq!(provider.pending_count(), 1);

    assert_eq!(
        session.switch_leaf(&parent_leaf, false).await.unwrap(),
        None
    );
    let output = session.run_command("job_status", "job-1").await.unwrap();
    assert_eq!(status_fields(&output)[7], "cancelled");
    assert_eq!(
        durable_job_records_for_id(&session, "job-1").len(),
        2,
        "recovery must not duplicate an existing terminal record"
    );

    let (_dir2, workspace2) = make_workspace();
    write_script(&workspace2, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider2 = Arc::new(RoutedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("branch summary"),
    ]));
    let provider2_dyn: Arc<dyn ModelProvider> = provider2.clone();
    let mut session2 = session_with_provider(&workspace2, test_config(), provider2_dyn);
    assert_eq!(
        run(&mut session2, "first").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session2.load_session().unwrap();
    let assistant_one =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::Assistant)[0]
            .clone();
    let store = session2.store();
    let session2_id = session2.session_id().to_string();
    let inherited = job_info(
        &session2_id,
        "job-inherited",
        Some(assistant_one),
        JobStatus::Pending,
    );
    append_durable_job(store.as_ref(), &session2_id, &inherited);
    assert_eq!(
        run(&mut session2, "second").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session2.load_session().unwrap();
    let second_user =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::User)[1].clone();

    let summary = session2.fork(&second_user).await.unwrap();
    assert_eq!(summary.as_deref(), Some("branch summary"));
    let fork_entries = session2.load_session().unwrap();
    let fork_leaf = fork_entries.leaf.clone().unwrap();
    let branch_summary_id = fork_entries
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::BranchSummary { summary, .. } if summary == "branch summary" => {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .unwrap();
    let records = durable_job_records_for_id(&session2, "job-inherited");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["branch"], branch_summary_id);
    assert_eq!(records[1]["reason"], "resumed");
    assert_ne!(fork_leaf, branch_summary_id);
    let output = session2
        .run_command("job_status", "job-inherited")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[4], branch_summary_id);
    let list = session2.run_command("job_list", "").await.unwrap();
    assert!(list.starts_with("1#"), "{list}");
    assert!(list.contains("job-inherited|jobs_ext|"), "{list}");
    assert!(list.contains("|cancelled|"), "{list}");
    assert_eq!(provider2.pending_count(), 0);
    assert!(session2.take_extension_errors().is_empty());
}

#[tokio::test]
async fn switch_leaf_recovery_and_cancel_cleanup_write_bound_session() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "jobs_ext.lua", JOBS_EXT_SCRIPT);
    let provider = Arc::new(RoutedProvider::new(vec![assistant_text("one")]));
    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let mut session = session_with_provider(&workspace, test_config(), provider_dyn);
    assert_eq!(
        run(&mut session, "hello").await,
        loom_core::AgentEndReason::Completed
    );
    let loaded = session.load_session().unwrap();
    let first_user =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::User)[0].clone();
    let assistant_one =
        extension_ecosystem_common::message_entry_ids(&loaded, loom_core::Role::Assistant)[0]
            .clone();
    let session_id = session.session_id().to_string();
    let store = session.store();
    let inherited = job_info(
        &session_id,
        "job-switch",
        Some(assistant_one.clone()),
        JobStatus::Pending,
    );
    let started_entry = append_durable_job(store.as_ref(), &session_id, &inherited);
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("extra"),
            },
        )
        .unwrap();

    assert_eq!(
        session.switch_leaf(&started_entry, false).await.unwrap(),
        None
    );
    let records = durable_job_records_for_id(&session, "job-switch");
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["status"], "cancelled");
    // The leaf is a job record; recovery binds to the branch head before it.
    assert_eq!(records[1]["branch"], assistant_one);
    assert_eq!(records[1]["reason"], "resumed");
    let output = session
        .run_command("job_status", "job-switch")
        .await
        .unwrap();
    let fields = status_fields(&output);
    assert_eq!(fields[7], "cancelled");
    assert_eq!(fields[4], assistant_one);

    assert_eq!(
        session.switch_leaf(&started_entry, false).await.unwrap(),
        None
    );
    assert_eq!(
        durable_job_records_for_id(&session, "job-switch").len(),
        2,
        "repeated switch recovery must not append duplicate terminal records"
    );
    assert_eq!(session.switch_leaf(&first_user, false).await.unwrap(), None);
    assert_eq!(
        session
            .run_command("job_status", "job-switch")
            .await
            .unwrap(),
        "nil"
    );
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");

    assert_eq!(
        session
            .run_command("job_submit", "cancel|key-c|||JOB_PENDING")
            .await
            .unwrap(),
        "job-1"
    );
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 1);
    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "true"
    );
    let records = durable_job_records_for_id(&session, "job-1");
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(
        session.run_command("job_cancel", "job-1").await.unwrap(),
        "false"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(durable_job_records_for_id(&session, "job-1").len(), 2);

    assert_eq!(
        session
            .run_command("job_submit", "bound|key-b|||JOB_PENDING")
            .await
            .unwrap(),
        "job-2"
    );
    let old_id = session.session_id().to_string();
    let other_id = session.store().create().unwrap().id;
    session.switch_session(&other_id).unwrap();
    let old_records = durable_job_records_in_store(store.as_ref(), &old_id);
    let job2: Vec<Value> = old_records
        .into_iter()
        .filter(|record| record["job_id"] == "job-2")
        .collect();
    assert_eq!(job2.len(), 2, "{job2:?}");
    assert_eq!(job2[1]["status"], "cancelled");
    assert_eq!(job2[1]["session_id"], old_id);
    assert!(
        durable_job_records_in_store(store.as_ref(), &other_id).is_empty(),
        "cancel_all must write terminal records to the bound session"
    );
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");
    assert_eq!(
        session.run_command("job_status", "job-2").await.unwrap(),
        "nil"
    );

    session.switch_session(&old_id).unwrap();
    let list = session.run_command("job_list", "").await.unwrap();
    assert!(list.starts_with("2#"), "{list}");
    let output = session.run_command("job_status", "job-2").await.unwrap();
    assert_eq!(status_fields(&output)[7], "cancelled");

    let _new_id = session.new_session().unwrap();
    assert_eq!(session.run_command("job_list", "").await.unwrap(), "0#");
    assert!(session.take_extension_errors().is_empty());
}
