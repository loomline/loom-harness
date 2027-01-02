//! Session-log ABI service (`session_log`) routed strictly by `scope.session_id`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use loom_core::{ContentBlock, ContextTrust, LoomError, Message, MessageProvenance, Role};
use loom_ext::abi::{
    SERVICE_SESSION_LOG, SESSION_READ, SESSION_WRITE, STATE_WRITE, ServiceCall, ServiceError,
    ServiceHandler,
};
use loom_session::{
    EntryKind, ExtensionContentVisibility, ExtensionStateSnapshot, ExtensionStateStatus,
    SessionStore,
};
use serde_json::{Value, json};

type WakerFn = Arc<dyn Fn() + Send + Sync>;

/// Maximum number of undrained client-visible content updates buffered per
/// session log service; oldest entries are evicted when exceeded.
pub const MAX_PENDING_CONTENT_UPDATES: usize = 512;

/// Host [`ServiceHandler`] implementing `SERVICE_SESSION_LOG` against a
/// [`SessionStore`], isolating every read and write to `call.scope.session_id`.
pub struct RuntimeSessionLogService {
    store: Arc<dyn SessionStore>,
    state_updates: Mutex<Vec<(String, ExtensionStateSnapshot)>>,
    content_updates: Mutex<VecDeque<(String, String, Message)>>,
    waker: RwLock<Option<WakerFn>>,
}

