//! Text fallback for extension custom UI in the line REPL.
//!
//! The line REPL installs [`ReplUiBroker`] into the session slot so extension
//! commands and tools can call `ctx.request_ui`. Broker methods run on the
//! extension call thread and only talk to the REPL task through an unbounded
//! command channel; [`ReplUiPump`] runs on the REPL task itself and uses the
//! REPL's own input stream and output writer, so no lock is held across I/O
//! and no terminal ownership moves across threads.
//!
//! Text flow rules:
//! - Documents are validated with the protocol validator before rendering;
//!   title/text/list/progress lines are stripped of control characters (no
//!   terminal escapes) and each field is capped at [`MAX_RENDER_CHARS`].
//! - Interactive nodes (confirm/select/input, including fields nested in rows
//!   and forms) are asked in document traversal order. Values are bool or
//!   string scalars keyed by control id.
//! - Confirm accepts `y`/`yes`/`n`/`no`, with blank using the default or
//!   `false`. Select accepts a 1-based number or exact option text, with blank
//!   using the default when present. Input accepts blank using the default or
//!   `""`. Invalid answers re-prompt. Input `secret` is not masked and
//!   `multiline` is read as a single line; the UI itself does not echo input.
//! - A line whose trimmed text is `:cancel` cancels the active request with
//!   `action = cancelled` and empty values. End of input cancels every pending
//!   request the same way, and later requests are cancelled immediately.
//! - Documents without interactive nodes render and stay pending until `wait`,
//!   which resolves them as `submitted` with empty values. Updating a pending
//!   document re-renders it, resets collected values, and re-prompts. Closing
//!   fails the waiter with a `Cancelled` error and clears the display.
//! - After EOF the pump answers every new `show` with `cancelled`, so nothing
//!   can hang.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostExtensionUiBroker, ExtensionUiHandle as HostHandle,
    ExtensionUiRequest as HostRequest,
};
use loom_core::{ErrorKind, LoomError};
use loom_protocol::ui::{
    ExtensionUiAction, ExtensionUiResponse, MAX_UI_VALUE_BYTES, UiDocument, UiListItem, UiNode,
    validate_ui_document, validate_ui_response,
};
use serde_json::{Value as JsonValue, json};
use tokio::sync::{mpsc, oneshot};

const CANCEL_TOKEN: &str = ":cancel";
const MAX_RENDER_CHARS: usize = 2000;

/// Commands sent from broker callers to the REPL-task pump.
#[derive(Debug)]
pub(crate) enum UiCommand {
    Show {
        handle: HostHandle,
        document: UiDocument,
    },
    Update {
        request_id: String,
        document: UiDocument,
    },
    Close {
        request_id: String,
        reason: Option<String>,
    },
    CloseSession {
        session_id: String,
        reason: String,
    },
    /// A waiter resolved a static document without involving the pump.
    Resolved {
        request_id: String,
    },
}

struct PendingUi {
    handle: HostHandle,
    document: UiDocument,
    waited: bool,
    sender: oneshot::Sender<Result<ExtensionUiResponse, LoomError>>,
}

struct BrokerState {
    pending: HashMap<String, PendingUi>,
    waiters: HashMap<String, oneshot::Receiver<Result<ExtensionUiResponse, LoomError>>>,
    closed: Option<String>,
}

struct ReplUiInner {
    next_id: AtomicU64,
    commands: mpsc::UnboundedSender<UiCommand>,
    state: Mutex<BrokerState>,
}

impl ReplUiInner {
    fn lock_state(&self) -> MutexGuard<'_, BrokerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Host broker installed on the line REPL session. Methods only touch the
/// broker registry and enqueue pump commands, so they never block on the REPL
/// input loop.
#[derive(Clone)]
pub(crate) struct ReplUiBroker {
    inner: Arc<ReplUiInner>,
}

/// Creates a broker and the receiver the REPL loop pumps while handling
/// commands and turns.
pub(crate) fn channel() -> (ReplUiBroker, mpsc::UnboundedReceiver<UiCommand>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let broker = ReplUiBroker {
        inner: Arc::new(ReplUiInner {
            next_id: AtomicU64::new(0),
            commands: sender,
            state: Mutex::new(BrokerState {
                pending: HashMap::new(),
                waiters: HashMap::new(),
                closed: None,
            }),
        }),
    };
    (broker, receiver)
}

fn invalid_request(reason: &str, message: &str) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message).with_details(json!({ "reason": reason }))
}

