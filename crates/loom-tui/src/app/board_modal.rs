//! Generic shared board modal state, key handling, and `AppState` helpers.
//!
//! Backs `CommandActionKind::InspectBoard` without hardcoding any domain
//! slash command names or orchestrator concepts.

use crossterm::event::KeyCode;
use loom_app_client::{
    BoardAdjacencyEdgeDto, BoardListResult, BoardMarkReadResult, BoardPostDto, BoardPostResult,
    BoardReadParams, BoardReadResult, BoardSummary, ClientError, methods,
};

use crate::action::ModalAction;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::Effect;
use super::modal_keys::{ModalKeyOutcome, move_selection, plain_char};
use super::modals::Modal;
use super::state::AppState;

/// Default viewer member id passed to `board/read` and `board/mark_read`.
pub const DEFAULT_BOARD_MEMBER_ID: &str = "user";

/// Default maximum posts fetched per `board/read` request.
pub const DEFAULT_BOARD_READ_LIMIT: usize = 200;

/// Active interaction mode inside the board modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardModalMode {
    /// Post feed with unread `"New"` divider, filters, and follow mode.
    Posts,
    /// Structured mention adjacency edges (`from -> to (count)`).
    Adjacency,
    /// Board selector shown when switching between boards.
    PickBoard,
    /// Substring query input (`/`).
    Search,
    /// Compose a new post (`p`).
    Compose,
    /// Filter posts by sender (`s`).
    FilterSender,
    /// Filter posts by mention (`@`).
    FilterMention,
}

/// State owned by `Modal::Board`.
#[derive(Debug, Clone)]
pub struct BoardModalState {
    /// Owning session id used for `board/read` calls triggered inside the modal.
    pub session_id: String,
    /// Monotonic generation id assigned when the modal is opened.
    pub modal_id: u64,
    /// Sequence id of the latest `board/list` request issued by this modal.
    pub list_request_id: u64,
    /// Sequence id of the latest `board/read` request issued by this modal.
    pub read_request_id: u64,
    /// Next request sequence id allocated within this modal.
    next_request_id: u64,
    /// Boards returned by `board/list`.
    pub boards: Vec<BoardSummary>,
    /// Currently active board id.
    pub selected_board_id: Option<String>,
    /// Highlighted row in `PickBoard` mode.
    pub board_selected: usize,
    /// Posts returned by `board/read` (plus live `BoardPosted` appends).
    pub posts: Vec<BoardPostDto>,
    /// First unread sequence number used to render the `"--- New ---"` divider.
    pub unread_from_seq: Option<u64>,
    /// Total unread post count for the active viewer.
    pub unread_count: usize,
    /// Highest persisted sequence number on the active board.
    pub latest_seq: u64,
    /// Directed mention adjacency edges (`from -> to (count)`).
    pub adjacency: Vec<BoardAdjacencyEdgeDto>,
    /// Highlighted row in `Adjacency` mode.
    pub selected_edge: usize,
    /// Selected post row index in `Posts` mode.
    pub selected_post: usize,
    /// When true, incoming `BoardPosted` events advance selection to the latest post.
    pub follow: bool,
    /// Active modal mode.
    pub mode: BoardModalMode,
    /// Active substring search query.
    pub query: Option<String>,
    /// Active sender filter.
    pub sender_filter: Option<String>,
    /// Active mention filter.
    pub mention_filter: Option<String>,
    /// Shared single-line editor for search, filter, and compose modes.
    pub input: Composer,
    /// Whether an RPC for this modal is currently in flight.
    pub loading: bool,
    /// Last RPC error displayed inline inside the modal.
    pub error: Option<String>,
    /// Parent post sequence number when composing a reply (`r`).
    pub compose_reply_to: Option<u64>,
}

impl BoardModalState {
    /// Create a new board modal state optionally targeting `initial_board_id`.
    pub fn new(session_id: String, initial_board_id: Option<String>, loading: bool) -> Self {
        Self {
            session_id,
            modal_id: 0,
            list_request_id: 0,
            read_request_id: 0,
            next_request_id: 1,
            boards: Vec::new(),
            selected_board_id: initial_board_id,
            board_selected: 0,
            posts: Vec::new(),
            unread_from_seq: None,
            unread_count: 0,
            latest_seq: 0,
            adjacency: Vec::new(),
            selected_edge: 0,
            selected_post: 0,
            follow: true,
            mode: BoardModalMode::Posts,
            query: None,
            sender_filter: None,
            mention_filter: None,
            input: Composer::new(),
            loading,
            error: None,
            compose_reply_to: None,
        }
    }

