//! Server-level registry tracking live parent [`SubagentHost`] instances,
//! child-to-parent ownership lookup, subsession descriptor synthesis, and
//! app-server child approval bubbling wiring.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use loom_app_server::broker::ProtocolPermissionBroker;
use loom_app_server::ownership::SessionOwnershipRegistry;
use loom_app_server::runtime::RuntimeShared;
use loom_core::PermissionBroker;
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
    child_observers_installed: HashSet<String>,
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
                child_observers_installed: HashSet::new(),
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
        let (ownership, should_install_broker, should_install_observer) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let prev = guard.parents.insert(parent_id.clone(), host.clone());
            let host_changed = prev.as_ref().is_none_or(|prev| !prev.ptr_eq(&host));
            if guard.store.is_none() {
                guard.store = Some(store.clone());
            }
            for child in host.runtime().list_children(Some(&parent_id)) {
                guard
                    .child_to_parent
                    .insert(child.child_session_id, parent_id.clone());
            }
            let has_ownership = guard.ownership.is_some();
            let install_broker = if has_ownership {
                guard.child_brokers_installed.insert(parent_id.clone()) || host_changed
            } else {
                false
            };
            let install_observer = if has_ownership {
                guard.child_observers_installed.insert(parent_id.clone()) || host_changed
            } else {
                false
            };
            (guard.ownership.clone(), install_broker, install_observer)
        };
        if let Some(ownership) = ownership {
            if should_install_broker {
                install_child_approval_bubbling(
                    &host,
                    parent_id.clone(),
                    store.clone(),
                    ownership.clone(),
                );
            }
            if should_install_observer {
                install_child_lifecycle_observer(self.clone(), &host, store, ownership);
            }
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
                if let Some(shared) = ownership.get_child_shared(&child_id).await {
                    let _ =
                        loom_app_server::broker::resolve_all_pending(&shared, "cancelled").await;
                } else if let Some(shared) = ownership.get_shared(&child_id).await {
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

pub(crate) struct PersistedChildStatus {
    pub(crate) status: String,
    pub(crate) started_at_ms: Option<u64>,
    pub(crate) ended_at_ms: Option<u64>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) error: Option<String>,
}

pub(crate) fn persisted_child_status_record(
    store: &dyn SessionStore,
    parent_session_id: &str,
    child_session_id: &str,
) -> Option<PersistedChildStatus> {
    let parent = store.load(parent_session_id).ok()?;
    let mut started_at_ms = None;
    let mut latest = None;
    for entry in &parent.entries {
        let EntryKind::Custom {
            namespace: Some(ns),
            data,
        } = &entry.kind
        else {
            continue;
        };
        if ns != "subagent"
            || data.get("record").and_then(|v| v.as_str()) != Some("status")
            || data.get("child_session_id").and_then(|v| v.as_str()) != Some(child_session_id)
        {
            continue;
        }
        if let Some(ts) = data.get("started_at_ms").and_then(|v| v.as_u64())
            && started_at_ms.is_none()
        {
            started_at_ms = Some(ts);
        }
        if let Some(status) = data.get("status").and_then(|v| v.as_str()) {
            latest = Some(PersistedChildStatus {
                status: status.to_string(),
                started_at_ms: data
                    .get("started_at_ms")
                    .and_then(|v| v.as_u64())
                    .or(started_at_ms),
                ended_at_ms: data.get("ended_at_ms").and_then(|v| v.as_u64()),
                duration_ms: data.get("duration_ms").and_then(|v| v.as_u64()),
                error: data
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            });
        }
    }
    latest
}

pub(crate) fn persisted_child_status(
    store: &dyn SessionStore,
    parent_session_id: &str,
    child_session_id: &str,
) -> Option<String> {
    persisted_child_status_record(store, parent_session_id, child_session_id).map(|r| r.status)
}

fn child_usage_summary(session: &Session) -> Option<loom_protocol::SessionUsageSummary> {
    let totals = loom_session::usage_totals(session).ok()?;
    if totals.is_empty() {
        return None;
    }
    let mut summary = loom_protocol::SessionUsageSummary {
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        reasoning_tokens: None,
        cost_usd: None,
    };
    for row in totals {
        summary.input_tokens = summary.input_tokens.saturating_add(row.input_tokens);
        summary.output_tokens = summary.output_tokens.saturating_add(row.output_tokens);
        summary.cache_read_input_tokens = summary
            .cache_read_input_tokens
            .saturating_add(row.cache_read_input_tokens);
        summary.cache_creation_input_tokens = summary
            .cache_creation_input_tokens
            .saturating_add(row.cache_creation_input_tokens);
        if let Some(reasoning) = row.reasoning_tokens {
            summary.reasoning_tokens = Some(
                summary
                    .reasoning_tokens
                    .unwrap_or(0)
                    .saturating_add(reasoning),
            );
        }
    }
    Some(summary)
}

fn install_child_lifecycle_observer(
    registry: SubagentHostRegistry,
    host: &SubagentHost,
    store: Arc<dyn SessionStore>,
    ownership: Arc<SessionOwnershipRegistry>,
) {
    let obs_host = host.clone();
    host.set_child_lifecycle_observer(Some(Arc::new(move |parent_id: &str, child_id: &str| {
        registry.register_child(child_id.to_string(), parent_id.to_string());
        let descriptor = build_subsession_descriptor(child_id, parent_id, Some(&obs_host), &store);
        let subagents = obs_host
            .runtime()
            .list_children(Some(parent_id))
            .into_iter()
            .filter(|c| c.state.is_running())
            .count();
        let parent_id = parent_id.to_string();
        let ownership = ownership.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                ownership.emit_subsession_updated(descriptor).await;
                ownership
                    .emit_subagent_active_work(&parent_id, subagents)
                    .await;
            });
        }
    })));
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

