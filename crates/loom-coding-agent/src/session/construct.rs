use std::path::PathBuf;
use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use crate::config::{self, Config, ResolvedModel};
use crate::host::{
    CodingHostOptions, PrepareCodingHostParams, PreparedCodingHost, ResumeSpec, prepare_coding_host,
};

use super::services::{catalog_for_options, options_api_key_store};
use super::{CodingSession, SessionOptions, resolve_explicit_model_with_env};

/// Fluent builder for creating or resuming a [`CodingSession`].
///
/// Replaces the combinatorial `new_with_*` / `resume_with_*` constructors.
/// When resuming, [`Self::resolved`] honors a persisted `ModelChange` entry
/// while [`Self::resolved_explicit`] and [`Self::explicit_model`] pin the
/// caller-selected or configured model.
pub struct CodingSessionBuilder {
    workspace: PathBuf,
    config: Option<Config>,
    resolved: Option<ResolvedModel>,
    provider: Option<Arc<dyn ModelProvider>>,
    options: SessionOptions,
    resume_session_id: Option<String>,
    honor_persisted_model: bool,
}

impl CodingSessionBuilder {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            config: None,
            resolved: None,
            provider: None,
            options: SessionOptions::default(),
            resume_session_id: None,
            honor_persisted_model: true,
        }
    }

    pub fn config(mut self, config: Config) -> Self {
        self.config = Some(config);
        self
    }

    /// Supply a pre-resolved model. When resuming, a persisted `ModelChange`
    /// entry still takes precedence unless [`Self::explicit_model`] is set.
    pub fn resolved(mut self, resolved: ResolvedModel) -> Self {
        self.resolved = Some(resolved);
        self.honor_persisted_model = true;
        self
    }

    /// Supply a caller-selected resolved model that pins the session model on
    /// resume instead of restoring a persisted `ModelChange` entry.
    pub fn resolved_explicit(mut self, resolved: ResolvedModel) -> Self {
        self.resolved = Some(resolved);
        self.honor_persisted_model = false;
        self
    }

    /// Pin the caller-selected or configured model on resume instead of
    /// restoring a persisted `ModelChange` entry.
    pub fn explicit_model(mut self) -> Self {
        self.honor_persisted_model = false;
        self
    }

    pub fn provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn provider_override(mut self, provider: Option<Arc<dyn ModelProvider>>) -> Self {
        self.provider = provider;
        self
    }

    pub fn options(mut self, options: SessionOptions) -> Self {
        self.options = options;
        self
    }

    pub fn resume(mut self, session_id: impl Into<String>) -> Self {
        self.resume_session_id = Some(session_id.into());
        self
    }

    fn prepare_host(self) -> Result<PreparedCodingHost, LoomError> {
        let config = match self.config {
            Some(config) => config,
            None => Config::load(&self.workspace)?,
        };
        let catalog = catalog_for_options(&config, &self.options);
        let resolved = match self.resolved {
            Some(resolved) => resolved,
            None => {
                let env_store = options_api_key_store(&self.options);
                if self.provider.is_some() {
                    resolve_explicit_model_with_env(&config, &catalog, &|key| env_store.get(key))?
                } else {
                    config::resolve_model_with_env(&config, &catalog, &|key| env_store.get(key))?
                }
            }
        };
        let resume = self.resume_session_id.map(|session_id| {
            ResumeSpec::honor_persisted(session_id)
                .with_honor_persisted_model(self.honor_persisted_model)
        });
        prepare_coding_host(PrepareCodingHostParams {
            workspace: self.workspace,
            config,
            catalog,
            resolved,
            provider: self.provider,
            options: CodingHostOptions::from(self.options),
            resume,
        })
    }

    pub fn build(self) -> Result<CodingSession, LoomError> {
        self.prepare_host()?.start().map(CodingSession::from_host)
    }

    pub async fn build_async(self) -> Result<CodingSession, LoomError> {
        self.prepare_host()?
            .start_async()
            .await
            .map(CodingSession::from_host)
    }
}

impl CodingSession {
    pub fn builder(workspace: impl Into<PathBuf>) -> CodingSessionBuilder {
        CodingSessionBuilder::new(workspace)
    }

    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        Self::builder(workspace).build()
    }

    pub fn resume(workspace: impl Into<PathBuf>, session_id: &str) -> Result<Self, LoomError> {
        Self::builder(workspace).resume(session_id).build()
    }
}
