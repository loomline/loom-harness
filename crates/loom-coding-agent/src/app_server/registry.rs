//! Server-level registry tracking live parent [`SubagentHost`] instances,
//! child-to-parent ownership lookup, subsession descriptor synthesis, and
//! app-server child approval bubbling wiring.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use loom_app_server::broker::ProtocolPermissionBroker;
use loom_app_server::ownership::SessionOwnershipRegistry;
use loom_app_server::runtime::RuntimeShared;
use loom_core::PermissionBroker;
use loom_protocol::SessionEvent;
use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
use loom_session::{EntryKind, Session, SessionStore};
use loom_subagent::{ChildPhase, ChildServiceGrants, ChildState, PauseReason};

use crate::subagent::{ChildMetadata, SubagentHost, child_metadata};

const DEFAULT_CHILD_JOURNAL_EVENTS: usize = 512;

struct RegistryInner {
    parents: HashMap<String, SubagentHost>,
    child_to_parent: HashMap<String, String>,
    ownership: Option<Arc<SessionOwnershipRegistry>>,
    store: Option<Arc<dyn SessionStore>>,
    child_brokers_installed: HashSet<String>,
}

/// Shared map linking live parent sessions to their [`SubagentHost`] so
/// `BackendFactory`, lock-free `trigger/list`, `session/list` decorators, and
/// `ChildCodingSessionBackend` all share one authoritative ownership view.
#[derive(Clone)]
pub struct SubagentHostRegistry {
    inner: Arc<StdMutex<RegistryInner>>,
}

