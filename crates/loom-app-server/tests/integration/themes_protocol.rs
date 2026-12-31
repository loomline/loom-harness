use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_artifacts::{BlobStore, FileBlobStore};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PermissionBroker,
};
use loom_protocol::results::{CommandRunResult, ResourceReloadResult, ThemeDescriptor};
use loom_protocol::{SessionEvent, methods};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

struct ThemeTestBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    themes: Arc<Mutex<Vec<ThemeDescriptor>>>,
    turn_themes: Option<Vec<ThemeDescriptor>>,
}

#[async_trait]
impl SessionBackend for ThemeTestBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("test-model".to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store)
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        if let Some(next) = self.turn_themes.take() {
            *self.themes.lock().unwrap() = next;
        }
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn themes(&self) -> Vec<ThemeDescriptor> {
        self.themes.lock().unwrap().clone()
    }

    fn command_facet(&self) -> Option<&dyn loom_app_server::CommandFacet> {
        Some(self)
    }

    fn command_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::CommandFacet> {
        Some(self)
    }

    async fn reload_resources(
        &mut self,
        _session_id: &str,
    ) -> Result<ResourceReloadResult, LoomError> {
        Ok(ResourceReloadResult {
            added: Vec::new(),
            updated: Vec::new(),
            removed: Vec::new(),
            invalid: Vec::new(),
            generation: 2,
            diagnostics: Vec::new(),
            model_index_changed: false,
            commands_changed: false,
        })
    }
}

#[async_trait]
impl loom_app_server::CommandFacet for ThemeTestBackend {
    async fn run_command(
        &mut self,
        _session_id: &str,
        _name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        *self.themes.lock().unwrap() = vec![ThemeDescriptor {
            name: "cmd-theme".to_string(),
            description: Some("Updated by command".to_string()),
            data: json!({"base": "dark", "accent": "#22c55e"}),
        }];
        Ok(CommandRunResult::display("themes updated"))
    }
}

async fn send_rpc(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    id: u64,
    method: &str,
    params: Value,
) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let line = format!("{payload}\n");
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_response(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    expected_id: u64,
) -> (Value, Vec<SessionEvent>) {
    let mut events = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "server closed unexpectedly");
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return (msg, events);
        }
        if msg.get("method").and_then(Value::as_str) == Some("session/event") {
            let event: SessionEvent =
                serde_json::from_value(msg["params"]["event"].clone()).unwrap();
            events.push(event);
        }
    }
}

#[tokio::test]
async fn snapshot_includes_themes_and_resource_reload_emits_themes_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(tmp.path().join("sessions")));
    let blobs: Arc<dyn BlobStore> = Arc::new(FileBlobStore::for_dir(tmp.path().join("blobs")));
    let themes = Arc::new(Mutex::new(vec![ThemeDescriptor {
        name: "nord".to_string(),
        description: Some("Nord palette".to_string()),
        data: json!({"base": "dark", "accent": "#88c0d0"}),
    }]));

    let factory_store = Arc::clone(&store);
    let factory_themes = Arc::clone(&themes);
    let factory: BackendFactory = Arc::new(move |_req: BackendRequest| {
        let session_id = factory_store.create().unwrap().id;
        Ok(Box::new(ThemeTestBackend {
            session_id,
            store: Arc::clone(&factory_store),
            themes: Arc::clone(&factory_themes),
            turn_themes: None,
        }))
    });

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut reader = BufReader::new(client_read);

    let config = ServerConfig::new(blobs);
    let server =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });

    send_rpc(
        &mut client_write,
        1,
        methods::INITIALIZE,
        json!({
            "protocol_version": 1,
            "client_info": {"name": "theme-test", "version": "0.1.0"}
        }),
    )
    .await;
    let (init_resp, _) = recv_response(&mut reader, 1).await;
    assert!(init_resp.get("error").is_none(), "{init_resp}");

    send_rpc(&mut client_write, 2, methods::SESSION_CREATE, json!({})).await;
    let (create_resp, _) = recv_response(&mut reader, 2).await;
    let session_id = create_resp["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    send_rpc(
        &mut client_write,
        3,
        methods::SESSION_LOAD,
        json!({"session_id": session_id}),
    )
    .await;
    let (load_resp, _) = recv_response(&mut reader, 3).await;
    assert_eq!(load_resp["result"]["snapshot"]["themes"][0]["name"], "nord");

    let next_theme = ThemeDescriptor {
        name: "solar".to_string(),
        description: Some("Solar light".to_string()),
        data: json!({"base": "light", "accent": "#b58900"}),
    };
    *themes.lock().unwrap() = vec![next_theme.clone()];

    send_rpc(
        &mut client_write,
        4,
        methods::RESOURCE_RELOAD,
        json!({"session_id": session_id}),
    )
    .await;
    let (reload_resp, mut events) = recv_response(&mut reader, 4).await;
    assert!(reload_resp.get("error").is_none(), "{reload_resp}");

    let mut saw_themes_changed = events.iter().any(|event| {
        matches!(event, SessionEvent::ThemesChanged { themes } if themes == std::slice::from_ref(&next_theme))
    });
    while !saw_themes_changed {
        let mut line = String::new();
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reader.read_line(&mut line),
        )
        .await
        .expect("timed out waiting for themes_changed")
        .unwrap();
        assert!(n > 0);
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/event") {
            let event: SessionEvent =
                serde_json::from_value(msg["params"]["event"].clone()).unwrap();
            if matches!(event, SessionEvent::ThemesChanged { ref themes } if themes == std::slice::from_ref(&next_theme))
            {
                saw_themes_changed = true;
            }
            events.push(event);
        }
    }
    assert!(saw_themes_changed);

    // Reloading again with identical themes must not emit a duplicate themes_changed.
    send_rpc(
        &mut client_write,
        5,
        methods::RESOURCE_RELOAD,
        json!({"session_id": session_id}),
    )
    .await;
    let (_reload2, events2) = recv_response(&mut reader, 5).await;
    assert!(
        !events2
            .iter()
            .any(|event| matches!(event, SessionEvent::ThemesChanged { .. })),
        "unchanged themes must not emit themes_changed: {events2:?}"
    );

    drop(client_write);
    drop(reader);
    let _ = server.await;
}