impl RuntimeSessionLogService {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store,
            state_updates: Mutex::new(Vec::new()),
            content_updates: Mutex::new(VecDeque::new()),
            waker: RwLock::new(None),
        }
    }

    pub fn set_waker(&self, waker: Option<WakerFn>) {
        *self.waker.write().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    /// Drains pending [`ExtensionStateSnapshot`] updates produced by `set_state`.
    pub fn take_state_updates(&self) -> Vec<ExtensionStateSnapshot> {
        self.state_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .map(|(_, snapshot)| snapshot)
            .collect()
    }

    /// Drains pending [`ExtensionStateSnapshot`] updates produced by `set_state`
    /// for `session_id`, preserving FIFO order for other sessions.
    pub fn take_state_updates_for_session(&self, session_id: &str) -> Vec<ExtensionStateSnapshot> {
        let mut updates = self.state_updates.lock().unwrap_or_else(|e| e.into_inner());
        let mut taken = Vec::new();
        let mut remaining = Vec::with_capacity(updates.len());
        for (sid, snapshot) in updates.drain(..) {
            if sid == session_id {
                taken.push(snapshot);
            } else {
                remaining.push((sid, snapshot));
            }
        }
        *updates = remaining;
        taken
    }

    /// Clears queued state updates (for example on session reset/switch).
    pub fn clear_state_updates(&self) {
        self.state_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Clears queued state updates belonging only to `session_id`.
    pub fn clear_state_updates_for_session(&self, session_id: &str) {
        self.state_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(sid, _)| sid != session_id);
    }

    /// Drains queued client-visible extension content updates (`user_only` /
    /// `both`) for `session_id`, preserving FIFO order.
    pub fn take_content_updates_for_session(&self, session_id: &str) -> Vec<(String, Message)> {
        let mut queue = self
            .content_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut taken = Vec::new();
        let mut remaining = VecDeque::with_capacity(queue.len());
        for item in queue.drain(..) {
            if item.0 == session_id {
                taken.push((item.1, item.2));
            } else {
                remaining.push_back(item);
            }
        }
        *queue = remaining;
        taken
    }

    /// Clears queued content updates belonging only to `session_id`.
    pub fn clear_content_updates_for_session(&self, session_id: &str) {
        self.content_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(sid, _, _)| sid != session_id);
    }

    /// Clears all queued content updates.
    pub fn clear_content_updates(&self) {
        self.content_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn notify_waker(&self) {
        let waker = self.waker.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    fn append_entry(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let namespace = call
            .params
            .get("namespace")
            .or_else(|| call.params.get("entry_type"))
            .and_then(Value::as_str)
            .filter(|ns| !ns.trim().is_empty())
            .ok_or_else(|| {
                ServiceError::InvalidParams(
                    "session_log.append_entry requires non-empty `namespace`".to_string(),
                )
            })?;
        let data = call
            .params
            .get("data")
            .or_else(|| call.params.get("payload"))
            .filter(|val| !val.is_null())
            .cloned()
            .ok_or_else(|| {
                ServiceError::InvalidParams(
                    "session_log.append_entry requires non-null `data`".to_string(),
                )
            })?;
        let entry = self
            .store
            .append(
                &call.scope.session_id,
                EntryKind::Custom {
                    namespace: Some(loom_session::extension_namespace(
                        &call.extension_id,
                        namespace,
                    )),
                    data,
                },
            )
            .map_err(map_loom_error)?;
        Ok(json!({ "entry_id": entry.id }))
    }

    fn append_content(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let body = call
            .params
            .get("payload")
            .filter(|v| v.is_object())
            .unwrap_or(&call.params);
        let custom_type = body
            .get("custom_type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ServiceError::InvalidParams(
                    "session_log.append_content: `custom_type` is required and must be a non-empty string"
                        .to_string(),
                )
            })?;
        let visibility = parse_content_visibility(body.get("visibility"))?;
        let content = parse_content_blocks(body)?;

        let kind = validate_provenance_and_extract_kind(body.get("provenance"), custom_type)?;
        // Always enforce authoritative extension provenance even if a caller
        // attempted to spoof source or trust fields.
        let provenance = MessageProvenance {
            source: format!("extension:{}", call.extension_id),
            trust: ContextTrust::Untrusted,
            kind,
        };

        let live_message = matches!(
            visibility,
            ExtensionContentVisibility::UserOnly | ExtensionContentVisibility::Both
        )
        .then(|| Message::new(Role::User, content.clone()).with_provenance(provenance.clone()));
        let entry = loom_session::append_extension_content(
            self.store.as_ref(),
            &call.scope.session_id,
            loom_session::ExtensionContentInput {
                extension: &call.extension_id,
                custom_type,
                visibility,
                provenance,
                content,
            },
        )
        .map_err(map_loom_error)?;
        if let Some(message) = live_message {
            {
                let mut queue = self
                    .content_updates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                while queue.len() >= MAX_PENDING_CONTENT_UPDATES {
                    queue.pop_front();
                }
                queue.push_back((call.scope.session_id.clone(), entry.id.clone(), message));
            }
            self.notify_waker();
        }
        Ok(json!({ "entry_id": entry.id }))
    }

    fn set_state(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let key = call
            .params
            .get("key")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ServiceError::InvalidParams(
                    "session_log.set_state requires non-empty `key`".to_string(),
                )
            })?;
        let value = call
            .params
            .get("value")
            .filter(|v| !v.is_null())
            .cloned()
            .ok_or_else(|| {
                ServiceError::InvalidParams(
                    "session_log.set_state requires non-null `value`".to_string(),
                )
            })?;
        let status: Option<ExtensionStateStatus> = match call.params.get("status") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(serde_json::from_value(raw.clone()).map_err(|err| {
                ServiceError::InvalidParams(format!("invalid `status` field: {err}"))
            })?),
        };
        let entry = self
            .store
            .append(
                &call.scope.session_id,
                EntryKind::ExtensionState {
                    extension: call.extension_id.clone(),
                    key: key.to_string(),
                    value,
                    status,
                },
            )
            .map_err(map_loom_error)?;

        let mut revision = 0u64;
        if let Ok(session) = self.store.load(&call.scope.session_id)
            && let Ok(states) = loom_session::extension_states(&session)
            && let Some(snapshot) = states
                .into_iter()
                .find(|s| s.extension == call.extension_id && s.key == key)
        {
            revision = snapshot.revision;
            self.state_updates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((call.scope.session_id.clone(), snapshot));
            self.notify_waker();
        }
        Ok(json!({ "entry_id": entry.id, "revision": revision }))
    }

    fn read_entries(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let namespace = call
            .params
            .get("namespace")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let after = call
            .params
            .get("after")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let session = self
            .store
            .load(&call.scope.session_id)
            .map_err(map_loom_error)?;
        let entries =
            loom_session::read_extension_entries(&session, &call.extension_id, namespace, after)
                .map_err(map_loom_error)?;
        Ok(json!({ "entries": entries }))
    }

    fn bookmarks(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let session = self
            .store
            .load(&call.scope.session_id)
            .map_err(map_loom_error)?;
        let bookmarks = loom_session::session_bookmarks(&session);
        Ok(json!({ "bookmarks": bookmarks }))
    }

    fn read_messages(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let session = self
            .store
            .load(&call.scope.session_id)
            .map_err(map_loom_error)?;
        let messages = session.project().map_err(map_loom_error)?;
        Ok(json!({ "messages": messages }))
    }

    fn metadata_op(&self, call: &ServiceCall) -> Result<Value, ServiceError> {
        let session_id = &call.scope.session_id;
        match call.method.as_str() {
            "session_name" => {
                let session = self.store.load(session_id).map_err(map_loom_error)?;
                Ok(json!({ "name": loom_session::session_name(&session) }))
            }
            "set_session_name" => {
                let name = required_str(&call.params, "name", "set_session_name")?;
                let entry = loom_session::set_session_name(self.store.as_ref(), session_id, name)
                    .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "clear_session_name" => {
                let entry = loom_session::clear_session_name(self.store.as_ref(), session_id)
                    .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "labels" => {
                let session = self.store.load(session_id).map_err(map_loom_error)?;
                Ok(json!({ "labels": loom_session::session_labels(&session) }))
            }
            "add_label" => {
                let label = required_str(&call.params, "label", "add_label")?;
                let entry = loom_session::add_session_label(self.store.as_ref(), session_id, label)
                    .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "remove_label" => {
                let label = required_str(&call.params, "label", "remove_label")?;
                let entry =
                    loom_session::remove_session_label(self.store.as_ref(), session_id, label)
                        .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "set_bookmark" => {
                let entry_id = required_str(&call.params, "entry_id", "set_bookmark")?;
                let label = call.params.get("label").and_then(Value::as_str);
                let entry = loom_session::set_session_bookmark(
                    self.store.as_ref(),
                    session_id,
                    entry_id,
                    label,
                )
                .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "remove_bookmark" => {
                let entry_id = required_str(&call.params, "entry_id", "remove_bookmark")?;
                let entry = loom_session::remove_session_bookmark(
                    self.store.as_ref(),
                    session_id,
                    entry_id,
                )
                .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "session_metadata" => {
                let ns = required_str(&call.params, "namespace", "session_metadata")?;
                let session = self.store.load(session_id).map_err(map_loom_error)?;
                Ok(json!({ "metadata": loom_session::session_metadata(&session, ns) }))
            }
            "set_session_metadata" => {
                let ns = call
                    .params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = call.params.get("key").and_then(Value::as_str).unwrap_or("");
                if ns.trim().is_empty() || key.trim().is_empty() {
                    return Err(ServiceError::InvalidParams(
                        "metadata namespace and key must not be empty".to_string(),
                    ));
                }
                let value = call.params.get("value").cloned().unwrap_or(Value::Null);
                let entry = loom_session::set_session_metadata(
                    self.store.as_ref(),
                    session_id,
                    ns,
                    key,
                    value,
                )
                .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            "remove_session_metadata" => {
                let ns = call
                    .params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = call.params.get("key").and_then(Value::as_str).unwrap_or("");
                if ns.trim().is_empty() || key.trim().is_empty() {
                    return Err(ServiceError::InvalidParams(
                        "metadata namespace and key must not be empty".to_string(),
                    ));
                }
                let entry =
                    loom_session::remove_session_metadata(self.store.as_ref(), session_id, ns, key)
                        .map_err(map_loom_error)?;
                Ok(json!({ "entry_id": entry.id }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown session_log method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl ServiceHandler for RuntimeSessionLogService {
    fn service_name(&self) -> &str {
        SERVICE_SESSION_LOG
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "append_entry"
            | "append_content"
            | "set_session_name"
            | "clear_session_name"
            | "add_label"
            | "remove_label"
            | "set_bookmark"
            | "remove_bookmark"
            | "set_session_metadata"
            | "remove_session_metadata" => Some(SESSION_WRITE),
            "set_state" => Some(STATE_WRITE),
            "read_entries" | "bookmarks" | "read_messages" | "session_name" | "labels"
            | "session_metadata" => Some(SESSION_READ),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "append_entry" => self.append_entry(&call),
            "append_content" => self.append_content(&call),
            "set_state" => self.set_state(&call),
            "read_entries" => self.read_entries(&call),
            "bookmarks" => self.bookmarks(&call),
            "read_messages" => self.read_messages(&call),
            _ => self.metadata_op(&call),
        }
    }
}

fn parse_content_visibility(
    value: Option<&Value>,
) -> Result<ExtensionContentVisibility, ServiceError> {
    match value {
        None | Some(Value::Null) => Ok(ExtensionContentVisibility::Both),
        Some(Value::String(s)) => match s.as_str() {
            "model_only" => Ok(ExtensionContentVisibility::ModelOnly),
            "user_only" => Ok(ExtensionContentVisibility::UserOnly),
            "both" => Ok(ExtensionContentVisibility::Both),
            other => Err(ServiceError::InvalidParams(format!(
                "invalid `visibility` value `{other}`: expected model_only, user_only, or both"
            ))),
        },
        Some(other) => Err(ServiceError::InvalidParams(format!(
            "invalid `visibility` field: expected string, got {other}"
        ))),
    }
}

fn validate_provenance_and_extract_kind(
    value: Option<&Value>,
    default_kind: &str,
) -> Result<String, ServiceError> {
    let Some(raw) = value.filter(|v| !v.is_null()) else {
        return Ok(default_kind.to_string());
    };
    let Some(map) = raw.as_object() else {
        return Err(ServiceError::InvalidParams(
            "invalid `provenance`: expected object".to_string(),
        ));
    };
    if let Some(source) = map.get("source").filter(|v| !v.is_null()) {
        let Some(text) = source.as_str() else {
            return Err(ServiceError::InvalidParams(
                "invalid `provenance.source`: expected string".to_string(),
            ));
        };
        if text.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "`provenance.source` must not be blank".to_string(),
            ));
        }
    }
    if let Some(trust) = map.get("trust").filter(|v| !v.is_null()) {
        let Some(text) = trust.as_str() else {
            return Err(ServiceError::InvalidParams(
                "invalid `provenance.trust`: expected string".to_string(),
            ));
        };
        if !matches!(text, "trusted" | "untrusted") {
            return Err(ServiceError::InvalidParams(format!(
                "invalid `provenance.trust` value `{text}`: expected trusted or untrusted"
            )));
        }
    }
    let kind = match map.get("kind").filter(|v| !v.is_null()) {
        None => default_kind.to_string(),
        Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
        Some(_) => {
            return Err(ServiceError::InvalidParams(
                "invalid `provenance.kind`: expected non-empty string".to_string(),
            ));
        }
    };
    Ok(kind)
}

fn parse_content_blocks(body: &Value) -> Result<Vec<ContentBlock>, ServiceError> {
    if let Some(content) = body.get("content") {
        if let Some(text) = content.as_str() {
            if text.is_empty() {
                return Err(ServiceError::InvalidParams(
                    "`content` must not be empty".to_string(),
                ));
            }
            return Ok(vec![ContentBlock::text(text)]);
        }
        let blocks =
            serde_json::from_value::<Vec<ContentBlock>>(content.clone()).map_err(|err| {
                ServiceError::InvalidParams(format!("invalid `content` blocks: {err}"))
            })?;
        if blocks.is_empty() {
            return Err(ServiceError::InvalidParams(
                "`content` must not be empty".to_string(),
            ));
        }
        return Ok(blocks);
    }
    if let Some(text) = body.get("text").and_then(Value::as_str) {
        if text.is_empty() {
            return Err(ServiceError::InvalidParams(
                "`content` must not be empty".to_string(),
            ));
        }
        return Ok(vec![ContentBlock::text(text)]);
    }
    Err(ServiceError::InvalidParams(
        "session_log.append_content requires `content` or `text`".to_string(),
    ))
}

fn required_str<'a>(params: &'a Value, field: &str, method: &str) -> Result<&'a str, ServiceError> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ServiceError::InvalidParams(format!(
                "session_log.{method} requires non-empty `{field}`"
            ))
        })
}

fn map_loom_error(error: LoomError) -> ServiceError {
    match error.kind {
        loom_core::ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        loom_core::ErrorKind::NotFound => ServiceError::NotFound(error.message),
        loom_core::ErrorKind::Permission => ServiceError::ScopeDenied {
            capability: SESSION_WRITE.to_string(),
            reason: error.message,
        },
        loom_core::ErrorKind::Cancelled => ServiceError::Cancelled,
        _ => ServiceError::Internal(error.message),
    }
}
