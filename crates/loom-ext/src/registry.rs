//! Ordered extension registry and immutable published snapshots.
//!
//! Registration order is load order, then registration order within each
//! extension. Named registrations (tools, commands, providers, skills,
//! templates) use last-wins override: a later registration with the same name
//! suppresses earlier active ones, and the snapshot keeps winners in the order
//! of their winning registration. Unregistering a winner removes it without
//! re-revealing suppressed earlier entries. Hooks, middleware, and event
//! handlers append in order and are never de-duplicated by name.

use std::fmt;
use std::sync::Arc;

use loom_core::{
    Hook, HookRegistry, LoomError, Middleware, MiddlewareRegistry, ModelProvider, Tool, ToolOrigin,
};
use serde::{Deserialize, Serialize};

use crate::api::{
    CommandInfo, Extension, ExtensionId, ExtensionValue, RegisteredCommand, RegisteredSkill,
    RegisteredTemplate, RegistrationHandle, RegistrationId,
};
use crate::bus::{BusHandler, RegisteredBusEntry};
use crate::context::{ExtensionContext, GenerationClock, stale_generation_error};
use crate::event::{EventHandler, EventKind, Generation};
use crate::lifecycle::{RegisteredSessionMutationEntry, SessionMutationHandler};
use crate::lock::AsyncMutex;
use crate::runtime::ExecutionScope;
use crate::settled::{RegisteredSettledEntry, SettledHandler};

/// Metadata for one loaded extension instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    pub id: ExtensionId,
    pub name: String,
    pub version: String,
    pub generation: Generation,
}

/// A load or setup error recorded by a builder. Contained errors do not abort
/// the generation build; hosts inspect [`ExtensionSnapshot::errors`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_id: Option<ExtensionId>,
    pub message: String,
}

impl ExtensionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            extension_id: None,
            message: message.into(),
        }
    }

    pub fn for_extension(extension_id: impl Into<ExtensionId>, message: impl Into<String>) -> Self {
        Self {
            extension_id: Some(extension_id.into()),
            message: message.into(),
        }
    }
}