    /// Allocate a non-zero monotonic request sequence id for this modal.
    pub(crate) fn allocate_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        id
    }

    /// Title of the currently selected board, if known.
    pub fn current_board_title(&self) -> Option<&str> {
        let id = self.selected_board_id.as_deref()?;
        self.boards
            .iter()
            .find(|board| board.board_id == id)
            .map(|board| board.title.as_str())
            .or(Some(id))
    }

    /// Builds a `BoardReadParams` reflecting the active board and filters.
    pub fn read_params(&self, session_id: &str) -> Option<BoardReadParams> {
        let board_id = self.selected_board_id.clone()?;
        Some(BoardReadParams {
            session_id: session_id.to_string(),
            board_id,
            member_id: Some(DEFAULT_BOARD_MEMBER_ID.to_string()),
            sender: self.sender_filter.clone(),
            mention: self.mention_filter.clone(),
            query: self.query.clone(),
            after_seq: None,
            limit: Some(DEFAULT_BOARD_READ_LIMIT),
        })
    }

    /// True when any query, sender, or mention filter is active.
    pub fn has_filters(&self) -> bool {
        self.query.is_some() || self.sender_filter.is_some() || self.mention_filter.is_some()
    }

    /// Returns whether `post` matches the currently active client-side filters.
    pub fn post_matches_filters(&self, post: &BoardPostDto) -> bool {
        if let Some(sender) = self.sender_filter.as_deref()
            && post.sender != sender
        {
            return false;
        }
        if let Some(mention) = self.mention_filter.as_deref() {
            let needle = mention.strip_prefix('@').unwrap_or(mention);
            let matched = post.mentions.iter().any(|token| {
                token.strip_prefix('@').unwrap_or(token.as_str()) == needle
                    || token.eq_ignore_ascii_case("@all") && needle.eq_ignore_ascii_case("all")
            });
            if !matched {
                return false;
            }
        }
        if let Some(query) = self.query.as_deref() {
            let q = query.to_ascii_lowercase();
            let in_body = post.body.to_ascii_lowercase().contains(&q);
            let in_sender = post.sender.to_ascii_lowercase().contains(&q);
            let in_recipients = post
                .recipients
                .iter()
                .any(|r| r.to_ascii_lowercase().contains(&q));
            if !in_body && !in_sender && !in_recipients {
                return false;
            }
        }
        true
    }

    /// Applies a `board/list` result and returns the board id to fetch if any.
    pub fn apply_list(&mut self, boards: Vec<BoardSummary>) -> Option<String> {
        self.boards = boards;
        self.error = None;
        if let Some(selected) = self.selected_board_id.as_deref() {
            if let Some(pos) = self.boards.iter().position(|b| b.board_id == selected) {
                self.board_selected = pos;
                return Some(selected.to_string());
            }
            if !self.boards.is_empty() {
                // Preserve explicit target even if not yet listed on disk.
                return Some(selected.to_string());
            }
            self.loading = false;
            return Some(selected.to_string());
        }
        if let Some(first) = self.boards.first() {
            self.board_selected = 0;
            self.selected_board_id = Some(first.board_id.clone());
            return Some(first.board_id.clone());
        }
        self.loading = false;
        None
    }

    /// Applies a `board/read` response to the modal state.
    pub fn apply_read(&mut self, result: BoardReadResult) {
        if self
            .selected_board_id
            .as_deref()
            .is_some_and(|id| id != result.board_id)
        {
            return;
        }
        self.selected_board_id = Some(result.board_id);
        self.posts = result.posts;
        self.unread_from_seq = result.unread_from_seq;
        self.unread_count = result.unread_count;
        self.latest_seq = result.latest_seq;
        self.adjacency = result.adjacency;
        self.selected_edge = self
            .selected_edge
            .min(self.adjacency.len().saturating_sub(1));
        self.selected_post = if self.follow {
            self.posts.len().saturating_sub(1)
        } else {
            self.selected_post.min(self.posts.len().saturating_sub(1))
        };
        self.loading = false;
        self.error = None;
    }

    /// Applies an incoming live `SessionEvent::BoardPosted`.
    pub fn apply_board_posted(&mut self, board_id: &str, post: &BoardPostDto) {
        if let Some(summary) = self.boards.iter_mut().find(|b| b.board_id == board_id)
            && post.seq > summary.latest_seq
        {
            summary.latest_seq = post.seq;
            summary.unread_count = summary.unread_count.saturating_add(1);
        }
        if self.selected_board_id.as_deref() != Some(board_id) {
            return;
        }
        if self.posts.iter().any(|existing| existing.seq == post.seq) {
            return;
        }
        self.latest_seq = self.latest_seq.max(post.seq);
        if self.unread_from_seq.is_none() {
            self.unread_from_seq = Some(post.seq);
        }
        self.unread_count = self.unread_count.saturating_add(1);
        for mention in &post.mentions {
            let target = mention.strip_prefix('@').unwrap_or(mention.as_str());
            if target.is_empty() || target == post.sender {
                continue;
            }
            if let Some(edge) = self
                .adjacency
                .iter_mut()
                .find(|e| e.from == post.sender && e.to == target)
            {
                edge.count += 1;
            } else {
                self.adjacency.push(BoardAdjacencyEdgeDto {
                    from: post.sender.clone(),
                    to: target.to_string(),
                    count: 1,
                });
            }
        }
        if self.post_matches_filters(post) {
            self.posts.push(post.clone());
            self.posts.sort_by_key(|p| p.seq);
            if self.follow {
                self.selected_post = self.posts.len().saturating_sub(1);
            }
        }
    }

    /// Clears unread markers up to `last_read_seq` after `board/mark_read`.
    pub fn apply_mark_read(&mut self, last_read_seq: u64) {
        let remaining = self.posts.iter().filter(|p| p.seq > last_read_seq).count();
        self.unread_count = remaining;
        self.unread_from_seq = self
            .posts
            .iter()
            .find(|p| p.seq > last_read_seq)
            .map(|p| p.seq);
        if let Some(id) = self.selected_board_id.as_deref()
            && let Some(summary) = self.boards.iter_mut().find(|b| b.board_id == id)
        {
            summary.unread_count = remaining;
        }
        self.error = None;
    }
}

