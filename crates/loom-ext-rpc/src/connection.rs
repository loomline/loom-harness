//! JSON-RPC connection state over a framed byte stream.
//!
//! A reader thread parses incoming lines and resolves pending requests; a
//! writer thread serializes outgoing lines. The connection is independent of
//! process management so it can be driven over in-memory duplex pipes in
//! tests and over child stdin/stdout in [`crate::process::RpcProcess`].

use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures::FutureExt;
use futures::channel::oneshot;
use futures_timer::Delay;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError, ToolUpdateSender};
use serde_json::{Value, json};

use crate::codec::LfCodec;
use crate::protocol::{
    DEFAULT_MAX_MESSAGE_BYTES, IncomingMessage, ProgressParams, RpcErrorObject, RpcId,
    error_response_envelope, notification_envelope, parse_incoming, request_envelope,
    response_envelope,
};

enum WriterMsg {
    Frame(Vec<u8>),
    Close,
}

struct PendingRequest {
    method: String,
    sender: oneshot::Sender<Result<Value, LoomError>>,
}

/// Cap on remembered abandoned request ids. Beyond this the oldest id is
/// evicted so a child that never answers timed-out or cancelled calls cannot
/// grow connection state without bound.
const MAX_ABANDONED_IDS: usize = 1024;

/// Bounded set of request ids whose callers stopped waiting. The eviction
/// order is insertion order. Tracks whether any id was evicted so late
/// responses after overflow warn and continue instead of tearing down a
/// healthy connection.
#[derive(Default)]
struct AbandonedIds {
    order: VecDeque<RpcId>,
    evicted_any: bool,
}

impl AbandonedIds {
    fn insert(&mut self, id: RpcId) {
        if self.order.contains(&id) {
            return;
        }
        while self.order.len() >= MAX_ABANDONED_IDS {
            self.order.pop_front();
            self.evicted_any = true;
        }
        self.order.push_back(id);
    }

    fn has_evicted(&self) -> bool {
        self.evicted_any
    }

    fn remove(&mut self, id: &RpcId) -> bool {
        if let Some(index) = self.order.iter().position(|existing| existing == id) {
            self.order.remove(index);
            true
        } else {
            false
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.evicted_any = false;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    fn contains(&self, id: &RpcId) -> bool {
        self.order.contains(id)
    }
}

struct ConnState {
    closed: Option<LoomError>,
    pending: HashMap<u64, PendingRequest>,
    abandoned: AbandonedIds,
    progress: HashMap<String, (u64, ToolUpdateSender)>,
}

/// Cleans up a pending request if its future is dropped before a response,
/// timeout, or cancellation resolves it.
struct PendingGuard<'a> {
    inner: &'a ConnectionInner,
    id: u64,
    cancel_notification: Option<&'a (&'a str, Value)>,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.inner.abandon_pending(self.id) {
            self.inner.send_cancel_best_effort(self.cancel_notification);
        }
    }
}

struct ConnectionInner {
    label: String,
    codec: LfCodec,
    writer: Mutex<Option<Sender<WriterMsg>>>,
    state: Mutex<ConnState>,
    next_id: AtomicU64,
    threads: Mutex<Vec<JoinHandle<()>>>,
    input_closed: Option<Arc<AtomicBool>>,
}

enum PendingLookup {
    Found(PendingRequest),
    Abandoned,
    Closed,
    EvictedUnknown,
    Unknown,
}

type PendingResult = Result<Value, LoomError>;

/// One JSON-RPC connection. Cloning shares the same background threads.
#[derive(Clone)]
pub(crate) struct RpcConnection {
    inner: Arc<ConnectionInner>,
}

/// Removes a call's progress registration when dropped.
pub(crate) struct ProgressGuard {
    inner: Arc<ConnectionInner>,
    call_id: String,
    token: u64,
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock_state();
        if state
            .progress
            .get(&self.call_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            state.progress.remove(&self.call_id);
        }
    }
}