impl fmt::Display for ExtensionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.extension_id {
            Some(id) => write!(f, "extension `{id}`: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for ExtensionError {}

#[derive(Clone)]
struct Registration<T> {
    id: RegistrationId,
    extension_id: ExtensionId,
    active: bool,
    value: T,
}

#[derive(Clone, Default)]
pub(crate) struct RegistrationState {
    next_id: u64,
    tools: Vec<Registration<Arc<dyn Tool>>>,
    commands: Vec<Registration<RegisteredCommandEntry>>,
    providers: Vec<Registration<RegisteredProvider>>,
    hooks: Vec<Registration<Arc<dyn Hook>>>,
    middlewares: Vec<Registration<Arc<dyn Middleware>>>,
    skills: Vec<Registration<RegisteredSkill>>,
    templates: Vec<Registration<RegisteredTemplate>>,
    extension_values: Vec<Registration<ExtensionValue>>,
    handlers: Vec<Registration<RegisteredHandlerEntry>>,
    settled: Vec<Registration<RegisteredSettledEntry>>,
    session_mutations: Vec<Registration<RegisteredSessionMutationEntry>>,
    bus_subscriptions: Vec<Registration<RegisteredBusEntry>>,
}

#[derive(Clone)]
pub(crate) struct RegisteredCommandEntry {
    pub(crate) command: RegisteredCommand,
    pub(crate) context: ExtensionContext,
}

#[derive(Clone)]
pub(crate) struct RegisteredProvider {
    pub(crate) name: String,
    pub(crate) provider: Arc<dyn ModelProvider>,
}

#[derive(Clone)]
pub(crate) struct RegisteredHandlerEntry {
    pub(crate) kind: EventKind,
    pub(crate) handler: Arc<dyn EventHandler>,
    pub(crate) context: ExtensionContext,
}

pub(crate) struct RegisteredExtension {
    pub(crate) info: ExtensionInfo,
    pub(crate) context: ExtensionContext,
    pub(crate) extension: Option<AsyncMutex<Box<dyn Extension>>>,
}

fn require_name(kind: &str, name: &str) -> Result<(), LoomError> {
    if name.trim().is_empty() {
        return Err(LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            format!("{kind} name must not be empty"),
        ));
    }
    Ok(())
}

fn allocate(state: &mut RegistrationState, context: &ExtensionContext) -> RegistrationHandle {
    state.next_id += 1;
    RegistrationHandle {
        extension_id: context.extension_id().clone(),
        id: RegistrationId::new(state.next_id),
        generation: context.generation(),
    }
}

fn push_named<T>(
    entries: &mut Vec<Registration<T>>,
    handle: &RegistrationHandle,
    name: &str,
    value: T,
    name_of: impl Fn(&T) -> String,
) {
    for entry in entries.iter_mut() {
        if entry.active && name_of(&entry.value) == name {
            entry.active = false;
        }
    }
    entries.push(Registration {
        id: handle.id,
        extension_id: handle.extension_id.clone(),
        active: true,
        value,
    });
}

fn remove_by_id<T>(entries: &mut Vec<Registration<T>>, handle: &RegistrationHandle) -> bool {
    if let Some(position) = entries
        .iter()
        .position(|entry| entry.id == handle.id && entry.extension_id == handle.extension_id)
    {
        entries.remove(position);
        true
    } else {
        false
    }
}

fn active_values<T>(entries: Vec<Registration<T>>) -> Vec<T> {
    entries
        .into_iter()
        .filter(|entry| entry.active)
        .map(|entry| entry.value)
        .collect()
}

/// Mutable ordered registration store for the generation being built.
pub struct ExtensionRegistry {
    clock: Arc<GenerationClock>,
    registrations: RegistrationState,
    extensions: Vec<RegisteredExtension>,
    errors: Vec<ExtensionError>,
}

impl ExtensionRegistry {
    pub fn new(clock: Arc<GenerationClock>) -> Self {
        Self {
            clock,
            registrations: RegistrationState::default(),
            extensions: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Removes a registration. Fails with a stale-generation error when the
    /// handle belongs to a generation that is no longer active.
    pub fn unregister(&mut self, handle: RegistrationHandle) -> Result<(), LoomError> {
        if !self.clock.is_active(handle.generation) {
            return Err(stale_generation_error(
                Some(&handle.extension_id),
                handle.generation,
                self.clock.active(),
            ));
        }
        let state = &mut self.registrations;
        let removed = remove_by_id(&mut state.tools, &handle)
            || remove_by_id(&mut state.commands, &handle)
            || remove_by_id(&mut state.providers, &handle)
            || remove_by_id(&mut state.hooks, &handle)
            || remove_by_id(&mut state.middlewares, &handle)
            || remove_by_id(&mut state.skills, &handle)
            || remove_by_id(&mut state.templates, &handle)
            || remove_by_id(&mut state.extension_values, &handle)
            || remove_by_id(&mut state.handlers, &handle)
            || remove_by_id(&mut state.settled, &handle)
            || remove_by_id(&mut state.session_mutations, &handle)
            || remove_by_id(&mut state.bus_subscriptions, &handle);
        if removed {
            Ok(())
        } else {
            Err(LoomError::new(
                loom_core::ErrorKind::NotFound,
                format!(
                    "registration {} for extension `{}` was not found",
                    handle.id, handle.extension_id
                ),
            ))
        }
    }

    pub fn record_error(&mut self, error: ExtensionError) {
        self.errors.push(error);
    }

    /// Freezes the registry into an immutable snapshot for `generation`.
    pub fn into_snapshot(self, generation: Generation) -> ExtensionSnapshot {
        let clock = Some(self.clock);
        let state = self.registrations;
        let mut tools = Vec::new();
        let mut tool_origins = Vec::new();
        for entry in state.tools.into_iter().filter(|entry| entry.active) {
            let id = entry.extension_id.as_str();
            let origin = if id.starts_with("builtin:") {
                ToolOrigin::Builtin
            } else {
                ToolOrigin::Extension(id.to_string())
            };
            tools.push(entry.value);
            tool_origins.push(origin);
        }
        ExtensionSnapshot {
            generation,
            clock,
            extensions: self.extensions,
            tools,
            tool_origins,
            commands: active_values(state.commands),
            providers: active_values(state.providers),
            hooks: active_values(state.hooks),
            middlewares: active_values(state.middlewares),
            skills: active_values(state.skills),
            templates: active_values(state.templates),
            extension_values: active_values(state.extension_values),
            handlers: active_values(state.handlers),
            settled: active_values(state.settled),
            session_mutations: active_values(state.session_mutations),
            bus_subscriptions: active_values(state.bus_subscriptions),
            errors: self.errors,
        }
    }

    pub(crate) fn has_extension(&self, id: &ExtensionId) -> bool {
        self.extensions.iter().any(|entry| &entry.info.id == id)
    }

    pub(crate) fn add_extension_record(
        &mut self,
        info: ExtensionInfo,
        context: ExtensionContext,
        extension: Option<Box<dyn Extension>>,
    ) {
        self.extensions.push(RegisteredExtension {
            info,
            context,
            extension: extension.map(AsyncMutex::new),
        });
    }

    pub(crate) fn backup_registrations(&self) -> RegistrationState {
        self.registrations.clone()
    }

    pub(crate) fn restore_registrations(&mut self, state: RegistrationState) {
        self.registrations = state;
    }

    pub(crate) fn add_event_handler(
        &mut self,
        context: &ExtensionContext,
        kind: EventKind,
        handler: Arc<dyn EventHandler>,
    ) -> RegistrationHandle {
        let handle = allocate(&mut self.registrations, context);
        let value = RegisteredHandlerEntry {
            kind,
            handler,
            context: context.clone(),
        };
        self.registrations.handlers.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value,
        });
        handle
    }

