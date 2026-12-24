//! Domain-agnostic multi-agent board and named artifact index wire contracts.

use loom_core::ArtifactRef;
use serde::{Deserialize, Serialize};

/// Summary metadata for one collaboration board returned by `board/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSummary {
    pub board_id: String,
    pub scope_id: String,
    pub title: String,
    #[serde(default)]
    pub latest_seq: u64,
    #[serde(default)]
    pub unread_count: usize,
}

/// Wire representation of one durable board post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPostDto {
    pub seq: u64,
    pub post_id: String,
    pub board_id: String,
    pub sender: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    pub created_at_ms: u64,
}

/// Weighted directed mention edge aggregated across a board's posts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardAdjacencyEdgeDto {
    pub from: String,
    pub to: String,
    pub count: usize,
}

/// Request parameters for `board/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardListParams {
    pub session_id: String,
}

/// Response payload for `board/list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BoardListResult {
    #[serde(default)]
    pub boards: Vec<BoardSummary>,
}

/// Request parameters for `board/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardReadParams {
    pub session_id: String,
    pub board_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Response payload for `board/read`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BoardReadResult {
    pub board_id: String,
    #[serde(default)]
    pub posts: Vec<BoardPostDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_from_seq: Option<u64>,
    #[serde(default)]
    pub unread_count: usize,
    #[serde(default)]
    pub latest_seq: u64,
    #[serde(default)]
    pub adjacency: Vec<BoardAdjacencyEdgeDto>,
}

/// Request parameters for `board/post`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPostParams {
    pub session_id: String,
    pub board_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
}

/// Response payload for `board/post`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPostResult {
    pub post: BoardPostDto,
}

/// Request parameters for `board/mark_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardMarkReadParams {
    pub session_id: String,
    pub board_id: String,
    pub member_id: String,
    pub last_read_seq: u64,
}

/// Response payload for `board/mark_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardMarkReadResult {
    pub last_read_seq: u64,
}

/// One indexed named artifact entry returned by `artifact/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedArtifactEntry {
    pub id: String,
    pub scope_id: String,
    pub name: String,
    pub kind: String,
    pub artifact_id: String,
    pub byte_len: u64,
    pub media_type: String,
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub created_at_ms: u64,
}

impl NamedArtifactEntry {
    /// Builds an [`ArtifactRef`] suitable for fetching content via `artifact/read`.
    pub fn artifact_ref(&self) -> ArtifactRef {
        ArtifactRef {
            id: self.artifact_id.clone(),
            location: format!("blob:{}", self.artifact_id),
            bytes: usize::try_from(self.byte_len).unwrap_or(usize::MAX),
            sha256: Some(self.artifact_id.clone()),
        }
    }
}

/// Request parameters for `artifact/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactListParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Response payload for `artifact/list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArtifactListResult {
    #[serde(default)]
    pub artifacts: Vec<NamedArtifactEntry>,
}
