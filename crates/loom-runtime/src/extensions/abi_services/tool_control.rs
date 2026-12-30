//! Tool catalog inspection (`tool_catalog`) and session-level narrow-only tool
//! declaration control (`tool_control`) ABI services.
//!
//! Session control state only narrows the host-owned toolkit ceiling, hides
//! model declarations without removing nested `execute_tool` eligibility,
//! overrides model-facing descriptions without mutating underlying `ToolSpec`s,
//! or activates already-eligible deferred tools via sticky tail-append. It
//! never enables host-disabled or unregistered tools and never modifies
//! `PermissionPolicy`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_core::{Hook, HookPoint, HookRegistration, LoomError, ToolExposure, ToolLoadout, Toolkit};
use loom_ext::abi::{
    SERVICE_TOOL_CATALOG, SERVICE_TOOL_CONTROL, ServiceCall, ServiceError, ServiceHandler,
    TOOLS_CONTROL, TOOLS_READ,
};
use loom_session::{Session, SessionStore, session_metadata_value, set_session_metadata};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const TOOL_CONTROL_METADATA_NAMESPACE: &str = "toolkit";
pub const TOOL_CONTROL_METADATA_KEY: &str = "control";

/// Serializable session-level tool control state bound to a `catalog_generation`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolControlState {
    /// When `Some`, narrows the active tool ceiling to the intersection with
    /// these names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tools: Option<BTreeSet<String>>,
    /// Tools omitted from model declarations and direct model calls while
    /// remaining callable through nested `execute_tool` (unless denied or
    /// outside the host ceiling).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hidden_declarations: BTreeSet<String>,
    /// Per-session model-facing description overrides keyed by tool name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub description_overrides: BTreeMap<String, String>,
    /// `Toolkit::catalog_generation()` observed when this state was written.
    #[serde(default)]
    pub catalog_generation: u64,
}

impl ToolControlState {
    pub fn is_empty(&self) -> bool {
        self.active_tools.is_none()
            && self.hidden_declarations.is_empty()
            && self.description_overrides.is_empty()
    }

    /// Reconciles persisted state against the live catalog. When
    /// `catalog_generation` changed and any referenced tool was removed, resets
    /// cleanly to defaults bound to `current_generation`. Returns `true` when
    /// the state changed.
    pub fn reconcile_with_catalog(
        &mut self,
        current_generation: u64,
        available: &BTreeSet<String>,
    ) -> bool {
        if self.catalog_generation != 0 && self.catalog_generation != current_generation {
            let has_removed = self
                .active_tools
                .as_ref()
                .is_some_and(|set| set.iter().any(|name| !available.contains(name)))
                || self
                    .hidden_declarations
                    .iter()
                    .any(|name| !available.contains(name))
                || self
                    .description_overrides
                    .keys()
                    .any(|name| !available.contains(name));
            if has_removed {
                *self = Self {
                    catalog_generation: current_generation,
                    ..Self::default()
                };
                return true;
            }
        }
        let mut changed = false;
        if let Some(set) = &mut self.active_tools {
            let before = set.len();
            set.retain(|name| available.contains(name));
            if set.len() != before {
                changed = true;
            }
        }
        let before_hidden = self.hidden_declarations.len();
        self.hidden_declarations
            .retain(|name| available.contains(name));
        if self.hidden_declarations.len() != before_hidden {
            changed = true;
        }
        let before_overrides = self.description_overrides.len();
        self.description_overrides
            .retain(|name, _| available.contains(name));
        if self.description_overrides.len() != before_overrides {
            changed = true;
        }
        if self.catalog_generation != current_generation {
            self.catalog_generation = current_generation;
            changed = true;
        }
        changed
    }

    /// Applies this state onto `loadout` as a narrow-only overlay.
    pub fn apply_to(&self, loadout: &mut ToolLoadout) {
        if let Some(names) = &self.active_tools {
            loadout.allow_only(names);
        }
        for name in &self.hidden_declarations {
            loadout.hide_declaration(name);
        }
        for (name, description) in &self.description_overrides {
            loadout.override_description(name, description.clone());
        }
    }
}