    pub(crate) fn add_settled_handler(
        &mut self,
        context: &ExtensionContext,
        handler: Arc<dyn SettledHandler>,
    ) -> RegistrationHandle {
        let handle = allocate(&mut self.registrations, context);
        let value = RegisteredSettledEntry {
            handler,
            context: context.clone(),
        };
        self.registrations.settled.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value,
        });
        handle
    }

    pub(crate) fn add_session_mutation_handler(
        &mut self,
        context: &ExtensionContext,
        handler: Arc<dyn SessionMutationHandler>,
    ) -> RegistrationHandle {
        let handle = allocate(&mut self.registrations, context);
        let value = RegisteredSessionMutationEntry {
            handler,
            context: context.clone(),
        };
        self.registrations.session_mutations.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value,
        });
        handle
    }

    pub(crate) fn add_bus_subscription(
        &mut self,
        context: &ExtensionContext,
        topic: String,
        handler: Arc<dyn BusHandler>,
    ) -> RegistrationHandle {
        let handle = allocate(&mut self.registrations, context);
        let value = RegisteredBusEntry {
            topic,
            handler,
            context: context.clone(),
        };
        self.registrations.bus_subscriptions.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value,
        });
        handle
    }

    pub(crate) fn add_hook(
        &mut self,
        context: &ExtensionContext,
        hook: Arc<dyn Hook>,
    ) -> RegistrationHandle {
        let handle = allocate(&mut self.registrations, context);
        self.registrations.hooks.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value: hook,
        });
        handle
    }

    pub(crate) fn add_middleware(
        &mut self,
        context: &ExtensionContext,
        middleware: Arc<dyn Middleware>,
    ) -> RegistrationHandle {
        let handle = allocate(&mut self.registrations, context);
        self.registrations.middlewares.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value: middleware,
        });
        handle
    }

    pub(crate) fn add_tool(
        &mut self,
        context: &ExtensionContext,
        tool: Arc<dyn Tool>,
    ) -> Result<RegistrationHandle, LoomError> {
        let name = tool.name().to_string();
        require_name("tool", &name)?;
        let handle = allocate(&mut self.registrations, context);
        push_named(
            &mut self.registrations.tools,
            &handle,
            &name,
            tool,
            |tool| tool.name().to_string(),
        );
        Ok(handle)
    }

    pub(crate) fn add_command(
        &mut self,
        context: &ExtensionContext,
        command: RegisteredCommand,
    ) -> Result<RegistrationHandle, LoomError> {
        let name = command.name.clone();
        require_name("command", &name)?;
        let handle = allocate(&mut self.registrations, context);
        let value = RegisteredCommandEntry {
            command,
            context: context.clone(),
        };
        push_named(
            &mut self.registrations.commands,
            &handle,
            &name,
            value,
            |entry| entry.command.name.clone(),
        );
        Ok(handle)
    }

    pub(crate) fn add_provider(
        &mut self,
        context: &ExtensionContext,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<RegistrationHandle, LoomError> {
        let name = provider.name().to_string();
        require_name("provider", &name)?;
        let handle = allocate(&mut self.registrations, context);
        let value = RegisteredProvider {
            name: name.clone(),
            provider,
        };
        push_named(
            &mut self.registrations.providers,
            &handle,
            &name,
            value,
            |entry| entry.name.clone(),
        );
        Ok(handle)
    }

    pub(crate) fn add_skill(
        &mut self,
        context: &ExtensionContext,
        skill: RegisteredSkill,
    ) -> Result<RegistrationHandle, LoomError> {
        require_name("skill", &skill.name)?;
        let name = skill.name.clone();
        let handle = allocate(&mut self.registrations, context);
        push_named(
            &mut self.registrations.skills,
            &handle,
            &name,
            skill,
            |skill| skill.name.clone(),
        );
        Ok(handle)
    }

    pub(crate) fn add_template(
        &mut self,
        context: &ExtensionContext,
        template: RegisteredTemplate,
    ) -> Result<RegistrationHandle, LoomError> {
        require_name("template", &template.name)?;
        let name = template.name.clone();
        let handle = allocate(&mut self.registrations, context);
        push_named(
            &mut self.registrations.templates,
            &handle,
            &name,
            template,
            |template| template.name.clone(),
        );
        Ok(handle)
    }

    pub(crate) fn add_extension_value(
        &mut self,
        context: &ExtensionContext,
        value: ExtensionValue,
    ) -> Result<RegistrationHandle, LoomError> {
        require_name("extension value kind", &value.kind)?;
        require_name("extension value", &value.name)?;
        let handle = allocate(&mut self.registrations, context);
        for entry in self.registrations.extension_values.iter_mut() {
            if entry.active && entry.value.kind == value.kind && entry.value.name == value.name {
                entry.active = false;
            }
        }
        self.registrations.extension_values.push(Registration {
            id: handle.id,
            extension_id: handle.extension_id.clone(),
            active: true,
            value,
        });
        Ok(handle)
    }
}

