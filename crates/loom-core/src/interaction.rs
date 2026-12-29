use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::permission::{ApprovalMode, ApprovalReason, GrantScope};
use crate::tool::ToolAnnotations;

fn annotations_are_empty(annotations: &ToolAnnotations) -> bool {
    annotations == &ToolAnnotations::default()
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Structured question carried by a multi-question [`InteractionKind::UserInput`]
/// wizard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputQuestion {
    pub header: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub option_descriptions: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub multi_select: bool,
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
        /// Optional descriptions aligned with `options` by index.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        option_descriptions: Vec<String>,
        /// Whether multiple choices may be selected simultaneously.
        #[serde(default, skip_serializing_if = "is_false")]
        multi_select: bool,
        /// Optional structured questions for a multi-step wizard.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<UserInputQuestion>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub id: String,
    pub kind: InteractionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ApprovalReason>,
    #[serde(default, skip_serializing_if = "ApprovalMode::is_standard")]
    pub approval_mode: ApprovalMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_allow_unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_scope_label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_options: Vec<GrantScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_timeout_ms: Option<u64>,
}

impl PendingInteraction {
    pub fn new(id: impl Into<String>, kind: InteractionKind) -> Self {
        Self {
            id: id.into(),
            kind,
            session_id: None,
            parent_session_id: None,
            source_label: None,
            invocation_id: None,
            operation_id: None,
            attempt: None,
            argument_digest: None,
            reason: None,
            approval_mode: ApprovalMode::Standard,
            always_allow_unavailable_reason: None,
            execution_scope: None,
            execution_scope_label: None,
            suggestions: Vec::new(),
            scope_options: Vec::new(),
            remaining_timeout_ms: None,
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_parent_session_id(mut self, parent_session_id: impl Into<String>) -> Self {
        self.parent_session_id = Some(parent_session_id.into());
        self
    }

    pub fn with_source_label(mut self, source_label: impl Into<String>) -> Self {
        self.source_label = Some(source_label.into());
        self
    }

    pub fn with_execution_correlation(
        mut self,
        invocation_id: Option<String>,
        operation_id: Option<String>,
        attempt: Option<u32>,
    ) -> Self {
        self.invocation_id = invocation_id;
        self.operation_id = operation_id;
        self.attempt = attempt;
        self
    }

    pub fn with_argument_digest(mut self, digest: impl Into<String>) -> Self {
        self.argument_digest = Some(digest.into());
        self
    }

    pub fn with_reason(mut self, reason: ApprovalReason) -> Self {
        self.reason = Some(reason);
        self
    }

    pub fn with_approval_mode(mut self, approval_mode: ApprovalMode) -> Self {
        self.approval_mode = approval_mode;
        self
    }

    pub fn with_always_allow_unavailable_reason(mut self, reason: impl Into<String>) -> Self {
        self.always_allow_unavailable_reason = Some(reason.into());
        self
    }

    pub fn with_execution_scope(mut self, scope: Option<String>, label: Option<String>) -> Self {
        self.execution_scope = scope;
        self.execution_scope_label = label;
        self
    }

    pub fn with_suggestions(mut self, suggestions: Vec<String>) -> Self {
        self.suggestions = suggestions;
        self
    }

    pub fn with_scope_options(mut self, scope_options: Vec<GrantScope>) -> Self {
        self.scope_options = scope_options;
        self
    }

    pub fn with_remaining_timeout_ms(mut self, remaining_timeout_ms: u64) -> Self {
        self.remaining_timeout_ms = Some(remaining_timeout_ms);
        self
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
                option_descriptions: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionResolution {
    Approved {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_scope: Option<GrantScope>,
    },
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
        Self::Approved { grant_scope: None }
    }

    pub fn approved_with_scope(grant_scope: GrantScope) -> Self {
        Self::Approved {
            grant_scope: Some(grant_scope),
        }
    }

    pub fn grant_scope(&self) -> Option<&GrantScope> {
        match self {
            Self::Approved { grant_scope } => grant_scope.as_ref(),
            _ => None,
        }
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