/// Reads persisted [`ToolControlState`] from the active branch of `session`.
pub fn read_persisted_tool_control(session: &Session) -> ToolControlState {
    let Some(value) = session_metadata_value(
        session,
        TOOL_CONTROL_METADATA_NAMESPACE,
        TOOL_CONTROL_METADATA_KEY,
    ) else {
        return ToolControlState::default();
    };
    serde_json::from_value(value).unwrap_or_default()
}

/// Persists `state` onto the active branch of `session_id`.
pub fn persist_tool_control(
    store: &dyn SessionStore,
    session_id: &str,
    state: &ToolControlState,
) -> Result<(), LoomError> {
    let payload = serde_json::to_value(state)
        .map_err(|err| LoomError::session(format!("serialize tool control state: {err}")))?;
    set_session_metadata(
        store,
        session_id,
        TOOL_CONTROL_METADATA_NAMESPACE,
        TOOL_CONTROL_METADATA_KEY,
        payload,
    )?;
    Ok(())
}

#[derive(Clone)]
struct SessionToolEntry {
    base_toolkit: Toolkit,
    state: ToolControlState,
    /// Optional monotonic bump callback invoked when session control narrows
    /// or alters tool declarations (never on tail-append deferred activation).
    on_state_mutated: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Shared session-indexed registry backing both [`RuntimeToolCatalogService`]
/// and [`RuntimeToolControlService`].
pub struct SessionToolRegistry {
    sessions: RwLock<HashMap<String, SessionToolEntry>>,
    store: RwLock<Option<Arc<dyn SessionStore>>>,
}

impl SessionToolRegistry {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            store: RwLock::new(None),
        }
    }

    pub fn with_store(store: Arc<dyn SessionStore>) -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            store: RwLock::new(Some(store)),
        }
    }

    pub fn set_store(&self, store: Option<Arc<dyn SessionStore>>) {
        *self.store.write().unwrap_or_else(|e| e.into_inner()) = store;
    }

    /// Registers or refreshes the host-owned base toolkit for `session_id`
    /// while preserving reconciled session control state.
    pub fn register_toolkit(
        &self,
        session_id: impl Into<String>,
        base_toolkit: Toolkit,
        persisted_override: Option<ToolControlState>,
    ) -> ToolControlState {
        let session_id = session_id.into();
        let current_generation = base_toolkit.catalog_generation();
        let available = available_ceiling_names(&base_toolkit);
        let mut sessions = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        let mut state = match persisted_override {
            Some(state) => state,
            None => sessions
                .get(&session_id)
                .map(|entry| entry.state.clone())
                .unwrap_or_default(),
        };
        state.reconcile_with_catalog(current_generation, &available);
        let on_state_mutated = sessions
            .get(&session_id)
            .and_then(|entry| entry.on_state_mutated.clone());
        sessions.insert(
            session_id,
            SessionToolEntry {
                base_toolkit,
                state: state.clone(),
                on_state_mutated,
            },
        );
        state
    }

    pub fn clear_session(&self, session_id: &str) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub fn state_for(&self, session_id: &str) -> ToolControlState {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|entry| entry.state.clone())
            .unwrap_or_default()
    }

    pub fn base_toolkit_for(&self, session_id: &str) -> Option<Toolkit> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|entry| entry.base_toolkit.clone())
    }

    /// Returns a derived toolkit with the session's current control state
    /// applied on top of `base`.
    pub fn apply_to_toolkit(&self, session_id: &str, base: &Toolkit) -> Toolkit {
        let state = self.state_for(session_id);
        if state.is_empty() {
            return base.clone();
        }
        let mut loadout = base.loadout();
        state.apply_to(&mut loadout);
        base.apply_loadout(loadout)
    }

    fn effective_loadout_for(&self, session_id: &str) -> Option<(u64, ToolLoadout)> {
        let entry = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)?
            .clone();
        let generation = entry.base_toolkit.catalog_generation();
        let mut loadout = entry.base_toolkit.loadout();
        entry.state.apply_to(&mut loadout);
        Some((generation, loadout))
    }

    fn persist_state(
        &self,
        session_id: &str,
        state: &ToolControlState,
    ) -> Result<(), ServiceError> {
        let store = self.store.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(store) = store {
            persist_tool_control(store.as_ref(), session_id, state)
                .map_err(|err| ServiceError::Internal(err.message))?;
        }
        Ok(())
    }

    fn mutate_state(
        &self,
        session_id: &str,
        mutate: impl FnOnce(&Toolkit, &BTreeSet<String>, &mut ToolControlState) -> Value,
    ) -> Result<Value, ServiceError> {
        let (state, response, callback) = {
            let mut sessions = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            let entry =
                sessions
                    .get_mut(session_id)
                    .ok_or_else(|| ServiceError::ServiceUnavailable {
                        service: format!("{SERVICE_TOOL_CONTROL}:{session_id}"),
                    })?;
            let available = available_ceiling_names(&entry.base_toolkit);
            let generation = entry.base_toolkit.catalog_generation();
            entry.state.catalog_generation = generation;
            let response = mutate(&entry.base_toolkit, &available, &mut entry.state);
            entry.state.catalog_generation = entry.base_toolkit.catalog_generation();
            (
                entry.state.clone(),
                response,
                entry.on_state_mutated.clone(),
            )
        };
        self.persist_state(session_id, &state)?;
        if let Some(cb) = callback {
            cb();
        }
        Ok(response)
    }

    /// Creates a `Hook::tool_loadout` that applies session control state
    /// before extension `tool_loadout` hooks run.
    pub fn loadout_hook(self: &Arc<Self>, session_id: impl Into<String>) -> Arc<dyn Hook> {
        Arc::new(ToolControlLoadoutHook {
            registry: Arc::clone(self),
            session_id: session_id.into(),
        })
    }

    pub fn loadout_hook_registration() -> HookRegistration {
        HookRegistration::new("runtime:tool_control")
            .with_point(HookPoint::ToolLoadout)
            .with_stage(i32::MIN)
    }
}

