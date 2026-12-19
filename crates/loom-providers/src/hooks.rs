//! Provider request hook contracts.
//!
//! Header hooks run per request after auth and custom headers are resolved, so
//! hook headers can add or override entries before the HTTP request is built.
//! Hook failures and invalid header names/values become non-retryable errors
//! and no request is sent.

use std::sync::Arc;

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use serde::{Deserialize, Serialize};

use crate::auth::set_header;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequestContext {
    pub provider: String,
    pub model: String,
}

pub trait RequestHeaderHook: Send + Sync {
    fn headers(&self, context: &ProviderRequestContext)
    -> Result<Vec<(String, String)>, LoomError>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaticHeaderHook {
    headers: Vec<(String, String)>,
}

impl StaticHeaderHook {
    pub fn new(headers: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            headers: headers.into_iter().collect(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

impl RequestHeaderHook for StaticHeaderHook {
    fn headers(
        &self,
        _context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        Ok(self.headers.clone())
    }
}

/// Run hooks in order and merge their headers over the existing header list.
pub(crate) fn apply_header_hooks(
    hooks: &[Arc<dyn RequestHeaderHook>],
    provider: &str,
    model: &str,
    headers: &mut Vec<(String, String)>,
) -> Result<(), LoomError> {
    if hooks.is_empty() {
        return Ok(());
    }
    let context = ProviderRequestContext {
        provider: provider.to_string(),
        model: model.to_string(),
    };
    for hook in hooks {
        let extra = hook.headers(&context).map_err(|error| {
            let error = error.with_retryable(false);
            if error.phase.is_none() {
                error.with_phase(ErrorPhase::Setup)
            } else {
                error
            }
        })?;
        for (name, value) in extra {
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                config_error(format!(
                    "provider request hook returned invalid header name `{name}`: {error}"
                ))
            })?;
            reqwest::header::HeaderValue::from_str(&value).map_err(|error| {
                config_error(format!(
                    "provider request hook returned invalid value for header `{name}`: {error}"
                ))
            })?;
            set_header(headers, &name, &value);
        }
    }
    Ok(())
}

fn config_error(message: String) -> LoomError {
    LoomError::new(ErrorKind::Config, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}

impl crate::anthropic::AnthropicProvider {
    pub fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.header_hooks.push(hook);
        self
    }

    pub fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.header_hooks.extend(hooks);
        self
    }
}

impl crate::openai::OpenAiProvider {
    pub fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.header_hooks.push(hook);
        self
    }

    pub fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.header_hooks.extend(hooks);
        self
    }
}

impl crate::openai_responses::OpenAiResponsesProvider {
    pub fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.header_hooks.push(hook);
        self
    }

    pub fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.header_hooks.extend(hooks);
        self
    }
}
