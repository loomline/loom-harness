//! Optional host-supplied traits backing capability-gated board and named
//! artifact index RPCs.
//!
//! `loom-app-server` stays decoupled from concrete storage engines (such as
//! `loom-collab`); hosts implement these traits and register them via
//! [`crate::ServerConfig::with_board_provider`] and
//! [`crate::ServerConfig::with_artifact_list_provider`].

use async_trait::async_trait;
use loom_core::LoomError;
use loom_protocol::board::{
    ArtifactListParams, BoardMarkReadParams, BoardPostDto, BoardPostParams, BoardReadParams,
    BoardReadResult, BoardSummary, NamedArtifactEntry,
};

/// Object-safe host provider backing `board/list`, `board/read`, `board/post`,
/// and `board/mark_read`.
#[async_trait]
pub trait BoardProvider: Send + Sync {
    /// Lists boards visible to `session_id`.
    async fn list_boards(&self, session_id: &str) -> Result<Vec<BoardSummary>, LoomError>;

    /// Reads posts, unread cursor metadata, and mention adjacency for a board.
    async fn read_board(&self, params: &BoardReadParams) -> Result<BoardReadResult, LoomError>;

    /// Appends a new post to a board and returns the persisted DTO.
    async fn post_board(&self, params: &BoardPostParams) -> Result<BoardPostDto, LoomError>;

    /// Persists a member's read cursor and returns the stored `last_read_seq`.
    async fn mark_read(&self, params: &BoardMarkReadParams) -> Result<u64, LoomError>;
}

/// Object-safe host provider backing `artifact/list`.
#[async_trait]
pub trait ArtifactListProvider: Send + Sync {
    /// Lists named artifact index entries matching `params`.
    async fn list_artifacts(
        &self,
        params: &ArtifactListParams,
    ) -> Result<Vec<NamedArtifactEntry>, LoomError>;
}