impl Default for SubagentHostRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentHostRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(RegistryInner {
                parents: HashMap::new(),
                child_to_parent: HashMap::new(),
                ownership: None,
                store: None,
                child_brokers_installed: HashSet::new(),
            })),
        }
    }

    pub fn with_ownership(self, ownership: Arc<SessionOwnershipRegistry>) -> Self {
        self.set_ownership(ownership);
        self
    }

    pub fn set_ownership(&self, ownership: Arc<SessionOwnershipRegistry>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ownership = Some(ownership);
    }

    pub fn ownership(&self) -> Option<Arc<SessionOwnershipRegistry>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ownership
            .clone()
    }

    pub fn with_store(self, store: Arc<dyn SessionStore>) -> Self {
        self.set_store(store);
        self
    }

    pub fn set_store(&self, store: Arc<dyn SessionStore>) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).store = Some(store);
    }

    pub fn store(&self) -> Option<Arc<dyn SessionStore>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .clone()
    }

    /// Registers a live parent session's [`SubagentHost`] and wires opt-in
    /// child approval bubbling when an ownership registry is configured.
    pub fn register_parent(
        &self,
        parent_session_id: impl Into<String>,
        host: SubagentHost,
        store: Arc<dyn SessionStore>,
    ) {
        let parent_id = parent_session_id.into();
        let (ownership, should_install_broker) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.parents.insert(parent_id.clone(), host.clone());
            if guard.store.is_none() {
                guard.store = Some(store.clone());
            }
            for child in host.runtime().list_children(Some(&parent_id)) {
                guard
                    .child_to_parent
                    .insert(child.child_session_id, parent_id.clone());
            }
            let install = guard.ownership.is_some()
                && guard.child_brokers_installed.insert(parent_id.clone());
            (guard.ownership.clone(), install)
        };
        if should_install_broker && let Some(ownership) = ownership {
            install_child_approval_bubbling(&host, parent_id, store, ownership);
        }
    }

    /// Explicitly records a `child_session_id -> parent_session_id` mapping.
    pub fn register_child(&self, child_session_id: String, parent_session_id: String) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .child_to_parent
            .insert(child_session_id, parent_session_id);
    }

    pub fn host_for_parent(&self, parent_session_id: &str) -> Option<SubagentHost> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .parents
            .get(parent_session_id)
            .cloned()
    }

    /// Lock-free lookup of a parent [`SubagentHost`] owning `session_id`
    /// directly, or the parent host owning `session_id` when it is a child.
    pub fn host_for_session_or_parent(&self, session_id: &str) -> Option<(String, SubagentHost)> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(host) = guard.parents.get(session_id) {
            return Some((session_id.to_string(), host.clone()));
        }
        if let Some(parent_id) = guard.child_to_parent.get(session_id)
            && let Some(host) = guard.parents.get(parent_id)
        {
            return Some((parent_id.clone(), host.clone()));
        }
        for (parent_id, host) in &guard.parents {
            if host.runtime().child_status(session_id).is_some() {
                return Some((parent_id.clone(), host.clone()));
            }
        }
        None
    }

    /// Resolves `(parent_session_id, host)` for a child session using live
    /// registry maps first, then persisted `ChildMetadata`.
    pub fn resolve_child(
        &self,
        child_session_id: &str,
        store: Option<&dyn SessionStore>,
    ) -> Option<(String, SubagentHost)> {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(parent_id) = guard.child_to_parent.get(child_session_id).cloned()
                && let Some(host) = guard.parents.get(&parent_id).cloned()
            {
                return Some((parent_id, host));
            }
            let found = guard.parents.iter().find_map(|(parent_id, host)| {
                host.runtime()
                    .child_status(child_session_id)
                    .map(|_| (parent_id.clone(), host.clone()))
            });
            if let Some((parent_id, host)) = found {
                guard
                    .child_to_parent
                    .insert(child_session_id.to_string(), parent_id.clone());
                return Some((parent_id, host));
            }
        }
        let fallback_store = self.store();
        let meta = if let Some(s) = store {
            s.load(child_session_id).ok()
        } else {
            fallback_store
                .as_deref()
                .and_then(|s| s.load(child_session_id).ok())
        }
        .and_then(|session| child_metadata(&session))?;
        let parent_id = meta.parent_session_id?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(host) = guard.parents.get(&parent_id).cloned() {
            guard
                .child_to_parent
                .insert(child_session_id.to_string(), parent_id.clone());
            return Some((parent_id, host));
        }
        None
    }

    /// Builds a live [`LiveSessionDecorator`] that merges in-memory
    /// `SubsessionDescriptor`s and parent relationships into `session/list`.
    pub fn live_session_decorator(&self) -> loom_app_server::LiveSessionDecorator {
        let registry = self.clone();
        Arc::new(move |entry| {
            if entry.subsession.is_some() {
                return;
            }
            let Some(store) = registry.store() else {
                return;
            };
            if let Some((parent_id, host)) =
                registry.resolve_child(&entry.session_id, Some(store.as_ref()))
            {
                let desc =
                    build_subsession_descriptor(&entry.session_id, &parent_id, Some(&host), &store);
                if entry.relationship.is_none() {
                    entry.relationship = Some(loom_protocol::results::SessionRelationship {
                        parent_session_id: Some(parent_id),
                        kind: Some("subsession".to_string()),
                    });
                }
                if desc.model.is_some() {
                    entry.model = desc.model.clone();
                }
                entry.subsession = Some(desc);
                return;
            }
            if let Some(parent_id) = entry
                .relationship
                .as_ref()
                .and_then(|rel| rel.parent_session_id.clone())
            {
                let desc = build_subsession_descriptor(&entry.session_id, &parent_id, None, &store);
                entry.subsession = Some(desc);
            }
        })
    }

    /// Builds a lock-free [`TriggerProvider`] backed directly by this registry.
    pub fn trigger_provider(&self) -> loom_app_server::TriggerProvider {
        super::triggers::lock_free_trigger_provider(self.clone())
    }
}

/// Wires opt-in approval bubbling on `host` for the app-server:
/// - Enables `ChildServiceGrants::allow_approval_broker`.
/// - Installs a per-child `ProtocolPermissionBroker` bound to a dedicated
///   `child_session_id` `RuntimeShared` (registered synchronously on `ownership`
///   with `narrowed_child = true`, `parent_session_id`, and `source_label`).
/// - Installs a `ChildApprovalCleanupHook` invoking `resolve_all_pending` on
///   kill/interrupt/timeout/shutdown.
pub fn install_child_approval_bubbling(
    host: &SubagentHost,
    parent_session_id: String,
    store: Arc<dyn SessionStore>,
    ownership: Arc<SessionOwnershipRegistry>,
) {
    host.set_service_grants(ChildServiceGrants::deny_all().with_approval_broker(true));

    let factory_host = host.clone();
    let factory_parent = parent_session_id.clone();
    let factory_store = store.clone();
    let factory_ownership = ownership.clone();
    host.set_child_approval_broker_factory(Some(Arc::new(move |child_id: &str| {
        let desc = build_subsession_descriptor(
            child_id,
            &factory_parent,
            Some(&factory_host),
            &factory_store,
        );
        let model = desc.model.clone();
        let label = desc.label.clone();
        let child_shared = RuntimeShared::with_ownership_and_journal(
            child_id.to_string(),
            factory_store.clone(),
            factory_ownership.clone(),
            DEFAULT_CHILD_JOURNAL_EVENTS,
            model,
            None,
            None,
        )
        .ok()?;
        child_shared.set_narrowed_child(true);
        child_shared.set_parent_session_id(Some(factory_parent.clone()));
        child_shared.set_source_label(Some(label));
        let child_shared = Arc::new(child_shared);
        factory_ownership.register_child_shared_sync(child_id.to_string(), child_shared.clone());
        Some(Arc::new(ProtocolPermissionBroker::new(child_shared)) as Arc<dyn PermissionBroker>)
    })));

    let cleanup_ownership = ownership;
    host.add_approval_cleanup_handler(Arc::new(move |child_id: &str| {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let ownership = cleanup_ownership.clone();
            let child_id = child_id.to_string();
            handle.spawn(async move {
                if let Some(shared) = ownership.get_shared(&child_id).await {
                    let _ =
                        loom_app_server::broker::resolve_all_pending(&shared, "cancelled").await;
                }
            });
        }
    }));
}