impl RpcConnection {
    pub(crate) fn new(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        label: impl Into<String>,
        max_message_bytes: usize,
        input_closed: Option<Arc<AtomicBool>>,
    ) -> Result<Self, LoomError> {
        let max_message_bytes = if max_message_bytes == 0 {
            DEFAULT_MAX_MESSAGE_BYTES
        } else {
            max_message_bytes
        };
        let (writer_tx, writer_rx) = mpsc::channel::<WriterMsg>();
        let inner = Arc::new(ConnectionInner {
            label: label.into(),
            codec: LfCodec::new(max_message_bytes),
            writer: Mutex::new(Some(writer_tx)),
            state: Mutex::new(ConnState {
                closed: None,
                pending: HashMap::new(),
                abandoned: AbandonedIds::default(),
                progress: HashMap::new(),
            }),
            next_id: AtomicU64::new(1),
            threads: Mutex::new(Vec::new()),
            input_closed,
        });
        let writer_inner = Arc::clone(&inner);
        let writer_handle = thread::Builder::new()
            .name("loom-ext-rpc-writer".to_string())
            .spawn(move || writer_loop(writer_inner, writer, writer_rx))
            .map_err(|error| spawn_thread_error(&error))?;
        let reader_inner = Arc::clone(&inner);
        let reader_handle = thread::Builder::new()
            .name("loom-ext-rpc-reader".to_string())
            .spawn(move || reader_loop(reader_inner, reader));
        let reader_handle = match reader_handle {
            Ok(handle) => handle,
            Err(error) => {
                inner.close_input();
                let _ = writer_handle.join();
                return Err(spawn_thread_error(&error));
            }
        };
        {
            let mut threads = inner.threads.lock().unwrap_or_else(|e| e.into_inner());
            threads.push(writer_handle);
            threads.push(reader_handle);
        }
        Ok(Self { inner })
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LoomError> {
        self.inner
            .request(method, params, timeout, None, None)
            .await
    }

    pub(crate) async fn request_cancellable(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
        cancel_notification: Option<(&str, Value)>,
    ) -> Result<Value, LoomError> {
        self.inner
            .request(method, params, timeout, cancel, cancel_notification)
            .await
    }

    pub(crate) fn notify(&self, method: &str, params: Value) -> Result<(), LoomError> {
        self.inner
            .send_value(&notification_envelope(method, params))
    }

    pub(crate) fn register_progress(
        &self,
        call_id: impl Into<String>,
        sender: ToolUpdateSender,
    ) -> ProgressGuard {
        let call_id = call_id.into();
        let token = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .lock_state()
            .progress
            .insert(call_id.clone(), (token, sender));
        ProgressGuard {
            inner: Arc::clone(&self.inner),
            call_id,
            token,
        }
    }

    pub(crate) fn close_input(&self) {
        self.inner.close_input();
    }

    pub(crate) fn fail_closed(&self, error: LoomError) {
        self.inner.fail_closed(error);
    }

    pub(crate) fn join_background(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut threads = self.inner.threads.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *threads)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn spawn_thread_error(error: &std::io::Error) -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        format!("failed to spawn extension RPC I/O thread: {error}"),
    )
}

fn reader_loop(inner: Arc<ConnectionInner>, reader: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(reader);
    loop {
        match inner.codec.read_frame(&mut reader) {
            Ok(Some(value)) => {
                if let Err(error) = inner.handle_incoming(value) {
                    inner.fail_closed(error);
                    break;
                }
            }
            Ok(None) => {
                let error = LoomError::new(
                    ErrorKind::Upstream,
                    format!(
                        "extension process exited: stdout closed for `{}`",
                        inner.label
                    ),
                )
                .with_phase(ErrorPhase::Transport);
                inner.fail_closed(error);
                break;
            }
            Err(error) => {
                inner.fail_closed(error);
                break;
            }
        }
    }
}