fn close_error(reason: Option<&str>) -> LoomError {
    if reason == Some("timeout") {
        return LoomError::new(ErrorKind::Timeout, "extension UI request timed out")
            .with_details(json!({ "reason": "timeout" }));
    }
    let message = match reason {
        Some(reason) if !reason.is_empty() => format!("extension UI closed: {reason}"),
        _ => "extension UI closed".to_string(),
    };
    LoomError::new(ErrorKind::Cancelled, message)
        .with_details(json!({ "reason": reason.unwrap_or("closed") }))
}

fn submitted_response() -> ExtensionUiResponse {
    ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: BTreeMap::new(),
    }
}

fn cancelled_response() -> ExtensionUiResponse {
    ExtensionUiResponse {
        action: ExtensionUiAction::Cancelled,
        values: BTreeMap::new(),
    }
}

fn node_has_interactive(node: &UiNode) -> bool {
    match node {
        UiNode::Row { children } => children.iter().any(node_has_interactive),
        UiNode::Form { fields, .. } => fields.iter().any(node_has_interactive),
        UiNode::Select { .. } | UiNode::Confirm { .. } | UiNode::Input { .. } => true,
        UiNode::Text { .. }
        | UiNode::Markdown { .. }
        | UiNode::List { .. }
        | UiNode::Progress { .. } => false,
    }
}

fn document_has_interactive(document: &UiDocument) -> bool {
    document.body.iter().any(node_has_interactive)
}

impl ReplUiBroker {
    fn deliver(&self, request_id: &str, response: ExtensionUiResponse) {
        if let Err(error) = validate_ui_response(&response) {
            self.fail_request(request_id, error);
            return;
        }
        let sender = {
            let mut state = self.inner.lock_state();
            state.pending.remove(request_id).map(|entry| entry.sender)
        };
        if let Some(sender) = sender {
            let _ = sender.send(Ok(response));
        }
    }

    fn fail_request(&self, request_id: &str, error: LoomError) {
        let sender = {
            let mut state = self.inner.lock_state();
            state.pending.remove(request_id).map(|entry| entry.sender)
        };
        if let Some(sender) = sender {
            let _ = sender.send(Err(error));
        }
    }

    /// Resolves a request whose current document has no interactive nodes, but
    /// only after the extension started waiting for it. This keeps a pending
    /// `show -> update -> close` sequence deterministic while still making a
    /// static `request_ui` return `submitted`.
    fn resolve_if_waiting_static(&self, request_id: &str) -> bool {
        let sender = {
            let mut state = self.inner.lock_state();
            let ready = state
                .pending
                .get(request_id)
                .is_some_and(|entry| entry.waited && !document_has_interactive(&entry.document));
            if !ready {
                return false;
            }
            state.pending.remove(request_id).map(|entry| entry.sender)
        };
        let Some(sender) = sender else {
            return false;
        };
        let _ = sender.send(Ok(submitted_response()));
        true
    }

    /// Fails every pending request and refuses new shows. Called when the REPL
    /// exits so no extension waiter can stay blocked.
    pub(crate) fn shutdown(&self, reason: &str) {
        let senders = {
            let mut state = self.inner.lock_state();
            if state.closed.is_none() {
                state.closed = Some(reason.to_string());
            }
            state
                .pending
                .drain()
                .map(|(_, entry)| entry.sender)
                .collect::<Vec<_>>()
        };
        for sender in senders {
            let _ = sender.send(Err(close_error(Some(reason))));
        }
    }
}

