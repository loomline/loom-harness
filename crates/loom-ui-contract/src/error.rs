//! Structured validation error type for UI contracts.

/// Structured error returned by UI contract validation and capability parsing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct UiContractError {
    pub reason: &'static str,
    pub path: Option<String>,
    pub message: String,
}

impl UiContractError {
    /// Builds an invalid-payload error with a stable reason code and field path.
    pub fn invalid(
        reason: &'static str,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            reason,
            path: Some(path.into()),
            message: message.into(),
        }
    }

    /// Builds an error indicating the host or client lacks rich UI support.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            reason: crate::descriptors::REASON_UI_UNSUPPORTED,
            path: None,
            message: message.into(),
        }
    }

    /// Prepends a collection path prefix to this error's field path.
    pub fn with_prefixed_path(mut self, prefix: impl AsRef<str>) -> Self {
        let prefix = prefix.as_ref();
        self.path = Some(match self.path {
            Some(child) => format!("{prefix}.{child}"),
            None => prefix.to_string(),
        });
        self
    }
}
