mod extension_ecosystem_common;
mod session_metadata_common;

use std::sync::Arc;

use extension_ecosystem_common::{
    assistant_text, make_workspace, run, test_config, write_package, write_script,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEndReason, ContentBlock, ErrorKind, Role};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_metadata_common::{find_entry, make_session, text_messages, tool_ctx, tool_text};

#[tokio::test]
async fn coding_session_metadata_is_branch_aware_and_persists_across_resume_and_fork() {
    let (_dir, workspace) = make_workspace();
    let (mut session, provider, _store, options) =
        make_session(&workspace, vec![assistant_text("a1"), assistant_text("a2")]);
    assert_eq!(run(&mut session, "u1").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let user_ids: Vec<String> = loaded
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(entry.id.clone()),
            _ => None,
        })
        .collect();
    let first_user = user_ids[0].clone();

    let name_id = session.set_session_name("Main").unwrap();
    assert!(name_id.starts_with("entry-"), "{name_id}");
    session.add_session_label("alpha").unwrap();
    session
        .set_session_bookmark(&first_user, Some("first"))
        .unwrap();
    session
        .set_session_metadata("notes", "stage", json!("one"))
        .unwrap();
    session
        .set_session_metadata("notes", "gone", json!(true))
        .unwrap();

    assert_eq!(run(&mut session, "u2").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let user_ids: Vec<String> = loaded
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(entry.id.clone()),
            _ => None,
        })
        .collect();
    let second_user = user_ids[1].clone();

    session.set_session_name("Branch").unwrap();
    session.add_session_label("beta").unwrap();
    session
        .set_session_bookmark(&second_user, Some("second"))
        .unwrap();
    session
        .set_session_metadata("notes", "stage", json!("two"))
        .unwrap();
    session.remove_session_metadata("notes", "gone").unwrap();
    session
        .set_session_metadata("notes", "extra", json!("x"))
        .unwrap();

    assert_eq!(session.session_name().unwrap().as_deref(), Some("Branch"));
    assert_eq!(session.session_labels().unwrap(), vec!["alpha", "beta"]);
    let bookmarks = session.session_bookmarks().unwrap();
    assert_eq!(bookmarks.len(), 2);
    assert_eq!(bookmarks[0].entry_id, first_user);
    assert_eq!(bookmarks[0].label.as_deref(), Some("first"));
    assert_eq!(bookmarks[1].entry_id, second_user);
    assert_eq!(bookmarks[1].label.as_deref(), Some("second"));
    let notes = session.session_metadata("notes").unwrap();
    assert_eq!(notes.get("stage"), Some(&json!("two")));
    assert_eq!(notes.get("extra"), Some(&json!("x")));
    assert!(!notes.contains_key("gone"));

    let before_errors = session.load_session().unwrap().entries.len();
    let invalid_calls = [
        session.set_session_name("   ").unwrap_err(),
        session.add_session_label("").unwrap_err(),
        session
            .set_session_bookmark("missing-entry", None)
            .unwrap_err(),
        session
            .set_session_metadata("session", "key", json!(1))
            .unwrap_err(),
        session
            .set_session_metadata("bad ns", "key", json!(1))
            .unwrap_err(),
        session
            .set_session_metadata("valid", "", json!(1))
            .unwrap_err(),
        session.remove_session_metadata("session", "k").unwrap_err(),
    ];
    for error in &invalid_calls {
        assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
    }
    assert!(
        invalid_calls[0].message.contains("invalid session name"),
        "{:?}",
        invalid_calls[0]
    );
    assert!(
        invalid_calls[3].message.contains("reserved"),
        "{:?}",
        invalid_calls[3]
    );
    assert!(
        invalid_calls[4]
            .message
            .contains("invalid metadata namespace"),
        "{:?}",
        invalid_calls[4]
    );
    assert!(
        invalid_calls[5].message.contains("invalid metadata key"),
        "{:?}",
        invalid_calls[5]
    );
    assert_eq!(session.load_session().unwrap().entries.len(), before_errors);
    let valid_id = session
        .set_session_metadata("valid", "k", json!(1))
        .unwrap();
    assert!(valid_id.starts_with("entry-"), "{valid_id}");
    assert_eq!(
        session.session_metadata("valid").unwrap().get("k"),
        Some(&json!(1))
    );
    session.remove_session_metadata("valid", "k").unwrap();
    assert!(session.session_metadata("valid").unwrap().is_empty());

    let tree = session.tree().unwrap();
    let metadata_node = tree
        .nodes
        .iter()
        .find(|node| node.label.as_deref() == Some("session metadata: notes.stage"))
        .expect("metadata tree node");
    assert_eq!(metadata_node.kind, "session_metadata");
    assert!(tree.nodes.iter().any(|node| node.kind == "session_metadata"
        && node.label.as_deref() == Some("session metadata: session.name")));

    let model_project = session.project().unwrap();
    assert_eq!(model_project.len(), 4);
    assert_eq!(text_messages(&model_project), vec!["u1", "a1", "u2", "a2"]);
    let client_project = session.load_session().unwrap().project_client().unwrap();
    assert_eq!(client_project.len(), 4);
    assert!(
        text_messages(&client_project)
            .iter()
            .all(|text| !text.contains("session metadata")),
        "metadata entries must never be projected"
    );

    assert_eq!(
        session.switch_leaf(&second_user, false).await.unwrap(),
        None
    );
    assert_eq!(session.session_name().unwrap().as_deref(), Some("Main"));
    assert_eq!(session.session_labels().unwrap(), vec!["alpha"]);
    let bookmarks = session.session_bookmarks().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0].entry_id, first_user);
    assert_eq!(bookmarks[0].label.as_deref(), Some("first"));
    let notes = session.session_metadata("notes").unwrap();
    assert_eq!(notes.get("stage"), Some(&json!("one")));
    assert_eq!(notes.get("gone"), Some(&json!(true)));
    assert!(!notes.contains_key("extra"));
    assert!(session.session_metadata("other").unwrap().is_empty());

    let switched_entry = session.set_session_name("Switched").unwrap();
    drop(session);

    let resume_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("fork summary")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(resume_provider)
        .options(options)
        .resume("session-1")
        .build()
        .unwrap();
    assert_eq!(resumed.session_id(), "session-1");
    assert_eq!(resumed.session_name().unwrap().as_deref(), Some("Switched"));
    assert_eq!(resumed.session_labels().unwrap(), vec!["alpha"]);
    let notes = resumed.session_metadata("notes").unwrap();
    assert_eq!(notes.get("stage"), Some(&json!("one")));
    assert_eq!(notes.get("gone"), Some(&json!(true)));
    assert!(!notes.contains_key("extra"));
    assert_eq!(provider.requests().len(), 2);

    let fork_summary = resumed.fork(&first_user).await.unwrap();
    assert_eq!(fork_summary.as_deref(), Some("fork summary"));
    assert_eq!(resumed.session_name().unwrap(), None);
    assert!(resumed.session_labels().unwrap().is_empty());
    assert!(resumed.session_bookmarks().unwrap().is_empty());
    assert!(resumed.session_metadata("notes").unwrap().is_empty());

    resumed.set_session_name("Forked").unwrap();
    resumed.add_session_label("gamma").unwrap();
    resumed
        .set_session_metadata("notes", "stage", json!("fork"))
        .unwrap();
    assert_eq!(resumed.session_name().unwrap().as_deref(), Some("Forked"));
    assert_eq!(resumed.session_labels().unwrap(), vec!["gamma"]);
    assert_eq!(
        resumed.session_metadata("notes").unwrap().get("stage"),
        Some(&json!("fork"))
    );

    assert_eq!(
        resumed.switch_leaf(&switched_entry, false).await.unwrap(),
        None
    );
    assert_eq!(resumed.session_name().unwrap().as_deref(), Some("Switched"));
    assert_eq!(resumed.session_labels().unwrap(), vec!["alpha"]);
    let notes = resumed.session_metadata("notes").unwrap();
    assert_eq!(notes.get("stage"), Some(&json!("one")));
    assert_eq!(notes.get("gone"), Some(&json!(true)));
    assert!(!notes.contains_key("extra"));
    let bookmarks = resumed.session_bookmarks().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0].entry_id, first_user);
    let tree = resumed.tree().unwrap();
    assert!(
        tree.nodes
            .iter()
            .any(|node| node.kind == "branch_summary" && !node.on_path)
    );
    assert!(tree.nodes.iter().any(|node| node.kind == "session_metadata"
        && node.label.as_deref() == Some("session metadata: session.name")
        && node.on_path));
}

