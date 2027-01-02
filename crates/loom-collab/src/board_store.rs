//! Object-safe [`BoardStore`] trait, memory/file implementations, and
//! [`SharedBoardService`] orchestration with `@mention` auto-wake callbacks.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use serde_json::Value;
use uuid::Uuid;

use crate::board::{
    BoardAdjacencyEdge, BoardFilter, BoardPost, BoardPostsView, BoardReadCursor, MentionTarget,
    parse_mentions_with_groups,
};
use crate::util::{atomic_write_file, now_ms, validate_safe_id};

/// Callback invoked after a post is persisted when non-sender targets are mentioned.
pub type BoardWakeHook = Arc<dyn Fn(&BoardPost, &[String]) + Send + Sync>;

/// Optional observer notified for every persisted board post.
pub type BoardPostHook = Arc<dyn Fn(&BoardPost) + Send + Sync>;

/// Object-safe durable storage contract for shared collaboration boards.
#[async_trait]
pub trait BoardStore: Send + Sync {
    /// Appends `post` to `board_id`, assigning the authoritative monotonic `seq`
    /// (and filling `post_id` / `created_at_ms` when omitted).
    async fn append_post(&self, board_id: &str, post: BoardPost) -> Result<BoardPost, LoomError>;

    /// Lists posts matching `filter` in ascending `seq` order.
    async fn list_posts(
        &self,
        board_id: &str,
        filter: &BoardFilter,
    ) -> Result<Vec<BoardPost>, LoomError>;

    /// Returns the highest persisted `seq` for `board_id`, or `0` when empty.
    async fn latest_seq(&self, board_id: &str) -> Result<u64, LoomError>;

    /// Returns the saved read cursor for `member_id` on `board_id`, if any.
    async fn get_cursor(
        &self,
        board_id: &str,
        member_id: &str,
    ) -> Result<Option<BoardReadCursor>, LoomError>;

    /// Persists a member's read cursor for `board_id`.
    async fn set_cursor(
        &self,
        board_id: &str,
        cursor: BoardReadCursor,
    ) -> Result<BoardReadCursor, LoomError>;

    /// Lists all saved read cursors for `board_id`.
    async fn list_cursors(&self, board_id: &str) -> Result<Vec<BoardReadCursor>, LoomError>;

    /// Reads a consistent point-in-time snapshot combining `latest_seq`,
    /// `member_id`'s cursor, filtered `posts`, and unread boundary metrics.
    async fn snapshot_for_member(
        &self,
        board_id: &str,
        member_id: &str,
        filter: &BoardFilter,
    ) -> Result<BoardPostsView, LoomError>;
}

fn build_posts_view(
    posts: &[BoardPost],
    latest_seq: u64,
    last_read_seq: u64,
    filter: &BoardFilter,
) -> BoardPostsView {
    let mut filtered: Vec<BoardPost> = posts
        .iter()
        .filter(|post| filter.matches(post))
        .cloned()
        .collect();
    if let Some(limit) = filter.limit {
        filtered.truncate(limit);
    }
    let unread_from_seq = posts
        .iter()
        .find(|post| post.seq > last_read_seq)
        .map(|post| post.seq);
    let unread_count = posts.iter().filter(|post| post.seq > last_read_seq).count();
    BoardPostsView {
        posts: filtered,
        unread_from_seq,
        unread_count,
        latest_seq,
    }
}

#[derive(Default)]
struct MemoryBoardState {
    next_seq: u64,
    posts: Vec<BoardPost>,
    cursors: BTreeMap<String, BoardReadCursor>,
}

/// In-memory [`BoardStore`] for tests and ephemeral hosts.
#[derive(Default)]
pub struct MemoryBoardStore {
    boards: Mutex<HashMap<String, MemoryBoardState>>,
}

