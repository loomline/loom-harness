use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::{BackendRequest, SessionBackend};
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, Message, ModelEvent, Role,
};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("default".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

fn session_path(workspace: &Path, session_id: &str) -> PathBuf {
    loom_coding_agent::session::sessions_dir(workspace).join(format!("{session_id}.jsonl"))
}

fn line_count(path: &Path) -> usize {
    std::fs::read_to_string(path).unwrap().lines().count()
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    session
        .run_turn(AgentInput::from(input), cancel, &mut on_event)
        .await
        .unwrap()
}

async fn run_backend_turn(backend: &mut Box<dyn SessionBackend>, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    backend
        .run_turn(AgentInput::from(input), cancel, &mut on_event)
        .await
        .unwrap()
}

fn message_entry_ids(session: &loom_session::Session, role: Role) -> Vec<String> {
    session
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == role => Some(entry.id.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn runtime_tree_and_switch_leaf_without_summary_projects_target_branch() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);

    let loaded = session.load_session().unwrap();
    let tree = session.tree().unwrap();
    assert_eq!(tree.leaf, loaded.leaf);
    assert_eq!(tree.nodes.len(), loaded.entries.len());
    let active: Vec<String> = loaded
        .current_path()
        .unwrap()
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    assert_eq!(tree.active_path, active);
    let active_set: HashSet<&str> = active.iter().map(String::as_str).collect();
    for (node, entry) in tree.nodes.iter().zip(&loaded.entries) {
        assert_eq!(node.id, entry.id);
        assert_eq!(node.parent_id, entry.parent_id);
        assert_eq!(node.on_path, active_set.contains(entry.id.as_str()));
        if let EntryKind::Message { message } = &entry.kind {
            assert_eq!(node.kind, "message");
            assert_eq!(
                node.role.as_deref(),
                Some(match message.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::System => "system",
                })
            );
        }
    }
    let message_labels: Vec<(String, Option<String>)> = tree
        .nodes
        .iter()
        .filter(|node| node.kind == "message")
        .map(|node| (node.id.clone(), node.label.clone()))
        .collect();
    let loaded_messages: Vec<(String, Option<String>)> = loaded
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Message { .. }))
        .map(|entry| {
            let label = tree
                .nodes
                .iter()
                .find(|node| node.id == entry.id)
                .and_then(|node| node.label.clone());
            (entry.id.clone(), label)
        })
        .collect();
    assert_eq!(message_labels, loaded_messages);

    let users = message_entry_ids(&loaded, Role::User);
    let first_user_id = users[0].clone();
    let second_user_id = users[1].clone();
    let old_leaf = loaded.leaf.clone().unwrap();
    let path = session_path(&workspace, session.session_id());
    let lines_before = line_count(&path);

    let summary = session.switch_leaf(&first_user_id, false).await.unwrap();
    assert_eq!(summary, None);
    assert_eq!(
        provider.requests().len(),
        2,
        "switching without summarize must not call the provider"
    );
    let after = session.load_session().unwrap();
    assert_eq!(after.leaf.as_deref(), Some(first_user_id.as_str()));
    assert_eq!(after.entries.len(), loaded.entries.len());
    assert_eq!(line_count(&path), lines_before + 1);
    assert_eq!(session.project().unwrap(), vec![Message::user("first")]);
    assert_eq!(
        after.project_at(&old_leaf).unwrap(),
        vec![
            Message::user("first"),
            Message::assistant_text("one"),
            Message::user("second"),
            Message::assistant_text("two"),
        ]
    );

    let tree = session.tree().unwrap();
    assert_eq!(tree.leaf.as_deref(), Some(first_user_id.as_str()));
    let expected_path: Vec<String> = loaded
        .path(&first_user_id)
        .unwrap()
        .into_iter()
        .map(|entry| entry.id.clone())
        .collect();
    assert_eq!(tree.active_path, expected_path);
    let second_user_node = tree
        .nodes
        .iter()
        .find(|node| node.id == second_user_id)
        .unwrap();
    assert!(!second_user_node.on_path);

    let error = session
        .switch_leaf("missing-entry", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        session.load_session().unwrap().leaf.as_deref(),
        Some(first_user_id.as_str())
    );
}