#[async_trait]
impl HostExtensionUiBroker for ReplUiBroker {
    async fn show(&self, request: HostRequest) -> Result<HostHandle, LoomError> {
        validate_ui_document(&request.document)?;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let request_id = format!("repl-ui-{id}");
        let handle = HostHandle {
            request_id: request_id.clone(),
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        };
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.inner.lock_state();
            if let Some(reason) = state.closed.as_deref() {
                return Err(close_error(Some(reason)));
            }
            state.pending.insert(
                request_id.clone(),
                PendingUi {
                    handle: handle.clone(),
                    document: request.document.clone(),
                    waited: false,
                    sender,
                },
            );
            state.waiters.insert(request_id.clone(), receiver);
        }
        let command = UiCommand::Show {
            handle: handle.clone(),
            document: request.document,
        };
        if self.inner.commands.send(command).is_err() {
            let mut state = self.inner.lock_state();
            state.pending.remove(&request_id);
            state.waiters.remove(&request_id);
            return Err(close_error(Some("closed")));
        }
        Ok(handle)
    }

    async fn update(&self, handle: &HostHandle, document: UiDocument) -> Result<(), LoomError> {
        validate_ui_document(&document)?;
        {
            let mut state = self.inner.lock_state();
            let matches = state
                .pending
                .get_mut(&handle.request_id)
                .filter(|entry| entry.handle.session_id == handle.session_id);
            let Some(entry) = matches else {
                return Err(invalid_request(
                    "unknown_extension_ui_request",
                    "extension UI request is not pending",
                ));
            };
            entry.document = document.clone();
        }
        self.inner
            .commands
            .send(UiCommand::Update {
                request_id: handle.request_id.clone(),
                document,
            })
            .map_err(|_| close_error(Some("closed")))
    }

    async fn close(&self, handle: &HostHandle, reason: Option<String>) -> Result<(), LoomError> {
        let sender = {
            let mut state = self.inner.lock_state();
            let matches = state
                .pending
                .get(&handle.request_id)
                .is_some_and(|entry| entry.handle.session_id == handle.session_id);
            if !matches {
                return Ok(());
            }
            state
                .pending
                .remove(&handle.request_id)
                .map(|entry| entry.sender)
        };
        let _ = self.inner.commands.send(UiCommand::Close {
            request_id: handle.request_id.clone(),
            reason: reason.clone(),
        });
        if let Some(sender) = sender {
            let _ = sender.send(Err(close_error(reason.as_deref())));
        }
        Ok(())
    }

    async fn wait(&self, handle: &HostHandle) -> Result<ExtensionUiResponse, LoomError> {
        let receiver = {
            let mut state = self.inner.lock_state();
            let receiver = state.waiters.remove(&handle.request_id).ok_or_else(|| {
                invalid_request(
                    "unknown_extension_ui_request",
                    "extension UI request is not pending or was already awaited",
                )
            })?;
            let mut mismatch = false;
            let mut resolve_static = false;
            if let Some(entry) = state.pending.get_mut(&handle.request_id) {
                if entry.handle.session_id != handle.session_id {
                    mismatch = true;
                } else if !document_has_interactive(&entry.document) {
                    resolve_static = true;
                } else {
                    entry.waited = true;
                }
            }
            if mismatch {
                state.waiters.insert(handle.request_id.clone(), receiver);
                return Err(invalid_request(
                    "unknown_extension_ui_request",
                    "extension UI request belongs to another session",
                ));
            }
            if resolve_static {
                let response = submitted_response();
                if let Some(entry) = state.pending.remove(&handle.request_id) {
                    let _ = entry.sender.send(Ok(response.clone()));
                }
                drop(state);
                let _ = self.inner.commands.send(UiCommand::Resolved {
                    request_id: handle.request_id.clone(),
                });
                return Ok(response);
            }
            receiver
        };
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(close_error(Some("closed"))),
        }
    }

    async fn close_session(&self, session_id: &str, reason: &str) {
        let senders = {
            let mut state = self.inner.lock_state();
            let ids = state
                .pending
                .iter()
                .filter(|(_, entry)| entry.handle.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| state.pending.remove(&id).map(|entry| entry.sender))
                .collect::<Vec<_>>()
        };
        let _ = self.inner.commands.send(UiCommand::CloseSession {
            session_id: session_id.to_string(),
            reason: reason.to_string(),
        });
        for sender in senders {
            let _ = sender.send(Err(close_error(Some(reason))));
        }
    }
}

#[derive(Debug)]
enum StaticStep {
    Text {
        text: String,
        link: Option<String>,
    },
    List {
        items: Vec<UiListItem>,
    },
    Progress {
        label: Option<String>,
        current: u64,
        total: Option<u64>,
    },
}