const META_SCRIPT: &str = r##"
loom.register_command{
  name = "lua_meta_set",
  execute = function(args, ctx)
    local name_id = ctx.set_session_name("Lua Main")
    ctx.add_label("lua-one")
    ctx.add_label("lua-two")
    ctx.set_session_metadata{
      namespace = "ui",
      key = "settings",
      value = { theme = "dark", n = 2 },
    }
    ctx.append_session_metadata("ui", "flag", true)
    return name_id
  end,
}
loom.register_command{
  name = "lua_meta_get",
  execute = function(args, ctx)
    local labels = ctx.labels()
    local meta = ctx.session_metadata("ui")
    return tostring(ctx.session_name()) .. "|" .. tostring(#labels) .. "|" ..
      tostring(meta.settings and meta.settings.theme) .. "|" .. tostring(meta.flag)
  end,
}
loom.register_command{
  name = "lua_bookmark",
  execute = function(args, ctx)
    return ctx.set_bookmark(args, "noted")
  end,
}
loom.register_command{
  name = "lua_bookmark_plain",
  execute = function(args, ctx)
    return ctx.set_bookmark(args)
  end,
}
loom.register_command{
  name = "lua_bookmarks_get",
  execute = function(args, ctx)
    local marks = ctx.bookmarks()
    if #marks == 0 then return "none" end
    return marks[1].entry_id .. "|" .. tostring(marks[1].label)
  end,
}
loom.register_command{
  name = "lua_meta_remove",
  execute = function(args, ctx)
    ctx.remove_label("lua-one")
    ctx.remove_session_metadata{ namespace = "ui", key = "flag" }
    ctx.remove_bookmark(args)
    ctx.clear_session_name()
    return "ok"
  end,
}
loom.register_command{
  name = "lua_bad_name",
  execute = function(args, ctx)
    ctx.set_session_name("   ")
    return "unreachable"
  end,
}
loom.register_command{
  name = "lua_bad_ns",
  execute = function(args, ctx)
    ctx.set_session_metadata("bad ns", "k", 1)
    return "unreachable"
  end,
}
loom.register_command{
  name = "lua_reserved_ns",
  execute = function(args, ctx)
    ctx.append_session_metadata{ namespace = "session", key = "k", value = 1 }
    return "unreachable"
  end,
}
loom.register_command{
  name = "lua_bad_key",
  execute = function(args, ctx)
    ctx.remove_session_metadata("ui", "")
    return "unreachable"
  end,
}
loom.register_command{
  name = "lua_bad_args",
  execute = function(args, ctx)
    ctx.set_session_metadata()
    return "unreachable"
  end,
}
"##;

#[tokio::test]
async fn lua_metadata_apis_round_trip_validate_and_surface_errors() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "meta.lua", META_SCRIPT);
    let (mut session, _provider, _store, _options) =
        make_session(&workspace, vec![assistant_text("seed")]);
    assert_eq!(run(&mut session, "seed").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let entry_id = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => Some(entry.id.clone()),
            _ => None,
        })
        .unwrap();

    let name_id = session.run_command("lua_meta_set", "").await.unwrap();
    assert!(name_id.starts_with("entry-"), "{name_id}");
    assert_eq!(session.session_name().unwrap().as_deref(), Some("Lua Main"));
    assert_eq!(
        session.session_labels().unwrap(),
        vec!["lua-one", "lua-two"]
    );
    let ui = session.session_metadata("ui").unwrap();
    assert_eq!(ui.get("settings"), Some(&json!({"theme": "dark", "n": 2})));
    assert_eq!(ui.get("flag"), Some(&json!(true)));
    assert_eq!(
        session.run_command("lua_meta_get", "").await.unwrap(),
        "Lua Main|2|dark|true"
    );

    let bookmark_id = session
        .run_command("lua_bookmark", &entry_id)
        .await
        .unwrap();
    assert!(bookmark_id.starts_with("entry-"), "{bookmark_id}");
    let bookmarks = session.session_bookmarks().unwrap();
    assert_eq!(bookmarks.len(), 1);
    assert_eq!(bookmarks[0].entry_id, entry_id);
    assert_eq!(bookmarks[0].label.as_deref(), Some("noted"));
    assert_eq!(
        session.run_command("lua_bookmarks_get", "").await.unwrap(),
        format!("{entry_id}|noted")
    );

    let plain_id = session
        .run_command("lua_bookmark_plain", &entry_id)
        .await
        .unwrap();
    assert!(plain_id.starts_with("entry-"));
    assert_eq!(session.session_bookmarks().unwrap()[0].label, None);
    assert_eq!(
        session.run_command("lua_bookmarks_get", "").await.unwrap(),
        format!("{entry_id}|nil")
    );

    assert_eq!(
        session
            .run_command("lua_meta_remove", &entry_id)
            .await
            .unwrap(),
        "ok"
    );
    assert_eq!(session.session_name().unwrap(), None);
    assert_eq!(session.session_labels().unwrap(), vec!["lua-two"]);
    assert!(session.session_bookmarks().unwrap().is_empty());
    let ui = session.session_metadata("ui").unwrap();
    assert!(ui.contains_key("settings"));
    assert!(!ui.contains_key("flag"));
    assert_eq!(
        session.run_command("lua_meta_get", "").await.unwrap(),
        "nil|1|dark|nil"
    );

    let errors = [
        ("lua_bad_name", "invalid session name"),
        ("lua_bad_ns", "invalid metadata namespace"),
        ("lua_reserved_ns", "reserved for typed session metadata"),
        (
            "lua_bad_key",
            "metadata namespace and key must not be empty",
        ),
        (
            "lua_bad_args",
            "expected a table argument or namespace, key, value",
        ),
    ];
    for (command, needle) in errors {
        let error = session.run_command(command, "").await.unwrap_err();
        assert!(
            error.message.contains(needle),
            "{command}: expected `{needle}`, got `{}`",
            error.message
        );
    }
    let recorded = session.take_extension_errors();
    assert!(
        recorded
            .iter()
            .any(|error| error.contains("command:lua_bad_name")),
        "{recorded:?}"
    );
}

