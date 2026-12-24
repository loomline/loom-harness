mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{TestEnv, create_session, spawn_server_with};
use loom_app_server::{ArtifactListProvider, BackendCapabilities, BoardProvider};
use loom_artifacts::BlobStore;
use loom_core::LoomError;
use loom_protocol::board::{
    ArtifactListParams, BoardAdjacencyEdgeDto, BoardMarkReadParams, BoardPostDto, BoardPostParams,
    BoardReadParams, BoardReadResult, BoardSummary, NamedArtifactEntry,
};
use loom_protocol::events::SessionEvent;
use loom_protocol::methods;
use serde_json::json;

struct FakeBoardProvider {
    posts: Mutex<Vec<BoardPostDto>>,
    cursors: Mutex<std::collections::HashMap<(String, String), u64>>,
}

impl FakeBoardProvider {
    fn new() -> Self {
        Self {
            posts: Mutex::new(Vec::new()),
            cursors: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

#[async_trait]
impl BoardProvider for FakeBoardProvider {
    async fn list_boards(&self, _session_id: &str) -> Result<Vec<BoardSummary>, LoomError> {
        let posts = self.posts.lock().unwrap();
        let latest_seq = posts.last().map_or(0, |p| p.seq);
        let last_read = self
            .cursors
            .lock()
            .unwrap()
            .get(&("team-a".to_string(), "user".to_string()))
            .copied()
            .unwrap_or(0);
        let unread_count = posts.iter().filter(|p| p.seq > last_read).count();
        Ok(vec![BoardSummary {
            board_id: "team-a".to_string(),
            scope_id: "scope-1".to_string(),
            title: "Team A".to_string(),
            latest_seq,
            unread_count,
        }])
    }

    async fn read_board(&self, params: &BoardReadParams) -> Result<BoardReadResult, LoomError> {
        let all = self.posts.lock().unwrap().clone();
        let member = params.member_id.as_deref().unwrap_or("user");
        let last_read = self
            .cursors
            .lock()
            .unwrap()
            .get(&(params.board_id.clone(), member.to_string()))
            .copied()
            .unwrap_or(0);
        let latest_seq = all.last().map_or(0, |p| p.seq);
        let unread_posts: Vec<&BoardPostDto> = all.iter().filter(|p| p.seq > last_read).collect();
        let unread_from_seq = unread_posts.first().map(|p| p.seq);
        let unread_count = unread_posts.len();

        let mut posts: Vec<BoardPostDto> = all
            .iter()
            .filter(|p| p.board_id == params.board_id)
            .filter(|p| {
                params
                    .sender
                    .as_deref()
                    .is_none_or(|sender| p.sender == sender)
            })
            .filter(|p| {
                params.mention.as_deref().is_none_or(|needle| {
                    let clean = needle.strip_prefix('@').unwrap_or(needle);
                    p.mentions
                        .iter()
                        .any(|m| m.strip_prefix('@').unwrap_or(m) == clean)
                })
            })
            .filter(|p| {
                params.query.as_deref().is_none_or(|q| {
                    let needle = q.to_ascii_lowercase();
                    p.body.to_ascii_lowercase().contains(&needle)
                        || p.sender.to_ascii_lowercase().contains(&needle)
                })
            })
            .filter(|p| params.after_seq.is_none_or(|after| p.seq > after))
            .cloned()
            .collect();
        if let Some(limit) = params.limit {
            posts.truncate(limit);
        }

        let mut counts: std::collections::BTreeMap<(String, String), usize> =
            std::collections::BTreeMap::new();
        for post in &all {
            for mention in &post.mentions {
                let target = mention.strip_prefix('@').unwrap_or(mention);
                if !target.is_empty() && target != post.sender {
                    *counts
                        .entry((post.sender.clone(), target.to_string()))
                        .or_insert(0) += 1;
                }
            }
        }
        let adjacency = counts
            .into_iter()
            .map(|((from, to), count)| BoardAdjacencyEdgeDto { from, to, count })
            .collect();

        Ok(BoardReadResult {
            board_id: params.board_id.clone(),
            posts,
            unread_from_seq,
            unread_count,
            latest_seq,
            adjacency,
        })
    }

    async fn post_board(&self, params: &BoardPostParams) -> Result<BoardPostDto, LoomError> {
        let mut posts = self.posts.lock().unwrap();
        let seq = posts.last().map_or(1, |p| p.seq + 1);
        let mentions: Vec<String> = params
            .body
            .split_whitespace()
            .filter(|tok| tok.starts_with('@') && tok.len() > 1)
            .map(|tok| tok.trim_end_matches(['.', ',', ':']).to_string())
            .collect();
        let post = BoardPostDto {
            seq,
            post_id: format!("post-{seq}"),
            board_id: params.board_id.clone(),
            sender: params.sender.clone().unwrap_or_else(|| "user".to_string()),
            recipients: Vec::new(),
            mentions,
            body: params.body.clone(),
            reply_to: params.reply_to,
            created_at_ms: 1_700_000_000_000 + seq,
        };
        posts.push(post.clone());
        Ok(post)
    }

    async fn mark_read(&self, params: &BoardMarkReadParams) -> Result<u64, LoomError> {
        self.cursors.lock().unwrap().insert(
            (params.board_id.clone(), params.member_id.clone()),
            params.last_read_seq,
        );
        Ok(params.last_read_seq)
    }
}

struct FakeArtifactListProvider {
    entries: Vec<NamedArtifactEntry>,
}

#[async_trait]
impl ArtifactListProvider for FakeArtifactListProvider {
    async fn list_artifacts(
        &self,
        params: &ArtifactListParams,
    ) -> Result<Vec<NamedArtifactEntry>, LoomError> {
        Ok(self
            .entries
            .iter()
            .filter(|e| {
                params
                    .scope_id
                    .as_deref()
                    .is_none_or(|scope| e.scope_id == scope)
            })
            .filter(|e| params.kind.as_deref().is_none_or(|kind| e.kind == kind))
            .cloned()
            .collect())
    }
}

#[tokio::test]
async fn single_agent_host_disables_boards_and_artifact_list_by_default() {
    let env = TestEnv::new(vec![]);
    let caps = BackendCapabilities::default();
    assert!(!caps.boards);
    assert!(!caps.artifact_list);

    let (mut client, _handle) = spawn_server_with(&env, env.server_config(), 64 * 1024);
    let init = client.initialize().await;
    let methods = init["capabilities"]["methods"].as_array().unwrap();
    for disabled in [
        methods::BOARD_LIST,
        methods::BOARD_READ,
        methods::BOARD_POST,
        methods::BOARD_MARK_READ,
        methods::ARTIFACT_LIST,
    ] {
        assert!(
            !methods.iter().any(|m| m == disabled),
            "default single-agent host must omit {disabled}"
        );
    }

    let board_err = client
        .call_err(methods::BOARD_LIST, json!({ "session_id": "s1" }))
        .await;
    assert_eq!(board_err["code"], -32601);

    let artifact_err = client
        .call_err(methods::ARTIFACT_LIST, json!({ "session_id": "s1" }))
        .await;
    assert_eq!(artifact_err["code"], -32601);
}

#[tokio::test]
async fn secondary_host_runs_board_and_artifact_rpcs_with_live_events() {
    let env = TestEnv::new(vec![]);
    let blob_bytes = b"# Milestone Report\nAll checks passed.\n".to_vec();
    let blob_ref = env.blobs.put(blob_bytes.clone()).await.unwrap();

    let artifact_entry = NamedArtifactEntry {
        id: "ms-1".to_string(),
        scope_id: "scope-1".to_string(),
        name: "report.md".to_string(),
        kind: "milestone".to_string(),
        artifact_id: blob_ref.id.clone(),
        byte_len: blob_ref.bytes as u64,
        media_type: "text/markdown".to_string(),
        version: 1,
        author: Some("worker-1".to_string()),
        created_at_ms: 1_700_000_000_500,
    };

    let caps = BackendCapabilities {
        boards: true,
        artifact_list: true,
        ..BackendCapabilities::default()
    };
    let config = env
        .server_config()
        .with_capabilities(caps)
        .with_board_provider(Arc::new(FakeBoardProvider::new()))
        .with_artifact_list_provider(Arc::new(FakeArtifactListProvider {
            entries: vec![artifact_entry.clone()],
        }));

    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let init = client.initialize().await;
    let methods = init["capabilities"]["methods"].as_array().unwrap();
    for enabled in [
        methods::BOARD_LIST,
        methods::BOARD_READ,
        methods::BOARD_POST,
        methods::BOARD_MARK_READ,
        methods::ARTIFACT_LIST,
    ] {
        assert!(
            methods.iter().any(|m| m == enabled),
            "collab host must advertise {enabled}"
        );
    }

    let session_id = create_session(&mut client).await;
    let _sub = client
        .call("session/subscribe", json!({ "session_id": session_id }))
        .await;

    let posted1 = client
        .call(
            methods::BOARD_POST,
            json!({
                "session_id": session_id,
                "board_id": "team-a",
                "sender": "worker-1",
                "body": "Initial draft ready @reviewer-1"
            }),
        )
        .await;
    assert_eq!(posted1["post"]["seq"], 1);

    let event1 = loop {
        let ev = client.next_event().await;
        if let SessionEvent::BoardPosted { board_id, post } = ev.event {
            break (board_id, post);
        }
    };
    assert_eq!(event1.0, "team-a");
    assert_eq!(event1.1.seq, 1);
    assert_eq!(event1.1.sender, "worker-1");

    let _posted2 = client
        .call(
            methods::BOARD_POST,
            json!({
                "session_id": session_id,
                "board_id": "team-a",
                "sender": "reviewer-1",
                "body": "Looks good @worker-1",
                "reply_to": 1
            }),
        )
        .await;

    let list = client
        .call(methods::BOARD_LIST, json!({ "session_id": session_id }))
        .await;
    assert_eq!(list["boards"][0]["board_id"], "team-a");
    assert_eq!(list["boards"][0]["latest_seq"], 2);
    assert_eq!(list["boards"][0]["unread_count"], 2);

    // Full read reports unread_from_seq=1 and both adjacency edges.
    let read_all = client
        .call(
            methods::BOARD_READ,
            json!({
                "session_id": session_id,
                "board_id": "team-a",
                "member_id": "user"
            }),
        )
        .await;
    assert_eq!(read_all["posts"].as_array().unwrap().len(), 2);
    assert_eq!(read_all["unread_from_seq"], 1);
    assert_eq!(read_all["unread_count"], 2);
    assert_eq!(read_all["adjacency"].as_array().unwrap().len(), 2);

    // Search + sender + mention filters narrow results properly.
    let filtered = client
        .call(
            methods::BOARD_READ,
            json!({
                "session_id": session_id,
                "board_id": "team-a",
                "sender": "worker-1",
                "mention": "@reviewer-1",
                "query": "draft"
            }),
        )
        .await;
    assert_eq!(filtered["posts"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["posts"][0]["seq"], 1);

    // Marking read clears unread count and divider.
    let marked = client
        .call(
            methods::BOARD_MARK_READ,
            json!({
                "session_id": session_id,
                "board_id": "team-a",
                "member_id": "user",
                "last_read_seq": 2
            }),
        )
        .await;
    assert_eq!(marked["last_read_seq"], 2);
    let read_after = client
        .call(
            methods::BOARD_READ,
            json!({
                "session_id": session_id,
                "board_id": "team-a",
                "member_id": "user"
            }),
        )
        .await;
    assert_eq!(read_after["unread_count"], 0);
    assert!(read_after.get("unread_from_seq").is_none());

    // Artifact index listing + content preview via artifact/read.
    let artifacts = client
        .call(
            methods::ARTIFACT_LIST,
            json!({
                "session_id": session_id,
                "scope_id": "scope-1",
                "kind": "milestone"
            }),
        )
        .await;
    assert_eq!(artifacts["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(artifacts["artifacts"][0]["name"], "report.md");

    let read_blob = client
        .call(
            methods::ARTIFACT_READ,
            json!({
                "ref": artifact_entry.artifact_ref(),
                "offset": 0,
                "limit": 1024
            }),
        )
        .await;
    assert_eq!(read_blob["data_base64"], STANDARD.encode(&blob_bytes));
    assert_eq!(read_blob["total_bytes"], blob_bytes.len());
}