fn writer_loop(
    inner: Arc<ConnectionInner>,
    mut writer: Box<dyn Write + Send>,
    receiver: mpsc::Receiver<WriterMsg>,
) {
    while let Ok(message) = receiver.recv() {
        match message {
            WriterMsg::Frame(bytes) => {
                if let Err(error) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                    let error = LoomError::new(
                        ErrorKind::Upstream,
                        format!(
                            "extension process exited: failed to write to `{}`: {error}",
                            inner.label
                        ),
                    )
                    .with_phase(ErrorPhase::Transport);
                    inner.fail_closed(error);
                    break;
                }
            }
            WriterMsg::Close => break,
        }
    }
    // Report closure only after the writer (the child's stdin) is dropped.
    drop(writer);
    if let Some(flag) = &inner.input_closed {
        flag.store(true, Ordering::SeqCst);
    }
}

impl ConnectionInner {
    fn lock_state(&self) -> MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn send_value(&self, value: &Value) -> Result<(), LoomError> {
        let frame = self.codec.encode(value)?;
        let sender = {
            let writer = self
                .writer
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match writer.as_ref() {
                Some(sender) => sender.clone(),
                None => return Err(self.unavailable_error()),
            }
        };
        sender
            .send(WriterMsg::Frame(frame))
            .map_err(|_| self.unavailable_error())
    }

    fn unavailable_error(&self) -> LoomError {
        if let Some(error) = self.closed_error() {
            return error;
        }
        LoomError::new(
            ErrorKind::Upstream,
            format!(
                "extension process exited: input closed for `{}`",
                self.label
            ),
        )
        .with_phase(ErrorPhase::Transport)
    }

    fn closed_error(&self) -> Option<LoomError> {
        self.lock_state().closed.clone()
    }

    fn close_input(&self) {
        let sender = {
            let mut writer = self
                .writer
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            writer.take()
        };
        if let Some(sender) = sender {
            let _ = sender.send(WriterMsg::Close);
        }
    }

    fn fail_closed(&self, error: LoomError) {
        let pending: Vec<PendingRequest> = {
            let mut state = self.lock_state();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(error.clone());
            state.abandoned.clear();
            state.progress.clear();
            state.pending.drain().map(|(_, pending)| pending).collect()
        };
        self.close_input();
        for pending in pending {
            let _ = pending.sender.send(Err(error.clone()));
        }
    }

    fn remove_pending(&self, id: u64) {
        self.lock_state().pending.remove(&id);
    }

    fn abandon_pending(&self, id: u64) -> bool {
        let mut state = self.lock_state();
        if state.pending.remove(&id).is_some() {
            state.abandoned.insert(RpcId::Number(id));
            true
        } else {
            false
        }
    }

    fn send_cancel_best_effort(&self, notification: Option<&(&str, Value)>) {
        let Some((method, params)) = notification else {
            return;
        };
        let envelope = notification_envelope(method, params.clone());
        if let Err(error) = self.send_value(&envelope) {
            tracing::debug!(
                target: "loom_ext_rpc",
                error = %error.message,
                "failed to send cancellation notification"
            );
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
        cancel_notification: Option<(&str, Value)>,
    ) -> Result<Value, LoomError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(LoomError::cancel().with_details(json!({ "method": method })));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel::<PendingResult>();
        {
            let mut state = self.lock_state();
            if let Some(error) = &state.closed {
                return Err(error.clone());
            }
            state.pending.insert(
                id,
                PendingRequest {
                    method: method.to_string(),
                    sender,
                },
            );
        }
        let envelope = request_envelope(id, method, params);
        if let Err(error) = self.send_value(&envelope) {
            self.remove_pending(id);
            return Err(error);
        }
        let _pending_guard = PendingGuard {
            inner: self,
            id,
            cancel_notification: cancel_notification.as_ref(),
        };
        let response = receiver.fuse();
        let delay = Delay::new(timeout).fuse();
        let cancel_future = async {
            match cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        }
        .fuse();
        futures::pin_mut!(response, delay, cancel_future);
        futures::select! {
            result = response => match result {
                Ok(outcome) => outcome,
                Err(_) => Err(self.closed_error().unwrap_or_else(|| {
                    LoomError::new(
                        ErrorKind::Internal,
                        format!("extension request `{method}` response channel closed"),
                    )
                })),
            },
            _ = delay => {
                if self.abandon_pending(id) {
                    self.send_cancel_best_effort(cancel_notification.as_ref());
                }
                Err(LoomError::new(
                    ErrorKind::Timeout,
                    format!(
                        "extension request `{method}` timed out after {} ms",
                        timeout.as_millis()
                    ),
                )
                .with_phase(ErrorPhase::Protocol)
                .with_details(json!({
                    "method": method,
                    "timeout_ms": timeout.as_millis() as u64,
                })))
            }
            _ = cancel_future => {
                if self.abandon_pending(id) {
                    self.send_cancel_best_effort(cancel_notification.as_ref());
                }
                Err(LoomError::cancel().with_details(json!({ "method": method })))
            }
        }
    }

