//! Scoped UI mediation service enforcing write-time descriptor byte limits
//! and `ui://` resource ownership.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
pub use loom_ext::abi::UiBrokerBackend;
use loom_ext::abi::{AbiExecutionScope, ServiceError};
use loom_ui_contract::{
    UiDescriptor, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiResourceMessage,
    parse_ui_resource_uri, validate_ui_descriptor, validate_ui_descriptors,
    validate_ui_render_descriptor, validate_ui_render_descriptors,
    validate_ui_resource_declaration, validate_ui_resource_message_for_extension,
    validate_ui_resources,
};

use crate::participant::{GenerationCommitContext, GenerationParticipant, ParticipantState};

/// Maximum number of queued inbound `ui://` resource messages per resource URI.
pub const MAX_RESOURCE_MESSAGE_QUEUE: usize = 64;

struct LiveResourceEntry {
    generation: u64,
    scope: AbiExecutionScope,
    declaration: UiResourceDeclaration,
    inbox: VecDeque<UiResourceMessage>,
}

#[derive(Default)]
struct SessionUiState {
    descriptors: BTreeMap<(String, String), (u64, UiDescriptor)>,
    render_descriptors: BTreeMap<(String, UiRenderKind, String), (u64, UiRenderDescriptor)>,
    resources: BTreeMap<String, LiveResourceEntry>,
    dirty: bool,
}

struct StagedResourceEntry {
    scope: AbiExecutionScope,
    extension_id: String,
    declaration: UiResourceDeclaration,
}

/// Asynchronous broker operations returned by
/// [`ScopedUiService::commit_generation_store`] so callers can finish an
/// in-memory generation swap synchronously before awaiting broker notifications.
pub struct UiCommitBrokerPlan {
    generation: u64,
    broker: Option<Arc<dyn UiBrokerBackend>>,
    evicted_resources: Vec<(AbiExecutionScope, String, String)>,
    staged_resources: Vec<(String, StagedResourceEntry)>,
}

impl UiCommitBrokerPlan {
    fn has_broker_work(&self) -> bool {
        self.broker.is_some()
            && (!self.evicted_resources.is_empty() || !self.staged_resources.is_empty())
    }
}

#[derive(Default)]
struct StagedSessionUiState {
    descriptors: BTreeMap<(String, String), UiDescriptor>,
    render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    resources: BTreeMap<String, StagedResourceEntry>,
}

#[derive(Default)]
struct UiStore {
    active_generation: u64,
    sessions: HashMap<String, SessionUiState>,
    staged: HashMap<u64, HashMap<String, StagedSessionUiState>>,
}

impl UiStore {
    fn is_staged_generation(&self, generation: u64) -> bool {
        self.staged.contains_key(&generation)
            || (self.active_generation > 0 && generation > self.active_generation)
    }
}

/// Session-scoped [`UiService`] validating bounds at write time so offending
/// writes are rejected without discarding existing state.
///
/// Writes from staged (candidate) reload generations are isolated in a
/// per-generation staging table until [`Self::commit_generation`] promotes them
/// or [`Self::discard_generation`] drops them.
pub struct ScopedUiService {
    broker: RwLock<Option<Arc<dyn UiBrokerBackend>>>,
    store: RwLock<UiStore>,
}

impl ScopedUiService {
    pub fn new() -> Self {
        Self {
            broker: RwLock::new(None),
            store: RwLock::new(UiStore::default()),
        }
    }

    pub fn active_generation(&self) -> u64 {
        self.store
            .read()
            .expect("ui store lock poisoned")
            .active_generation
    }

    /// Marks `generation` as staged so writes tagged with `generation` are
    /// isolated from live session UI state until commit or discard.
    pub fn stage_generation(&self, generation: u64) {
        self.store
            .write()
            .expect("ui store lock poisoned")
            .staged
            .entry(generation)
            .or_default();
    }

