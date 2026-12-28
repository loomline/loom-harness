mod common;

use std::path::Path;
use std::sync::Arc;

use common::{
    RunBehavior, TestEnv, create_session, prompt_params, spawn_server, spawn_server_with,
};
use loom_app_server::error::map_loom_error;
use loom_app_server::search::{SearchLimits, search_workspace};
use loom_app_server::server::{ActiveSearch, ConnectionState, Outbound};
use loom_app_server::{BackendFactory, BackendRequest, ServerConfig};
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_protocol::WorkspaceInfo;
use loom_protocol::error_codes;
use loom_protocol::jsonrpc::Request;
use loom_protocol::{SessionEvent, methods};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::mpsc;

fn write(root: &Path, rel: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, "contents").unwrap();
}

fn workspace_config(env: &TestEnv, root: &Path) -> ServerConfig {
    env.server_config().with_workspace(WorkspaceInfo {
        root: root.to_string_lossy().into_owned(),
        name: Some("ws".into()),
    })
}

fn assert_reason(error: &Value, code: i64, reason: &str) {
    assert_eq!(error["code"], code, "{error}");
    assert_eq!(error["data"]["kind"], "invalid_request", "{error}");
    assert_eq!(error["data"]["details"]["reason"], reason, "{error}");
}

fn unused_factory() -> BackendFactory {
    Arc::new(|_request: BackendRequest| Err(LoomError::new(ErrorKind::Internal, "backend unused")))
}

async fn dispatch_response(
    state: &Arc<ConnectionState>,
    rx: &mut mpsc::Receiver<Outbound>,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    loom_app_server::handlers::dispatch(
        state.clone(),
        Request::new(id, method).with_params(params),
    )
    .await;
    match rx.recv().await.expect("outbound message") {
        Outbound::Response(response) => serde_json::to_value(response).unwrap(),
        other => panic!("unexpected outbound message: {other:?}"),
    }
}

fn direct_state(config: ServerConfig) -> (Arc<ConnectionState>, mpsc::Receiver<Outbound>) {
    let (tx, rx) = mpsc::channel(16);
    let state = Arc::new(ConnectionState::new(config, unused_factory(), tx));
    state.mark_initialized();
    (state, rx)
}

#[tokio::test]
async fn search_returns_ranked_relative_matches_and_indices() {
    let env = TestEnv::new(vec![]);
    let ws = tempdir().unwrap();
    write(ws.path(), "main.rs");
    write(ws.path(), "src/main.rs");
    write(ws.path(), "src/domain.rs");
    let (mut client, _handle) =
        spawn_server_with(&env, workspace_config(&env, ws.path()), 64 * 1024);
    let initialized = client.initialize().await;
    let advertised = initialized["capabilities"]["methods"]
        .as_array()
        .expect("methods array");
    let advertised: Vec<&str> = advertised.iter().filter_map(Value::as_str).collect();
    // Single-agent defaults omit the 9 opt-in board/artifact/task methods.
    assert_eq!(advertised.len(), methods::ALL.len() - 9);
    assert!(advertised.contains(&methods::FILES_SEARCH));
    assert!(advertised.contains(&methods::FILES_SEARCH_CANCEL));
    assert!(!advertised.contains(&methods::BOARD_LIST));
    assert!(!advertised.contains(&methods::ARTIFACT_LIST));

    let result = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "s1", "query": "main"}),
        )
        .await;
    assert_eq!(result["search_id"], "s1");
    assert_eq!(result["query"], "main");
    assert_eq!(result["truncated"], false);
    let matches = result["matches"].as_array().expect("matches array");
    let paths: Vec<&str> = matches
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["main.rs", "src/main.rs", "src/domain.rs"]);
    assert_eq!(matches[0]["indices"], json!([0, 1, 2, 3]));
    assert_eq!(matches[1]["indices"], json!([4, 5, 6, 7]));
    assert_eq!(matches[2]["indices"], json!([6, 7, 8, 9]));
    let scores: Vec<i64> = matches
        .iter()
        .map(|m| m["score"].as_i64().expect("numeric score"))
        .collect();
    assert!(scores[0] > scores[1] && scores[1] > scores[2]);

    let blank = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "blank", "query": "  \t "}),
        )
        .await;
    assert_eq!(blank["search_id"], "blank");
    assert_eq!(blank["query"], "  \t ");
    assert_eq!(blank["matches"], json!([]));
    assert_eq!(blank["truncated"], false);
}

#[tokio::test]
async fn configured_custom_state_dir_is_skipped_by_server_search() {
    let env = TestEnv::new(vec![]);
    let ws = tempdir().unwrap();
    write(ws.path(), ".agent-state/secret.txt");
    write(ws.path(), "visible.txt");
    let config =
        workspace_config(&env, ws.path()).with_ignored_search_names([".agent-state".to_string()]);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;

    let result = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "s", "query": "secret"}),
        )
        .await;
    assert_eq!(result["matches"], json!([]));
    let visible = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "v", "query": "visible"}),
        )
        .await;
    let paths: Vec<&str> = visible["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["visible.txt"]);
}

