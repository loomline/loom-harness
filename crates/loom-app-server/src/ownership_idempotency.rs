//! Bounded FIFO idempotency caches for session, server, and subsession requests.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};

use loom_protocol::jsonrpc::RpcError;
use serde_json::Value;

/// Default maximum number of `client_request_id` entries cached per scope.
pub const DEFAULT_IDEMPOTENCY_CACHE_CAPACITY: usize = 256;

type MethodRequestKey = (String, String);

/// Bounded per-session FIFO cache for idempotent `(method, client_request_id)` replies.
#[derive(Debug, Clone)]
pub struct IdempotencyCache {
    capacity: usize,
    order: VecDeque<MethodRequestKey>,
    entries: HashMap<MethodRequestKey, Value>,
}

impl Default for IdempotencyCache {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_CACHE_CAPACITY)
    }
}

impl IdempotencyCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    pub fn get(&self, method: &str, client_request_id: &str) -> Option<Value> {
        self.entries
            .get(&(method.to_string(), client_request_id.to_string()))
            .cloned()
    }

    pub fn insert(&mut self, method: &str, client_request_id: String, value: Value) {
        let key = (method.to_string(), client_request_id);
        match self.entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.insert(value);
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let inserted_key = entry.key().clone();
                entry.insert(value);
                while self.order.len() >= self.capacity {
                    if let Some(evicted) = self.order.pop_front() {
                        self.entries.remove(&evicted);
                    }
                }
                self.order.push_back(inserted_key);
            }
        }
    }
}

type ServerIdempotencyKey = (String, String, String);
type ServerIdempotencyResult = Result<Value, RpcError>;
type ServerWatchTx = tokio::sync::watch::Sender<Option<ServerIdempotencyResult>>;
pub(crate) type ServerWatchRx = tokio::sync::watch::Receiver<Option<ServerIdempotencyResult>>;

struct ServerIdempotencyInner {
    capacity: usize,
    order: VecDeque<ServerIdempotencyKey>,
    entries: HashMap<ServerIdempotencyKey, Value>,
    in_flight: HashMap<ServerIdempotencyKey, (u64, ServerWatchTx)>,
    next_token: u64,
}

pub(crate) enum ServerIdempotencyClaim {
    Cached(Value),
    Wait(ServerWatchRx),
    Leader(ServerIdempotencyGuard),
}

pub(crate) struct ServerIdempotencyGuard {
    inner: Arc<StdMutex<ServerIdempotencyInner>>,
    key: ServerIdempotencyKey,
    token: u64,
    completed: bool,
}

impl ServerIdempotencyGuard {
    pub(crate) fn complete_ok(mut self, value: Value) {
        self.completed = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key).map(|(_, tx)| tx)
        } else {
            None
        };
        insert_server_entry(&mut inner, self.key.clone(), value.clone());
        if let Some(tx) = tx {
            let _ = tx.send(Some(Ok(value)));
        }
    }

    pub(crate) fn complete_err(mut self, err: RpcError) {
        self.completed = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key).map(|(_, tx)| tx)
        } else {
            None
        };
        if let Some(tx) = tx {
            let _ = tx.send(Some(Err(err)));
        }
    }
}

impl Drop for ServerIdempotencyGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key);
        }
    }
}

fn insert_server_entry(
    inner: &mut ServerIdempotencyInner,
    key: ServerIdempotencyKey,
    value: Value,
) {
    match inner.entries.entry(key) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            entry.insert(value);
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            let inserted_key = entry.key().clone();
            entry.insert(value);
            while inner.order.len() >= inner.capacity {
                if let Some(evicted) = inner.order.pop_front() {
                    inner.entries.remove(&evicted);
                }
            }
            inner.order.push_back(inserted_key);
        }
    }
}

pub(crate) async fn wait_server_idempotent(
    mut rx: ServerWatchRx,
) -> Option<ServerIdempotencyResult> {
    loop {
        if let Some(result) = rx.borrow().clone() {
            return Some(result);
        }
        if rx.changed().await.is_err() {
            return rx.borrow().clone();
        }
    }
}

/// Bounded server-level FIFO cache for idempotent replies keyed by
/// `(method, session_id, client_request_id)`.
///
/// Covers RPCs that run without a live runtime (`session/delete` and cold
/// `session/set_name`).
#[derive(Clone)]
pub(crate) struct ServerIdempotencyCache {
    inner: Arc<StdMutex<ServerIdempotencyInner>>,
}

impl Default for ServerIdempotencyCache {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_CACHE_CAPACITY)
    }
}