impl Default for SessionToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn available_ceiling_names(toolkit: &Toolkit) -> BTreeSet<String> {
    let loadout = toolkit.loadout();
    loadout
        .ceiling()
        .iter()
        .filter(|name| !loadout.denied().contains(*name))
        .cloned()
        .collect()
}

struct ToolControlLoadoutHook {
    registry: Arc<SessionToolRegistry>,
    session_id: String,
}

#[async_trait]
impl Hook for ToolControlLoadoutHook {
    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        let state = self.registry.state_for(&self.session_id);
        state.apply_to(loadout);
        Ok(())
    }
}

fn descriptor_json(
    loadout: &ToolLoadout,
    descriptor: &loom_core::ToolDescriptor,
    catalog_generation: u64,
) -> Value {
    let name = descriptor.name.as_str();
    let effective_description = loadout
        .description_override(name)
        .unwrap_or(descriptor.description.as_str());
    json!({
        "name": descriptor.name,
        "description": descriptor.description,
        "effective_description": effective_description,
        "namespace": descriptor.namespace,
        "origin": descriptor.origin.to_string(),
        "groups": descriptor.groups,
        "exposure": descriptor.exposure,
        "annotations": descriptor.annotations,
        "default_active": descriptor.default_active,
        "read_only": descriptor.read_only,
        "registered": true,
        "active": loadout.is_active(name),
        "deferred": descriptor.exposure == ToolExposure::Deferred,
        "hidden": descriptor.exposure == ToolExposure::Hidden,
        "hidden_declaration": loadout.is_declaration_hidden(name),
        "in_ceiling": loadout.in_ceiling(name),
        "denied": loadout.denied().contains(name),
        "catalog_generation": catalog_generation,
    })
}

/// Host [`ServiceHandler`] exposing read-only tool catalog inspection
/// (`tool_catalog`, requires `tools:read`).
pub struct RuntimeToolCatalogService {
    registry: Arc<SessionToolRegistry>,
}

