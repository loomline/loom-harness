mod extension_ecosystem_common;
mod session_metadata_common;

use std::sync::Arc;

use extension_ecosystem_common::{assistant_text, make_workspace, run, test_config, write_script};
use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEndReason, ContentBlock, ContextTrust, MessageProvenance};
use loom_session::{EntryKind, ExtensionContentVisibility};
use loom_testing::ScriptedProvider;
use session_metadata_common::{find_entry, make_session, message_with_text, text_messages};

const CONTENT_SCRIPT: &str = r##"
local function summarize(entries)
  local parts = {}
  for _, e in ipairs(entries) do
    if e.type == "content" then
      table.insert(parts, e.entry_id .. "|" .. e.custom_type .. "|" ..
        e.visibility .. "|" .. e.provenance.source .. "|" ..
        e.provenance.trust .. "|" .. e.provenance.kind .. "|" ..
        tostring(#e.content))
    elseif e.type == "custom" then
      table.insert(parts, "custom|" .. e.entry_id .. "|" .. tostring(e.data.value))
    else
      table.insert(parts, e.type)
    end
  end
  return table.concat(parts, "\n")
end

loom.register_command{
  name = "content_read",
  execute = function(args, ctx)
    return summarize(ctx.read_entries())
  end,
}
loom.register_command{
  name = "content_read_after",
  execute = function(args, ctx)
    return summarize(ctx.read_entries{ after = args })
  end,
}
loom.register_command{
  name = "content_read_notes",
  execute = function(args, ctx)
    return summarize(ctx.read_entries{ namespace = "notes" })
  end,
}
loom.register_command{
  name = "content_count",
  execute = function(args, ctx)
    local count = 0
    for _, e in ipairs(ctx.read_entries()) do
      if e.type == "content" then count = count + 1 end
    end
    return tostring(count)
  end,
}
loom.register_command{
  name = "append_custom",
  execute = function(args, ctx)
    return loom.append_entry{ namespace = "notes", data = { value = args } }
  end,
}
loom.register_command{
  name = "append_default",
  execute = function(args, ctx)
    return loom.append_content{ custom_type = "note", content = "default body" }
  end,
}
loom.register_command{
  name = "append_model",
  execute = function(args, ctx)
    return ctx.append_content{
      custom_type = "model_note",
      visibility = "model_only",
      content = { { type = "text", text = "model only" } },
      provenance = { source = "ext:custom", trust = "trusted", kind = "audit" },
    }
  end,
}
loom.register_command{
  name = "append_user",
  execute = function(args, ctx)
    return loom.append_content{
      custom_type = "user_note",
      visibility = "user_only",
      content = { { type = "text", text = "user only" } },
      provenance = { trust = "trusted" },
    }
  end,
}
loom.register_command{
  name = "append_both",
  execute = function(args, ctx)
    return ctx.append_content{
      custom_type = "both_note",
      visibility = "both",
      content = {
        { type = "text", text = "block one" },
        { type = "text", text = "block two" },
      },
    }
  end,
}
loom.register_command{
  name = "bad_type",
  execute = function(args, ctx)
    loom.append_content{ custom_type = "bad type", content = "x" }
    return "unreachable"
  end,
}
loom.register_command{
  name = "bad_visibility",
  execute = function(args, ctx)
    ctx.append_content{ custom_type = "note", visibility = "everyone", content = "x" }
    return "unreachable"
  end,
}
loom.register_command{
  name = "empty_content",
  execute = function(args, ctx)
    loom.append_content{ custom_type = "note", content = {} }
    return "unreachable"
  end,
}
loom.register_command{
  name = "missing_type",
  execute = function(args, ctx)
    ctx.append_content{ content = "x" }
    return "unreachable"
  end,
}
loom.register_command{
  name = "bad_content",
  execute = function(args, ctx)
    loom.append_content{ custom_type = "note", content = 42 }
    return "unreachable"
  end,
}
loom.register_command{
  name = "bad_trust",
  execute = function(args, ctx)
    loom.append_content{
      custom_type = "note",
      content = "x",
      provenance = { trust = "maybe" },
    }
    return "unreachable"
  end,
}
loom.register_command{
  name = "blank_source",
  execute = function(args, ctx)
    loom.append_content{
      custom_type = "note",
      content = "x",
      provenance = { source = "  " },
    }
    return "unreachable"
  end,
}
loom.register_command{
  name = "bad_provenance",
  execute = function(args, ctx)
    loom.append_content{ custom_type = "note", content = "x", provenance = "nope" }
    return "unreachable"
  end,
}
loom.register_command{
  name = "bad_after",
  execute = function(args, ctx)
    ctx.read_entries{ after = "missing" }
    return "unreachable"
  end,
}
"##;

#[tokio::test]
async fn lua_content_visibility_provenance_reads_projection_and_branch_persistence() {
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, "content.lua", CONTENT_SCRIPT);
    let (mut session, provider, _store, options) =
        make_session(&workspace, vec![assistant_text("answer")]);

    let default_id = session.run_command("append_default", "").await.unwrap();
    let model_id = session.run_command("append_model", "").await.unwrap();
    let user_id = session.run_command("append_user", "").await.unwrap();
    let both_id = session.run_command("append_both", "").await.unwrap();
    let custom_id = session
        .run_command("append_custom", "custom1")
        .await
        .unwrap();
    for id in [&default_id, &model_id, &user_id, &both_id, &custom_id] {
        assert!(id.starts_with("entry-"), "{id}");
    }

    let default_provenance = MessageProvenance {
        source: "extension:content".to_string(),
        trust: ContextTrust::Untrusted,
        kind: "note".to_string(),
    };
    match find_entry(&session, &default_id).kind {
        EntryKind::ExtensionContent {
            extension,
            custom_type,
            visibility,
            provenance,
            content,
        } => {
            assert_eq!(extension, "content");
            assert_eq!(custom_type, "note");
            assert_eq!(visibility, ExtensionContentVisibility::Both);
            assert_eq!(provenance, default_provenance);
            assert_eq!(content, vec![ContentBlock::text("default body")]);
        }
        other => panic!("unexpected default entry: {other:?}"),
    }
    match find_entry(&session, &model_id).kind {
        EntryKind::ExtensionContent {
            custom_type,
            visibility,
            provenance,
            content,
            ..
        } => {
            assert_eq!(custom_type, "model_note");
            assert_eq!(visibility, ExtensionContentVisibility::ModelOnly);
            assert_eq!(
                provenance,
                MessageProvenance {
                    source: "extension:content".to_string(),
                    trust: ContextTrust::Untrusted,
                    kind: "audit".to_string(),
                }
            );
            assert_eq!(content, vec![ContentBlock::text("model only")]);
        }
        other => panic!("unexpected model entry: {other:?}"),
    }
    match find_entry(&session, &user_id).kind {
        EntryKind::ExtensionContent {
            custom_type,
            visibility,
            provenance,
            content,
            ..
        } => {
            assert_eq!(custom_type, "user_note");
            assert_eq!(visibility, ExtensionContentVisibility::UserOnly);
            assert_eq!(
                provenance,
                MessageProvenance {
                    source: "extension:content".to_string(),
                    trust: ContextTrust::Untrusted,
                    kind: "user_note".to_string(),
                }
            );
            assert_eq!(content, vec![ContentBlock::text("user only")]);
        }
        other => panic!("unexpected user entry: {other:?}"),
    }
    match find_entry(&session, &both_id).kind {
        EntryKind::ExtensionContent {
            custom_type,
            visibility,
            provenance,
            content,
            ..
        } => {
            assert_eq!(custom_type, "both_note");
            assert_eq!(visibility, ExtensionContentVisibility::Both);
            assert_eq!(
                provenance,
                MessageProvenance {
                    source: "extension:content".to_string(),
                    trust: ContextTrust::Untrusted,
                    kind: "both_note".to_string(),
                }
            );
            assert_eq!(
                content,
                vec![
                    ContentBlock::text("block one"),
                    ContentBlock::text("block two")
                ]
            );
        }
        other => panic!("unexpected both entry: {other:?}"),
    }

    let tree = session.tree().unwrap();
    for custom_type in ["note", "model_note", "user_note", "both_note"] {
        let label = format!("extension content: content.{custom_type}");
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.kind == "extension_content"
                    && node.label.as_deref() == Some(label.as_str())),
            "missing tree label {label}"
        );
    }

    let read = session.run_command("content_read", "").await.unwrap();
    assert!(
        read.contains(&format!(
            "{default_id}|note|both|extension:content|untrusted|note|1"
        )),
        "{read}"
    );
    assert!(
        read.contains(&format!(
            "{model_id}|model_note|model_only|extension:content|untrusted|audit|1"
        )),
        "{read}"
    );
    assert!(
        read.contains(&format!(
            "{user_id}|user_note|user_only|extension:content|untrusted|user_note|1"
        )),
        "{read}"
    );
    assert!(
        read.contains(&format!(
            "{both_id}|both_note|both|extension:content|untrusted|both_note|2"
        )),
        "{read}"
    );
    assert!(
        read.contains(&format!("custom|{custom_id}|custom1")),
        "{read}"
    );

    let after = session
        .run_command("content_read_after", &default_id)
        .await
        .unwrap();
    assert!(!after.contains(&default_id), "{after}");
    assert!(after.contains(&model_id), "{after}");
    assert!(after.contains(&user_id), "{after}");
    assert!(after.contains(&both_id), "{after}");
    assert!(after.contains(&custom_id), "{after}");

    let filtered = session.run_command("content_read_notes", "").await.unwrap();
    assert!(
        filtered.contains(&format!("custom|{custom_id}|custom1")),
        "{filtered}"
    );
    assert!(filtered.contains(&model_id), "{filtered}");
    assert!(!filtered.contains("foreign"), "{filtered}");

    let model_messages = session.project().unwrap();
    let model_texts = text_messages(&model_messages).join("\n");
    assert!(model_texts.contains("default body"), "{model_texts}");
    assert!(model_texts.contains("model only"), "{model_texts}");
    assert!(model_texts.contains("block one"), "{model_texts}");
    assert!(model_texts.contains("block two"), "{model_texts}");
    assert!(!model_texts.contains("user only"), "{model_texts}");
    assert_eq!(
        message_with_text(&model_messages, "model only").provenance,
        Some(MessageProvenance {
            source: "extension:content".to_string(),
            trust: ContextTrust::Untrusted,
            kind: "audit".to_string(),
        })
    );
    assert_eq!(
        message_with_text(&model_messages, "default body").provenance,
        Some(default_provenance.clone())
    );

    let client_messages = session.load_session().unwrap().project_client().unwrap();
    let client_texts = text_messages(&client_messages).join("\n");
    assert!(client_texts.contains("default body"), "{client_texts}");
    assert!(client_texts.contains("user only"), "{client_texts}");
    assert!(client_texts.contains("block one"), "{client_texts}");
    assert!(!client_texts.contains("model only"), "{client_texts}");
    assert_eq!(
        message_with_text(&client_messages, "user only").provenance,
        Some(MessageProvenance {
            source: "extension:content".to_string(),
            trust: ContextTrust::Untrusted,
            kind: "user_note".to_string(),
        })
    );

    assert_eq!(
        run(&mut session, "question").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request_texts = text_messages(&requests[0].messages).join("\n");
    assert!(request_texts.contains("default body"), "{request_texts}");
    assert!(request_texts.contains("model only"), "{request_texts}");
    assert!(request_texts.contains("block one"), "{request_texts}");
    assert!(!request_texts.contains("user only"), "{request_texts}");
    assert_eq!(
        message_with_text(&requests[0].messages, "model only").provenance,
        Some(MessageProvenance {
            source: "extension:content".to_string(),
            trust: ContextTrust::Untrusted,
            kind: "audit".to_string(),
        })
    );

    let errors = [
        ("bad_type", "invalid custom_type"),
        ("bad_visibility", "invalid `visibility` value `everyone`"),
        ("empty_content", "`content` must not be empty"),
        ("missing_type", "`custom_type` is required"),
        ("bad_content", "invalid `content`"),
        ("bad_after", "after entry not on active path"),
    ];
    for (command, needle) in errors {
        let error = session.run_command(command, "").await.unwrap_err();
        assert!(
            error.message.contains(needle),
            "{command}: expected `{needle}`, got `{}`",
            error.message
        );
    }
    // Under authoritative router provenance stamping, caller-supplied
    // `provenance` fields (even invalid/spoofed `trust`, blank `source`, or
    // non-object values) are unconditionally overwritten with
    // `source = "extension:content"` and `trust = untrusted`.
    for command in ["bad_trust", "blank_source", "bad_provenance"] {
        session.run_command(command, "").await.unwrap();
        let last = session
            .load_session()
            .unwrap()
            .entries
            .pop()
            .expect("appended extension content entry");
        match last.kind {
            EntryKind::ExtensionContent { provenance, .. } => {
                assert_eq!(provenance.source, "extension:content", "{command}");
                assert_eq!(provenance.trust, ContextTrust::Untrusted, "{command}");
            }
            other => panic!("{command}: unexpected entry {other:?}"),
        }
    }

    assert_eq!(session.switch_leaf(&model_id, false).await.unwrap(), None);
    let model_texts = text_messages(&session.project().unwrap()).join("\n");
    assert!(model_texts.contains("default body"), "{model_texts}");
    assert!(model_texts.contains("model only"), "{model_texts}");
    assert!(!model_texts.contains("user only"), "{model_texts}");
    assert!(!model_texts.contains("block one"), "{model_texts}");
    let client_texts =
        text_messages(&session.load_session().unwrap().project_client().unwrap()).join("\n");
    assert!(client_texts.contains("default body"), "{client_texts}");
    assert!(!client_texts.contains("model only"), "{client_texts}");
    assert!(!client_texts.contains("user only"), "{client_texts}");
    assert_eq!(session.run_command("content_count", "").await.unwrap(), "2");

    let new_both = session.run_command("append_both", "").await.unwrap();
    assert_eq!(session.run_command("content_count", "").await.unwrap(), "3");
    let loaded = session.load_session().unwrap();
    let path_ids: Vec<String> = loaded
        .current_path()
        .unwrap()
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    assert!(path_ids.contains(&default_id), "{path_ids:?}");
    assert!(path_ids.contains(&model_id), "{path_ids:?}");
    assert!(path_ids.contains(&new_both), "{path_ids:?}");
    assert!(!path_ids.contains(&user_id), "{path_ids:?}");
    assert!(!path_ids.contains(&both_id), "{path_ids:?}");
    assert!(!path_ids.contains(&custom_id), "{path_ids:?}");
    drop(session);

    let resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .options(options)
        .resume("session-1")
        .build()
        .unwrap();
    assert_eq!(resumed.session_id(), "session-1");
    let resumed_loaded = resumed.load_session().unwrap();
    assert!(
        resumed_loaded
            .entries
            .iter()
            .any(|entry| entry.id == both_id),
        "abandoned branch entries stay in the durable log"
    );
    let resumed_model_texts = text_messages(&resumed.project().unwrap()).join("\n");
    assert!(
        resumed_model_texts.contains("default body"),
        "{resumed_model_texts}"
    );
    assert!(
        resumed_model_texts.contains("model only"),
        "{resumed_model_texts}"
    );
    assert!(
        resumed_model_texts.contains("block one"),
        "{resumed_model_texts}"
    );
    assert!(
        !resumed_model_texts.contains("user only"),
        "{resumed_model_texts}"
    );
    let resumed_client_texts = text_messages(&resumed_loaded.project_client().unwrap()).join("\n");
    assert!(
        resumed_client_texts.contains("default body"),
        "{resumed_client_texts}"
    );
    assert!(
        resumed_client_texts.contains("block one"),
        "{resumed_client_texts}"
    );
    assert!(
        !resumed_client_texts.contains("model only"),
        "{resumed_client_texts}"
    );
    assert!(
        !resumed_client_texts.contains("user only"),
        "{resumed_client_texts}"
    );
    let mut resumed = resumed;
    assert_eq!(resumed.run_command("content_count", "").await.unwrap(), "3");
    assert_eq!(
        resumed.tree().unwrap().nodes.len(),
        resumed_loaded.entries.len()
    );
}