/// Immutable published generation of extensions, registrations, and load
/// errors. Cheap to share via `Arc`; old snapshots stay usable by in-flight
/// callers, though writes from their contexts fail the stale-generation guard.
pub struct ExtensionSnapshot {
    pub(crate) generation: Generation,
    /// Unpublished snapshots keep their generation active while alive and
    /// restore the published generation on drop; published snapshots are a
    /// no-op because active already equals published.
    clock: Option<Arc<GenerationClock>>,
    pub(crate) extensions: Vec<RegisteredExtension>,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    /// Parallel to `tools`: registration origin stamped by the extension id.
    pub(crate) tool_origins: Vec<ToolOrigin>,
    pub(crate) commands: Vec<RegisteredCommandEntry>,
    pub(crate) providers: Vec<RegisteredProvider>,
    pub(crate) hooks: Vec<Arc<dyn Hook>>,
    pub(crate) middlewares: Vec<Arc<dyn Middleware>>,
    pub(crate) skills: Vec<RegisteredSkill>,
    pub(crate) templates: Vec<RegisteredTemplate>,
    pub(crate) extension_values: Vec<ExtensionValue>,
    pub(crate) handlers: Vec<RegisteredHandlerEntry>,
    pub(crate) settled: Vec<RegisteredSettledEntry>,
    pub(crate) session_mutations: Vec<RegisteredSessionMutationEntry>,
    pub(crate) bus_subscriptions: Vec<RegisteredBusEntry>,
    pub(crate) errors: Vec<ExtensionError>,
}

/// Alias matching the extension-set naming used by hosts.
pub type ExtensionSet = ExtensionSnapshot;

impl Drop for ExtensionSnapshot {
    fn drop(&mut self) {
        if let Some(clock) = &self.clock {
            clock.abandon_generation(self.generation);
        }
    }
}

