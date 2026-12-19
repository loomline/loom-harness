//! Registration handles, command/skill/template data, the [`Extension`] trait,
//! and the capability-checked [`ExtensionApi`].

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bus::{BusHandler, validate_bus_topic};
use crate::capability::{
    COMMAND_REGISTER, CapabilityGrant, EVENT_SUBSCRIBE, HOOK_REGISTER, MIDDLEWARE_REGISTER,
    PROVIDER_REGISTER, SKILL_REGISTER, TEMPLATE_REGISTER, TOOL_REGISTER,
};
use crate::context::{CommandContext, ExtensionContext};
use crate::event::{EventHandler, EventKind, Generation, SessionShutdownReason};
use crate::lifecycle::SessionMutationHandler;
use crate::registry::ExtensionRegistry;
use crate::settled::SettledHandler;

/// Identifies one extension instance in a registry generation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExtensionId(String);

impl ExtensionId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ExtensionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for ExtensionId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for ExtensionId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl AsRef<str> for ExtensionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Registry-local identifier allocated to each registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RegistrationId(u64);

impl RegistrationId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for RegistrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Handle returned by every registration. It records the owning extension and
/// the generation that created it so unregistering can reject stale handles.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RegistrationHandle {
    pub extension_id: ExtensionId,
    pub id: RegistrationId,
    pub generation: Generation,
}

/// Handler for a registered slash-style command.
#[async_trait]
pub trait CommandHandler: Send + Sync {
    async fn execute(&self, args: &str, ctx: &CommandContext) -> Result<String, LoomError>;
}

/// A registered command. The name is the invocation key; later registrations
/// with the same name override earlier ones.
#[derive(Clone)]
pub struct RegisteredCommand {
    pub name: String,
    pub description: String,
    pub handler: Arc<dyn CommandHandler>,
}

impl RegisteredCommand {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        handler: Arc<dyn CommandHandler>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            handler,
        }
    }
}

impl fmt::Debug for RegisteredCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredCommand")
            .field("name", &self.name)
            .field("description", &self.description)
            .finish_non_exhaustive()
    }
}

/// Wire-safe command metadata for protocol and UI consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
}

impl From<&RegisteredCommand> for CommandInfo {
    fn from(command: &RegisteredCommand) -> Self {
        Self {
            name: command.name.clone(),
            description: command.description.clone(),
        }
    }
}

/// A registered skill body. Later registrations with the same name override
/// earlier ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredSkill {
    pub name: String,
    pub description: String,
    pub instructions: String,
}

impl RegisteredSkill {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            instructions: instructions.into(),
        }
    }
}

/// A registered prompt template. Later registrations with the same name
/// override earlier ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredTemplate {
    pub name: String,
    pub description: String,
    pub template: String,
}

impl RegisteredTemplate {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        template: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            template: template.into(),
        }
    }
}

/// Opaque extension-defined value registered under a kind and name.
///
/// Capability crates own the `kind` and the schema of `value`; this crate only
/// enforces capability checks, stale-generation protection, and last-wins
/// replacement per `(kind, name)` pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionValue {
    pub kind: String,
    pub name: String,
    pub value: Value,
}

impl ExtensionValue {
    pub fn new(kind: impl Into<String>, name: impl Into<String>, value: Value) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            value,
        }
    }
}