    /// Drops any staged descriptors, render descriptors, and resources recorded
    /// for `generation`, leaving live session state untouched.
    pub fn discard_generation(&self, generation: u64) {
        self.store
            .write()
            .expect("ui store lock poisoned")
            .staged
            .remove(&generation);
    }

    /// Promotes staged UI state for `generation` to live, removes stale entries
    /// from earlier generations, and advances `active_generation`.
    pub fn commit_generation(&self, generation: u64) {
        let plan = self.commit_generation_inner(generation, true);
        let _ = plan;
    }

    /// Synchronously promotes staged UI state for `generation` to live, removes
    /// stale entries from earlier generations, advances `active_generation`, and
    /// returns the broker withdrawal/declaration plan to run after the caller's
    /// synchronous commit section finishes.
    pub fn commit_generation_store(&self, generation: u64) -> UiCommitBrokerPlan {
        let broker = self.current_broker();
        let mut plan = self.commit_generation_inner(generation, broker.is_none());
        plan.generation = generation;
        plan.broker = broker;
        plan
    }

    /// Executes broker resource withdrawals and declarations produced by
    /// [`Self::commit_generation_store`]. Staged `ui://` resources are promoted
    /// into live UI state only when the broker accepts them (fail-closed,
    /// matching live writes).
    pub async fn apply_broker_plan(&self, plan: UiCommitBrokerPlan) {
        let Some(broker) = plan.broker else {
            return;
        };
        let generation = plan.generation;
        for (scope, extension_id, uri) in plan.evicted_resources {
            let _ = broker.withdraw_resource(&scope, &extension_id, &uri).await;
        }
        for (session_id, entry) in plan.staged_resources {
            if broker
                .declare_resource(&entry.scope, &entry.extension_id, entry.declaration.clone())
                .await
                .is_err()
            {
                continue;
            }
            let uri = entry.declaration.uri.clone();
            let should_withdraw = {
                let mut store = self.store.write().expect("ui store lock poisoned");
                if store.active_generation != generation {
                    let owned_by_other = store
                        .sessions
                        .get(&session_id)
                        .and_then(|s| s.resources.get(&uri))
                        .is_some_and(|existing| existing.generation != generation);
                    !owned_by_other
                } else {
                    let live = store.sessions.entry(session_id).or_default();
                    let already_registered = live.resources.contains_key(&uri);
                    let mut candidate: Vec<UiResourceDeclaration> = live
                        .resources
                        .iter()
                        .filter(|(existing_uri, _)| *existing_uri != &uri)
                        .map(|(_, existing)| existing.declaration.clone())
                        .collect();
                    candidate.push(entry.declaration.clone());
                    if validate_ui_resources(&candidate).is_ok() {
                        live.resources.insert(
                            uri.clone(),
                            LiveResourceEntry {
                                generation,
                                scope: entry.scope.clone(),
                                declaration: entry.declaration,
                                inbox: VecDeque::new(),
                            },
                        );
                        false
                    } else {
                        !already_registered
                    }
                }
            };
            if should_withdraw {
                let _ = broker
                    .withdraw_resource(&entry.scope, &entry.extension_id, &uri)
                    .await;
            }
        }
    }

    /// Like [`Self::commit_generation`], withdrawing evicted outgoing `ui://`
    /// resources from the broker and promoting staged `ui://` resources only
    /// when the broker accepts them (fail-closed, matching live writes).
    pub async fn commit_generation_with_broker(&self, generation: u64) {
        let plan = self.commit_generation_store(generation);
        self.apply_broker_plan(plan).await;
    }