fn read_effect(state: &mut BoardModalState, session_id: &str) -> Option<Effect> {
    let params = state.read_params(session_id)?;
    let request_id = state.allocate_request_id();
    state.read_request_id = request_id;
    Some(Effect::LoadBoardRead {
        params,
        modal_id: state.modal_id,
        request_id,
    })
}

fn list_effect(state: &mut BoardModalState) -> Effect {
    let request_id = state.allocate_request_id();
    state.list_request_id = request_id;
    Effect::LoadBoards {
        modal_id: state.modal_id,
        request_id,
    }
}

pub(crate) fn board_modal_key(
    state: &mut BoardModalState,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    let session_id = state.session_id.clone();
    match state.mode {
        BoardModalMode::Posts => posts_mode_key(state, &session_id, key, action),
        BoardModalMode::Adjacency => adjacency_mode_key(state, &session_id, key, action),
        BoardModalMode::PickBoard => pick_board_key(state, &session_id, action),
        BoardModalMode::Search
        | BoardModalMode::Compose
        | BoardModalMode::FilterSender
        | BoardModalMode::FilterMention => input_mode_key(state, &session_id, key, action, width),
    }
}

fn posts_mode_key(
    state: &mut BoardModalState,
    session_id: &str,
    key: KeyStroke,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
        Some(ModalAction::Up) => {
            if !state.posts.is_empty() {
                state.follow = false;
                state.selected_post = move_selection(state.selected_post, -1, state.posts.len());
            }
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            if !state.posts.is_empty() {
                state.selected_post = move_selection(state.selected_post, 1, state.posts.len());
                if state.selected_post + 1 == state.posts.len() {
                    state.follow = true;
                }
            }
            ModalKeyOutcome::None
        }
        _ => {
            if let Some(ch) = plain_char(key) {
                match ch {
                    '/' => {
                        state.input.set_text(state.query.as_deref().unwrap_or(""));
                        state.mode = BoardModalMode::Search;
                    }
                    's' => {
                        state
                            .input
                            .set_text(state.sender_filter.as_deref().unwrap_or(""));
                        state.mode = BoardModalMode::FilterSender;
                    }
                    '@' => {
                        state
                            .input
                            .set_text(state.mention_filter.as_deref().unwrap_or(""));
                        state.mode = BoardModalMode::FilterMention;
                    }
                    'p' => {
                        if state.selected_board_id.is_some() {
                            state.compose_reply_to = None;
                            state.input.set_text("");
                            state.mode = BoardModalMode::Compose;
                        }
                    }
                    'f' => {
                        state.follow = !state.follow;
                        if state.follow && !state.posts.is_empty() {
                            state.selected_post = state.posts.len() - 1;
                        }
                    }
                    'g' => {
                        state.mode = BoardModalMode::Adjacency;
                        state.selected_edge = state
                            .selected_edge
                            .min(state.adjacency.len().saturating_sub(1));
                    }
                    'm' => {
                        if let Some(board_id) = state.selected_board_id.clone() {
                            return ModalKeyOutcome::Effect(Effect::BoardMarkRead {
                                board_id,
                                member_id: DEFAULT_BOARD_MEMBER_ID.to_string(),
                                last_read_seq: state.latest_seq,
                                modal_id: state.modal_id,
                            });
                        }
                    }
                    'c' => {
                        if state.has_filters() {
                            state.query = None;
                            state.sender_filter = None;
                            state.mention_filter = None;
                            state.loading = true;
                            if let Some(effect) = read_effect(state, session_id) {
                                return ModalKeyOutcome::Effect(effect);
                            }
                        }
                    }
                    'b' => {
                        if state.boards.len() > 1 {
                            state.mode = BoardModalMode::PickBoard;
                        } else {
                            state.loading = true;
                            return ModalKeyOutcome::Effect(list_effect(state));
                        }
                    }
                    'r' => {
                        if state.selected_board_id.is_some()
                            && let Some(post) = state.posts.get(state.selected_post)
                        {
                            state.compose_reply_to = Some(post.seq);
                            state.input.set_text("");
                            state.mode = BoardModalMode::Compose;
                        }
                    }
                    'R' => {
                        state.loading = true;
                        if let Some(effect) = read_effect(state, session_id) {
                            return ModalKeyOutcome::Effect(effect);
                        }
                        return ModalKeyOutcome::Effect(list_effect(state));
                    }
                    _ => {}
                }
            }
            ModalKeyOutcome::None
        }
    }
}