pub(crate) fn map_child_state(state: ChildState) -> (SubsessionState, Option<String>) {
    match state {
        ChildState::Running => (SubsessionState::Running, None),
        ChildState::Idle => (SubsessionState::Idle, None),
        ChildState::Paused {
            reason: PauseReason::QuotaExhausted,
        } => (SubsessionState::Paused, Some("quota_exhausted".to_string())),
        ChildState::Failed => (SubsessionState::Failed, None),
        ChildState::TimedOut => (SubsessionState::TimedOut, None),
        ChildState::Interrupted => (SubsessionState::Interrupted, None),
        ChildState::Killed => (SubsessionState::Killed, None),
    }
}

pub(crate) fn map_child_phase(phase: ChildPhase) -> SubsessionPhase {
    match phase {
        ChildPhase::Starting => SubsessionPhase::Starting,
        ChildPhase::Running => SubsessionPhase::Running,
        ChildPhase::Returning => SubsessionPhase::Returning,
        ChildPhase::Finished => SubsessionPhase::Finished,
    }
}

pub(crate) fn persisted_child_status(
    store: &dyn SessionStore,
    parent_session_id: &str,
    child_session_id: &str,
) -> Option<String> {
    let parent = store.load(parent_session_id).ok()?;
    parent.entries.iter().rev().find_map(|entry| {
        let EntryKind::Custom {
            namespace: Some(ns),
            data,
        } = &entry.kind
        else {
            return None;
        };
        if ns != "subagent" {
            return None;
        }
        if data.get("record").and_then(|v| v.as_str()) != Some("status") {
            return None;
        }
        if data.get("child_session_id").and_then(|v| v.as_str()) != Some(child_session_id) {
            return None;
        }
        data.get("status")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    })
}

pub(crate) fn persisted_child_ids_in_spawn_order(
    store: &dyn SessionStore,
    parent_session_id: &str,
) -> Vec<(String, Option<String>, Option<String>)> {
    let Ok(parent) = store.load(parent_session_id) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in &parent.entries {
        let EntryKind::Custom {
            namespace: Some(ns),
            data,
        } = &entry.kind
        else {
            continue;
        };
        if ns != "subagent" || data.get("record").is_some() {
            continue;
        }
        let Some(child_id) = data.get("child_session_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if data.get("parent_session_id").and_then(|v| v.as_str()) != Some(parent_session_id) {
            continue;
        }
        if seen.insert(child_id.to_string()) {
            let name = data
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let definition = data
                .get("definition")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            out.push((child_id.to_string(), name, definition));
        }
    }
    out
}

fn latest_model(session: &Session) -> Option<String> {
    session
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, .. } => Some(model.clone()),
            EntryKind::Usage {
                model: Some(model), ..
            } => Some(model.clone()),
            _ => None,
        })
}

