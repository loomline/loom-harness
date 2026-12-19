use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::{CancellationToken, ContentBlock, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::{Generation, JobInfo, JobStatus, ModelCompleteRequest, ModelJobSink};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::json;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn write_package(workspace: &Path, name: &str, manifest: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("manifest.toml"), manifest).unwrap();
    std::fs::write(dir.join("main.lua"), source).unwrap();
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

async fn run_named_tool(set: &ExtensionSet, name: &str, args: serde_json::Value) -> String {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(args, tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

fn sample_job(id: &str) -> JobInfo {
    JobInfo {
        job_id: id.to_string(),
        extension_id: "ext".to_string(),
        generation: Generation::new(1),
        session_id: "sess-1".to_string(),
        branch: None,
        purpose: "summary".to_string(),
        idempotency_key: Some("key-1".to_string()),
        status: JobStatus::Started,
        result: None,
        error: None,
    }
}

#[derive(Default)]
struct RecordingJobSink {
    requests: Mutex<Vec<(String, Generation, ModelCompleteRequest)>>,
    cancelled: Mutex<Vec<(String, Generation, String)>>,
    status_calls: Mutex<Vec<(String, Generation, String)>>,
    list_calls: Mutex<Vec<(String, Generation)>>,
    jobs: Mutex<BTreeMap<String, JobInfo>>,
}

impl ModelJobSink for RecordingJobSink {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push((extension_id.to_string(), generation, request));
        Ok(format!("job-{}", requests.len()))
    }

    fn cancel_job(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<bool, LoomError> {
        self.cancelled.lock().unwrap().push((
            extension_id.to_string(),
            generation,
            job_id.to_string(),
        ));
        Ok(true)
    }

    fn job_status(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<Option<JobInfo>, LoomError> {
        self.status_calls.lock().unwrap().push((
            extension_id.to_string(),
            generation,
            job_id.to_string(),
        ));
        Ok(self.jobs.lock().unwrap().get(job_id).cloned())
    }

    fn list_jobs(
        &self,
        extension_id: &str,
        generation: Generation,
    ) -> Result<Vec<JobInfo>, LoomError> {
        self.list_calls
            .lock()
            .unwrap()
            .push((extension_id.to_string(), generation));
        Ok(self.jobs.lock().unwrap().values().cloned().collect())
    }
}

#[tokio::test]
async fn model_complete_jobs_status_list_and_cancel_bridge() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "complete",
  execute = function(args, ctx)
    local req = {
      purpose = "summary",
      messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
    }
    if args.with_key then req.idempotency_key = "key-1" end
    return loom.model.complete(req)
  end,
}
loom.register_tool{
  name = "bad_complete",
  execute = function(args, ctx)
    local function try(spec)
      local ok, err = pcall(function() return loom.model.complete(spec) end)
      return tostring(err)
    end
    return try({
      purpose = "p",
      messages = { { role = "user", content = { { type = "text", text = "x" } } } },
      idempotency_key = 5,
    }) .. "|" .. try({
      purpose = "p",
      messages = { { role = "user", content = { { type = "text", text = "x" } } } },
      idempotency_key = "",
    })
  end,
}
loom.register_tool{
  name = "jobs_probe",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    local out = {}
    local status = loom.jobs.status("job-1")
    out[#out+1] = status and table.concat({
      status.job_id,
      status.extension_id,
      tostring(status.generation),
      status.purpose,
      status.status,
    }, ":") or "nil"
    out[#out+1] = tostring(loom.jobs.status("missing") == nil)
    out[#out+1] = try(function() return loom.jobs.status("") end)
    out[#out+1] = try(function() return loom.jobs.status(5) end)
    local list = loom.jobs.list()
    out[#out+1] = tostring(#list) .. ":" .. list[1].job_id .. ":" .. list[1].status
    out[#out+1] = tostring(loom.jobs.cancel("job-1"))
    return table.concat(out, "|")
  end,
}
"#,
    );
    let sink = Arc::new(RecordingJobSink::default());
    sink.jobs
        .lock()
        .unwrap()
        .insert("job-1".to_string(), sample_job("job-1"));
    let sink_dyn: Arc<dyn ModelJobSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_model_job_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    assert_eq!(run_named_tool(&set, "complete", json!({})).await, "job-1");
    assert_eq!(
        run_named_tool(&set, "complete", json!({"with_key": true})).await,
        "job-2"
    );
    let requests = sink.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "ext");
    assert_eq!(requests[0].1, Generation::new(1));
    assert_eq!(requests[0].2.purpose, "summary");
    assert_eq!(requests[0].2.idempotency_key, None);
    assert_eq!(requests[1].2.idempotency_key.as_deref(), Some("key-1"));

    let output = run_named_tool(&set, "bad_complete", json!({})).await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), 2, "{output}");
    assert!(parts[0].contains("idempotency_key"), "{}", parts[0]);
    assert!(parts[0].contains("expected string"), "{}", parts[0]);
    assert!(parts[1].contains("idempotency_key"), "{}", parts[1]);
    assert!(parts[1].contains("non-empty"), "{}", parts[1]);

    let output = run_named_tool(&set, "jobs_probe", json!({})).await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), 6, "{output}");
    assert_eq!(parts[0], "job-1:ext:1:summary:started");
    assert_eq!(parts[1], "true");
    assert!(parts[2].contains("job_id"), "{}", parts[2]);
    assert!(parts[2].contains("non-empty"), "{}", parts[2]);
    assert!(parts[3].contains("job id string"), "{}", parts[3]);
    assert_eq!(parts[4], "1:job-1:started");
    assert_eq!(parts[5], "true");
    assert_eq!(
        sink.status_calls.lock().unwrap().clone(),
        vec![
            ("ext".to_string(), Generation::new(1), "job-1".to_string()),
            ("ext".to_string(), Generation::new(1), "missing".to_string()),
        ]
    );
    assert_eq!(
        sink.list_calls.lock().unwrap().clone(),
        vec![("ext".to_string(), Generation::new(1))]
    );
    assert_eq!(
        sink.cancelled.lock().unwrap().clone(),
        vec![("ext".to_string(), Generation::new(1), "job-1".to_string())]
    );
}