pub(crate) fn latest_model_identity(session: &Session) -> (Option<String>, Option<String>) {
    session
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, provider } => {
                Some((Some(model.clone()), provider.clone()))
            }
            EntryKind::Usage {
                model: Some(model),
                origin,
                ..
            } if origin.is_main() => Some((Some(model.clone()), None)),
            _ => None,
        })
        .unwrap_or((None, None))
}

fn latest_model(session: &Session) -> Option<String> {
    latest_model_identity(session).0
}

fn resolve_root_session_id(
    parent_session_id: &str,
    store: &Arc<dyn SessionStore>,
) -> Option<String> {
    let mut current = parent_session_id.to_string();
    let mut visited = HashSet::new();
    visited.insert(current.clone());
    for _ in 0..64 {
        let Ok(session) = store.load(&current) else {
            break;
        };
        let Some(next) = child_metadata(&session).and_then(|m| m.parent_session_id) else {
            break;
        };
        if !visited.insert(next.clone()) {
            break;
        }
        current = next;
    }
    Some(current)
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

    let persisted =
        persisted_child_status_record(store.as_ref(), parent_session_id, child_session_id);
    let (state, pause_reason, phase) = if let Some(summary) = &live_summary {
        let (s, pr) = map_child_state(summary.state);
        (s, pr, map_child_phase(summary.phase))
    } else {
        match persisted.as_ref().map(|r| r.status.as_str()) {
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
    let telemetry = host.and_then(|h| h.child_telemetry(child_session_id));
    let started_at_ms = telemetry
        .as_ref()
        .and_then(|t| t.started_at_ms)
        .or_else(|| persisted.as_ref().and_then(|p| p.started_at_ms));
    let ended_at_ms = telemetry
        .as_ref()
        .and_then(|t| t.ended_at_ms)
        .or_else(|| persisted.as_ref().and_then(|p| p.ended_at_ms));
    let duration_ms = ended_at_ms
        .and_then(|end| started_at_ms.map(|start| end.saturating_sub(start)))
        .or_else(|| persisted.as_ref().and_then(|p| p.duration_ms));
    let depth = live_summary
        .as_ref()
        .map(|s| s.depth)
        .or_else(|| meta.as_ref().and_then(|m| m.depth));
    let usage = child_session.as_ref().and_then(child_usage_summary);
    let last_activity_at_ms = telemetry
        .as_ref()
        .and_then(|t| t.last_activity_at_ms)
        .or(ended_at_ms)
        .or(started_at_ms);
    let current_activity = (state == SubsessionState::Running)
        .then(|| telemetry.as_ref().and_then(|t| t.current_activity.clone()))
        .flatten();
    let error = matches!(
        state,
        SubsessionState::Failed | SubsessionState::TimedOut | SubsessionState::Interrupted
    )
    .then(|| {
        telemetry
            .as_ref()
            .and_then(|t| t.error.clone())
            .or_else(|| persisted.as_ref().and_then(|p| p.error.clone()))
    })
    .flatten();
    let tool_use_id = telemetry.and_then(|t| t.tool_use_id);

    let root_session_id = resolve_root_session_id(parent_session_id, store);

    SubsessionDescriptor {
        child_session_id: child_session_id.to_string(),
        parent_session_id: parent_session_id.to_string(),
        root_session_id,
        label,
        description,
        state,
        pause_reason,
        phase,
        started_at_ms,
        ended_at_ms,
        duration_ms,
        model,
        color,
        tool_use_id,
        pending_approvals,
        interactive: !state.is_killed(),
        depth,
        usage,
        last_activity_at_ms,
        current_activity,
        error,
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

/// Emits a `SubsessionUpdated` event through the live parent (and open child)
/// runtimes when an ownership registry is available.
pub(crate) async fn emit_subsession_updated(
    ownership: Option<&SessionOwnershipRegistry>,
    descriptor: SubsessionDescriptor,
) {
    let Some(ownership) = ownership else {
        return;
    };
    ownership.emit_subsession_updated(descriptor).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::Usage;
    use loom_session::FileSessionStore;
    use serde_json::json;

    #[test]
    fn build_subsession_descriptor_populates_timestamps_depth_usage_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let parent = store.create().unwrap();
        let child = store.create().unwrap();

        store
            .append(
                &child.id,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data: json!({
                        "record": "child_metadata",
                        "parent_session_id": parent.id,
                        "name": "worker-1",
                        "depth": 2,
                    }),
                },
            )
            .unwrap();
        store
            .append(
                &child.id,
                EntryKind::Usage {
                    model: Some("test-model".to_string()),
                    usage: Usage {
                        input_tokens: 120,
                        output_tokens: 45,
                        cache_read_input_tokens: Some(10),
                        cache_creation_input_tokens: Some(5),
                        cache_creation_5m_input_tokens: None,
                        cache_creation_1h_input_tokens: None,
                        budget_units: None,
                        reasoning_tokens: None,
                    },
                    origin: loom_session::UsageOrigin::Main,
                },
            )
            .unwrap();
        store
            .append(
                &parent.id,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data: json!({
                        "record": "status",
                        "child_session_id": child.id,
                        "status": "running",
                        "started_at_ms": 1_000,
                    }),
                },
            )
            .unwrap();
        store
            .append(
                &parent.id,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data: json!({
                        "record": "status",
                        "child_session_id": child.id,
                        "status": "failed",
                        "ended_at_ms": 1_450,
                        "duration_ms": 450,
                        "error": "boom",
                    }),
                },
            )
            .unwrap();

        let desc = build_subsession_descriptor(&child.id, &parent.id, None, &store);
        assert_eq!(desc.state, SubsessionState::Failed);
        assert_eq!(desc.started_at_ms, Some(1_000));
        assert_eq!(desc.ended_at_ms, Some(1_450));
        assert_eq!(desc.duration_ms, Some(450));
        assert_eq!(desc.depth, Some(2));
        assert_eq!(desc.last_activity_at_ms, Some(1_450));
        assert_eq!(desc.current_activity, None);
        assert_eq!(desc.error.as_deref(), Some("boom"));
        let usage = desc.usage.expect("aggregated child usage");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 45);
        assert_eq!(usage.cache_read_input_tokens, 10);
        assert_eq!(usage.cache_creation_input_tokens, 5);
    }

    fn test_subagent_host(
        workspace: &std::path::Path,
        store: Arc<dyn SessionStore>,
        session_id: &str,
    ) -> SubagentHost {
        struct DummyProvider;
        impl loom_core::ModelProvider for DummyProvider {
            fn name(&self) -> &str {
                "dummy"
            }
            fn stream(&self, _request: loom_core::ModelRequest) -> loom_core::ModelStream {
                Box::pin(futures::stream::empty())
            }
        }
        let context = crate::subagent::SubagentContext {
            workspace: workspace.to_path_buf(),
            services: None,
            store,
            provider: Arc::new(DummyProvider),
            provider_name: "test".to_string(),
            model: "test-model".to_string(),
            params: loom_core::ModelParams::default(),
            model_info: None,
            config: crate::config::Config::default(),
            session_id: session_id.to_string(),
            permission_snapshot: crate::permission::CodingPermissionSnapshot::new(
                loom_core::PermissionMode::new("default"),
                Vec::new(),
                crate::permission::PlanModeState::new(workspace, session_id),
            ),
            resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(
                Arc::new(loom_resources::ResourceSet::default()),
            ),
            skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
            skill_allowlist: None,
            skill_tool_excluded: false,
            toolkit: loom_core::Toolkit::new(Vec::new(), Vec::new()),
            hooks: loom_core::HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            builtin_tool_names: Default::default(),
            extension_hooks: loom_core::HookRegistry::new(),
            extension_set: None,
            scoped_contributions: None,
            mcp_servers_snapshot: None,
            user_mcp_servers: None,
            parent_prompt_sections: None,
            resolved_rules: Vec::new(),
        };
        SubagentHost::new(context).unwrap()
    }

    #[tokio::test]
    async fn register_parent_reinstalls_broker_and_observer_for_distinct_host() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let parent = store.create().unwrap();
        let child = store.create().unwrap();
        let ownership = Arc::new(SessionOwnershipRegistry::new());
        let registry = SubagentHostRegistry::new()
            .with_ownership(ownership.clone())
            .with_store(store.clone());

        let host1 = test_subagent_host(dir.path(), store.clone(), &parent.id);
        let host2 = test_subagent_host(dir.path(), store.clone(), &parent.id);

        registry.register_parent(parent.id.clone(), host1, store.clone());
        registry.register_parent(parent.id.clone(), host2.clone(), store);

        // Second host must have approval bubbling installed.
        let (bubbled, broker) = host2.approval_broker_for_child(&child.id);
        assert!(bubbled, "expected approval bubbling on replacement host");
        assert!(broker.is_some());
        assert!(ownership.get_child_shared(&child.id).await.is_some());

        // Second host must have lifecycle observer installed.
        host2.notify_child_lifecycle(&parent.id, &child.id);
        let resolved = registry.resolve_child(&child.id, None);
        assert_eq!(resolved.map(|(pid, _)| pid), Some(parent.id));
    }
}