impl MemoryBoardStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl BoardStore for MemoryBoardStore {
    async fn append_post(
        &self,
        board_id: &str,
        mut post: BoardPost,
    ) -> Result<BoardPost, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let mut boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        let state = boards.entry(board_id.to_string()).or_default();
        state.next_seq += 1;
        post.seq = state.next_seq;
        post.board_id = board_id.to_string();
        if post.post_id.is_empty() {
            post.post_id = format!("post-{}", Uuid::new_v4().simple());
        }
        if post.created_at_ms == 0 {
            post.created_at_ms = now_ms();
        }
        state.posts.push(post.clone());
        Ok(post)
    }

    async fn list_posts(
        &self,
        board_id: &str,
        filter: &BoardFilter,
    ) -> Result<Vec<BoardPost>, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = boards.get(board_id) else {
            return Ok(Vec::new());
        };
        let mut out: Vec<BoardPost> = state
            .posts
            .iter()
            .filter(|post| filter.matches(post))
            .cloned()
            .collect();
        if let Some(limit) = filter.limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn latest_seq(&self, board_id: &str) -> Result<u64, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        Ok(boards.get(board_id).map_or(0, |state| state.next_seq))
    }

    async fn get_cursor(
        &self,
        board_id: &str,
        member_id: &str,
    ) -> Result<Option<BoardReadCursor>, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        Ok(boards
            .get(board_id)
            .and_then(|state| state.cursors.get(member_id).cloned()))
    }

    async fn set_cursor(
        &self,
        board_id: &str,
        mut cursor: BoardReadCursor,
    ) -> Result<BoardReadCursor, LoomError> {
        validate_safe_id("board_id", board_id)?;
        if cursor.updated_at_ms == 0 {
            cursor.updated_at_ms = now_ms();
        }
        let mut boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        let state = boards.entry(board_id.to_string()).or_default();
        state
            .cursors
            .insert(cursor.member_id.clone(), cursor.clone());
        Ok(cursor)
    }

    async fn list_cursors(&self, board_id: &str) -> Result<Vec<BoardReadCursor>, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        Ok(boards
            .get(board_id)
            .map(|state| state.cursors.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn snapshot_for_member(
        &self,
        board_id: &str,
        member_id: &str,
        filter: &BoardFilter,
    ) -> Result<BoardPostsView, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let boards = self.boards.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = boards.get(board_id) else {
            return Ok(BoardPostsView {
                posts: Vec::new(),
                unread_from_seq: None,
                unread_count: 0,
                latest_seq: 0,
            });
        };
        let last_read_seq = state
            .cursors
            .get(member_id)
            .map_or(0, |cursor| cursor.last_read_seq);
        Ok(build_posts_view(
            &state.posts,
            state.next_seq,
            last_read_seq,
            filter,
        ))
    }
}

/// File-backed [`BoardStore`] storing append-only JSONL post logs at
/// `<state_dir>/boards/<board_id>.jsonl` and atomic cursor maps at
/// `<state_dir>/boards/<board_id>.cursors.json`.
pub struct FileBoardStore {
    boards_dir: PathBuf,
    lock: Mutex<()>,
}

impl FileBoardStore {
    /// Roots the store under `<state_dir>/boards`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self::for_boards_dir(state_dir.into().join("boards"))
    }

    /// Roots the store directly at `boards_dir`.
    pub fn for_boards_dir(boards_dir: impl Into<PathBuf>) -> Self {
        Self {
            boards_dir: boards_dir.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn boards_dir(&self) -> &Path {
        &self.boards_dir
    }

    fn posts_path(&self, board_id: &str) -> Result<PathBuf, LoomError> {
        validate_safe_id("board_id", board_id)?;
        Ok(self.boards_dir.join(format!("{board_id}.jsonl")))
    }

    fn cursors_path(&self, board_id: &str) -> Result<PathBuf, LoomError> {
        validate_safe_id("board_id", board_id)?;
        Ok(self.boards_dir.join(format!("{board_id}.cursors.json")))
    }

    fn read_posts_locked(&self, path: &Path) -> Result<Vec<BoardPost>, LoomError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(path).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to read board log `{}`: {err}", path.display()),
            )
        })?;
        let mut posts = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let post: BoardPost = serde_json::from_str(trimmed).map_err(|err| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!(
                        "corrupt board post at `{}`:{}: {err}",
                        path.display(),
                        idx + 1
                    ),
                )
            })?;
            posts.push(post);
        }
        Ok(posts)
    }

    fn read_cursors_locked(
        &self,
        path: &Path,
    ) -> Result<BTreeMap<String, BoardReadCursor>, LoomError> {
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(path).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to read board cursors `{}`: {err}", path.display()),
            )
        })?;
        if raw.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        serde_json::from_str(&raw).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("corrupt board cursors `{}`: {err}", path.display()),
            )
        })
    }
}