pub(crate) fn build_subsession_descriptor(
    child_session_id: &str,
    parent_session_id: &str,
    host: Option<&SubagentHost>,
    store: &Arc<dyn SessionStore>,
) -> SubsessionDescriptor {
    let child_session = store.load(child_session_id).ok();
    let meta: Option<ChildMetadata> = child_session.as_ref().and_then(child_metadata);
    let pending_approvals = child_session
        .as_ref()
        .and_then(|s| loom_session::pending_interactions(s).ok())
        .map_or(0, |items| items.len());
    let persisted_model = child_session.as_ref().and_then(latest_model);

    let live_summary = host.and_then(|h| {
        h.runtime()
            .list_children(Some(parent_session_id))
            .into_iter()
            .find(|c| c.child_session_id == child_session_id)
    });

    let (state, pause_reason, phase) = if let Some(summary) = &live_summary {
        let (s, pr) = map_child_state(summary.state);
        (s, pr, map_child_phase(summary.phase))
    } else {
        match persisted_child_status(store.as_ref(), parent_session_id, child_session_id).as_deref()
        {
            Some("killed") => (SubsessionState::Killed, None, SubsessionPhase::Finished),
            Some("running") => (SubsessionState::Running, None, SubsessionPhase::Running),
            Some("failed") => (SubsessionState::Failed, None, SubsessionPhase::Finished),
            Some("timed_out") => (SubsessionState::TimedOut, None, SubsessionPhase::Finished),
            Some("interrupted") => (
                SubsessionState::Interrupted,
                None,
                SubsessionPhase::Finished,
            ),
            Some("paused") => (
                SubsessionState::Paused,
                Some("quota_exhausted".to_string()),
                SubsessionPhase::Finished,
            ),
            _ => (SubsessionState::Idle, None, SubsessionPhase::Finished),
        }
    };

    let def = meta.as_ref().and_then(|m| m.definition_spec.as_ref());
    let label = live_summary
        .as_ref()
        .and_then(|s| s.name.clone().or_else(|| s.definition.clone()))
        .or_else(|| meta.as_ref().and_then(|m| m.name.clone()))
        .or_else(|| def.map(|d| d.name.clone()))
        .unwrap_or_else(|| child_session_id.to_string());
    let description = def.map(|d| d.description.clone()).unwrap_or_default();
    let color = def.and_then(|d| d.color.clone());
    let model = persisted_model.or_else(|| def.and_then(|d| d.model.clone()));

    SubsessionDescriptor {
        child_session_id: child_session_id.to_string(),
        parent_session_id: parent_session_id.to_string(),
        label,
        description,
        state,
        pause_reason,
        phase,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model,
        color,
        tool_use_id: None,
        pending_approvals,
        interactive: !state.is_killed(),
    }
}

/// Collects live and persisted child [`SubsessionDescriptor`]s owned by
/// `parent_session_id` without duplicating entries.
pub(crate) fn child_subsession_descriptors(
    parent_session_id: &str,
    host: &SubagentHost,
    store: &Arc<dyn SessionStore>,
) -> Vec<SubsessionDescriptor> {
    let mut seen = HashSet::new();
    let mut descriptors = Vec::new();
    for (child_id, _, _) in persisted_child_ids_in_spawn_order(store.as_ref(), parent_session_id) {
        if seen.insert(child_id.clone()) {
            descriptors.push(build_subsession_descriptor(
                &child_id,
                parent_session_id,
                Some(host),
                store,
            ));
        }
    }
    for child in host.runtime().list_children(Some(parent_session_id)) {
        if seen.insert(child.child_session_id.clone()) {
            descriptors.push(build_subsession_descriptor(
                &child.child_session_id,
                parent_session_id,
                Some(host),
                store,
            ));
        }
    }
    descriptors
}

/// Broadcasts a `SubsessionUpdated` event to parent and child subscribers when
/// an ownership registry is available.
pub(crate) async fn emit_subsession_updated(
    ownership: Option<&SessionOwnershipRegistry>,
    descriptor: SubsessionDescriptor,
) {
    let Some(ownership) = ownership else {
        return;
    };
    let parent_id = descriptor.parent_session_id.clone();
    let child_id = descriptor.child_session_id.clone();
    let params = loom_protocol::SessionEventParams {
        session_id: parent_id.clone(),
        log_epoch: 0,
        seq: 0,
        event_id: uuid::Uuid::new_v4().simple().to_string(),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        execution: None,
        frame: None,
        event: SessionEvent::SubsessionUpdated { descriptor },
    };
    let value = serde_json::to_value(&params).expect("subsession_updated serializes");
    let notification =
        loom_protocol::Notification::new(loom_protocol::methods::SESSION_EVENT).with_params(value);
    ownership
        .broadcast_to_sessions(&parent_id, &child_id, notification)
        .await;
}