fn adjacency_mode_key(
    state: &mut BoardModalState,
    session_id: &str,
    key: KeyStroke,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => {
            state.compose_reply_to = None;
            state.mode = BoardModalMode::Posts;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Up) => {
            state.selected_edge = move_selection(state.selected_edge, -1, state.adjacency.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            state.selected_edge = move_selection(state.selected_edge, 1, state.adjacency.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => {
            let Some(edge) = state.adjacency.get(state.selected_edge) else {
                state.mode = BoardModalMode::Posts;
                return ModalKeyOutcome::None;
            };
            state.sender_filter = Some(edge.from.clone());
            state.mention_filter = None;
            state.mode = BoardModalMode::Posts;
            state.loading = true;
            match read_effect(state, session_id) {
                Some(effect) => ModalKeyOutcome::Effect(effect),
                None => ModalKeyOutcome::None,
            }
        }
        _ => {
            if matches!(plain_char(key), Some('g')) {
                state.mode = BoardModalMode::Posts;
            }
            ModalKeyOutcome::None
        }
    }
}

fn pick_board_key(
    state: &mut BoardModalState,
    session_id: &str,
    action: Option<ModalAction>,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => {
            state.compose_reply_to = None;
            state.mode = BoardModalMode::Posts;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Up) => {
            state.board_selected = move_selection(state.board_selected, -1, state.boards.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Down) => {
            state.board_selected = move_selection(state.board_selected, 1, state.boards.len());
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => {
            if let Some(board) = state.boards.get(state.board_selected) {
                state.selected_board_id = Some(board.board_id.clone());
                state.query = None;
                state.sender_filter = None;
                state.mention_filter = None;
                state.mode = BoardModalMode::Posts;
                state.loading = true;
                if let Some(effect) = read_effect(state, session_id) {
                    return ModalKeyOutcome::Effect(effect);
                }
            }
            state.mode = BoardModalMode::Posts;
            ModalKeyOutcome::None
        }
        _ => ModalKeyOutcome::None,
    }
}

fn input_mode_key(
    state: &mut BoardModalState,
    session_id: &str,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    match action {
        Some(ModalAction::Cancel) => {
            state.compose_reply_to = None;
            state.mode = BoardModalMode::Posts;
            ModalKeyOutcome::None
        }
        Some(ModalAction::Confirm) => {
            let text = state.input.expanded_text().trim().to_string();
            let value = (!text.is_empty()).then_some(text);
            let mode = state.mode;
            state.mode = BoardModalMode::Posts;
            match mode {
                BoardModalMode::Search => {
                    state.query = value;
                    state.loading = true;
                    read_effect(state, session_id)
                        .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect)
                }
                BoardModalMode::FilterSender => {
                    state.sender_filter = value;
                    state.loading = true;
                    read_effect(state, session_id)
                        .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect)
                }
                BoardModalMode::FilterMention => {
                    state.mention_filter =
                        value.map(|v| v.strip_prefix('@').unwrap_or(&v).to_string());
                    state.loading = true;
                    read_effect(state, session_id)
                        .map_or(ModalKeyOutcome::None, ModalKeyOutcome::Effect)
                }
                BoardModalMode::Compose => {
                    let reply_to = state.compose_reply_to.take();
                    if let (Some(board_id), Some(body)) = (state.selected_board_id.clone(), value) {
                        ModalKeyOutcome::Effect(Effect::BoardPost {
                            board_id,
                            sender: Some(DEFAULT_BOARD_MEMBER_ID.to_string()),
                            body,
                            reply_to,
                            modal_id: state.modal_id,
                        })
                    } else {
                        ModalKeyOutcome::None
                    }
                }
                _ => ModalKeyOutcome::None,
            }
        }
        _ => {
            if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
                state.input.handle_edit_key(key, width);
            }
            ModalKeyOutcome::None
        }
    }
}