/// Lifetime hooks for a Rust or Lua-backed extension implementation.
/// Defaults are no-ops so extensions only implement what they need.
#[async_trait]
pub trait Extension: Send + Sync {
    /// Called once while a new generation is being built. Register tools,
    /// hooks, commands, handlers, and so on through `api`; all registration
    /// calls are capability-checked.
    async fn setup(&mut self, _api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn session_start(&mut self, _ctx: &ExtensionContext) -> Result<(), LoomError> {
        Ok(())
    }

    async fn session_shutdown(
        &mut self,
        _reason: SessionShutdownReason,
        _ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Capability-checked registration surface passed to [`Extension::setup`].
/// Every method verifies that the owning extension's grant contains the
/// matching operation token and that its generation is still active.
pub struct ExtensionApi<'a> {
    registry: &'a mut ExtensionRegistry,
    context: ExtensionContext,
}

impl<'a> ExtensionApi<'a> {
    pub fn new(registry: &'a mut ExtensionRegistry, context: ExtensionContext) -> Self {
        Self { registry, context }
    }

    pub fn context(&self) -> &ExtensionContext {
        &self.context
    }

    pub fn extension_id(&self) -> &ExtensionId {
        self.context.extension_id()
    }

    pub fn generation(&self) -> Generation {
        self.context.generation()
    }

    pub fn capabilities(&self) -> &CapabilityGrant {
        self.context.capabilities()
    }

    fn authorize(&self, token: &str) -> Result<(), LoomError> {
        self.context.capabilities().require(token)?;
        self.context.ensure_current()
    }

    pub fn on(
        &mut self,
        kind: EventKind,
        handler: Arc<dyn EventHandler>,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(EVENT_SUBSCRIBE)?;
        Ok(self
            .registry
            .add_event_handler(&self.context, kind, handler))
    }

    /// Registers an actionable settled-idle handler. Requires
    /// `event:subscribe` and an active generation.
    pub fn on_settled(
        &mut self,
        handler: Arc<dyn SettledHandler>,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(EVENT_SUBSCRIBE)?;
        Ok(self.registry.add_settled_handler(&self.context, handler))
    }

    /// Registers a session mutation hook consulted before switch, fork, and
    /// tree mutations. Requires `hook:register` and an active generation.
    pub fn on_session_mutation(
        &mut self,
        handler: Arc<dyn SessionMutationHandler>,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(HOOK_REGISTER)?;
        Ok(self
            .registry
            .add_session_mutation_handler(&self.context, handler))
    }

    /// Subscribes to one exact bus topic. Requires `event:subscribe`, a valid
    /// `namespace/name` topic, and an active generation.
    pub fn subscribe_bus(
        &mut self,
        topic: impl Into<String>,
        handler: Arc<dyn BusHandler>,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(EVENT_SUBSCRIBE)?;
        let topic = topic.into();
        validate_bus_topic(&topic)?;
        Ok(self
            .registry
            .add_bus_subscription(&self.context, topic, handler))
    }

    pub fn register_hook(&mut self, hook: Arc<dyn Hook>) -> Result<RegistrationHandle, LoomError> {
        self.authorize(HOOK_REGISTER)?;
        Ok(self.registry.add_hook(&self.context, hook))
    }

    pub fn register_middleware(
        &mut self,
        middleware: Arc<dyn Middleware>,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(MIDDLEWARE_REGISTER)?;
        Ok(self.registry.add_middleware(&self.context, middleware))
    }

    pub fn register_tool(&mut self, tool: Arc<dyn Tool>) -> Result<RegistrationHandle, LoomError> {
        self.authorize(TOOL_REGISTER)?;
        self.registry.add_tool(&self.context, tool)
    }

    pub fn register_command(
        &mut self,
        command: RegisteredCommand,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(COMMAND_REGISTER)?;
        self.registry.add_command(&self.context, command)
    }

    pub fn register_provider(
        &mut self,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(PROVIDER_REGISTER)?;
        self.registry.add_provider(&self.context, provider)
    }

    pub fn register_skill(
        &mut self,
        skill: RegisteredSkill,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(SKILL_REGISTER)?;
        self.registry.add_skill(&self.context, skill)
    }

    pub fn register_template(
        &mut self,
        template: RegisteredTemplate,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(TEMPLATE_REGISTER)?;
        self.registry.add_template(&self.context, template)
    }

    /// Registers an opaque kind/name/value entry. Requires `capability` and
    /// an active generation; later same-kind, same-name registrations win.
    pub fn register_extension_value(
        &mut self,
        capability: &str,
        value: ExtensionValue,
    ) -> Result<RegistrationHandle, LoomError> {
        self.authorize(capability)?;
        self.registry.add_extension_value(&self.context, value)
    }

    pub fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.context.append_entry(namespace, data)
    }

    pub fn unregister(&mut self, handle: RegistrationHandle) -> Result<(), LoomError> {
        // A stale API must not mutate the registry even if the handle claims to
        // belong to the active generation, and an extension may only remove its
        // own registrations.
        self.context.ensure_current()?;
        if handle.extension_id != *self.context.extension_id() {
            return Err(LoomError::new(
                loom_core::ErrorKind::NotFound,
                format!(
                    "registration {} for extension `{}` was not found",
                    handle.id, handle.extension_id
                ),
            ));
        }
        self.registry.unregister(handle)
    }
}

impl fmt::Debug for ExtensionApi<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionApi")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}