#[tokio::test]
async fn default_limit_is_fifty_and_max_limit_bounds_results() {
    let env = TestEnv::new(vec![]);
    let ws = tempdir().unwrap();
    for index in 0..60 {
        write(ws.path(), &format!("many/item-{index:02}.txt"));
    }
    let (mut client, _handle) =
        spawn_server_with(&env, workspace_config(&env, ws.path()), 64 * 1024);
    client.initialize().await;

    let defaulted = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "d", "query": "item-"}),
        )
        .await;
    assert_eq!(defaulted["matches"].as_array().unwrap().len(), 50);
    assert_eq!(defaulted["truncated"], true);

    let sixty = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "six", "query": "item-", "limit": 60}),
        )
        .await;
    assert_eq!(sixty["matches"].as_array().unwrap().len(), 60);
    assert_eq!(sixty["truncated"], false);

    let maxed = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "max", "query": "item-", "limit": 200}),
        )
        .await;
    assert_eq!(maxed["matches"].as_array().unwrap().len(), 60);
    assert_eq!(maxed["truncated"], false);
}

#[tokio::test]
async fn invalid_params_and_workspace_state_are_structured_errors() {
    let env = TestEnv::new(vec![]);
    let ws = tempdir().unwrap();
    write(ws.path(), "main.rs");
    let (mut client, _handle) =
        spawn_server_with(&env, workspace_config(&env, ws.path()), 64 * 1024);
    client.initialize().await;

    let zero = client
        .call_err(
            methods::FILES_SEARCH,
            json!({"search_id": "a", "query": "main", "limit": 0}),
        )
        .await;
    assert_reason(&zero, -32602, "invalid_limit");
    assert_eq!(zero["data"]["details"]["limit"], 0);
    let too_high = client
        .call_err(
            methods::FILES_SEARCH,
            json!({"search_id": "a", "query": "main", "limit": 201}),
        )
        .await;
    assert_reason(&too_high, -32602, "invalid_limit");
    let blank_id = client
        .call_err(
            methods::FILES_SEARCH,
            json!({"search_id": "   ", "query": "main"}),
        )
        .await;
    assert_reason(&blank_id, -32602, "empty_search_id");
    let long_query = "a".repeat(513);
    let too_long = client
        .call_err(
            methods::FILES_SEARCH,
            json!({"search_id": "a", "query": long_query}),
        )
        .await;
    assert_reason(&too_long, -32602, "query_too_long");
    assert_eq!(too_long["data"]["details"]["max_query_bytes"], 512);
    let missing = client
        .call_err(methods::FILES_SEARCH, json!({"query": "main"}))
        .await;
    assert_eq!(missing["code"], -32602);
    let cancel_blank = client
        .call_err(methods::FILES_SEARCH_CANCEL, json!({"search_id": "  "}))
        .await;
    assert_reason(&cancel_blank, -32602, "empty_search_id");

    let unknown = client
        .call(
            methods::FILES_SEARCH_CANCEL,
            json!({"search_id": "never-started"}),
        )
        .await;
    assert_eq!(
        unknown,
        json!({"search_id": "never-started", "cancelled": false})
    );
    let unknown_again = client
        .call(
            methods::FILES_SEARCH_CANCEL,
            json!({"search_id": "never-started"}),
        )
        .await;
    assert_eq!(
        unknown_again,
        json!({"search_id": "never-started", "cancelled": false})
    );

    // Without configured workspace metadata the optional search methods are
    // not advertised and requests fail as unknown methods.
    let no_workspace_env = TestEnv::new(vec![]);
    let (mut no_workspace, _handle) = spawn_server(&no_workspace_env);
    let initialized = no_workspace.initialize().await;
    let advertised = initialized["capabilities"]["methods"]
        .as_array()
        .expect("methods array");
    assert!(
        !advertised
            .iter()
            .any(|method| method == methods::FILES_SEARCH)
    );
    assert!(
        !advertised
            .iter()
            .any(|method| method == methods::FILES_SEARCH_CANCEL)
    );
    let missing_workspace = no_workspace
        .call_err(
            methods::FILES_SEARCH,
            json!({"search_id": "a", "query": "main"}),
        )
        .await;
    assert_eq!(missing_workspace["code"], -32601);

    // A workspace root that is missing or not a directory is invalid state.
    let missing_root = ws.path().join("does-not-exist");
    let (mut client, _handle) =
        spawn_server_with(&env, workspace_config(&env, &missing_root), 64 * 1024);
    client.initialize().await;
    let invalid_root = client
        .call_err(
            methods::FILES_SEARCH,
            json!({"search_id": "a", "query": "main"}),
        )
        .await;
    assert_reason(&invalid_root, -32003, "workspace_root_invalid");
}