impl ServerIdempotencyCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(ServerIdempotencyInner {
                capacity: capacity.max(1),
                order: VecDeque::new(),
                entries: HashMap::new(),
                in_flight: HashMap::new(),
                next_token: 1,
            })),
        }
    }

    pub(crate) fn get(
        &self,
        method: &str,
        session_id: &str,
        client_request_id: &str,
    ) -> Option<Value> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .entries
            .get(&(
                method.to_string(),
                session_id.to_string(),
                client_request_id.to_string(),
            ))
            .cloned()
    }

    pub(crate) fn insert(
        &self,
        method: &str,
        session_id: &str,
        client_request_id: String,
        value: Value,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (
            method.to_string(),
            session_id.to_string(),
            client_request_id,
        );
        insert_server_entry(&mut inner, key, value);
    }

    pub(crate) fn claim(
        &self,
        method: &str,
        session_id: &str,
        client_request_id: String,
    ) -> ServerIdempotencyClaim {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (
            method.to_string(),
            session_id.to_string(),
            client_request_id,
        );
        if let Some(cached) = inner.entries.get(&key) {
            return ServerIdempotencyClaim::Cached(cached.clone());
        }
        if let Some((_, tx)) = inner.in_flight.get(&key) {
            return ServerIdempotencyClaim::Wait(tx.subscribe());
        }
        let token = inner.next_token;
        inner.next_token = inner.next_token.wrapping_add(1).max(1);
        let (tx, _rx) = tokio::sync::watch::channel(None);
        inner.in_flight.insert(key.clone(), (token, tx));
        ServerIdempotencyClaim::Leader(ServerIdempotencyGuard {
            inner: Arc::clone(&self.inner),
            key,
            token,
            completed: false,
        })
    }
}

type SubsessionKey = (String, String);
type SubsessionResult = Result<Value, RpcError>;
type SubsessionWatchTx = tokio::sync::watch::Sender<Option<SubsessionResult>>;
type SubsessionWatchRx = tokio::sync::watch::Receiver<Option<SubsessionResult>>;

struct SubsessionIdempotencyInner {
    capacity: usize,
    order: VecDeque<SubsessionKey>,
    entries: HashMap<SubsessionKey, Value>,
    in_flight: HashMap<SubsessionKey, (u64, SubsessionWatchTx)>,
    next_token: u64,
}

/// Separate bounded FIFO idempotency cache and in-flight coalescer for
/// parent-routed subsession prompts, keyed by `(child_session_id, client_request_id)`.
#[derive(Clone)]
pub(crate) struct SubsessionIdempotency {
    inner: Arc<StdMutex<SubsessionIdempotencyInner>>,
}

impl Default for SubsessionIdempotency {
    fn default() -> Self {
        Self::new(DEFAULT_IDEMPOTENCY_CACHE_CAPACITY)
    }
}

pub(crate) enum SubsessionClaim {
    Cached(Value),
    Wait(SubsessionWatchRx),
    Leader(SubsessionClaimGuard),
}

pub(crate) enum SubsessionLookup {
    Cached(Value),
    Wait(SubsessionWatchRx),
    Missing,
}

pub(crate) struct SubsessionClaimGuard {
    inner: Arc<StdMutex<SubsessionIdempotencyInner>>,
    key: SubsessionKey,
    token: u64,
    completed: bool,
}

impl SubsessionClaimGuard {
    pub(crate) fn complete_ok(mut self, value: Value) {
        self.completed = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key).map(|(_, tx)| tx)
        } else {
            None
        };
        match inner.entries.entry(self.key.clone()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.insert(value.clone());
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(value.clone());
                while inner.order.len() >= inner.capacity {
                    if let Some(evicted) = inner.order.pop_front() {
                        inner.entries.remove(&evicted);
                    }
                }
                inner.order.push_back(self.key.clone());
            }
        }
        if let Some(tx) = tx {
            let _ = tx.send(Some(Ok(value)));
        }
    }

    pub(crate) fn complete_err(mut self, err: RpcError) {
        self.completed = true;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tx = if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key).map(|(_, tx)| tx)
        } else {
            None
        };
        if let Some(tx) = tx {
            let _ = tx.send(Some(Err(err)));
        }
    }
}

impl Drop for SubsessionClaimGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner
            .in_flight
            .get(&self.key)
            .is_some_and(|(token, _)| *token == self.token)
        {
            inner.in_flight.remove(&self.key);
        }
    }
}

impl SubsessionIdempotency {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(SubsessionIdempotencyInner {
                capacity: capacity.max(1),
                order: VecDeque::new(),
                entries: HashMap::new(),
                in_flight: HashMap::new(),
                next_token: 1,
            })),
        }
    }

    pub(crate) fn lookup(
        &self,
        child_session_id: &str,
        client_request_id: &str,
    ) -> SubsessionLookup {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (child_session_id.to_string(), client_request_id.to_string());
        if let Some(cached) = inner.entries.get(&key) {
            return SubsessionLookup::Cached(cached.clone());
        }
        if let Some((_, tx)) = inner.in_flight.get(&key) {
            return SubsessionLookup::Wait(tx.subscribe());
        }
        SubsessionLookup::Missing
    }

    pub(crate) fn claim(&self, key: SubsessionKey) -> SubsessionClaim {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = inner.entries.get(&key) {
            return SubsessionClaim::Cached(cached.clone());
        }
        if let Some((_, tx)) = inner.in_flight.get(&key) {
            return SubsessionClaim::Wait(tx.subscribe());
        }
        let token = inner.next_token;
        inner.next_token = inner.next_token.wrapping_add(1).max(1);
        let (tx, _rx) = tokio::sync::watch::channel(None);
        inner.in_flight.insert(key.clone(), (token, tx));
        SubsessionClaim::Leader(SubsessionClaimGuard {
            inner: Arc::clone(&self.inner),
            key,
            token,
            completed: false,
        })
    }
}