#[tokio::test]
async fn jobs_capability_missing_sink_and_stale_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
loom.register_tool{
  name = "capability_probe",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return table.concat({
      try(function() return loom.jobs.status("job-1") end),
      try(function() return loom.jobs.list() end),
      try(function() return loom.jobs.cancel("job-1") end),
    }, "|")
  end,
}
"#,
    );
    write_script(
        dir.path(),
        "nosink.lua",
        r#"
loom.register_tool{
  name = "no_sink",
  execute = function(args, ctx)
    local ok1, err1 = pcall(function() return loom.jobs.status("job-1") end)
    local ok2, err2 = pcall(function() return loom.jobs.list() end)
    return tostring(ok1) .. ":" .. tostring(err1) .. "|" .. tostring(ok2) .. ":" .. tostring(err2)
  end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let output = run_named_tool(&set, "capability_probe", json!({})).await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), 3, "{output}");
    for part in parts {
        assert!(part.contains("missing capability: model:call"), "{part}");
    }
    let output = run_named_tool(&set, "no_sink", json!({})).await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), 2, "{output}");
    for part in parts {
        assert!(part.starts_with("false:"), "{output}");
        assert!(part.contains("has no model job sink"), "{output}");
    }

    let dir2 = tempfile::tempdir().unwrap();
    write_script(
        dir2.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "old",
  execute = function(args, ctx)
    local ok1, err1 = pcall(function() return loom.jobs.status("job-1") end)
    local ok2, err2 = pcall(function() return loom.jobs.list() end)
    return tostring(ok1) .. ":" .. tostring(err1) .. "|" .. tostring(ok2) .. ":" .. tostring(err2)
  end,
}
"#,
    );
    let sink = Arc::new(RecordingJobSink::default());
    let sink_dyn: Arc<dyn ModelJobSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir2.path(), ".loom"),
        ExtensionOptions::default()
            .with_model_job_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let old_tool = host
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "old")
        .unwrap();
    write_script(
        dir2.path(),
        "ext.lua",
        r#"loom.register_tool{ name = "new", execute = function() return "v2" end }"#,
    );
    host.reload();
    let result = old_tool.execute(json!({}), tool_ctx("old")).await;
    let text = text_of(&result);
    let parts: Vec<&str> = text.split('|').collect();
    assert_eq!(parts.len(), 2, "{text}");
    for part in parts {
        assert!(part.starts_with("false:"), "{text}");
        assert!(part.contains("stale extension generation"), "{text}");
    }
    assert!(sink.status_calls.lock().unwrap().is_empty());
    assert!(sink.list_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn jobs_submit_alias_kind_and_capability_checks() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
local function request(args)
  local req = {
    purpose = "alias",
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
  }
  if args.kind ~= nil then req.kind = args.kind end
  if args.type ~= nil then req.type = args.type end
  if args.idempotency_key ~= nil then req.idempotency_key = args.idempotency_key end
  return req
end
loom.register_tool{
  name = "submit_alias",
  execute = function(args, ctx)
    local ok, value = pcall(function() return loom.jobs.submit(request(args)) end)
    return ok and value or ("ERR:" .. tostring(value))
  end,
}
"#,
    );
    let sink = Arc::new(RecordingJobSink::default());
    let sink_dyn: Arc<dyn ModelJobSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_model_job_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    assert_eq!(
        run_named_tool(&set, "submit_alias", json!({})).await,
        "job-1"
    );
    assert_eq!(
        run_named_tool(&set, "submit_alias", json!({"kind": "model_complete"})).await,
        "job-2"
    );
    assert_eq!(
        run_named_tool(&set, "submit_alias", json!({"type": "model_complete"})).await,
        "job-3"
    );
    let output = run_named_tool(&set, "submit_alias", json!({"kind": "shell"})).await;
    assert!(output.starts_with("ERR:"), "{output}");
    assert!(output.contains("unsupported job kind"), "{output}");
    let output = run_named_tool(&set, "submit_alias", json!({"type": 5})).await;
    assert!(output.starts_with("ERR:"), "{output}");
    assert!(output.contains("invalid `type`"), "{output}");
    let requests = sink.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for entry in &requests {
        assert_eq!(entry.2.purpose, "alias");
    }

    let dir2 = tempfile::tempdir().unwrap();
    write_package(
        dir2.path(),
        "limited",
        "name = \"limited\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        r#"
loom.register_tool{
  name = "submit_alias",
  execute = function(args, ctx)
    local ok, err = pcall(function()
      return loom.jobs.submit({
        purpose = "alias",
        messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
      })
    end)
    return tostring(ok) .. ":" .. tostring(err)
  end,
}
"#,
    );
    let sink2 = Arc::new(RecordingJobSink::default());
    let sink2_dyn: Arc<dyn ModelJobSink> = sink2.clone();
    let host2 = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir2.path(), ".loom"),
        ExtensionOptions::default()
            .with_model_job_sink(sink2_dyn)
            .with_workspace_trusted(true),
    );
    let set2 = host2.current();
    assert!(set2.load_errors().is_empty(), "{:?}", set2.load_errors());
    let output = run_named_tool(&set2, "submit_alias", json!({})).await;
    assert!(output.starts_with("false:"), "{output}");
    assert!(
        output.contains("missing capability: model:call"),
        "{output}"
    );
    assert!(sink2.requests.lock().unwrap().is_empty());

    let dir3 = tempfile::tempdir().unwrap();
    write_script(
        dir3.path(),
        "nosink.lua",
        r#"
loom.register_tool{
  name = "submit_alias",
  execute = function(args, ctx)
    local ok, err = pcall(function()
      return loom.jobs.submit({
        purpose = "alias",
        messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
      })
    end)
    return tostring(ok) .. ":" .. tostring(err)
  end,
}
"#,
    );
    let host3 = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir3.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set3 = host3.current();
    assert!(set3.load_errors().is_empty(), "{:?}", set3.load_errors());
    let output = run_named_tool(&set3, "submit_alias", json!({})).await;
    assert!(output.starts_with("false:"), "{output}");
    assert!(output.contains("has no model job sink"), "{output}");
}
