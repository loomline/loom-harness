//! Reentrant dispatch queue for nested tool execution.
//!
//! While a Lua callback blocks waiting for a nested host tool call, the host
//! may invoke hooks or tools on the same generation actor. Those calls would
//! deadlock if queued behind the blocked callback, so they are routed to the
//! innermost blocked callback through a LIFO stack of channels and executed
//! synchronously on the actor thread.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use loom_core::{CancellationToken, ToolUpdateSender};
use loom_ext::ExtensionContext;
use serde_json::Value as JsonValue;
use tokio::sync::oneshot;

use crate::convert::LuaReply;

pub(crate) enum ReentrantRequest {
    Invoke {
        context: ExtensionContext,
        callback_key: String,
        payload: JsonValue,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Tool {
        context: ExtensionContext,
        callback_key: String,
        args: JsonValue,
        call_id: String,
        tool_name: String,
        cancel: CancellationToken,
        updates: Option<ToolUpdateSender>,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
    Command {
        context: ExtensionContext,
        callback_key: String,
        args: String,
        reply: oneshot::Sender<Result<LuaReply, String>>,
    },
}

#[derive(Clone, Default)]
pub(crate) struct ReentrantStack {
    senders: Arc<Mutex<Vec<Sender<ReentrantRequest>>>>,
}

impl ReentrantStack {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn top(&self) -> Option<Sender<ReentrantRequest>> {
        self.senders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .cloned()
    }

    pub(crate) fn push(&self, sender: Sender<ReentrantRequest>) {
        self.senders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sender);
    }

    pub(crate) fn pop(&self) {
        self.senders.lock().unwrap_or_else(|e| e.into_inner()).pop();
    }
}