    fn handle_incoming(&self, value: Value) -> Result<(), LoomError> {
        match parse_incoming(value)? {
            IncomingMessage::Response { id, outcome } => {
                let lookup = {
                    let mut state = self.lock_state();
                    let pending = match &id {
                        RpcId::Number(number) => state.pending.remove(number),
                        RpcId::String(_) => None,
                    };
                    if let Some(pending) = pending {
                        PendingLookup::Found(pending)
                    } else if state.abandoned.remove(&id) {
                        PendingLookup::Abandoned
                    } else if state.closed.is_some() {
                        PendingLookup::Closed
                    } else if state.abandoned.has_evicted() {
                        PendingLookup::EvictedUnknown
                    } else {
                        PendingLookup::Unknown
                    }
                };
                match lookup {
                    PendingLookup::Found(pending) => {
                        let result = match outcome {
                            Ok(value) => Ok(value),
                            Err(error) => Err(error.to_loom_error(&pending.method)),
                        };
                        let _ = pending.sender.send(result);
                        Ok(())
                    }
                    PendingLookup::Abandoned | PendingLookup::Closed => Ok(()),
                    PendingLookup::EvictedUnknown => {
                        tracing::warn!(
                            target: "loom_ext_rpc",
                            extension = %self.label,
                            response_id = %id,
                            "ignoring unknown JSON-RPC response id after abandoned-id eviction"
                        );
                        Ok(())
                    }
                    PendingLookup::Unknown => Err(LoomError::new(
                        ErrorKind::Upstream,
                        format!("unexpected JSON-RPC response id {id}"),
                    )
                    .with_phase(ErrorPhase::Protocol)),
                }
            }
            IncomingMessage::Request { id, method, params } => {
                let outcome = match method.as_str() {
                    "progress" => self.handle_progress(params).map(|()| Value::Null),
                    "log" | "notify" => {
                        tracing::debug!(
                            target: "loom_ext_rpc",
                            extension = %self.label,
                            method = %method,
                            "extension notification request"
                        );
                        Ok(Value::Null)
                    }
                    _ => Err(RpcErrorObject::method_not_found(&method)),
                };
                let envelope = match outcome {
                    Ok(result) => response_envelope(&id, result),
                    Err(error) => error_response_envelope(&id, &error),
                };
                self.send_value(&envelope)
            }
            IncomingMessage::Notification { method, params } => {
                match method.as_str() {
                    "progress" => {
                        if let Err(error) = self.handle_progress(params) {
                            tracing::debug!(
                                target: "loom_ext_rpc",
                                extension = %self.label,
                                error = %error.message,
                                "ignoring malformed progress notification"
                            );
                        }
                    }
                    "log" | "notify" => {
                        tracing::debug!(
                            target: "loom_ext_rpc",
                            extension = %self.label,
                            method = %method,
                            "extension log notification"
                        );
                    }
                    other => {
                        tracing::debug!(
                            target: "loom_ext_rpc",
                            extension = %self.label,
                            method = %other,
                            "ignoring unknown extension notification"
                        );
                    }
                }
                Ok(())
            }
        }
    }

    fn handle_progress(&self, params: Value) -> Result<(), RpcErrorObject> {
        let params: ProgressParams = serde_json::from_value(params).map_err(|error| {
            RpcErrorObject::invalid_params(format!("invalid progress params: {error}"))
        })?;
        let sender = self
            .lock_state()
            .progress
            .get(&params.call_id)
            .map(|(_, sender)| sender.clone());
        if let Some(sender) = sender {
            let _ = sender.send(params.update);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;