#[derive(Clone, Debug)]
enum Field {
    Confirm {
        id: String,
        label: String,
        default: Option<bool>,
    },
    Select {
        id: String,
        label: String,
        options: Vec<String>,
        default: Option<String>,
    },
    Input {
        id: String,
        label: String,
        placeholder: Option<String>,
        default: Option<String>,
    },
}

impl Field {
    fn id(&self) -> &str {
        match self {
            Field::Confirm { id, .. } | Field::Select { id, .. } | Field::Input { id, .. } => id,
        }
    }
}

#[derive(Debug)]
enum Step {
    Static(StaticStep),
    Field(Field),
}

fn flatten_node(node: &UiNode, steps: &mut Vec<Step>) {
    match node {
        UiNode::Text { text, link } => steps.push(Step::Static(StaticStep::Text {
            text: text.clone(),
            link: link.clone(),
        })),
        UiNode::Markdown { text } => steps.push(Step::Static(StaticStep::Text {
            text: text.clone(),
            link: None,
        })),
        UiNode::Row { children } => {
            for child in children {
                flatten_node(child, steps);
            }
        }
        UiNode::Form { fields, .. } => {
            for field in fields {
                flatten_node(field, steps);
            }
        }
        UiNode::Select {
            id,
            label,
            options,
            default,
        } => steps.push(Step::Field(Field::Select {
            id: id.clone(),
            label: label.clone(),
            options: options.clone(),
            default: default.clone(),
        })),
        UiNode::Confirm { id, label, default } => steps.push(Step::Field(Field::Confirm {
            id: id.clone(),
            label: label.clone(),
            default: *default,
        })),
        UiNode::Input {
            id,
            label,
            placeholder,
            default,
            ..
        } => steps.push(Step::Field(Field::Input {
            id: id.clone(),
            label: label.clone(),
            placeholder: placeholder.clone(),
            default: default.clone(),
        })),
        UiNode::List { items } => steps.push(Step::Static(StaticStep::List {
            items: items.clone(),
        })),
        UiNode::Progress {
            label,
            current,
            total,
        } => steps.push(Step::Static(StaticStep::Progress {
            label: label.clone(),
            current: *current,
            total: *total,
        })),
    }
}

fn flatten_document(document: &UiDocument) -> Vec<Step> {
    let mut steps = Vec::new();
    for node in &document.body {
        flatten_node(node, &mut steps);
    }
    steps
}

struct ActiveUi {
    handle: HostHandle,
    document: UiDocument,
    steps: VecDeque<Step>,
    current: Option<Field>,
    values: BTreeMap<String, JsonValue>,
}

impl ActiveUi {
    fn new(handle: HostHandle, document: UiDocument) -> Self {
        let steps = flatten_document(&document).into();
        Self {
            handle,
            document,
            steps,
            current: None,
            values: BTreeMap::new(),
        }
    }

    fn reset(&mut self, document: UiDocument) {
        self.document = document;
        self.steps = flatten_document(&self.document).into();
        self.current = None;
        self.values.clear();
    }

    fn wants_line(&self) -> bool {
        self.current.is_some()
    }
}

/// Runs the text fallback on the REPL task. Callers forward broker commands
/// and input lines to it; it never awaits or locks.
pub(crate) struct ReplUiPump {
    broker: ReplUiBroker,
    active: Option<ActiveUi>,
    queue: VecDeque<ActiveUi>,
    eof: bool,
}

impl ReplUiPump {
    pub(crate) fn new(broker: ReplUiBroker) -> Self {
        Self {
            broker,
            active: None,
            queue: VecDeque::new(),
            eof: false,
        }
    }

    /// True when the next input line belongs to an extension UI prompt.
    pub(crate) fn wants_line(&self) -> bool {
        self.active.as_ref().is_some_and(ActiveUi::wants_line)
    }

    pub(crate) fn handle_command(&mut self, command: UiCommand, write: &dyn Fn(&str)) {
        match command {
            UiCommand::Show { handle, document } => self.handle_show(handle, document, write),
            UiCommand::Update {
                request_id,
                document,
            } => self.handle_update(&request_id, document, write),
            UiCommand::Close { request_id, reason } => {
                self.handle_close(&request_id, reason.as_deref(), write)
            }
            UiCommand::CloseSession { session_id, reason } => {
                self.handle_close_session(&session_id, &reason, write)
            }
            UiCommand::Resolved { request_id } => self.handle_resolved(&request_id, write),
        }
    }

