use crate::goal_support;
use crate::goal_support::{
    call_tool, goal_config, goal_status, provider, session_with, session_with_config, tool_names,
    wait_until,
};
use loom_core::AgentEndReason;
use loom_protocol::results::CommandKind;
use serde_json::json;

const EXPECTED_CAPABILITIES: [&str; 12] = [
    "turn:request",
    "session:read",
    "context:read",
    "prompt:modify",
    "model:call",
    "state:write",
    "event:subscribe",
    "hook:register",
    "tool:register",
    "command:register",
    "session:write",
    "ui:request",
];

#[test]
fn bundled_goal_extension_loads_by_default_with_tools_command_and_manifest() {
    let (_dir, ws) = goal_support::workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider);
    assert!(
        session.take_extension_errors().is_empty(),
        "bundled goal should load without errors"
    );

    let names = tool_names(&session);
    for required in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            names.iter().any(|name| name == required),
            "missing goal tool `{required}` in {names:?}"
        );
    }
    let goal_command = session
        .command_infos()
        .into_iter()
        .find(|info| info.name == "goal")
        .expect("/goal command registered");
    assert_eq!(goal_command.kind, CommandKind::Extension);
    assert!(goal_command.description.contains("persisted goal"));

    let (_generation, infos) = session.extension_infos();
    let info = infos
        .iter()
        .find(|info| info.name == "loom-goal")
        .expect("loom-goal extension info");
    assert_eq!(info.version, "0.1.0");
    assert_eq!(info.api_version.as_deref(), Some("1"));
    assert!(
        info.errors.is_empty(),
        "extension info errors: {:?}",
        info.errors
    );
    let mut capabilities = info.capabilities.clone();
    capabilities.sort();
    let mut expected: Vec<String> = EXPECTED_CAPABILITIES
        .iter()
        .map(|capability| capability.to_string())
        .collect();
    expected.sort();
    assert_eq!(capabilities, expected);
}

#[test]
fn disabled_goal_extension_loads_no_tools_or_command_without_errors() {
    let (_dir, ws) = goal_support::workspace();
    let provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({"enabled": false})), provider);
    assert!(
        session.take_extension_errors().is_empty(),
        "disabled extension should not record load errors"
    );
    let names = tool_names(&session);
    for hidden in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            !names.iter().any(|name| name == hidden),
            "disabled extension still exposes `{hidden}`"
        );
    }
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|info| info.name == "goal"),
        "disabled extension still exposes /goal"
    );
    let (_generation, infos) = session.extension_infos();
    assert!(
        !infos.iter().any(|info| info.name == "loom-goal"),
        "disabled extension should be absent from extension/list: {infos:?}"
    );
}

#[test]
fn invalid_goal_config_records_load_error_and_disables_extension() {
    for (config, expected_fragment) in [
        (json!({"verifier_max_tokens": 0}), "minimum of 1"),
        (json!({"unexpected_setting": 1}), "unexpected_setting"),
    ] {
        let (_dir, ws) = goal_support::workspace();
        let provider = provider();
        let mut session = session_with_config(&ws, goal_config(config), provider);
        let errors = session.take_extension_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.contains("invalid extension config")
                    && error.contains(expected_fragment)),
            "expected config load error mentioning `{expected_fragment}`, got {errors:?}"
        );
        let names = tool_names(&session);
        for hidden in ["get_goal", "create_goal", "update_goal"] {
            assert!(
                !names.iter().any(|name| name == hidden),
                "invalid-config extension still exposes `{hidden}`"
            );
        }
        assert!(
            !session
                .command_infos()
                .iter()
                .any(|info| info.name == "goal"),
            "invalid-config extension still exposes /goal"
        );
    }
}

#[tokio::test]
async fn valid_goal_config_changes_empty_response_threshold() {
    let (_dir, ws) = goal_support::workspace();
    let configured_provider = provider();
    let mut session = session_with_config(
        &ws,
        goal_config(json!({"empty_response_threshold": 1})),
        configured_provider,
    );
    assert!(session.take_extension_errors().is_empty());
    call_tool(&session, "create_goal", json!({"objective": "finish work"})).await;
    // One tool-less settled turn counts as an empty response and blocks
    // immediately under the configured threshold of 1.
    session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    let value = goal_support::wait_status(&session, "blocked").await;
    assert_eq!(value["blocker_reason"], "consecutive empty responses");
    assert_eq!(value["empty_responses"], 1);

    // The default threshold of 2 keeps the goal active after one empty turn.
    let (_dir2, ws2) = goal_support::workspace();
    let default_provider = provider();
    default_provider.push_verifier_pending();
    let mut default_session = session_with(&ws2, default_provider.clone());
    call_tool(
        &default_session,
        "create_goal",
        json!({"objective": "finish work"}),
    )
    .await;
    default_session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    wait_until(|| default_provider.verifier_request_count() == 1).await;
    assert_eq!(goal_status(&default_session).as_deref(), Some("active"));
    let value = goal_support::goal(&default_session).unwrap();
    assert_eq!(value["empty_responses"], 1);
}

#[tokio::test]
async fn installed_package_named_loom_goal_overrides_bundled_extension() {
    let (_dir, ws) = goal_support::workspace();
    let package = ws
        .join(".loom")
        .join("packages")
        .join("loom-goal")
        .join("9.9.9");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("manifest.toml"),
        "name = \"loom-goal\"\nversion = \"9.9.9\"\napi_version = \"1\"\nentry = \"main.lua\"\nrequires = [\"tool:register\"]\n",
    )
    .unwrap();
    std::fs::write(
        package.join("main.lua"),
        r#"
loom.register_tool{
  name = "goal_override_probe",
  description = "Installed loom-goal override marker",
  schema = { type = "object", properties = {} },
  execute = function() return "override" end,
}
"#,
    )
    .unwrap();
    let digest = loom_packages::package_tree_digest(&package).unwrap();
    let mut lockfile = loom_packages::Lockfile::default();
    lockfile.upsert(loom_packages::LockedPackage {
        name: "loom-goal".to_string(),
        version: "9.9.9".to_string(),
        source: "local:loom-goal".to_string(),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("loom-goal/9.9.9".to_string()),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile
        .save(&ws.join(".loom").join("packages.lock"))
        .unwrap();
    let provider = provider();
    let mut session = session_with(&ws, provider);
    assert!(
        session.take_extension_errors().is_empty(),
        "override package should load cleanly: {:?}",
        session.take_extension_errors()
    );
    let names = tool_names(&session);
    assert!(names.iter().any(|name| name == "goal_override_probe"));
    assert!(!names.iter().any(|name| name == "get_goal"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|info| info.name == "goal"),
        "bundled /goal must not load alongside the installed override"
    );
    assert!(session.run_command("goal", "status").await.is_err());
}