#[async_trait]
impl BoardStore for FileBoardStore {
    async fn append_post(
        &self,
        board_id: &str,
        mut post: BoardPost,
    ) -> Result<BoardPost, LoomError> {
        let path = self.posts_path(board_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let existing = self.read_posts_locked(&path)?;
        let next_seq = existing.last().map_or(1, |last| last.seq + 1);
        post.seq = next_seq;
        post.board_id = board_id.to_string();
        if post.post_id.is_empty() {
            post.post_id = format!("post-{}", Uuid::new_v4().simple());
        }
        if post.created_at_ms == 0 {
            post.created_at_ms = now_ms();
        }
        fs::create_dir_all(&self.boards_dir).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to create boards directory `{}`: {err}",
                    self.boards_dir.display()
                ),
            )
        })?;
        let mut line = serde_json::to_string(&post).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize board post: {err}"),
            )
        })?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to open board log `{}`: {err}", path.display()),
                )
            })?;
        file.write_all(line.as_bytes()).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to append board log `{}`: {err}", path.display()),
            )
        })?;
        Ok(post)
    }

    async fn list_posts(
        &self,
        board_id: &str,
        filter: &BoardFilter,
    ) -> Result<Vec<BoardPost>, LoomError> {
        let path = self.posts_path(board_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut posts: Vec<BoardPost> = self
            .read_posts_locked(&path)?
            .into_iter()
            .filter(|post| filter.matches(post))
            .collect();
        if let Some(limit) = filter.limit {
            posts.truncate(limit);
        }
        Ok(posts)
    }

    async fn latest_seq(&self, board_id: &str) -> Result<u64, LoomError> {
        let path = self.posts_path(board_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self
            .read_posts_locked(&path)?
            .last()
            .map_or(0, |last| last.seq))
    }

    async fn get_cursor(
        &self,
        board_id: &str,
        member_id: &str,
    ) -> Result<Option<BoardReadCursor>, LoomError> {
        let path = self.cursors_path(board_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self.read_cursors_locked(&path)?.remove(member_id))
    }

    async fn set_cursor(
        &self,
        board_id: &str,
        mut cursor: BoardReadCursor,
    ) -> Result<BoardReadCursor, LoomError> {
        let path = self.cursors_path(board_id)?;
        if cursor.updated_at_ms == 0 {
            cursor.updated_at_ms = now_ms();
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut cursors = self.read_cursors_locked(&path)?;
        cursors.insert(cursor.member_id.clone(), cursor.clone());
        let bytes = serde_json::to_vec_pretty(&cursors).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize board cursors: {err}"),
            )
        })?;
        atomic_write_file(&path, &bytes)?;
        Ok(cursor)
    }

    async fn list_cursors(&self, board_id: &str) -> Result<Vec<BoardReadCursor>, LoomError> {
        let path = self.cursors_path(board_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self.read_cursors_locked(&path)?.into_values().collect())
    }

    async fn snapshot_for_member(
        &self,
        board_id: &str,
        member_id: &str,
        filter: &BoardFilter,
    ) -> Result<BoardPostsView, LoomError> {
        let posts_path = self.posts_path(board_id)?;
        let cursors_path = self.cursors_path(board_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let posts = self.read_posts_locked(&posts_path)?;
        let latest_seq = posts.last().map_or(0, |last| last.seq);
        let last_read_seq = self
            .read_cursors_locked(&cursors_path)?
            .get(member_id)
            .map_or(0, |cursor| cursor.last_read_seq);
        Ok(build_posts_view(&posts, latest_seq, last_read_seq, filter))
    }
}