#[tokio::test]
async fn runtime_switch_leaf_with_summary_rebuilds_projection_and_preserves_fork() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("switch summary"),
        assistant_text("after switch"),
        assistant_text("fork summary"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "first").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "second").await, AgentEndReason::Completed);
    let loaded = session.load_session().unwrap();
    let users = message_entry_ids(&loaded, Role::User);
    let second_user_id = users[1].clone();
    let old_leaf = loaded.leaf.clone().unwrap();

    let summary = session.switch_leaf(&second_user_id, true).await.unwrap();
    assert_eq!(summary.as_deref(), Some("switch summary"));
    assert_eq!(provider.requests().len(), 3);
    let after = session.load_session().unwrap();
    let summary_leaf = after.leaf.clone().unwrap();
    assert_ne!(summary_leaf, second_user_id);
    let summary_entry = after.get(&summary_leaf).unwrap();
    assert_eq!(
        summary_entry.parent_id.as_deref(),
        Some(second_user_id.as_str())
    );
    assert_eq!(
        summary_entry.kind,
        EntryKind::BranchSummary {
            summary: "switch summary".into(),
            from_leaf: Some(old_leaf),
        }
    );
    assert_eq!(
        session.project().unwrap(),
        vec![
            Message::user("first"),
            Message::assistant_text("one"),
            Message::user("second"),
            Message::user("[branch summary]\nswitch summary"),
        ]
    );

    assert_eq!(
        run(&mut session, "continued").await,
        AgentEndReason::Completed
    );
    let request = &provider.requests()[3];
    assert!(
        request
            .messages
            .contains(&Message::user("[branch summary]\nswitch summary")),
        "{:?}",
        request.messages
    );
    assert!(!request.messages.contains(&Message::assistant_text("two")));
    let projected = session.project().unwrap();
    assert_eq!(
        projected[3],
        Message::user("[branch summary]\nswitch summary")
    );
    assert_eq!(projected[4], Message::user("continued"));
    assert_eq!(projected[5], Message::assistant_text("after switch"));

    // `session/fork` keeps generating its branch summary.
    let fork_summary = session.fork(&second_user_id).await.unwrap();
    assert_eq!(fork_summary.as_deref(), Some("fork summary"));
    assert_eq!(provider.requests().len(), 5);
    let projected = session.project().unwrap();
    assert_eq!(
        projected,
        vec![
            Message::user("first"),
            Message::assistant_text("one"),
            Message::user("second"),
            Message::user("[branch summary]\nfork summary"),
        ]
    );
}

#[tokio::test]
async fn backend_switch_leaf_wires_both_flags_and_rejects_unknown_targets() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
        assistant_text("switch summary"),
    ]));
    let factory = app_server_factory(workspace.clone(), test_config(), Some(provider.clone()));
    let mut backend = factory(BackendRequest::default()).unwrap();
    assert_eq!(
        run_backend_turn(&mut backend, "first").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_backend_turn(&mut backend, "second").await,
        AgentEndReason::Completed
    );
    let session_id = backend.session_id();
    let loaded = backend.store().load(&session_id).unwrap();
    let users = message_entry_ids(&loaded, Role::User);
    let first_user_id = users[0].clone();
    let second_user_id = users[1].clone();
    let old_leaf = loaded.leaf.clone().unwrap();

    let summary = backend
        .control_facet_mut()
        .expect("control facet")
        .switch_leaf(&second_user_id, true)
        .await
        .unwrap();
    assert_eq!(summary.as_deref(), Some("switch summary"));
    assert_eq!(provider.requests().len(), 3);
    let after = backend.store().load(&session_id).unwrap();
    let summary_leaf = after.leaf.clone().unwrap();
    assert_ne!(summary_leaf, second_user_id);
    assert_eq!(
        after.get(&summary_leaf).unwrap().parent_id.as_deref(),
        Some(second_user_id.as_str())
    );
    assert_eq!(
        after.get(&summary_leaf).unwrap().kind,
        EntryKind::BranchSummary {
            summary: "switch summary".into(),
            from_leaf: Some(old_leaf),
        }
    );

    let summary = backend
        .control_facet_mut()
        .expect("control facet")
        .switch_leaf(&first_user_id, false)
        .await
        .unwrap();
    assert_eq!(summary, None);
    assert_eq!(
        provider.requests().len(),
        3,
        "summarize=false must not call the provider"
    );
    let after = backend.store().load(&session_id).unwrap();
    assert_eq!(after.leaf.as_deref(), Some(first_user_id.as_str()));
    assert_eq!(after.project().unwrap(), vec![Message::user("first")]);

    let error = backend
        .control_facet_mut()
        .expect("control facet")
        .switch_leaf("missing-entry", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}