    fn handle_show(&mut self, handle: HostHandle, document: UiDocument, write: &dyn Fn(&str)) {
        if self.eof {
            self.broker
                .deliver(&handle.request_id, cancelled_response());
            return;
        }
        let ui = ActiveUi::new(handle, document);
        if self.active.as_ref().is_some_and(ActiveUi::wants_line) {
            self.queue.push_back(ui);
            return;
        }
        self.active = None;
        self.begin(ui, write);
    }

    fn begin(&mut self, ui: ActiveUi, write: &dyn Fn(&str)) {
        render_document_header(&ui.document, write);
        self.active = Some(ui);
        let _ = self.advance(write);
    }

    fn handle_update(&mut self, request_id: &str, document: UiDocument, write: &dyn Fn(&str)) {
        if self.eof {
            return;
        }
        if let Some(index) = self
            .queue
            .iter()
            .position(|ui| ui.handle.request_id == request_id)
        {
            if let Some(ui) = self.queue.get_mut(index) {
                ui.reset(document);
            }
            if self.broker.resolve_if_waiting_static(request_id) {
                self.queue.remove(index);
            }
            return;
        }
        if !self
            .active
            .as_ref()
            .is_some_and(|ui| ui.handle.request_id == request_id)
        {
            return;
        }
        if let Some(ui) = self.active.as_mut() {
            ui.reset(document.clone());
        }
        emit(write, "── extension UI updated ──");
        render_document_header(&document, write);
        if !self.advance(write) && self.broker.resolve_if_waiting_static(request_id) {
            self.active = None;
            self.start_next(write);
        }
    }

    fn handle_close(&mut self, request_id: &str, reason: Option<&str>, write: &dyn Fn(&str)) {
        let active_matches = self
            .active
            .as_ref()
            .is_some_and(|ui| ui.handle.request_id == request_id);
        if active_matches {
            self.active = None;
            let notice = match reason.filter(|reason| !reason.is_empty()) {
                Some(reason) => format!("(extension UI closed: {})", sanitize_inline(reason)),
                None => "(extension UI closed)".to_string(),
            };
            emit(write, &notice);
            self.start_next(write);
            return;
        }
        if let Some(index) = self
            .queue
            .iter()
            .position(|ui| ui.handle.request_id == request_id)
        {
            self.queue.remove(index);
        }
    }

    fn handle_close_session(&mut self, session_id: &str, reason: &str, write: &dyn Fn(&str)) {
        self.queue.retain(|ui| ui.handle.session_id != session_id);
        let active_matches = self
            .active
            .as_ref()
            .is_some_and(|ui| ui.handle.session_id == session_id);
        if active_matches {
            self.active = None;
            let notice = if reason.is_empty() {
                "(extension UI closed)".to_string()
            } else {
                format!("(extension UI closed: {})", sanitize_inline(reason))
            };
            emit(write, &notice);
            self.start_next(write);
        }
    }

    fn handle_resolved(&mut self, request_id: &str, write: &dyn Fn(&str)) {
        let active_matches = self
            .active
            .as_ref()
            .is_some_and(|ui| ui.handle.request_id == request_id);
        if active_matches {
            self.active = None;
            self.start_next(write);
            return;
        }
        if let Some(index) = self
            .queue
            .iter()
            .position(|ui| ui.handle.request_id == request_id)
        {
            self.queue.remove(index);
        }
    }

    /// Advances the active document to the next interactive field. Returns
    /// true when a field is waiting for a line, false when the document's
    /// steps are exhausted.
    fn advance(&mut self, write: &dyn Fn(&str)) -> bool {
        let Some(ui) = self.active.as_mut() else {
            return false;
        };
        loop {
            match ui.steps.pop_front() {
                Some(Step::Static(step)) => render_static(&step, write),
                Some(Step::Field(field)) => {
                    write_field_prompt(&field, write);
                    ui.current = Some(field);
                    return true;
                }
                None => return false,
            }
        }
    }

