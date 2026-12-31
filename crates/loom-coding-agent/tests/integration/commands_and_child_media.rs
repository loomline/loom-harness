use crate::app_server_support;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::app_server_support::{Client, test_config};
use base64::Engine as _;
use loom_app_server::{
    BackendCapabilities, BackendFactory, ServerConfig, SessionOwnershipRegistry, serve,
};
use loom_coding_agent::app_server::{SubagentHostRegistry, app_server_factory_with_registry};
use loom_coding_agent::session::SessionOptions;
use loom_core::{
    ContentBlock, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream, Role,
};
use loom_protocol::methods;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, SubagentDefinition};
use serde_json::json;

#[derive(Clone)]
struct RecordingProvider {
    turns: Arc<Mutex<VecDeque<Vec<ModelEvent>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl RecordingProvider {
    fn new(turns: Vec<Vec<ModelEvent>>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        "recording"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let events = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![ModelEvent::Message(Message::assistant_text("ok"))]);
        Box::pin(futures::stream::iter(events))
    }
}

fn tiny_png_bytes() -> Vec<u8> {
    let mut img = image::RgbaImage::new(2, 2);
    for px in img.pixels_mut() {
        *px = image::Rgba([255, 0, 0, 255]);
    }
    let mut out = Vec::new();
    let dyn_img = image::DynamicImage::ImageRgba8(img);
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("encode png");
    out
}