const LIMITED_META_SCRIPT: &str = r##"
loom.register_command{
  name = "limited_read",
  execute = function(args, ctx)
    local name = ctx.session_name()
    local entries = ctx.read_entries()
    local messages = ctx.session.messages()
    return tostring(name) .. "|" .. tostring(#entries) .. "|" .. tostring(#messages)
  end,
}
loom.register_command{
  name = "limited_set_name",
  execute = function(args, ctx)
    ctx.set_session_name("denied")
    return "unreachable"
  end,
}
loom.register_command{
  name = "limited_metadata",
  execute = function(args, ctx)
    ctx.set_session_metadata("ui", "k", 1)
    return "unreachable"
  end,
}
loom.register_command{
  name = "limited_content",
  execute = function(args, ctx)
    ctx.append_content{ custom_type = "note", content = "denied" }
    return "unreachable"
  end,
}
"##;

#[tokio::test]
async fn metadata_and_content_require_session_capabilities() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "limited",
        &["command:register", "session:read"],
        LIMITED_META_SCRIPT,
    );
    let (mut session, _provider, _store, _options) = make_session(&workspace, vec![]);
    assert_eq!(
        session.run_command("limited_read", "").await.unwrap(),
        "nil|0|0"
    );
    for command in ["limited_set_name", "limited_metadata", "limited_content"] {
        let error = session.run_command(command, "").await.unwrap_err();
        assert!(
            error.message.contains("missing capability: session:write"),
            "{command}: {}",
            error.message
        );
    }
    let loaded = session.load_session().unwrap();
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry.kind,
            EntryKind::ExtensionContent { .. }
                | EntryKind::SessionMetadata { .. }
                | EntryKind::Custom { .. }
        )),
        "{:?}",
        loaded.entries
    );
}

