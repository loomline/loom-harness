//! Coding-agent adapters exposing `loom-collab` shared boards and milestone
//! artifacts through the generic `loom-app-server` provider traits.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{ArtifactListProvider, BoardProvider};
use loom_artifacts::BlobStore;
use loom_collab::{
    BoardFilter, BoardPost, FileBoardStore, FileMilestoneIndex, MilestoneArtifactRecord,
    MilestoneArtifactStore, SharedBoardService, find_board_pointers,
};
use loom_core::LoomError;
use loom_protocol::board::{
    ArtifactListParams, BoardAdjacencyEdgeDto, BoardMarkReadParams, BoardPostDto, BoardPostParams,
    BoardReadParams, BoardReadResult, BoardSummary, NamedArtifactEntry,
};
use loom_session::SessionStore;

/// Default viewer member id used when a board RPC omits `member_id` or `sender`.
const DEFAULT_MEMBER_ID: &str = "user";

/// Shared board provider rooted at `<state_dir>/boards`.
pub struct CodingBoardProvider {
    service: Arc<SharedBoardService>,
    boards_dir: PathBuf,
    store: Arc<dyn SessionStore>,
}

impl CodingBoardProvider {
    /// Creates a board provider backed by `<state_dir>/boards`.
    pub fn for_state_dir(state_dir: &Path, store: Arc<dyn SessionStore>) -> Self {
        let board_store = Arc::new(FileBoardStore::new(state_dir));
        let boards_dir = board_store.boards_dir().to_path_buf();
        Self {
            service: Arc::new(SharedBoardService::new(board_store)),
            boards_dir,
            store,
        }
    }

    pub fn service(&self) -> &Arc<SharedBoardService> {
        &self.service
    }
}

fn post_to_dto(post: BoardPost) -> BoardPostDto {
    BoardPostDto {
        seq: post.seq,
        post_id: post.post_id,
        board_id: post.board_id,
        sender: post.sender,
        recipients: post.recipients,
        mentions: post.mentions.iter().map(|m| m.as_token()).collect(),
        body: post.body,
        reply_to: post.reply_to,
        created_at_ms: post.created_at_ms,
    }
}

fn discover_jsonl_ids(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && !stem.is_empty()
        {
            ids.push(stem.to_string());
        }
    }
    ids.sort();
    ids
}

#[async_trait]
impl BoardProvider for CodingBoardProvider {
    async fn list_boards(&self, session_id: &str) -> Result<Vec<BoardSummary>, LoomError> {
        let mut metadata: BTreeMap<String, (String, String)> = BTreeMap::new();
        if let Ok(session) = self.store.load(session_id) {
            for pointer in find_board_pointers(&session) {
                metadata.insert(pointer.board_id, (pointer.scope_id, pointer.title));
            }
        }
        let mut ids: BTreeSet<String> = metadata.keys().cloned().collect();
        for disk_id in discover_jsonl_ids(&self.boards_dir) {
            ids.insert(disk_id);
        }
        let mut boards = Vec::with_capacity(ids.len());
        for board_id in ids {
            let (scope_id, title) = metadata
                .remove(&board_id)
                .unwrap_or_else(|| (session_id.to_string(), board_id.clone()));
            let view = self
                .service
                .posts_for_member(&board_id, DEFAULT_MEMBER_ID, &BoardFilter::default())
                .await?;
            boards.push(BoardSummary {
                board_id,
                scope_id,
                title,
                latest_seq: view.latest_seq,
                unread_count: view.unread_count,
            });
        }
        Ok(boards)
    }