impl AppState {
    /// Opens the generic board modal backing `CommandActionKind::InspectBoard`.
    pub(crate) fn open_board_modal(&mut self, initial_board_id: Option<String>) -> Vec<Effect> {
        let supported = self.method_supported(methods::BOARD_LIST);
        let mut modal =
            BoardModalState::new(self.session_id.clone(), initial_board_id.clone(), supported);
        modal.modal_id = self.allocate_modal_id();
        if !supported {
            modal.error = Some("boards are not supported by this server".to_string());
            self.modals.push(Modal::Board(modal));
            return Vec::new();
        }
        let mut effects = vec![list_effect(&mut modal)];
        if self.method_supported(methods::BOARD_READ)
            && let Some(effect) = read_effect(&mut modal, &self.session_id)
        {
            effects.push(effect);
        }
        self.modals.push(Modal::Board(modal));
        effects
    }

    pub(crate) fn apply_board_posted_event(&mut self, board_id: &str, post: &BoardPostDto) {
        for modal in self.modals.iter_mut() {
            if let Modal::Board(state) = modal {
                state.apply_board_posted(board_id, post);
            }
        }
    }

    pub(crate) fn apply_board_list_outcome(
        &mut self,
        session_id: &str,
        modal_id: u64,
        request_id: u64,
        result: Result<BoardListResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        let mut effects = Vec::new();
        match result {
            Ok(list) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                        && state.list_request_id == request_id
                        && state.apply_list(list.boards.clone()).is_some()
                        && self.capabilities.supports_method(methods::BOARD_READ)
                        && let Some(effect) = read_effect(state, &self.session_id)
                    {
                        effects.push(effect);
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut matched = false;
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                        && state.list_request_id == request_id
                    {
                        matched = true;
                        state.loading = false;
                        state.error = Some(message.clone());
                    }
                }
                if matched {
                    self.report_error("list boards", &error);
                }
            }
        }
        effects
    }

    pub(crate) fn apply_board_read_outcome(
        &mut self,
        session_id: &str,
        modal_id: u64,
        request_id: u64,
        result: Result<BoardReadResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        match result {
            Ok(read) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                        && state.read_request_id == request_id
                    {
                        state.apply_read(read.clone());
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut matched = false;
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                        && state.read_request_id == request_id
                    {
                        matched = true;
                        state.loading = false;
                        state.error = Some(message.clone());
                    }
                }
                if matched {
                    self.report_error("read board", &error);
                }
            }
        }
    }

    pub(crate) fn apply_board_post_outcome(
        &mut self,
        session_id: &str,
        modal_id: u64,
        result: Result<BoardPostResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        match result {
            Ok(posted) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                    {
                        state.apply_board_posted(&posted.post.board_id, &posted.post);
                        state.error = None;
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut matched = false;
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                    {
                        matched = true;
                        state.error = Some(message.clone());
                    }
                }
                if matched {
                    self.report_error("post to board", &error);
                }
            }
        }
    }

    pub(crate) fn apply_board_mark_read_outcome(
        &mut self,
        session_id: &str,
        modal_id: u64,
        board_id: &str,
        result: Result<BoardMarkReadResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        match result {
            Ok(done) => {
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                        && state.selected_board_id.as_deref() == Some(board_id)
                    {
                        state.apply_mark_read(done.last_read_seq);
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut matched = false;
                for modal in self.modals.iter_mut() {
                    if let Modal::Board(state) = modal
                        && state.modal_id == modal_id
                    {
                        matched = true;
                        state.error = Some(message.clone());
                    }
                }
                if matched {
                    self.report_error("mark board read", &error);
                }
            }
        }
    }
}