async fn wait_for_themes_changed(
    reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    initial_events: Vec<SessionEvent>,
    expected: &[ThemeDescriptor],
) {
    if initial_events
        .iter()
        .any(|event| matches!(event, SessionEvent::ThemesChanged { themes } if themes == expected))
    {
        return;
    }
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reader.read_line(&mut line),
        )
        .await
        .expect("timed out waiting for themes_changed")
        .unwrap();
        assert!(n > 0, "server closed before emitting themes_changed");
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/event") {
            let event: SessionEvent =
                serde_json::from_value(msg["params"]["event"].clone()).unwrap();
            if matches!(event, SessionEvent::ThemesChanged { ref themes } if themes == expected) {
                return;
            }
        }
    }
}

#[tokio::test]
async fn command_run_and_turn_refresh_snapshot_themes_and_emit_themes_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(tmp.path().join("sessions")));
    let blobs: Arc<dyn BlobStore> = Arc::new(FileBlobStore::for_dir(tmp.path().join("blobs")));
    let themes = Arc::new(Mutex::new(vec![ThemeDescriptor {
        name: "initial".to_string(),
        description: None,
        data: json!({"base": "dark"}),
    }]));
    let turn_theme = ThemeDescriptor {
        name: "turn-theme".to_string(),
        description: Some("Updated by turn".to_string()),
        data: json!({"base": "light", "accent": "#ef4444"}),
    };
    let expected_cmd_theme = ThemeDescriptor {
        name: "cmd-theme".to_string(),
        description: Some("Updated by command".to_string()),
        data: json!({"base": "dark", "accent": "#22c55e"}),
    };

    let factory_store = Arc::clone(&store);
    let factory_themes = Arc::clone(&themes);
    let factory_turn_theme = turn_theme.clone();
    let factory: BackendFactory = Arc::new(move |_req: BackendRequest| {
        let session_id = factory_store.create().unwrap().id;
        Ok(Box::new(ThemeTestBackend {
            session_id,
            store: Arc::clone(&factory_store),
            themes: Arc::clone(&factory_themes),
            turn_themes: Some(vec![factory_turn_theme.clone()]),
        }))
    });

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut reader = BufReader::new(client_read);

    let config = ServerConfig::new(blobs);
    let server =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });

    send_rpc(
        &mut client_write,
        1,
        methods::INITIALIZE,
        json!({
            "protocol_version": 1,
            "client_info": {"name": "theme-test", "version": "0.1.0"}
        }),
    )
    .await;
    let (init_resp, _) = recv_response(&mut reader, 1).await;
    assert!(init_resp.get("error").is_none(), "{init_resp}");

    send_rpc(&mut client_write, 2, methods::SESSION_CREATE, json!({})).await;
    let (create_resp, _) = recv_response(&mut reader, 2).await;
    let session_id = create_resp["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    send_rpc(
        &mut client_write,
        3,
        methods::SESSION_LOAD,
        json!({"session_id": session_id}),
    )
    .await;
    let (load_resp, _) = recv_response(&mut reader, 3).await;
    assert_eq!(
        load_resp["result"]["snapshot"]["themes"][0]["name"],
        "initial"
    );

    send_rpc(
        &mut client_write,
        4,
        methods::COMMAND_RUN,
        json!({"session_id": session_id, "name": "refresh-themes", "arguments": ""}),
    )
    .await;
    let (cmd_resp, cmd_events) = recv_response(&mut reader, 4).await;
    assert!(cmd_resp.get("error").is_none(), "{cmd_resp}");
    wait_for_themes_changed(
        &mut reader,
        cmd_events,
        std::slice::from_ref(&expected_cmd_theme),
    )
    .await;

    send_rpc(
        &mut client_write,
        5,
        methods::SESSION_LOAD,
        json!({"session_id": session_id}),
    )
    .await;
    let (load_after_cmd, _) = recv_response(&mut reader, 5).await;
    assert_eq!(
        load_after_cmd["result"]["snapshot"]["themes"][0]["name"],
        "cmd-theme"
    );

    send_rpc(
        &mut client_write,
        6,
        methods::SESSION_PROMPT,
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "trigger theme change"}],
            "streaming_behavior": "follow_up"
        }),
    )
    .await;
    let (prompt_resp, prompt_events) = recv_response(&mut reader, 6).await;
    assert!(prompt_resp.get("error").is_none(), "{prompt_resp}");
    wait_for_themes_changed(
        &mut reader,
        prompt_events,
        std::slice::from_ref(&turn_theme),
    )
    .await;

    send_rpc(
        &mut client_write,
        7,
        methods::SESSION_LOAD,
        json!({"session_id": session_id}),
    )
    .await;
    let (load_after_turn, _) = recv_response(&mut reader, 7).await;
    assert_eq!(
        load_after_turn["result"]["snapshot"]["themes"][0]["name"],
        "turn-theme"
    );

    drop(client_write);
    drop(reader);
    let _ = server.await;
}