impl RuntimeToolCatalogService {
    pub fn new(registry: Arc<SessionToolRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl ServiceHandler for RuntimeToolCatalogService {
    fn service_name(&self) -> &str {
        SERVICE_TOOL_CATALOG
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(TOOLS_READ)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let Some((catalog_generation, loadout)) =
            self.registry.effective_loadout_for(&call.scope.session_id)
        else {
            return Err(ServiceError::ServiceUnavailable {
                service: format!("{SERVICE_TOOL_CATALOG}:{}", call.scope.session_id),
            });
        };
        match call.method.as_str() {
            "list" => {
                let mut registered = Vec::new();
                let mut active = Vec::new();
                let mut deferred = Vec::new();
                let mut hidden = Vec::new();
                let mut hidden_declarations = Vec::new();
                let mut tools = Vec::with_capacity(loadout.descriptors().len());
                for desc in loadout.descriptors() {
                    let name = desc.name.clone();
                    registered.push(name.clone());
                    if loadout.is_active(&name) {
                        active.push(name.clone());
                    }
                    if desc.exposure == ToolExposure::Deferred {
                        deferred.push(name.clone());
                    }
                    if desc.exposure == ToolExposure::Hidden {
                        hidden.push(name.clone());
                    }
                    if loadout.is_declaration_hidden(&name) {
                        hidden_declarations.push(name.clone());
                    }
                    tools.push(descriptor_json(&loadout, desc, catalog_generation));
                }
                Ok(json!({
                    "catalog_generation": catalog_generation,
                    "registered": registered,
                    "active": active,
                    "deferred": deferred,
                    "hidden": hidden,
                    "hidden_declarations": hidden_declarations,
                    "tools": tools,
                }))
            }
            "get" => {
                let name = call
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "tool_catalog.get requires non-empty `name`".to_string(),
                        )
                    })?;
                let desc = loadout
                    .descriptors()
                    .iter()
                    .find(|d| d.name == name)
                    .ok_or_else(|| ServiceError::NotFound(format!("unknown tool `{name}`")))?;
                Ok(descriptor_json(&loadout, desc, catalog_generation))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown tool_catalog method `{other}`"
            ))),
        }
    }
}

fn parse_optional_string_list(
    params: &Value,
    keys: &[&str],
    method: &str,
) -> Result<Option<Vec<String>>, ServiceError> {
    for key in keys {
        if let Some(value) = params.get(*key) {
            if value.is_null() {
                return Ok(None);
            }
            let items = value.as_array().ok_or_else(|| {
                ServiceError::InvalidParams(format!("{method} `{key}` must be an array of strings"))
            })?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    ServiceError::InvalidParams(format!("{method} `{key}` entries must be strings"))
                })?;
                out.push(s.to_string());
            }
            return Ok(Some(out));
        }
    }
    Ok(None)
}

/// Host [`ServiceHandler`] exposing narrow-only session tool declaration
/// controls (`tool_control`, requires `tools:control`).
pub struct RuntimeToolControlService {
    registry: Arc<SessionToolRegistry>,
}

impl RuntimeToolControlService {
    pub fn new(registry: Arc<SessionToolRegistry>) -> Self {
        Self { registry }
    }

    pub fn registry(&self) -> Arc<SessionToolRegistry> {
        Arc::clone(&self.registry)
    }
}

