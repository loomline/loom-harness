//! Best-effort, non-durable inter-extension event bus contracts.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use serde_json::Value;

use crate::capability::EVENT_PUBLISH;
use crate::context::ExtensionContext;
use crate::event::Generation;
use crate::registry::ExtensionSnapshot;
use crate::runtime::ExecutionScope;

/// Validates a bus topic of the form `namespace/name[/...]`: at least two
/// non-empty slash-separated segments using ASCII alphanumerics or `_`, `-`,
/// `.`, and `:`.
pub fn validate_bus_topic(topic: &str) -> Result<(), LoomError> {
    let invalid = |reason: &str| {
        LoomError::new(
            ErrorKind::Config,
            format!("invalid bus topic `{topic}`: {reason}"),
        )
    };
    if topic.is_empty() {
        return Err(invalid("topic must not be empty"));
    }
    let segments: Vec<&str> = topic.split('/').collect();
    if segments.len() < 2 {
        return Err(invalid(
            "topic must contain at least two `/`-separated segments",
        ));
    }
    for segment in segments {
        if segment.is_empty() {
            return Err(invalid("topic segments must not be empty"));
        }
        if !segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
        {
            return Err(invalid(
                "topic segments may contain only ASCII letters, digits, `_`, `-`, `.`, and `:`",
            ));
        }
    }
    Ok(())
}

/// Handler subscribed to one exact bus topic.
#[async_trait]
pub trait BusHandler: Send + Sync {
    async fn handle(
        &self,
        topic: &str,
        payload: &Value,
        scope: Option<&ExecutionScope>,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError>;
}

/// Host sink used when an extension publishes a bus event.
#[async_trait]
pub trait BusSink: Send + Sync {
    async fn publish(
        &self,
        extension_id: &str,
        generation: Generation,
        topic: &str,
        payload: Value,
        scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError>;
}

#[derive(Clone)]
pub(crate) struct RegisteredBusEntry {
    pub(crate) topic: String,
    pub(crate) handler: Arc<dyn BusHandler>,
    pub(crate) context: ExtensionContext,
}

/// Dispatches a bus event to registered subscribers of the exact topic in
/// registration order. Handler errors are logged and swallowed. Messages are
/// not persisted; delivery is best-effort.
pub async fn publish_bus_event(
    snapshot: &ExtensionSnapshot,
    topic: &str,
    payload: &Value,
    scope: Option<&ExecutionScope>,
) -> Result<(), LoomError> {
    validate_bus_topic(topic)?;
    for entry in snapshot
        .bus_subscriptions
        .iter()
        .filter(|entry| entry.topic == topic)
    {
        if let Err(error) = entry
            .handler
            .handle(topic, payload, scope, &entry.context)
            .await
        {
            tracing::warn!(
                extension = %entry.context.extension_id(),
                topic = %topic,
                error = %error,
                "extension bus handler failed"
            );
        }
    }
    Ok(())
}

impl ExtensionContext {
    /// Publishes a bus event through the host sink. When `scope` is omitted the
    /// context's own execution scope is used as the fallback.
    pub async fn publish_event(
        &self,
        topic: &str,
        payload: Value,
        scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError> {
        self.capabilities().require(EVENT_PUBLISH)?;
        self.ensure_current()?;
        validate_bus_topic(topic)?;
        let sink = self.bus_sink().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no bus sink", self.extension_id()),
            )
        })?;
        let scope = scope.or_else(|| self.scope().cloned());
        sink.publish(
            self.extension_id().as_str(),
            self.generation(),
            topic,
            payload,
            scope,
        )
        .await
    }
}