    fn commit_generation_inner(
        &self,
        generation: u64,
        insert_resources_immediately: bool,
    ) -> UiCommitBrokerPlan {
        let mut store = self.store.write().expect("ui store lock poisoned");
        store.active_generation = generation;
        let staged_sessions = store.staged.remove(&generation).unwrap_or_default();
        let mut evicted_resources = Vec::new();
        let mut staged_resources = Vec::new();

        for live in store.sessions.values_mut() {
            let before_desc = live.descriptors.len();
            let before_render = live.render_descriptors.len();
            live.descriptors
                .retain(|_, (entry_gen, _)| *entry_gen == generation);
            live.render_descriptors
                .retain(|_, (entry_gen, _)| *entry_gen == generation);
            let mut kept_resources = BTreeMap::new();
            for (uri, entry) in std::mem::take(&mut live.resources) {
                if entry.generation == generation {
                    kept_resources.insert(uri, entry);
                } else {
                    evicted_resources.push((entry.scope, entry.declaration.extension, uri));
                }
            }
            live.resources = kept_resources;
            if live.descriptors.len() != before_desc
                || live.render_descriptors.len() != before_render
            {
                live.dirty = true;
            }
        }

        for (session_id, staged) in staged_sessions {
            let live = store.sessions.entry(session_id.clone()).or_default();
            let changed = !staged.descriptors.is_empty() || !staged.render_descriptors.is_empty();
            for (key, desc) in staged.descriptors {
                live.descriptors.insert(key, (generation, desc));
            }
            for (key, desc) in staged.render_descriptors {
                live.render_descriptors.insert(key, (generation, desc));
            }
            for (uri, entry) in staged.resources {
                if insert_resources_immediately {
                    live.resources.insert(
                        uri,
                        LiveResourceEntry {
                            generation,
                            scope: entry.scope,
                            declaration: entry.declaration,
                            inbox: VecDeque::new(),
                        },
                    );
                } else {
                    staged_resources.push((session_id.clone(), entry));
                }
            }
            if changed {
                live.dirty = true;
            }
        }

        UiCommitBrokerPlan {
            generation,
            broker: None,
            evicted_resources,
            staged_resources,
        }
    }

    pub fn set_broker(&self, broker: Arc<dyn UiBrokerBackend>) {
        self.set_broker_opt(Some(broker));
    }

    pub fn set_broker_opt(&self, broker: Option<Arc<dyn UiBrokerBackend>>) {
        *self.broker.write().expect("ui broker lock poisoned") = broker;
    }

    fn current_broker(&self) -> Option<Arc<dyn UiBrokerBackend>> {
        self.broker.read().expect("ui broker lock poisoned").clone()
    }

