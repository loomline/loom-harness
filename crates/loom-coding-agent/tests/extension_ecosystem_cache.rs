mod extension_ecosystem_common;

use extension_ecosystem_common::{
    empty_provider, make_workspace, session_with_provider, test_config, write_package, write_script,
};
use serde_json::json;

const CACHE_SCRIPT: &str = r#"
loom.register_command{
  name = "cache_write",
  description = "Write cache entries",
  execute = function(args, ctx)
    loom.cache.set("beta", "hello")
    loom.cache.set("alpha", { n = 1, tags = { "a" } })
    return "written"
  end,
}
loom.register_command{
  name = "cache_read",
  description = "Read cache entries",
  execute = function(args, ctx)
    local alpha = loom.cache.get("alpha")
    local beta = loom.cache.get("beta")
    local missing = loom.cache.get("missing")
    return table.concat({
      tostring(alpha and alpha.n),
      tostring(alpha and alpha.tags and alpha.tags[1]),
      tostring(beta),
      tostring(missing == nil),
    }, ":")
  end,
}
loom.register_command{
  name = "cache_list",
  description = "List cache keys",
  execute = function(args, ctx)
    local keys = loom.cache.list()
    table.sort(keys)
    return table.concat(keys, ",")
  end,
}
loom.register_command{
  name = "cache_delete",
  description = "Delete cache entries",
  execute = function(args, ctx)
    local first = loom.cache.delete("alpha")
    local second = loom.cache.delete("alpha")
    return tostring(first) .. ":" .. tostring(second)
  end,
}
loom.register_command{
  name = "cache_escape",
  description = "Reject cache path traversal",
  execute = function(args, ctx)
    local ok, err = pcall(function()
      loom.cache.set("../x", 1)
    end)
    return tostring(ok) .. ":" .. tostring(err)
  end,
}
"#;

#[tokio::test]
async fn cache_round_trip_persists_across_sessions_and_isolates_extensions() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "cache_ops.lua", CACHE_SCRIPT);
    let cache_root = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("cache");
    let root = cache_root.join("extensions");
    let ext_dir = root.join("cache_ops");

    let mut first = session_with_provider(&workspace, test_config(), empty_provider());
    assert_eq!(
        first.run_command("cache_write", "").await.unwrap(),
        "written"
    );
    assert!(ext_dir.join("alpha.json").is_file());
    assert!(ext_dir.join("beta.json").is_file());
    let alpha: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(ext_dir.join("alpha.json")).unwrap())
            .unwrap();
    assert_eq!(alpha["n"], 1);
    assert_eq!(
        first.run_command("cache_read", "").await.unwrap(),
        "1:a:hello:true"
    );
    assert_eq!(
        first.run_command("cache_list", "").await.unwrap(),
        "alpha,beta"
    );

    let escape = first.run_command("cache_escape", "").await.unwrap();
    assert!(escape.starts_with("false:"), "{escape}");
    assert!(escape.contains("path separators"), "{escape}");
    assert!(!root.join("x.json").exists());
    assert!(!cache_root.join("x.json").exists());
    assert!(!ext_dir.join("x.json").exists());
    assert!(first.take_extension_errors().is_empty());
    drop(first);

    let mut second = session_with_provider(&workspace, test_config(), empty_provider());
    assert_eq!(
        second.run_command("cache_read", "").await.unwrap(),
        "1:a:hello:true"
    );
    assert_eq!(
        second.run_command("cache_list", "").await.unwrap(),
        "alpha,beta"
    );
    assert_eq!(
        second.run_command("cache_delete", "").await.unwrap(),
        "true:false"
    );
    assert_eq!(second.run_command("cache_list", "").await.unwrap(), "beta");
    assert!(!ext_dir.join("alpha.json").exists());
    assert!(ext_dir.join("beta.json").is_file());
    assert!(second.take_extension_errors().is_empty());

    let (_iso_dir, iso_workspace) = make_workspace();
    write_script(
        &iso_workspace,
        "alpha.lua",
        r#"
loom.register_command{
  name = "alpha_set",
  description = "Write alpha cache value",
  execute = function(args, ctx)
    loom.cache.set("shared", "from-alpha")
    return "alpha"
  end,
}
loom.register_command{
  name = "alpha_get",
  description = "Read alpha cache value",
  execute = function(args, ctx)
    return tostring(loom.cache.get("shared"))
  end,
}
"#,
    );
    write_script(
        &iso_workspace,
        "beta.lua",
        r#"
loom.register_command{
  name = "beta_set",
  description = "Write beta cache value",
  execute = function(args, ctx)
    loom.cache.set("shared", "from-beta")
    return "beta"
  end,
}
loom.register_command{
  name = "beta_get",
  description = "Read beta cache value",
  execute = function(args, ctx)
    return tostring(loom.cache.get("shared"))
  end,
}
"#,
    );
    let mut iso = session_with_provider(&iso_workspace, test_config(), empty_provider());
    assert_eq!(iso.run_command("alpha_set", "").await.unwrap(), "alpha");
    assert_eq!(iso.run_command("beta_set", "").await.unwrap(), "beta");
    assert_eq!(
        iso.run_command("alpha_get", "").await.unwrap(),
        "from-alpha"
    );
    assert_eq!(iso.run_command("beta_get", "").await.unwrap(), "from-beta");
    let iso_root = loom_coding_agent::config::workspace_layout(&iso_workspace)
        .state_dir()
        .join("cache")
        .join("extensions");
    assert!(iso_root.join("alpha").join("shared.json").is_file());
    assert!(iso_root.join("beta").join("shared.json").is_file());
    let alpha_value: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(iso_root.join("alpha").join("shared.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(alpha_value, json!("from-alpha"));
    assert!(iso.take_extension_errors().is_empty());
}

#[tokio::test]
async fn cache_capability_denied_without_manifest_tokens() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "limited",
        &["command:register"],
        r#"
loom.register_command{
  name = "cache_probe",
  description = "Probe cache capabilities",
  execute = function(args, ctx)
    local function try(fn)
      local ok, err = pcall(fn)
      return ok and "OK" or tostring(err)
    end
    return table.concat({
      try(function() loom.cache.set("k", 1) end),
      try(function() return loom.cache.get("k") end),
      try(function() return loom.cache.delete("k") end),
      try(function() return loom.cache.list() end),
    }, "|")
  end,
}
"#,
    );
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    let output = session.run_command("cache_probe", "").await.unwrap();
    let parts: Vec<&str> = output.split('|').collect();
    assert_eq!(parts.len(), 4, "{output}");
    assert!(
        parts[0].contains("missing capability: cache:write"),
        "{}",
        parts[0]
    );
    assert!(
        parts[1].contains("missing capability: cache:read"),
        "{}",
        parts[1]
    );
    assert!(
        parts[2].contains("missing capability: cache:write"),
        "{}",
        parts[2]
    );
    assert!(
        parts[3].contains("missing capability: cache:read"),
        "{}",
        parts[3]
    );
    let root = loom_coding_agent::config::workspace_layout(&workspace)
        .state_dir()
        .join("cache")
        .join("extensions");
    assert!(
        !root.exists(),
        "denied cache writes must not create the root"
    );
}
