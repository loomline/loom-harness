use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::tool::ToolAnnotations;

fn annotations_are_empty(annotations: &ToolAnnotations) -> bool {
    annotations == &ToolAnnotations::default()
}

/// Stateless interaction vocabulary: describe a pending interaction and its
/// resolution without owning any runtime waiting state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionKind {
    ToolApproval {
        call_id: String,
        tool_name: String,
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Tool hints carried from the permission request so remembered
        /// approvals can scope rules by command or path without tool names.
        #[serde(default, skip_serializing_if = "annotations_are_empty")]
        annotations: ToolAnnotations,
    },
    UserInput {
        prompt: String,
        /// Optional choices the client may offer alongside free-form input.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub id: String,
    pub kind: InteractionKind,
}

impl PendingInteraction {
    pub fn new(id: impl Into<String>, kind: InteractionKind) -> Self {
        Self {
            id: id.into(),
            kind,
        }
    }

    pub fn tool_approval(
        id: impl Into<String>,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        reason: Option<String>,
    ) -> Self {
        Self::new(
            id,
            InteractionKind::ToolApproval {
                call_id: call_id.into(),
                tool_name: tool_name.into(),
                arguments,
                reason,
                annotations: ToolAnnotations::default(),
            },
        )
    }

    /// Attach tool hints to a tool approval interaction. No-op for user input.
    pub fn with_tool_annotations(mut self, annotations: ToolAnnotations) -> Self {
        if let InteractionKind::ToolApproval {
            annotations: slot, ..
        } = &mut self.kind
        {
            *slot = annotations;
        }
        self
    }

    pub fn user_input(id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self::user_input_with_options(id, prompt, Vec::<String>::new())
    }

    pub fn user_input_with_options(
        id: impl Into<String>,
        prompt: impl Into<String>,
        options: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::new(
            id,
            InteractionKind::UserInput {
                prompt: prompt.into(),
                options: options.into_iter().map(Into::into).collect(),
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionResolution {
    Approved,
    ApprovedAlways,
    Denied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Answered {
        answer: String,
    },
}

impl InteractionResolution {
    pub fn approved() -> Self {
        Self::Approved
    }

    pub fn approved_always() -> Self {
        Self::ApprovedAlways
    }

    pub fn denied(reason: Option<String>) -> Self {
        Self::Denied { reason }
    }

    pub fn answered(answer: impl Into<String>) -> Self {
        Self::Answered {
            answer: answer.into(),
        }
    }
}

/// Broker that asks a connected client for free-form input (for example the
/// `ask_user` tool). Implementations own persistence of the pending
/// interaction and must fail closed when no client can answer.
#[async_trait]
pub trait UserInputBroker: Send + Sync {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError>;

    /// Ask a question with optional selectable choices.
    ///
    /// The default implementation composes the choices into the prompt text so
    /// brokers that only render plain text keep working; interactive clients
    /// that support structured choices should override it.
    async fn request_user_input_with_options(
        &self,
        prompt: &str,
        options: &[String],
    ) -> Result<String, LoomError> {
        if options.is_empty() {
            return self.request_user_input(prompt).await;
        }
        let mut composed = prompt.to_string();
        for option in options {
            composed.push_str("\n- ");
            composed.push_str(option);
        }
        self.request_user_input(&composed).await
    }
}