    /// Removes ephemeral descriptors recorded under `generation` across sessions.
    pub async fn clear_ephemeral_for_generation(&self, generation: u64) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        for state in store.sessions.values_mut() {
            let before = state.descriptors.len();
            state
                .descriptors
                .retain(|_, (entry_gen, desc)| !(desc.ephemeral && *entry_gen == generation));
            if state.descriptors.len() != before {
                state.dirty = true;
            }
        }
    }

    /// Removes ephemeral descriptors belonging to `session_id`.
    pub fn clear_ephemeral_for_session(&self, session_id: &str) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        if let Some(state) = store.sessions.get_mut(session_id) {
            let before = state.descriptors.len();
            state.descriptors.retain(|_, (_, desc)| !desc.ephemeral);
            if state.descriptors.len() != before {
                state.dirty = true;
            }
        }
    }

    /// Removes descriptors and render descriptors from generations older than `generation`.
    pub fn clear_stale_descriptors_for_generation(&self, session_id: &str, generation: u64) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        if let Some(state) = store.sessions.get_mut(session_id) {
            let before_desc = state.descriptors.len();
            let before_render = state.render_descriptors.len();
            state
                .descriptors
                .retain(|_, (entry_gen, _)| *entry_gen == generation);
            state
                .render_descriptors
                .retain(|_, (entry_gen, _)| *entry_gen == generation);
            if state.descriptors.len() != before_desc
                || state.render_descriptors.len() != before_render
            {
                state.dirty = true;
            }
        }
    }

    /// Removes all descriptors and render descriptors owned by extensions for `session_id`.
    pub fn clear_descriptors_for_session(&self, session_id: &str) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        if let Some(state) = store.sessions.get_mut(session_id) {
            let changed = !state.descriptors.is_empty() || !state.render_descriptors.is_empty();
            state.descriptors.clear();
            state.render_descriptors.clear();
            if changed {
                state.dirty = true;
            }
        }
    }

    /// Removes all descriptors and render descriptors for `session_id` and
    /// unconditionally marks the session dirty so hosts emit a replacement.
    pub fn reset_descriptors_for_session(&self, session_id: &str) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        let state = store.sessions.entry(session_id.to_string()).or_default();
        state.descriptors.clear();
        state.render_descriptors.clear();
        state.dirty = true;
    }

    /// Drains a full descriptor replacement if state changed since the last drain.
    pub fn take_updates_for_session(
        &self,
        session_id: &str,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        let mut store = self.store.write().expect("ui store lock poisoned");
        let state = store.sessions.get_mut(session_id)?;
        if !state.dirty {
            return None;
        }
        state.dirty = false;
        Some((
            state
                .descriptors
                .values()
                .map(|(_, desc)| desc.clone())
                .collect(),
            state
                .render_descriptors
                .values()
                .map(|(_, desc)| desc.clone())
                .collect(),
        ))
    }

    /// Removes all descriptors, render descriptors, and resources for `session_id`.
    pub fn clear_session(&self, session_id: &str) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        store.sessions.remove(session_id);
        for staged_sessions in store.staged.values_mut() {
            staged_sessions.remove(session_id);
        }
    }

    pub fn descriptors_for_session(&self, session_id: &str) -> Vec<UiDescriptor> {
        self.store
            .read()
            .expect("ui store lock poisoned")
            .sessions
            .get(session_id)
            .map(|state| {
                state
                    .descriptors
                    .values()
                    .map(|(_, desc)| desc.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn render_descriptors_for_session(&self, session_id: &str) -> Vec<UiRenderDescriptor> {
        self.store
            .read()
            .expect("ui store lock poisoned")
            .sessions
            .get(session_id)
            .map(|state| {
                state
                    .render_descriptors
                    .values()
                    .map(|(_, desc)| desc.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn resources_for_session(&self, session_id: &str) -> Vec<UiResourceDeclaration> {
        self.store
            .read()
            .expect("ui store lock poisoned")
            .sessions
            .get(session_id)
            .map(|state| {
                state
                    .resources
                    .values()
                    .map(|entry| entry.declaration.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn require_broker(&self) -> Result<Arc<dyn UiBrokerBackend>, ServiceError> {
        self.broker
            .read()
            .expect("ui broker lock poisoned")
            .clone()
            .ok_or_else(|| ServiceError::ServiceUnavailable {
                service: "ui (no UI broker configured)".to_string(),
            })
    }

    pub fn set_descriptor_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        descriptor: UiDescriptor,
    ) -> Result<(), ServiceError> {
        if descriptor.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot write descriptor owned by `{}`",
                descriptor.extension
            )));
        }
        validate_ui_descriptor(&descriptor)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        let key = (extension_id.to_string(), descriptor.id.clone());
        let mut store = self.store.write().expect("ui store lock poisoned");
        if store.is_staged_generation(generation) {
            let state = store
                .staged
                .entry(generation)
                .or_default()
                .entry(scope.session_id.clone())
                .or_default();
            let mut candidate: Vec<UiDescriptor> = state
                .descriptors
                .iter()
                .filter(|(existing_key, _)| *existing_key != &key)
                .map(|(_, existing)| existing.clone())
                .collect();
            candidate.push(descriptor.clone());
            validate_ui_descriptors(&candidate)
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
            state.descriptors.insert(key, descriptor);
            return Ok(());
        }

        let state = store.sessions.entry(scope.session_id.clone()).or_default();
        // Validate against the full proposed snapshot before mutating so an
        // oversized write leaves every existing descriptor intact.
        let mut candidate: Vec<UiDescriptor> = state
            .descriptors
            .iter()
            .filter(|(existing_key, _)| *existing_key != &key)
            .map(|(_, (_, existing))| existing.clone())
            .collect();
        candidate.push(descriptor.clone());
        validate_ui_descriptors(&candidate)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        state.descriptors.insert(key, (generation, descriptor));
        state.dirty = true;
        Ok(())
    }

    pub(super) fn remove_descriptor_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        id: &str,
    ) -> bool {
        let mut store = self.store.write().expect("ui store lock poisoned");
        let key = (extension_id.to_string(), id.to_string());
        if store.is_staged_generation(generation) {
            return store
                .staged
                .get_mut(&generation)
                .and_then(|sessions| sessions.get_mut(&scope.session_id))
                .is_some_and(|state| state.descriptors.remove(&key).is_some());
        }
        let Some(state) = store.sessions.get_mut(&scope.session_id) else {
            return false;
        };
        let removed = state.descriptors.remove(&key).is_some();
        if removed {
            state.dirty = true;
        }
        removed
    }

    pub fn set_render_descriptor_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), ServiceError> {
        if descriptor.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot write render descriptor owned by `{}`",
                descriptor.extension
            )));
        }
        validate_ui_render_descriptor(&descriptor)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        let key = (
            extension_id.to_string(),
            descriptor.kind,
            descriptor.custom_type.clone(),
        );
        let mut store = self.store.write().expect("ui store lock poisoned");
        if store.is_staged_generation(generation) {
            let state = store
                .staged
                .entry(generation)
                .or_default()
                .entry(scope.session_id.clone())
                .or_default();
            let mut candidate: Vec<UiRenderDescriptor> = state
                .render_descriptors
                .iter()
                .filter(|(existing_key, _)| *existing_key != &key)
                .map(|(_, existing)| existing.clone())
                .collect();
            candidate.push(descriptor.clone());
            validate_ui_render_descriptors(&candidate)
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
            state.render_descriptors.insert(key, descriptor);
            return Ok(());
        }

        let state = store.sessions.entry(scope.session_id.clone()).or_default();
        let mut candidate: Vec<UiRenderDescriptor> = state
            .render_descriptors
            .iter()
            .filter(|(existing_key, _)| *existing_key != &key)
            .map(|(_, (_, existing))| existing.clone())
            .collect();
        candidate.push(descriptor.clone());
        validate_ui_render_descriptors(&candidate)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        state
            .render_descriptors
            .insert(key, (generation, descriptor));
        state.dirty = true;
        Ok(())
    }

    pub(super) fn remove_render_descriptor_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> bool {
        let mut store = self.store.write().expect("ui store lock poisoned");
        let key = (extension_id.to_string(), kind, custom_type.to_string());
        if store.is_staged_generation(generation) {
            return store
                .staged
                .get_mut(&generation)
                .and_then(|sessions| sessions.get_mut(&scope.session_id))
                .is_some_and(|state| state.render_descriptors.remove(&key).is_some());
        }
        let Some(state) = store.sessions.get_mut(&scope.session_id) else {
            return false;
        };
        let removed = state.render_descriptors.remove(&key).is_some();
        if removed {
            state.dirty = true;
        }
        removed
    }

    pub(super) fn clear_descriptors_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
    ) {
        let mut store = self.store.write().expect("ui store lock poisoned");
        if store.is_staged_generation(generation) {
            if let Some(state) = store
                .staged
                .get_mut(&generation)
                .and_then(|sessions| sessions.get_mut(&scope.session_id))
            {
                state
                    .descriptors
                    .retain(|(owner, _), _| owner != extension_id);
                state
                    .render_descriptors
                    .retain(|(owner, _, _), _| owner != extension_id);
            }
            return;
        }
        let Some(state) = store.sessions.get_mut(&scope.session_id) else {
            return;
        };
        let before_desc = state.descriptors.len();
        let before_render = state.render_descriptors.len();
        state
            .descriptors
            .retain(|(owner, _), _| owner != extension_id);
        state
            .render_descriptors
            .retain(|(owner, _, _), _| owner != extension_id);
        if state.descriptors.len() != before_desc || state.render_descriptors.len() != before_render
        {
            state.dirty = true;
        }
    }

    pub(super) async fn declare_resource_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        let (authority, _path) = parse_ui_resource_uri(&declaration.uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        if authority != extension_id || declaration.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot declare ui resource `{}`",
                declaration.uri
            )));
        }
        validate_ui_resource_declaration(&declaration)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        let uri = declaration.uri.clone();
        let initial_active = {
            let mut store = self.store.write().expect("ui store lock poisoned");
            if store.is_staged_generation(generation) {
                let state = store
                    .staged
                    .entry(generation)
                    .or_default()
                    .entry(scope.session_id.clone())
                    .or_default();
                let mut candidate: Vec<UiResourceDeclaration> = state
                    .resources
                    .iter()
                    .filter(|(existing_uri, _)| *existing_uri != &uri)
                    .map(|(_, existing)| existing.declaration.clone())
                    .collect();
                candidate.push(declaration.clone());
                validate_ui_resources(&candidate)
                    .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                state.resources.insert(
                    uri,
                    StagedResourceEntry {
                        scope: scope.clone(),
                        extension_id: extension_id.to_string(),
                        declaration,
                    },
                );
                return Ok(());
            }

            if store.active_generation > 0 && generation != store.active_generation {
                return Err(ServiceError::StaleGeneration {
                    expected: store.active_generation,
                    actual: generation,
                });
            }
            let active_gen = store.active_generation;
            let state = store.sessions.entry(scope.session_id.clone()).or_default();
            validate_live_resource_candidate(&state.resources, &uri, &declaration)?;
            active_gen
        };

        let broker = self.current_broker();
        if let Some(broker) = &broker {
            broker
                .declare_resource(scope, extension_id, declaration.clone())
                .await?;
        }

        let post_await_outcome: Result<(), (ServiceError, bool)> = {
            let mut store = self.store.write().expect("ui store lock poisoned");
            if store.active_generation != initial_active
                || (store.active_generation > 0 && generation != store.active_generation)
            {
                let owned_by_other = store
                    .sessions
                    .get(&scope.session_id)
                    .and_then(|s| s.resources.get(&uri))
                    .is_some_and(|entry| entry.generation != generation);
                Err((
                    ServiceError::StaleGeneration {
                        expected: store.active_generation,
                        actual: generation,
                    },
                    !owned_by_other,
                ))
            } else {
                let state = store.sessions.entry(scope.session_id.clone()).or_default();
                let already_registered = state.resources.contains_key(&uri);
                match validate_live_resource_candidate(&state.resources, &uri, &declaration) {
                    Ok(()) => {
                        state.resources.insert(
                            uri.clone(),
                            LiveResourceEntry {
                                generation,
                                scope: scope.clone(),
                                declaration,
                                inbox: VecDeque::new(),
                            },
                        );
                        Ok(())
                    }
                    Err(err) => Err((err, !already_registered)),
                }
            }
        };
        if let Err((err, should_withdraw)) = post_await_outcome {
            if should_withdraw && let Some(broker) = &broker {
                let _ = broker.withdraw_resource(scope, extension_id, &uri).await;
            }
            return Err(err);
        }
        Ok(())
    }

    /// Validates and forwards an extension-originated `ui://` resource message
    /// to the broker, enforcing URI authority ownership and generation binding.
    pub async fn send_resource_message_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        let (authority, _path) = parse_ui_resource_uri(uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        if authority != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot send message for ui resource owned by `{authority}`"
            )));
        }
        validate_ui_resource_message_for_extension(extension_id, &message)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        {
            let store = self.store.read().expect("ui store lock poisoned");
            if store.active_generation > 0 && generation != store.active_generation {
                return Err(ServiceError::StaleGeneration {
                    expected: store.active_generation,
                    actual: generation,
                });
            }
            let entry = store
                .sessions
                .get(&scope.session_id)
                .and_then(|state| state.resources.get(uri))
                .ok_or_else(|| {
                    ServiceError::NotFound(format!("ui resource not declared: {uri}"))
                })?;
            if entry.declaration.extension != extension_id {
                return Err(ServiceError::OwnershipViolation(format!(
                    "extension `{extension_id}` cannot send message for ui resource owned by `{}`",
                    entry.declaration.extension
                )));
            }
            if entry.generation != generation {
                return Err(ServiceError::StaleGeneration {
                    expected: entry.generation,
                    actual: generation,
                });
            }
        }
        self.require_broker()?
            .send_resource_message(scope, extension_id, generation, uri, message)
            .await
    }

    /// Enqueues a client-originated `ui://` resource message for the owning
    /// extension after validating URI ownership, method whitelist, and active
    /// generation binding.
    pub fn push_resource_message(
        &self,
        session_id: &str,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        let (authority, _path) = parse_ui_resource_uri(uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        validate_ui_resource_message_for_extension(authority, &message)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        let mut store = self.store.write().expect("ui store lock poisoned");
        let active_generation = store.active_generation;
        let entry = store
            .sessions
            .get_mut(session_id)
            .and_then(|state| state.resources.get_mut(uri))
            .ok_or_else(|| ServiceError::NotFound(format!("ui resource not declared: {uri}")))?;
        if entry.declaration.extension != authority {
            return Err(ServiceError::OwnershipViolation(format!(
                "ui resource `{uri}` owner mismatch: expected `{authority}`, got `{}`",
                entry.declaration.extension
            )));
        }
        if active_generation > 0 && entry.generation != active_generation {
            return Err(ServiceError::StaleGeneration {
                expected: active_generation,
                actual: entry.generation,
            });
        }
        if entry.inbox.len() >= MAX_RESOURCE_MESSAGE_QUEUE {
            return Err(ServiceError::InvalidParams(format!(
                "ui resource message queue exceeds {MAX_RESOURCE_MESSAGE_QUEUE} entries"
            )));
        }
        entry.inbox.push_back(message);
        Ok(())
    }

    /// Drains queued inbound `ui://` resource messages for the owning extension
    /// and active generation.
    pub fn take_resource_messages_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        uri: &str,
    ) -> Result<Vec<UiResourceMessage>, ServiceError> {
        let (authority, _path) = parse_ui_resource_uri(uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        if authority != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot read messages for ui resource owned by `{authority}`"
            )));
        }
        let mut store = self.store.write().expect("ui store lock poisoned");
        if store.active_generation > 0 && generation != store.active_generation {
            return Err(ServiceError::StaleGeneration {
                expected: store.active_generation,
                actual: generation,
            });
        }
        let entry = store
            .sessions
            .get_mut(&scope.session_id)
            .and_then(|state| state.resources.get_mut(uri))
            .ok_or_else(|| ServiceError::NotFound(format!("ui resource not declared: {uri}")))?;
        if entry.declaration.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot read messages for ui resource owned by `{}`",
                entry.declaration.extension
            )));
        }
        if entry.generation != generation {
            return Err(ServiceError::StaleGeneration {
                expected: entry.generation,
                actual: generation,
            });
        }
        Ok(entry.inbox.drain(..).collect())
    }

    pub(super) async fn withdraw_resource_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        uri: &str,
    ) -> Result<(), ServiceError> {
        let (authority, _path) = parse_ui_resource_uri(uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        if authority != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot withdraw ui resource owned by `{authority}`"
            )));
        }
        {
            let mut store = self.store.write().expect("ui store lock poisoned");
            if store.is_staged_generation(generation) {
                if let Some(state) = store
                    .staged
                    .get_mut(&generation)
                    .and_then(|sessions| sessions.get_mut(&scope.session_id))
                {
                    if let Some(existing) = state.resources.get(uri)
                        && existing.extension_id != extension_id
                    {
                        return Err(ServiceError::OwnershipViolation(format!(
                            "extension `{extension_id}` cannot withdraw ui resource owned by `{}`",
                            existing.extension_id
                        )));
                    }
                    state.resources.remove(uri);
                }
                return Ok(());
            }
        }
        let had_resource = {
            let store = self.store.read().expect("ui store lock poisoned");
            if store.active_generation > 0 && store.active_generation != generation {
                return Err(ServiceError::StaleGeneration {
                    expected: store.active_generation,
                    actual: generation,
                });
            }
            match store
                .sessions
                .get(&scope.session_id)
                .and_then(|s| s.resources.get(uri))
            {
                Some(existing) if existing.declaration.extension != extension_id => {
                    return Err(ServiceError::OwnershipViolation(format!(
                        "extension `{extension_id}` cannot withdraw ui resource owned by `{}`",
                        existing.declaration.extension
                    )));
                }
                Some(existing) if existing.generation != generation => {
                    return Err(ServiceError::StaleGeneration {
                        expected: existing.generation,
                        actual: generation,
                    });
                }
                Some(_) => true,
                None => false,
            }
        };
        if had_resource && let Some(broker) = self.current_broker() {
            broker.withdraw_resource(scope, extension_id, uri).await?;
        }
        if had_resource {
            let mut store = self.store.write().expect("ui store lock poisoned");
            if store.active_generation > 0 && store.active_generation != generation {
                return Err(ServiceError::StaleGeneration {
                    expected: store.active_generation,
                    actual: generation,
                });
            }
            if let Some(state) = store.sessions.get_mut(&scope.session_id) {
                if let Some(existing) = state.resources.get(uri) {
                    if existing.declaration.extension != extension_id {
                        return Err(ServiceError::OwnershipViolation(format!(
                            "extension `{extension_id}` cannot withdraw ui resource owned by `{}`",
                            existing.declaration.extension
                        )));
                    }
                    if existing.generation != generation {
                        return Err(ServiceError::StaleGeneration {
                            expected: existing.generation,
                            actual: generation,
                        });
                    }
                }
                state.resources.remove(uri);
            }
        }
        Ok(())
    }
}