    pub(crate) fn handle_line(&mut self, line: &str, write: &dyn Fn(&str)) {
        if self.eof {
            return;
        }
        if line.trim() == CANCEL_TOKEN {
            self.cancel_active(write);
            return;
        }
        let Some(field) = self.active.as_ref().and_then(|ui| ui.current.clone()) else {
            return;
        };
        match parse_answer(&field, line) {
            Ok(value) => {
                if let Some(ui) = self.active.as_mut() {
                    ui.current = None;
                    ui.values.insert(field.id().to_string(), value);
                }
                if !self.advance(write) {
                    self.finish_submitted(write);
                }
            }
            Err(message) => {
                emit(write, &format!("invalid input: {message}"));
                write_field_prompt(&field, write);
            }
        }
    }

    fn finish_submitted(&mut self, write: &dyn Fn(&str)) {
        if let Some(ui) = self.active.take() {
            let response = ExtensionUiResponse {
                action: ExtensionUiAction::Submitted,
                values: ui.values,
            };
            self.broker.deliver(&ui.handle.request_id, response);
        }
        self.start_next(write);
    }

    fn cancel_active(&mut self, write: &dyn Fn(&str)) {
        let Some(ui) = self.active.take() else {
            return;
        };
        self.broker
            .deliver(&ui.handle.request_id, cancelled_response());
        emit(write, "(extension UI cancelled)");
        self.start_next(write);
    }

    pub(crate) fn handle_eof(&mut self, write: &dyn Fn(&str)) {
        if self.eof {
            return;
        }
        self.eof = true;
        let had_ui = self.active.is_some() || !self.queue.is_empty();
        if let Some(ui) = self.active.take() {
            self.broker
                .deliver(&ui.handle.request_id, cancelled_response());
        }
        while let Some(ui) = self.queue.pop_front() {
            self.broker
                .deliver(&ui.handle.request_id, cancelled_response());
        }
        if had_ui {
            emit(write, "(extension UI cancelled: end of input)");
        }
    }

    fn start_next(&mut self, write: &dyn Fn(&str)) {
        self.active = None;
        while let Some(ui) = self.queue.pop_front() {
            render_document_header(&ui.document, write);
            self.active = Some(ui);
            if self.advance(write) {
                return;
            }
            if self.queue.is_empty() {
                return;
            }
            self.active = None;
        }
    }

    /// Ends the pump with the REPL, failing every pending waiter.
    pub(crate) fn shutdown(&mut self, reason: &str) {
        self.broker.shutdown(reason);
        self.active = None;
        self.queue.clear();
    }
}

fn parse_answer(field: &Field, line: &str) -> Result<JsonValue, String> {
    let trimmed = line.trim();
    match field {
        Field::Confirm { default, .. } => {
            if trimmed.is_empty() {
                return Ok(JsonValue::Bool(default.unwrap_or(false)));
            }
            match trimmed.to_ascii_lowercase().as_str() {
                "y" | "yes" => Ok(JsonValue::Bool(true)),
                "n" | "no" => Ok(JsonValue::Bool(false)),
                _ => Err("expected y or n".to_string()),
            }
        }
        Field::Select {
            options, default, ..
        } => {
            if trimmed.is_empty() {
                return match default {
                    Some(default) => Ok(JsonValue::String(default.clone())),
                    None => Err(format!("expected 1-{} or an option", options.len())),
                };
            }
            if let Ok(number) = trimmed.parse::<usize>() {
                if (1..=options.len()).contains(&number) {
                    return Ok(JsonValue::String(options[number - 1].clone()));
                }
                return Err(format!("expected 1-{} or an option", options.len()));
            }
            if let Some(option) = options.iter().find(|option| option.as_str() == trimmed) {
                return Ok(JsonValue::String(option.clone()));
            }
            Err(format!("expected 1-{} or an option", options.len()))
        }
        Field::Input { default, .. } => {
            if trimmed.is_empty() {
                return Ok(JsonValue::String(default.clone().unwrap_or_default()));
            }
            if line.len() > MAX_UI_VALUE_BYTES {
                return Err(format!("input exceeds {MAX_UI_VALUE_BYTES} bytes"));
            }
            Ok(JsonValue::String(line.to_string()))
        }
    }
}