    async fn read_board(&self, params: &BoardReadParams) -> Result<BoardReadResult, LoomError> {
        let member_id = params
            .member_id
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(DEFAULT_MEMBER_ID);
        let filter = BoardFilter {
            sender: params.sender.clone(),
            recipient: None,
            mention: params.mention.clone(),
            query: params.query.clone(),
            after_seq: params.after_seq,
            limit: params.limit,
        };
        let view = self
            .service
            .posts_for_member(&params.board_id, member_id, &filter)
            .await?;
        let adjacency = self
            .service
            .mention_adjacency(&params.board_id)
            .await?
            .into_iter()
            .map(|edge| BoardAdjacencyEdgeDto {
                from: edge.from,
                to: edge.to,
                count: edge.count,
            })
            .collect();
        Ok(BoardReadResult {
            board_id: params.board_id.clone(),
            posts: view.posts.into_iter().map(post_to_dto).collect(),
            unread_from_seq: view.unread_from_seq,
            unread_count: view.unread_count,
            latest_seq: view.latest_seq,
            adjacency,
        })
    }

    async fn post_board(&self, params: &BoardPostParams) -> Result<BoardPostDto, LoomError> {
        let sender = params
            .sender
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_MEMBER_ID);
        let stored = self
            .service
            .post(
                &params.board_id,
                sender,
                &params.body,
                Vec::new(),
                params.reply_to,
                BTreeMap::new(),
            )
            .await?;
        Ok(post_to_dto(stored))
    }

    async fn mark_read(&self, params: &BoardMarkReadParams) -> Result<u64, LoomError> {
        let cursor = self
            .service
            .set_cursor(&params.board_id, &params.member_id, params.last_read_seq)
            .await?;
        Ok(cursor.last_read_seq)
    }
}

/// Named milestone artifact list provider rooted at `<state_dir>/milestones`.
pub struct CodingArtifactListProvider {
    store: Arc<MilestoneArtifactStore>,
    milestones_dir: PathBuf,
}

impl CodingArtifactListProvider {
    /// Creates an artifact list provider backed by `<state_dir>/milestones`
    /// and the shared workspace `BlobStore`.
    pub fn for_state_dir(state_dir: &Path, blobs: Arc<dyn BlobStore>) -> Self {
        let index = Arc::new(FileMilestoneIndex::new(state_dir));
        let milestones_dir = index.milestones_dir().to_path_buf();
        Self {
            store: Arc::new(MilestoneArtifactStore::new(blobs, index)),
            milestones_dir,
        }
    }

    pub fn store(&self) -> &Arc<MilestoneArtifactStore> {
        &self.store
    }
}

fn infer_media_type(record: &MilestoneArtifactRecord) -> String {
    if let Some(mime) = record
        .metadata
        .get("media_type")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
    {
        return mime.to_string();
    }
    let ext = Path::new(&record.name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        Some("html") => "text/html",
        Some("csv") => "text/csv",
        _ => "text/plain",
    }
    .to_string()
}

fn record_to_entry(record: MilestoneArtifactRecord) -> NamedArtifactEntry {
    let media_type = infer_media_type(&record);
    NamedArtifactEntry {
        id: record.id,
        scope_id: record.scope_id,
        name: record.name,
        kind: record.kind,
        artifact_id: record.blob_ref.id,
        byte_len: record.blob_ref.bytes as u64,
        media_type,
        version: record.version,
        author: record.author,
        created_at_ms: record.created_at_ms,
    }
}

#[async_trait]
impl ArtifactListProvider for CodingArtifactListProvider {
    async fn list_artifacts(
        &self,
        params: &ArtifactListParams,
    ) -> Result<Vec<NamedArtifactEntry>, LoomError> {
        let scopes = match params
            .scope_id
            .as_deref()
            .filter(|scope| !scope.trim().is_empty())
        {
            Some(scope) => vec![scope.to_string()],
            None => discover_jsonl_ids(&self.milestones_dir),
        };
        let mut records = Vec::new();
        for scope in scopes {
            records.extend(self.store.index().list_all(&scope)?);
        }
        if let Some(kind) = params.kind.as_deref().filter(|k| !k.trim().is_empty()) {
            records.retain(|record| record.kind == kind);
        }
        records.sort_by(|left, right| {
            left.created_at_ms
                .cmp(&right.created_at_ms)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.version.cmp(&right.version))
        });
        Ok(records.into_iter().map(record_to_entry).collect())
    }
}
