use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::{CancellationToken, ContentBlock, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::CacheSink;
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};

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

async fn run_named_tool(set: &ExtensionSet, name: &str) -> String {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(json!({}), tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

#[derive(Default)]
struct MemoryCacheSink {
    entries: Mutex<BTreeMap<(String, String), Value>>,
    calls: Mutex<Vec<String>>,
}

impl MemoryCacheSink {
    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl CacheSink for MemoryCacheSink {
    fn cache_get(&self, extension: &str, key: &str) -> Result<Option<Value>, LoomError> {
        self.record(format!("get:{extension}:{key}"));
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(extension.to_string(), key.to_string()))
            .cloned())
    }

    fn cache_set(&self, extension: &str, key: &str, value: &Value) -> Result<(), LoomError> {
        self.record(format!("set:{extension}:{key}"));
        self.entries
            .lock()
            .unwrap()
            .insert((extension.to_string(), key.to_string()), value.clone());
        Ok(())
    }

    fn cache_delete(&self, extension: &str, key: &str) -> Result<bool, LoomError> {
        self.record(format!("delete:{extension}:{key}"));
        Ok(self
            .entries
            .lock()
            .unwrap()
            .remove(&(extension.to_string(), key.to_string()))
            .is_some())
    }

    fn cache_list(&self, extension: &str) -> Result<Vec<String>, LoomError> {
        self.record(format!("list:{extension}"));
        Ok(self
            .entries
            .lock()
            .unwrap()
            .keys()
            .filter(|(entry_extension, _)| entry_extension == extension)
            .map(|(_, key)| key.clone())
            .collect())
    }
}

#[tokio::test]
async fn ephemeral_and_cache_round_trip_validation_and_reload_lifetimes() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "ephemeral_ops",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    local out = {}
    out[#out+1] = tostring(loom.ephemeral.set("count", { value = 1 }))
    local v = loom.ephemeral.get("count")
    out[#out+1] = tostring(v.value)
    out[#out+1] = tostring(loom.ephemeral.get("missing") == nil)
    out[#out+1] = tostring(loom.ephemeral.delete("count"))
    out[#out+1] = tostring(loom.ephemeral.delete("count"))
    loom.ephemeral.set("a", "x")
    loom.ephemeral.set("b", 2)
    out[#out+1] = tostring(loom.ephemeral.clear())
    out[#out+1] = tostring(loom.ephemeral.get("a") == nil)
    out[#out+1] = try(function() return loom.ephemeral.set("", 1) end)
    out[#out+1] = try(function() return loom.ephemeral.get("") end)
    out[#out+1] = try(function() return loom.ephemeral.delete(5) end)
    out[#out+1] = try(function() return loom.ephemeral.set("k") end)
    return table.concat(out, "|")
  end,
}
loom.register_tool{
  name = "ephemeral_keep",
  execute = function(args, ctx)
    loom.ephemeral.set("keep", "v1")
    return "kept"
  end,
}
loom.register_tool{
  name = "cache_ops",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    local out = {}
    out[#out+1] = tostring(loom.cache.set("one", { n = 1, tags = { "a" } }))
    local v = loom.cache.get("one")
    out[#out+1] = tostring(v.n) .. ":" .. tostring(#v.tags)
    out[#out+1] = tostring(loom.cache.get("missing") == nil)
    out[#out+1] = tostring(loom.cache.set("two", true))
    local keys = loom.cache.list()
    table.sort(keys)
    out[#out+1] = table.concat(keys, ",")
    out[#out+1] = tostring(loom.cache.delete("one"))
    out[#out+1] = tostring(loom.cache.delete("one"))
    out[#out+1] = try(function() return loom.cache.set("", 1) end)
    out[#out+1] = try(function() return loom.cache.get("") end)
    out[#out+1] = try(function() return loom.cache.delete(5) end)
    out[#out+1] = try(function() return loom.cache.set("k") end)
    return table.concat(out, "|")
  end,
}
"#,
    );
    let sink = Arc::new(MemoryCacheSink::default());
    let sink_dyn: Arc<dyn CacheSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_cache_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let output = run_named_tool(&set, "ephemeral_ops").await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(
        parts[..7],
        ["true", "1", "true", "true", "false", "true", "true"]
    );
    assert!(parts[7].contains("key"), "{}", parts[7]);
    assert!(parts[8].contains("key"), "{}", parts[8]);
    assert!(parts[9].contains("key must be a string"), "{}", parts[9]);
    assert!(parts[10].contains("value"), "{}", parts[10]);

    let output = run_named_tool(&set, "cache_ops").await;
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(
        parts[..7],
        ["true", "1:1", "true", "true", "one,two", "true", "false"]
    );
    assert!(parts[7].contains("key"), "{}", parts[7]);
    assert!(parts[8].contains("key"), "{}", parts[8]);
    assert!(parts[9].contains("key must be a string"), "{}", parts[9]);
    assert!(parts[10].contains("value"), "{}", parts[10]);
    assert_eq!(
        sink.entries
            .lock()
            .unwrap()
            .get(&("ext".to_string(), "two".to_string())),
        Some(&json!(true))
    );

    assert_eq!(run_named_tool(&set, "ephemeral_keep").await, "kept");
    write_script(
        dir.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "after_reload",
  execute = function(args, ctx)
    return tostring(loom.ephemeral.get("keep") == nil) .. "|" .. tostring(loom.cache.get("two"))
  end,
}
"#,
    );
    let reloaded = host.reload();
    assert_eq!(reloaded.generation(), 2);
    assert_eq!(run_named_tool(&reloaded, "after_reload").await, "true|true");
}

#[tokio::test]
async fn cache_ephemeral_capabilities_missing_sink_and_stale_fail_closed() {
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
      try(function() loom.ephemeral.set("k", 1) end),
      try(function() return loom.ephemeral.get("k") end),
      try(function() return loom.ephemeral.delete("k") end),
      try(function() return loom.ephemeral.clear() end),
      try(function() loom.cache.set("k", 1) end),
      try(function() return loom.cache.get("k") end),
      try(function() return loom.cache.delete("k") end),
      try(function() return loom.cache.list() end),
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
  name = "no_cache_sink",
  execute = function(args, ctx)
    local ok, err = pcall(function() return loom.cache.get("k") end)
    loom.ephemeral.set("local", "works")
    return tostring(ok) .. ":" .. tostring(err) .. ":" .. tostring(loom.ephemeral.get("local"))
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
    let output = run_named_tool(&set, "capability_probe").await;
    let expected = [
        "missing capability: state:write",
        "missing capability: session:read",
        "missing capability: state:write",
        "missing capability: state:write",
        "missing capability: cache:write",
        "missing capability: cache:read",
        "missing capability: cache:write",
        "missing capability: cache:read",
    ];
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), expected.len(), "{output}");
    for (part, needle) in parts.iter().zip(expected) {
        assert!(part.contains(needle), "{part} missing {needle}");
    }
    let output = run_named_tool(&set, "no_cache_sink").await;
    assert!(output.starts_with("false:"), "{output}");
    assert!(
        output.contains("extension `nosink` has no cache sink"),
        "{output}"
    );
    assert!(output.ends_with(":works"), "{output}");

    let dir2 = tempfile::tempdir().unwrap();
    write_script(
        dir2.path(),
        "ext.lua",
        r#"
loom.register_tool{
  name = "old",
  execute = function(args, ctx)
    local ok1, err1 = pcall(function() return loom.ephemeral.get("k") end)
    local ok2, err2 = pcall(function() return loom.cache.get("k") end)
    return tostring(ok1) .. ":" .. tostring(err1) .. "|" .. tostring(ok2) .. ":" .. tostring(err2)
  end,
}
"#,
    );
    let sink = Arc::new(MemoryCacheSink::default());
    let sink_dyn: Arc<dyn CacheSink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir2.path(), ".loom"),
        ExtensionOptions::default()
            .with_cache_sink(sink_dyn)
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
    assert!(sink.calls.lock().unwrap().is_empty());
}
