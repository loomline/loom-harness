mod extension_ecosystem_common;

use std::time::Duration;

use extension_ecosystem_common::{
    collect_state_values, empty_provider, make_workspace, session_with_provider, test_config,
    wait_state_update, write_package, write_script,
};
use serde_json::json;

const EMITTER_SCRIPT: &str = r#"
loom.register_command{
  name = "bus_emit",
  description = "Publish a demo event",
  execute = function(args, ctx)
    loom.bus.publish("demo/topic", { text = args, n = 1 })
    return "published"
  end,
}
loom.register_command{
  name = "bus_emit_many",
  description = "Publish ordered demo events",
  execute = function(args, ctx)
    loom.bus.publish("order/topic", { text = "a" })
    loom.bus.publish("order/topic", { text = "b" })
    loom.bus.publish("order/topic", { text = "c" })
    return "published many"
  end,
}
"#;

const LISTENER_SCRIPT: &str = r#"
seen = nil
loom.bus.subscribe("demo/topic", function(ev, ctx)
  seen = ev.payload.text
  loom.set_state{
    key = "bus_event",
    value = {
      type = ev.type,
      topic = ev.topic,
      text = ev.payload.text,
      n = ev.payload.n,
      scope_session = ev.scope and ev.scope.session_id or nil,
      ctx_session = ctx.session_id,
    },
  }
end)
loom.bus.subscribe("order/topic", function(ev, ctx)
  loom.set_state{ key = "bus_order", value = ev.payload.text }
end)
loom.register_command{
  name = "bus_seen",
  description = "Return the last seen bus payload",
  execute = function(args, ctx)
    return tostring(seen)
  end,
}
"#;

#[tokio::test]
async fn bus_publish_delivers_topic_payload_scope_and_preserves_order() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "emitter.lua", EMITTER_SCRIPT);
    write_script(&workspace, "listener.lua", LISTENER_SCRIPT);
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    let session_id = session.session_id().to_string();

    assert_eq!(
        session.run_command("bus_emit", "hello").await.unwrap(),
        "published"
    );
    let update = wait_state_update(&session, "bus_event").await;
    assert_eq!(update.extension, "listener");
    assert_eq!(update.value["type"], "bus");
    assert_eq!(update.value["topic"], "demo/topic");
    assert_eq!(update.value["text"], "hello");
    assert_eq!(update.value["n"], 1);
    assert_eq!(update.value["scope_session"], json!(session_id));
    assert_eq!(update.value["ctx_session"], json!(session_id));
    assert_eq!(session.run_command("bus_seen", "").await.unwrap(), "hello");

    assert_eq!(
        session.run_command("bus_emit_many", "").await.unwrap(),
        "published many"
    );
    let values = collect_state_values(&session, "bus_order", 3).await;
    assert_eq!(values, vec![json!("a"), json!("b"), json!("c")]);
    assert!(session.take_extension_errors().is_empty());
}

#[tokio::test]
async fn bus_handler_error_does_not_stop_later_subscribers_and_is_recorded() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "emitter.lua",
        r#"
loom.register_command{
  name = "bus_boom",
  description = "Publish a failing topic",
  execute = function(args, ctx)
    loom.bus.publish("boom/topic", { text = "x" })
    return "published"
  end,
}
"#,
    );
    write_script(
        &workspace,
        "listener.lua",
        r#"
loom.bus.subscribe("boom/topic", function(ev, ctx)
  error("boom handler")
end)
loom.bus.subscribe("boom/topic", function(ev, ctx)
  loom.set_state{ key = "after_error", value = ev.payload.text }
end)
"#,
    );
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    assert_eq!(
        session.run_command("bus_boom", "").await.unwrap(),
        "published"
    );
    let update = wait_state_update(&session, "after_error").await;
    assert_eq!(update.extension, "listener");
    assert_eq!(update.value, "x");
    let errors = session.take_extension_errors();
    assert!(
        errors.iter().any(|error| {
            error.contains("hook:bus:boom/topic") && error.contains("boom handler")
        }),
        "{errors:?}"
    );
}

#[tokio::test]
async fn bus_events_are_not_durable_across_sessions() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "emitter.lua", EMITTER_SCRIPT);
    write_script(&workspace, "listener.lua", LISTENER_SCRIPT);

    let mut first = session_with_provider(&workspace, test_config(), empty_provider());
    assert_eq!(
        first.run_command("bus_emit", "hello").await.unwrap(),
        "published"
    );
    let update = wait_state_update(&first, "bus_event").await;
    assert_eq!(update.value["text"], "hello");
    assert_eq!(first.run_command("bus_seen", "").await.unwrap(), "hello");

    let mut second = session_with_provider(&workspace, test_config(), empty_provider());
    assert_eq!(second.run_command("bus_seen", "").await.unwrap(), "nil");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        second
            .take_extension_state_updates()
            .iter()
            .all(|update| update.key != "bus_event"),
        "bus events must not be replayed into a fresh session"
    );
    assert!(second.take_extension_errors().is_empty());
}

#[tokio::test]
async fn bus_publish_capability_and_invalid_topic() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "subonly",
        &["command:register", "event:subscribe"],
        r#"
loom.bus.subscribe("cap/topic", function(ev, ctx) end)
loom.register_command{
  name = "try_publish",
  description = "Attempt publish without event:publish",
  execute = function(args, ctx)
    local ok, err = pcall(function()
      loom.bus.publish("cap/topic", { x = 1 })
    end)
    return tostring(ok) .. ":" .. tostring(err)
  end,
}
"#,
    );
    write_script(
        &workspace,
        "badtopic.lua",
        r#"
loom.register_command{
  name = "bad_topic",
  description = "Publish with an invalid topic",
  execute = function(args, ctx)
    loom.bus.publish("bad", { x = 1 })
    return "unreachable"
  end,
}
"#,
    );
    let mut session = session_with_provider(&workspace, test_config(), empty_provider());
    let output = session.run_command("try_publish", "").await.unwrap();
    assert!(output.starts_with("false:"), "{output}");
    assert!(
        output.contains("missing capability: event:publish"),
        "{output}"
    );

    let error = session.run_command("bad_topic", "").await.unwrap_err();
    assert!(
        error.message.contains("invalid bus topic `bad`"),
        "{}",
        error.message
    );
}
