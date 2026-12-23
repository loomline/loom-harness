#[path = "../extension_ecosystem_common/mod.rs"]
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

mod recovery;
mod submit_and_status;