#[derive(Default)]
struct BoardDirectory {
    members: BTreeSet<String>,
    groups: BTreeMap<String, BTreeSet<String>>,
}

/// High-level shared board service coordinating storage, member/group mention
/// resolution, auto-wake callbacks, unread cursor views, and adjacency queries.
pub struct SharedBoardService {
    store: Arc<dyn BoardStore>,
    directories: RwLock<HashMap<String, BoardDirectory>>,
    wake_hook: RwLock<Option<BoardWakeHook>>,
    post_hook: RwLock<Option<BoardPostHook>>,
}

impl SharedBoardService {
    pub fn new(store: Arc<dyn BoardStore>) -> Self {
        Self {
            store,
            directories: RwLock::new(HashMap::new()),
            wake_hook: RwLock::new(None),
            post_hook: RwLock::new(None),
        }
    }

    pub fn store(&self) -> &Arc<dyn BoardStore> {
        &self.store
    }

    /// Installs or clears the callback triggered for mentioned non-sender targets.
    pub fn set_wake_hook(&self, hook: Option<BoardWakeHook>) {
        *self.wake_hook.write().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Installs or clears an observer invoked for every persisted board post.
    pub fn set_post_hook(&self, hook: Option<BoardPostHook>) {
        *self.post_hook.write().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Registers a member on `board_id` so `@all` resolves to it.
    pub fn register_member(
        &self,
        board_id: impl Into<String>,
        member_id: impl Into<String>,
    ) -> Result<(), LoomError> {
        let board_id = board_id.into();
        let member_id = member_id.into();
        validate_safe_id("board_id", &board_id)?;
        if member_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "member_id must not be empty",
            ));
        }
        self.directories
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(board_id)
            .or_default()
            .members
            .insert(member_id);
        Ok(())
    }

    /// Registers a named group and its member ids on `board_id`.
    /// Members in the group are also registered on the board directory.
    pub fn register_group<I, S>(
        &self,
        board_id: impl Into<String>,
        group_name: impl Into<String>,
        members: I,
    ) -> Result<(), LoomError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let board_id = board_id.into();
        let group_name = group_name.into();
        validate_safe_id("board_id", &board_id)?;
        if group_name.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "group name must not be empty",
            ));
        }
        let mut dirs = self.directories.write().unwrap_or_else(|e| e.into_inner());
        let dir = dirs.entry(board_id).or_default();
        let entry = dir.groups.entry(group_name).or_default();
        for member in members {
            let member = member.into();
            if !member.trim().is_empty() {
                dir.members.insert(member.clone());
                entry.insert(member);
            }
        }
        Ok(())
    }

    /// Resolves parsed mention targets into deduplicated concrete member ids.
    pub fn resolve_mention_targets(
        &self,
        board_id: &str,
        mentions: &[MentionTarget],
    ) -> Vec<String> {
        let dirs = self.directories.read().unwrap_or_else(|e| e.into_inner());
        let dir = dirs.get(board_id);
        let mut resolved = BTreeSet::new();
        for target in mentions {
            match target {
                MentionTarget::All => {
                    if let Some(dir) = dir {
                        resolved.extend(dir.members.iter().cloned());
                    }
                }
                MentionTarget::Group(name) => {
                    if let Some(members) = dir.and_then(|d| d.groups.get(name)) {
                        resolved.extend(members.iter().cloned());
                    }
                }
                MentionTarget::Member(name) => {
                    resolved.insert(name.clone());
                }
            }
        }
        resolved.into_iter().collect()
    }

    /// Posts a message to `board_id`, extracting `@mentions` against registered
    /// groups, merging explicit recipients, persisting the post, and triggering
    /// the auto-wake hook for mentioned non-sender targets.
    pub async fn post(
        &self,
        board_id: &str,
        sender: impl Into<String>,
        body: impl Into<String>,
        explicit_recipients: Vec<String>,
        reply_to: Option<u64>,
        metadata: BTreeMap<String, Value>,
    ) -> Result<BoardPost, LoomError> {
        validate_safe_id("board_id", board_id)?;
        let sender = sender.into();
        let body = body.into();
        if sender.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "board post sender must not be empty",
            ));
        }
        let group_names: BTreeSet<String> = self
            .directories
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(board_id)
            .map(|dir| dir.groups.keys().cloned().collect())
            .unwrap_or_default();
        let mentions = parse_mentions_with_groups(&body, &group_names);
        let mentioned_targets = self.resolve_mention_targets(board_id, &mentions);
        let mut recipients = BTreeSet::new();
        for recipient in explicit_recipients {
            if !recipient.trim().is_empty() {
                recipients.insert(recipient);
            }
        }
        recipients.extend(mentioned_targets.iter().cloned());

        let draft = BoardPost {
            seq: 0,
            post_id: String::new(),
            board_id: board_id.to_string(),
            sender: sender.clone(),
            recipients: recipients.into_iter().collect(),
            mentions,
            body,
            reply_to,
            created_at_ms: 0,
            metadata,
        };
        let stored = self.store.append_post(board_id, draft).await?;

        let wake_targets: Vec<String> = mentioned_targets
            .into_iter()
            .filter(|target| target != &sender)
            .collect();
        if !wake_targets.is_empty() {
            let hook = self
                .wake_hook
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook(&stored, &wake_targets);
            }
        }
        let post_hook = self
            .post_hook
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = post_hook {
            hook(&stored);
        }
        Ok(stored)
    }

    pub async fn list_posts(
        &self,
        board_id: &str,
        filter: &BoardFilter,
    ) -> Result<Vec<BoardPost>, LoomError> {
        self.store.list_posts(board_id, filter).await
    }

    pub async fn get_cursor(
        &self,
        board_id: &str,
        member_id: &str,
    ) -> Result<Option<BoardReadCursor>, LoomError> {
        self.store.get_cursor(board_id, member_id).await
    }

    pub async fn set_cursor(
        &self,
        board_id: &str,
        member_id: impl Into<String>,
        last_read_seq: u64,
    ) -> Result<BoardReadCursor, LoomError> {
        self.store
            .set_cursor(
                board_id,
                BoardReadCursor {
                    member_id: member_id.into(),
                    last_read_seq,
                    updated_at_ms: now_ms(),
                },
            )
            .await
    }

    /// Returns posts matching `filter` annotated with the member's unread count
    /// and first unread `seq` (for rendering a `"New"` divider).
    pub async fn posts_for_member(
        &self,
        board_id: &str,
        member_id: &str,
        filter: &BoardFilter,
    ) -> Result<BoardPostsView, LoomError> {
        self.store
            .snapshot_for_member(board_id, member_id, filter)
            .await
    }

    /// Computes directed `(from, to, count)` mention adjacency edges across all
    /// posts on `board_id`, excluding self-mentions.
    pub async fn mention_adjacency(
        &self,
        board_id: &str,
    ) -> Result<Vec<BoardAdjacencyEdge>, LoomError> {
        let posts = self
            .store
            .list_posts(board_id, &BoardFilter::default())
            .await?;
        let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
        for post in posts {
            for target in self.resolve_mention_targets(board_id, &post.mentions) {
                if target != post.sender {
                    *counts.entry((post.sender.clone(), target)).or_insert(0) += 1;
                }
            }
        }
        Ok(counts
            .into_iter()
            .map(|((from, to), count)| BoardAdjacencyEdge { from, to, count })
            .collect())
    }
}