const RELOAD_META_V1: &str = r##"
loom.register_tool{
  name = "old_meta_tool",
  description = "Old metadata writer",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    ctx.set_session_metadata("ui", "k", 1)
    return "unreachable"
  end,
}
loom.register_tool{
  name = "old_content_tool",
  description = "Old content writer",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    ctx.append_content{ custom_type = "note", content = "stale" }
    return "unreachable"
  end,
}
"##;

const RELOAD_META_V2: &str = r##"
loom.register_tool{
  name = "fresh_content_tool",
  description = "Fresh content writer",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return ctx.append_content{ custom_type = "note", content = "fresh" }
  end,
}
"##;

#[tokio::test]
async fn stale_generation_metadata_and_content_calls_fail_closed() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "meta_ext.lua", RELOAD_META_V1);
    let (mut session, _provider, _store, _options) = make_session(&workspace, vec![]);
    let old_meta = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "old_meta_tool")
        .cloned()
        .expect("old metadata tool");
    let old_content = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "old_content_tool")
        .cloned()
        .expect("old content tool");

    write_script(&workspace, "meta_ext.lua", RELOAD_META_V2);
    assert!(session.reload_extensions());
    for (tool, name) in [
        (&old_meta, "old_meta_tool"),
        (&old_content, "old_content_tool"),
    ] {
        let result = tool.execute(json!({}), tool_ctx(name)).await;
        let text = tool_text(&result);
        assert!(result.is_error, "expected stale error, got {text}");
        assert!(
            text.contains("stale extension generation"),
            "expected stale generation error, got {text}"
        );
    }
    let loaded = session.load_session().unwrap();
    assert!(
        loaded.entries.iter().all(|entry| !matches!(
            entry.kind,
            EntryKind::ExtensionContent { .. }
                | EntryKind::SessionMetadata { .. }
                | EntryKind::Custom { .. }
        )),
        "{:?}",
        loaded.entries
    );

    let fresh = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "fresh_content_tool")
        .cloned()
        .expect("fresh content tool");
    let result = fresh
        .execute(json!({}), tool_ctx("fresh_content_tool"))
        .await;
    assert!(!result.is_error, "{}", tool_text(&result));
    let entry_id = tool_text(&result);
    assert!(entry_id.starts_with("entry-"), "{entry_id}");
    let entry = find_entry(&session, &entry_id);
    match entry.kind {
        EntryKind::ExtensionContent {
            custom_type,
            content,
            ..
        } => {
            assert_eq!(custom_type, "note");
            assert_eq!(content, vec![ContentBlock::text("fresh")]);
        }
        other => panic!("unexpected entry kind: {other:?}"),
    }
}