impl ExtensionSnapshot {
    pub fn empty(generation: Generation) -> Self {
        Self {
            generation,
            clock: None,
            extensions: Vec::new(),
            tools: Vec::new(),
            tool_origins: Vec::new(),
            commands: Vec::new(),
            providers: Vec::new(),
            hooks: Vec::new(),
            middlewares: Vec::new(),
            skills: Vec::new(),
            templates: Vec::new(),
            extension_values: Vec::new(),
            handlers: Vec::new(),
            settled: Vec::new(),
            session_mutations: Vec::new(),
            bus_subscriptions: Vec::new(),
            errors: Vec::new(),
        }
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn extensions(&self) -> Vec<ExtensionInfo> {
        self.extensions
            .iter()
            .map(|entry| entry.info.clone())
            .collect()
    }

    pub fn extension(&self, id: &ExtensionId) -> Option<ExtensionInfo> {
        self.extensions
            .iter()
            .find(|entry| &entry.info.id == id)
            .map(|entry| entry.info.clone())
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }

    /// Registered tools paired with their stamped origin in registration
    /// order, preserving the same ordering as [`Self::tools`].
    pub fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let origin = self
                    .tool_origins
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| ToolOrigin::Extension("unknown".into()));
                (Arc::clone(tool), origin)
            })
            .collect()
    }

    pub fn commands(&self) -> Vec<RegisteredCommand> {
        self.commands
            .iter()
            .map(|entry| entry.command.clone())
            .collect()
    }

    pub fn command_infos(&self) -> Vec<CommandInfo> {
        self.commands
            .iter()
            .map(|entry| CommandInfo::from(&entry.command))
            .collect()
    }

    pub fn find_command(&self, name: &str) -> Option<RegisteredCommand> {
        self.commands
            .iter()
            .find(|entry| entry.command.name == name)
            .map(|entry| entry.command.clone())
    }

    /// Executes a registered command with the registering extension's context.
    /// Returns `None` when no command has that name.
    pub async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        let Some(entry) = self
            .commands
            .iter()
            .find(|entry| entry.command.name == name)
        else {
            return Ok(None);
        };
        entry
            .command
            .handler
            .execute(args, &entry.context)
            .await
            .map(Some)
    }

    /// Executes a registered command with a current execution scope attached
    /// to the registering extension's context.
    pub async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: &ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        let Some(entry) = self
            .commands
            .iter()
            .find(|entry| entry.command.name == name)
        else {
            return Ok(None);
        };
        let context = entry.context.scoped(scope.clone());
        entry
            .command
            .handler
            .execute(args, &context)
            .await
            .map(Some)
    }

    pub fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.providers
            .iter()
            .map(|entry| (entry.name.clone(), Arc::clone(&entry.provider)))
            .collect()
    }

    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        self.hooks.clone()
    }

    pub fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        self.middlewares.clone()
    }

    pub fn skills(&self) -> Vec<RegisteredSkill> {
        self.skills.clone()
    }

    pub fn templates(&self) -> Vec<RegisteredTemplate> {
        self.templates.clone()
    }

    /// All active extension-defined values in registration order.
    pub fn extension_values(&self) -> Vec<ExtensionValue> {
        self.extension_values.clone()
    }

    /// Active extension-defined values of one kind in registration order.
    pub fn extension_values_of_kind(&self, kind: &str) -> Vec<ExtensionValue> {
        self.extension_values
            .iter()
            .filter(|value| value.kind == kind)
            .cloned()
            .collect()
    }

    /// Load errors recorded while building this generation.
    pub fn errors(&self) -> Vec<ExtensionError> {
        self.errors.clone()
    }

    pub fn event_handlers(&self, kind: EventKind) -> Vec<Arc<dyn EventHandler>> {
        self.handlers
            .iter()
            .filter(|entry| entry.kind == kind)
            .map(|entry| Arc::clone(&entry.handler))
            .collect()
    }

    /// Settled-idle handlers in registration order, paired with the context
    /// of the extension that registered them.
    pub fn settled_handlers(&self) -> Vec<(Arc<dyn SettledHandler>, ExtensionContext)> {
        self.settled
            .iter()
            .map(|entry| (Arc::clone(&entry.handler), entry.context.clone()))
            .collect()
    }

    /// Session mutation handlers in registration order, paired with the
    /// context of the extension that registered them.
    pub fn session_mutation_handlers(
        &self,
    ) -> Vec<(Arc<dyn SessionMutationHandler>, ExtensionContext)> {
        self.session_mutations
            .iter()
            .map(|entry| (Arc::clone(&entry.handler), entry.context.clone()))
            .collect()
    }

    /// Composes core's hook registry in registration order. First
    /// non-`Continue` decision wins there, matching core hook semantics.
    pub fn hook_registry(&self) -> HookRegistry {
        let mut registry = HookRegistry::new();
        for hook in &self.hooks {
            registry.add(Arc::clone(hook));
        }
        registry
    }

    /// Composes core's middleware registry in registration order; the first
    /// registered middleware is outermost.
    pub fn middleware_registry(&self) -> MiddlewareRegistry {
        let mut registry = MiddlewareRegistry::new();
        for middleware in &self.middlewares {
            registry.add(Arc::clone(middleware));
        }
        registry
    }

    pub(crate) fn extension_entries(&self) -> &[RegisteredExtension] {
        &self.extensions
    }

    pub(crate) fn handlers_matching(
        &self,
        kind: EventKind,
    ) -> impl Iterator<Item = &RegisteredHandlerEntry> {
        self.handlers.iter().filter(move |entry| entry.kind == kind)
    }
}

impl fmt::Debug for ExtensionSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionSnapshot")
            .field("generation", &self.generation)
            .field("extensions", &self.extensions.len())
            .field("tools", &self.tools.len())
            .field("commands", &self.commands.len())
            .field("providers", &self.providers.len())
            .field("hooks", &self.hooks.len())
            .field("middlewares", &self.middlewares.len())
            .field("skills", &self.skills.len())
            .field("templates", &self.templates.len())
            .field("extension_values", &self.extension_values.len())
            .field("handlers", &self.handlers.len())
            .field("settled", &self.settled.len())
            .field("session_mutations", &self.session_mutations.len())
            .field("bus_subscriptions", &self.bus_subscriptions.len())
            .field("errors", &self.errors.len())
            .finish()
    }
}