#[tokio::test]
async fn tasks_command_does_not_override_local_and_child_lists_model_and_accepts_parent_media() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let provider = Arc::new(RecordingProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("saw image"))],
        vec![ModelEvent::Message(Message::assistant_text(
            "saw media only",
        ))],
    ]));
    let blob_store: Arc<dyn loom_artifacts::BlobStore> =
        Arc::new(loom_testing::MemoryBlobStore::new());
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let caps = BackendCapabilities {
        attachments: true,
        media: vec![loom_core::MediaKind::Image, loom_core::MediaKind::File],
        ..BackendCapabilities::default()
    };
    let server_config = ServerConfig::new(blob_store.clone())
        .with_ownership(ownership)
        .with_store(store.clone())
        .with_capabilities(caps);
    let options = SessionOptions::new()
        .with_config_dir(config_dir)
        .with_session_store(store.clone())
        .with_blob_store(blob_store);
    let mut cfg = test_config();
    cfg.provider = Some("openai".to_string());
    cfg.model = Some("test-vision".to_string());
    cfg.providers.insert(
        "openai".to_string(),
        loom_runtime::ProviderSettings {
            kind: "openai".to_string(),
            models: vec![loom_runtime::ProviderModelConfig {
                id: "test-vision".to_string(),
                supports_images: Some(true),
                ..loom_runtime::ProviderModelConfig::default()
            }],
            ..loom_runtime::ProviderSettings::default()
        },
    );
    let factory: BackendFactory = app_server_factory_with_registry(
        workspace.clone(),
        cfg,
        Some(provider.clone()),
        options,
        registry.clone(),
    );
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _server = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    let mut client = Client::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Parent command/list exposes `/tasks` with `overrides_local: false`
    // so TUI keeps its lock-free local Tasks modal.
    let parent_cmds = client
        .call(methods::COMMAND_LIST, json!({"session_id": parent_id}))
        .await;
    let tasks = parent_cmds["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cmd| cmd["name"] == "tasks")
        .expect("parent command list includes tasks");
    assert!(!tasks["overrides_local"].as_bool().unwrap_or(false));

    // 2. Spawn a child session and check its command/list includes `/model`.
    let host = registry
        .host_for_parent(&parent_id)
        .expect("parent host registered");
    let mut def = SubagentDefinition::named("viewer");
    def.description = "inspects images".to_string();
    def.tools = Some(vec!["read".to_string()]);
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("viewer")
        .with_definition(def);
    let child_id = host
        .spawn_child_with_worktree(spec, false)
        .await
        .expect("spawn child")
        .child_session_id;
    host.runtime().ensure_tracked_child(
        &child_id,
        loom_subagent::TrackedChildMeta::new(&parent_id, None, 1, Some("viewer".to_string())),
        loom_subagent::ChildState::Idle,
        loom_subagent::ChildPhase::Finished,
    );

    client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    let child_cmds = client
        .call(methods::COMMAND_LIST, json!({"session_id": child_id}))
        .await;
    let child_model = child_cmds["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|cmd| cmd["name"] == "model")
        .expect("child command list must include /model");
    assert_eq!(child_model["action"]["kind"], "pick_model");

    // 3. Upload a valid PNG owned by the parent session.
    let png = tiny_png_bytes();
    let sha256 = app_server_support::sha256_hex(&png);
    let upload_id = "upload-dot-1".to_string();
    client
        .call(
            methods::ATTACHMENT_BEGIN,
            json!({
                "upload_id": upload_id,
                "session_id": parent_id,
                "name": "dot.png",
                "mime": "image/png",
                "total_bytes": png.len(),
                "total_chunks": 1,
                "sha256": sha256,
            }),
        )
        .await;
    client
        .call(
            methods::ATTACHMENT_CHUNK,
            json!({
                "upload_id": upload_id,
                "chunk_index": 0,
                "data_base64": base64::engine::general_purpose::STANDARD.encode(&png),
            }),
        )
        .await;
    let commit = client
        .call(methods::ATTACHMENT_COMMIT, json!({"upload_id": upload_id}))
        .await;
    let mut attachment_item = commit["ref"].clone();
    attachment_item
        .as_object_mut()
        .expect("attachment ref object")
        .insert("type".to_string(), json!("attachment"));

    // 4. Prompt child session directly (ChildCodingSessionBackend::run_turn)
    // with parent-owned image + text; verify media survives into the child
    // transcript and provider request, and wake callback is registered.
    client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "streaming_behavior": "follow_up",
                "content": [
                    {"type": "text", "text": "describe this dot"},
                    attachment_item.clone(),
                ],
            }),
        )
        .await;
    let events = client.until_agent_end().await;

    let session = store.load(&child_id).expect("load child session");
    let has_media_user_msg = session.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::Message { message }
                if message.role == Role::User
                    && message.content.iter().any(|b| matches!(b, ContentBlock::Media { .. }))
        )
    });
    assert!(
        has_media_user_msg,
        "child transcript must persist ContentBlock::Media"
    );

    let reqs = provider.requests();
    assert!(
        !reqs.is_empty(),
        "provider got no requests; events: {events:?}"
    );
    let req_has_media = reqs[0].messages.iter().any(|m| {
        m.role == Role::User
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Media { .. }))
    });
    assert!(
        req_has_media,
        "child provider request must include ContentBlock::Media"
    );

    // 5. Media-only prompt routed through CodingSubsessionControl
    // (parent_session_id set) wakes the idle child via ChildInputWakeCallback
    // and forwards ContentBlock::Media without stripping it.
    let _ = app_server_support::wait_idle(&mut client, &child_id).await;
    client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "streaming_behavior": "follow_up",
                "content": [attachment_item],
            }),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if provider.requests().len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("woken child provider received media-only prompt");
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    let second_has_media = reqs[1].messages.last().is_some_and(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Media { .. }))
    });
    assert!(
        second_has_media,
        "media-only prompt must forward ContentBlock::Media to child provider"
    );
}