fn emit(write: &dyn Fn(&str), line: &str) {
    write(&format!("{line}\n"));
}

fn sanitize_text(input: &str, multiline: bool) -> String {
    let mut output = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    for ch in input.chars() {
        let mapped = match ch {
            '\r' => None,
            '\n' if multiline => Some('\n'),
            '\n' => Some(' '),
            '\t' => Some(' '),
            other if other.is_control() => None,
            other => Some(other),
        };
        let Some(mapped) = mapped else {
            continue;
        };
        if chars >= MAX_RENDER_CHARS {
            truncated = true;
            break;
        }
        output.push(mapped);
        chars += 1;
    }
    if truncated {
        output.push('…');
    }
    output
}

fn sanitize_inline(text: &str) -> String {
    sanitize_text(text, false)
}

fn sanitize_block(text: &str) -> String {
    sanitize_text(text, true)
}

fn render_document_header(document: &UiDocument, write: &dyn Fn(&str)) {
    if let Some(title) = document.title.as_deref() {
        let title = sanitize_inline(title);
        if !title.is_empty() {
            emit(write, &format!("── {title} ──"));
        }
    }
}

fn render_static(step: &StaticStep, write: &dyn Fn(&str)) {
    match step {
        StaticStep::Text { text, link } => {
            let text = sanitize_block(text);
            for line in text.split('\n') {
                emit(write, line);
            }
            if let Some(link) = link {
                emit(write, &format!("link: {}", sanitize_inline(link)));
            }
        }
        StaticStep::List { items } => {
            if items.is_empty() {
                emit(write, "(empty list)");
            }
            for item in items {
                let mut line = format!("- {}", sanitize_inline(&item.label));
                if let Some(detail) = item.detail.as_deref() {
                    let detail = sanitize_inline(detail);
                    if !detail.is_empty() {
                        line.push_str(&format!(": {detail}"));
                    }
                }
                if let Some(link) = item.link.as_deref() {
                    line.push_str(&format!(" ({})", sanitize_inline(link)));
                }
                emit(write, &line);
            }
        }
        StaticStep::Progress {
            label,
            current,
            total,
        } => {
            let label = label
                .as_deref()
                .map(sanitize_inline)
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| "progress".to_string());
            let line = match total {
                Some(total) => format!("{label}: {current}/{total}"),
                None => format!("{label}: {current}"),
            };
            emit(write, &line);
        }
    }
}

fn write_field_prompt(field: &Field, write: &dyn Fn(&str)) {
    match field {
        Field::Confirm { label, default, .. } => {
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "confirm".to_string()
            } else {
                label
            };
            let hint = if *default == Some(true) { "Y/n" } else { "y/N" };
            emit(write, &format!("{label} [{hint}]"));
        }
        Field::Select {
            label,
            options,
            default,
            ..
        } => {
            for (index, option) in options.iter().enumerate() {
                let marker = if default.as_deref() == Some(option.as_str()) {
                    " (default)"
                } else {
                    ""
                };
                emit(
                    write,
                    &format!("  {}) {}{}", index + 1, sanitize_inline(option), marker),
                );
            }
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "select".to_string()
            } else {
                label
            };
            let prompt = match default {
                Some(default) => format!(
                    "{label} [1-{}, default: {}]",
                    options.len(),
                    sanitize_inline(default)
                ),
                None => format!("{label} [1-{}]", options.len()),
            };
            emit(write, &prompt);
        }
        Field::Input {
            label,
            placeholder,
            default,
            ..
        } => {
            if let Some(placeholder) = placeholder.as_deref() {
                let placeholder = sanitize_inline(placeholder);
                if !placeholder.is_empty() {
                    emit(write, &format!("hint: {placeholder}"));
                }
            }
            let label = sanitize_inline(label);
            let label = if label.is_empty() {
                "input".to_string()
            } else {
                label
            };
            let prompt = match default {
                Some(default) => format!("{label} [default: {}]", sanitize_inline(default)),
                None => label,
            };
            emit(write, &prompt);
        }
    }
}

#[cfg(test)]
#[path = "repl_ui_tests.rs"]
mod tests;