#[tokio::test]
async fn search_works_without_a_session_and_during_an_active_turn() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let ws = tempdir().unwrap();
    write(ws.path(), "src/main.rs");
    let (mut client, _handle) =
        spawn_server_with(&env, workspace_config(&env, ws.path()), 64 * 1024);
    client.initialize().await;

    let before_session = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "no-session", "query": "main"}),
        )
        .await;
    assert_eq!(before_session["matches"][0]["path"], "src/main.rs");

    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hold", "follow_up"),
        )
        .await;
    client
        .events_until(|params| matches!(params.event, SessionEvent::MessageDelta { .. }))
        .await;

    let during_turn = client
        .call(
            methods::FILES_SEARCH,
            json!({"search_id": "during-turn", "query": "main"}),
        )
        .await;
    assert_eq!(during_turn["matches"][0]["path"], "src/main.rs");
    let cancel = client
        .call(
            methods::FILES_SEARCH_CANCEL,
            json!({"search_id": "during-turn"}),
        )
        .await;
    assert_eq!(cancel["cancelled"], false);

    client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    client.until_agent_end().await;
}

#[tokio::test]
async fn pre_registered_search_cancel_cancels_token_and_is_idempotent() {
    let env = TestEnv::new(vec![]);
    let ws = tempdir().unwrap();
    write(ws.path(), "main.rs");
    let (state, mut rx) = direct_state(workspace_config(&env, ws.path()));
    let token = CancellationToken::new();
    state.searches.lock().unwrap().insert(
        "live".into(),
        ActiveSearch {
            id: 0,
            token: token.clone(),
        },
    );

    let reply = dispatch_response(
        &state,
        &mut rx,
        1,
        methods::FILES_SEARCH_CANCEL,
        json!({"search_id": "live"}),
    )
    .await;
    assert_eq!(
        reply["result"],
        json!({"search_id": "live", "cancelled": true})
    );
    assert!(token.is_cancelled());
    assert!(state.searches.lock().unwrap().is_empty());

    let again = dispatch_response(
        &state,
        &mut rx,
        2,
        methods::FILES_SEARCH_CANCEL,
        json!({"search_id": "live"}),
    )
    .await;
    assert_eq!(
        again["result"],
        json!({"search_id": "live", "cancelled": false})
    );

    // A cancelled search token maps through the shared error mapping to the
    // protocol cancelled error.
    let error = search_workspace(ws.path(), "main", 50, &token, &SearchLimits::default())
        .expect_err("cancelled token must fail");
    assert_eq!(error.kind, ErrorKind::Cancelled);
    let mapped = map_loom_error(error, error_codes::INTERNAL_ERROR);
    assert_eq!(mapped.code, error_codes::CANCELLED);
}

#[tokio::test]
async fn duplicate_active_search_id_is_rejected_and_completion_cleans_up() {
    let env = TestEnv::new(vec![]);
    let ws = tempdir().unwrap();
    write(ws.path(), "main.rs");
    let (state, mut rx) = direct_state(workspace_config(&env, ws.path()));
    let existing = CancellationToken::new();
    state.searches.lock().unwrap().insert(
        "dup".into(),
        ActiveSearch {
            id: 0,
            token: existing.clone(),
        },
    );

    let duplicate = dispatch_response(
        &state,
        &mut rx,
        1,
        methods::FILES_SEARCH,
        json!({"search_id": "dup", "query": "main"}),
    )
    .await;
    assert_eq!(duplicate["error"]["code"], -32003);
    assert_eq!(duplicate["error"]["data"]["kind"], "invalid_request");
    assert_eq!(
        duplicate["error"]["data"]["details"]["reason"],
        "search_already_active"
    );
    assert_eq!(duplicate["error"]["data"]["details"]["search_id"], "dup");
    assert!(!existing.is_cancelled());
    assert!(state.searches.lock().unwrap().contains_key("dup"));
    state.searches.lock().unwrap().remove("dup");
    existing.cancel();

    let completed = dispatch_response(
        &state,
        &mut rx,
        2,
        methods::FILES_SEARCH,
        json!({"search_id": "done", "query": "main"}),
    )
    .await;
    assert_eq!(completed["result"]["matches"][0]["path"], "main.rs");
    assert!(state.searches.lock().unwrap().is_empty());

    let blank = dispatch_response(
        &state,
        &mut rx,
        3,
        methods::FILES_SEARCH,
        json!({"search_id": "blank", "query": "   "}),
    )
    .await;
    assert_eq!(blank["result"]["matches"], json!([]));
    assert_eq!(blank["result"]["truncated"], false);
    assert!(state.searches.lock().unwrap().is_empty());

    // Once the previous search completed, the same id can be used again.
    let reused = dispatch_response(
        &state,
        &mut rx,
        4,
        methods::FILES_SEARCH,
        json!({"search_id": "done", "query": "main"}),
    )
    .await;
    assert_eq!(reused["result"]["search_id"], "done");
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}