#[tokio::test]
async fn steering_running_child_with_artifact_png_authorizes_and_delivers_media() {
    use futures::StreamExt;
    use tokio::sync::Notify;

    struct BlockingProvider {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        requests: Arc<Mutex<Vec<ModelRequest>>>,
    }

    impl ModelProvider for BlockingProvider {
        fn name(&self) -> &str {
            "blocking"
        }

        fn stream(&self, request: ModelRequest) -> ModelStream {
            self.requests.lock().unwrap().push(request);
            let call_count = self.requests.lock().unwrap().len();
            if call_count == 1 {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(
                    futures::stream::once(async move {
                        entered.notify_one();
                        release.notified().await;
                        vec![ModelEvent::Message(Message::assistant(vec![
                            ContentBlock::ToolCall {
                                id: "t1".to_string(),
                                name: "read".to_string(),
                                arguments: json!({"path": "missing"}),
                                arguments_error: None,
                            },
                        ]))]
                    })
                    .flat_map(futures::stream::iter),
                )
            } else {
                Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                    Message::assistant_text("got steered image"),
                )]))
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(BlockingProvider {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        requests: Arc::clone(&requests),
    });

    let blob_store: Arc<dyn loom_artifacts::BlobStore> =
        Arc::new(loom_testing::MemoryBlobStore::new());
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let options = SessionOptions::new()
        .with_config_dir(config_dir)
        .with_session_store(store.clone())
        .with_blob_store(blob_store.clone());
    let mut cfg = test_config();
    cfg.provider = Some("openai".to_string());
    cfg.model = Some("test-vision".to_string());
    cfg.providers.insert(
        "openai".to_string(),
        loom_runtime::ProviderSettings {
            kind: "openai".to_string(),
            models: vec![loom_runtime::ProviderModelConfig {
                id: "test-vision".to_string(),
                supports_images: Some(true),
                ..loom_runtime::ProviderModelConfig::default()
            }],
            ..loom_runtime::ProviderSettings::default()
        },
    );
    let factory: BackendFactory = app_server_factory_with_registry(
        workspace.clone(),
        cfg,
        Some(provider),
        options,
        registry.clone(),
    );
    let caps = BackendCapabilities {
        attachments: true,
        media: vec![loom_core::MediaKind::Image, loom_core::MediaKind::File],
        ..BackendCapabilities::default()
    };
    let server_config = ServerConfig::new(blob_store.clone())
        .with_ownership(ownership)
        .with_store(store.clone())
        .with_capabilities(caps);
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _server = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    let mut client = Client::new(client_io);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry
        .host_for_parent(&parent_id)
        .expect("parent host registered");
    let mut def = SubagentDefinition::named("viewer");
    def.description = "inspects images".to_string();
    def.tools = Some(vec!["read".to_string()]);
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("viewer")
        .with_definition(def);
    let bg_handle = host
        .delegate_background(spec, "start", false, None)
        .await
        .expect("delegate background child");
    let child_id = bg_handle.child_session_id;
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("background child reached first provider call");

    // Upload a PNG artifact owned by the parent session and steer the running child with it.
    let png = tiny_png_bytes();
    let sha256 = app_server_support::sha256_hex(&png);
    let upload_id = "upload-steer-1".to_string();
    client
        .call(
            methods::ATTACHMENT_BEGIN,
            json!({
                "upload_id": upload_id,
                "session_id": parent_id,
                "name": "steer.png",
                "mime": "image/png",
                "total_bytes": png.len(),
                "total_chunks": 1,
                "sha256": sha256,
            }),
        )
        .await;
    client
        .call(
            methods::ATTACHMENT_CHUNK,
            json!({
                "upload_id": upload_id,
                "chunk_index": 0,
                "data_base64": base64::engine::general_purpose::STANDARD.encode(&png),
            }),
        )
        .await;
    let commit = client
        .call(methods::ATTACHMENT_COMMIT, json!({"upload_id": upload_id}))
        .await;
    let mut attachment_item = commit["ref"].clone();
    attachment_item
        .as_object_mut()
        .expect("attachment ref object")
        .insert("type".to_string(), json!("attachment"));

    let prompt_res = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "streaming_behavior": "steer",
                "content": [
                    {"type": "text", "text": "look at this steered image"},
                    attachment_item,
                ],
            }),
        )
        .await;
    assert_eq!(prompt_res["queued"], json!(true));

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if requests.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steered background child received second provider request");

    let reqs = requests.lock().unwrap();
    assert!(reqs.len() >= 2, "expected steered second provider request");
    let has_resolved_image = reqs[1].messages.iter().any(|m| {
        m.role == Role::User
            && m.content.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::Media {
                        source: loom_core::MediaSource::Base64 { .. },
                        ..
                    }
                )
            })
    });
    assert!(
        has_resolved_image,
        "steered artifact PNG must be authorized and materialized to Base64 for the child provider"
    );
}