#[async_trait]
impl ServiceHandler for RuntimeToolControlService {
    fn service_name(&self) -> &str {
        SERVICE_TOOL_CONTROL
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(TOOLS_CONTROL)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let session_id = call.scope.session_id.clone();
        match call.method.as_str() {
            "get_state" => {
                if self.registry.base_toolkit_for(&session_id).is_none() {
                    return Err(ServiceError::ServiceUnavailable {
                        service: format!("{SERVICE_TOOL_CONTROL}:{session_id}"),
                    });
                }
                let state = self.registry.state_for(&session_id);
                serde_json::to_value(state).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "set_active_tools" => {
                let requested = parse_optional_string_list(
                    &call.params,
                    &["tools", "active_tools"],
                    "tool_control.set_active_tools",
                )?;
                self.registry
                    .mutate_state(&session_id, |_base, available, state| {
                        let mut applied = Vec::new();
                        let mut rejected = Vec::new();
                        match requested {
                            None => {
                                state.active_tools = None;
                            }
                            Some(names) => {
                                let mut allowed = BTreeSet::new();
                                for name in names {
                                    if available.contains(&name) {
                                        if allowed.insert(name.clone()) {
                                            applied.push(name);
                                        }
                                    } else {
                                        rejected.push(name);
                                    }
                                }
                                state.active_tools = Some(allowed);
                            }
                        }
                        json!({
                            "state": state,
                            "applied": applied,
                            "rejected": rejected,
                        })
                    })
            }
            "set_hidden_declarations" => {
                let requested = parse_optional_string_list(
                    &call.params,
                    &["tools", "hidden_declarations"],
                    "tool_control.set_hidden_declarations",
                )?
                .unwrap_or_default();
                self.registry
                    .mutate_state(&session_id, |_base, available, state| {
                        let mut applied = Vec::new();
                        let mut rejected = Vec::new();
                        let mut next = BTreeSet::new();
                        for name in requested {
                            if available.contains(&name) {
                                if next.insert(name.clone()) {
                                    applied.push(name);
                                }
                            } else {
                                rejected.push(name);
                            }
                        }
                        state.hidden_declarations = next;
                        json!({
                            "state": state,
                            "applied": applied,
                            "rejected": rejected,
                        })
                    })
            }
            "set_description_overrides" => {
                let raw = call
                    .params
                    .get("overrides")
                    .or_else(|| call.params.get("description_overrides"))
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "tool_control.set_description_overrides requires `overrides` object"
                                .to_string(),
                        )
                    })?;
                let map: BTreeMap<String, String> =
                    serde_json::from_value(raw.clone()).map_err(|err| {
                        ServiceError::InvalidParams(format!(
                            "tool_control.set_description_overrides invalid map: {err}"
                        ))
                    })?;
                self.registry
                    .mutate_state(&session_id, |_base, available, state| {
                        let mut applied = Vec::new();
                        let mut rejected = Vec::new();
                        let mut next = BTreeMap::new();
                        for (name, desc) in map {
                            if available.contains(&name) {
                                applied.push(name.clone());
                                next.insert(name, desc);
                            } else {
                                rejected.push(name);
                            }
                        }
                        state.description_overrides = next;
                        json!({
                            "state": state,
                            "applied": applied,
                            "rejected": rejected,
                        })
                    })
            }
            "activate_deferred" => {
                let mut names = parse_optional_string_list(
                    &call.params,
                    &["tools", "names"],
                    "tool_control.activate_deferred",
                )?
                .unwrap_or_default();
                if let Some(single) = call.params.get("name").and_then(Value::as_str) {
                    names.push(single.to_string());
                }
                if names.is_empty() {
                    return Err(ServiceError::InvalidParams(
                        "tool_control.activate_deferred requires `name` or `tools`".to_string(),
                    ));
                }
                self.registry
                    .mutate_state(&session_id, |base, available, state| {
                        let mut activated = Vec::new();
                        let mut rejected = Vec::new();
                        for name in names {
                            if !available.contains(&name)
                                || state.hidden_declarations.contains(&name)
                            {
                                rejected.push(name);
                                continue;
                            }
                            match base.activate_tool(&name) {
                                Ok(true) => {
                                    if let Some(set) = &mut state.active_tools {
                                        set.insert(name.clone());
                                    }
                                    activated.push(name);
                                }
                                Ok(false) => {
                                    if let Some(set) = &mut state.active_tools {
                                        set.insert(name.clone());
                                    }
                                }
                                Err(_) => rejected.push(name),
                            }
                        }
                        json!({
                            "state": state,
                            "activated": activated,
                            "rejected": rejected,
                        })
                    })
            }
            "reset" => self
                .registry
                .mutate_state(&session_id, |base, _available, state| {
                    *state = ToolControlState {
                        catalog_generation: base.catalog_generation(),
                        ..ToolControlState::default()
                    };
                    json!({ "state": state })
                }),
            other => Err(ServiceError::NotFound(format!(
                "unknown tool_control method `{other}`"
            ))),
        }
    }
}