impl Default for ScopedUiService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl GenerationParticipant for ScopedUiService {
    fn on_stage(&self, candidate_generation: u64) {
        self.stage_generation(candidate_generation);
    }

    fn on_rollback_sync(&self, staged_generation: u64) {
        self.discard_generation(staged_generation);
    }

    async fn on_quiesce(
        &self,
        outgoing_generation: u64,
        _grace: Duration,
    ) -> Option<ParticipantState> {
        self.clear_ephemeral_for_generation(outgoing_generation)
            .await;
        None
    }

    fn on_commit_sync(&self, ctx: &GenerationCommitContext<'_>) -> Option<ParticipantState> {
        let plan = self.commit_generation_store(ctx.new_generation);
        plan.has_broker_work()
            .then(|| Box::new(plan) as ParticipantState)
    }

    async fn on_post_commit(&self, plan: ParticipantState) {
        if let Ok(plan) = plan.downcast::<UiCommitBrokerPlan>() {
            self.apply_broker_plan(*plan).await;
        }
    }
}

fn validate_live_resource_candidate(
    existing: &BTreeMap<String, LiveResourceEntry>,
    uri: &str,
    declaration: &UiResourceDeclaration,
) -> Result<(), ServiceError> {
    let mut candidate: Vec<UiResourceDeclaration> = existing
        .iter()
        .filter(|(k, _)| k.as_str() != uri)
        .map(|(_, e)| e.declaration.clone())
        .collect();
    candidate.push(declaration.clone());
    validate_ui_resources(&candidate).map_err(|err| ServiceError::InvalidParams(err.to_string()))
}

pub(super) fn check_handle_extension(
    extension_id: &str,
    handle: &loom_ui_contract::ExtensionUiHandle,
) -> Result<(), ServiceError> {
    if handle.extension != extension_id {
        return Err(ServiceError::OwnershipViolation(format!(
            "extension `{extension_id}` cannot operate on ui handle owned by `{}`",
            handle.extension
        )));
    }
    Ok(())
}
