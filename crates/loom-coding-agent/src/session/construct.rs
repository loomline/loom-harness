use std::path::PathBuf;
use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use crate::config::{self, Config, ResolvedModel};
use crate::host::CodingHostSession;

use super::services::{catalog_for_options, options_api_key_store};
use super::{CodingSession, SessionOptions, resolve_explicit_model_with_env};

impl CodingSession {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let host = CodingHostSession::new(workspace)?;
        Ok(Self::from_host(host))
    }

    /// Builds a session backed by explicit or default services. The provider
    /// is caller-supplied so embedded hosts can avoid environment lookups.
    pub fn new_with_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_with_options(workspace, config, provider, options)?;
        Ok(Self::from_host(host))
    }

    pub fn new_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_with_provider(workspace, config, provider)?;
        Ok(Self::from_host(host))
    }

    /// Builds a session from an already loaded config, resolved model, and
    /// explicit provider without re-resolving model/provider environment.
    pub fn new_with_provider_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_with_provider_and_resolved(
            workspace, config, resolved, provider,
        )?;
        Ok(Self::from_host(host))
    }

    /// Resolved-provider variant with injected session services.
    pub fn new_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_with_provider_and_resolved_and_options(
            workspace, config, resolved, provider, options,
        )?;
        Ok(Self::from_host(host))
    }

    /// Resumes a session with an already resolved model and explicit provider
    /// without re-resolving model/provider environment.
    pub fn resume_with_provider_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        honor_persisted_model: bool,
    ) -> Result<Self, LoomError> {
        Self::resume_with_provider_and_resolved_and_options(
            workspace,
            config,
            session_id,
            resolved,
            provider,
            honor_persisted_model,
            SessionOptions::default(),
        )
    }

    /// Resumes with an already resolved model, explicit provider, and session
    /// services.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        honor_persisted_model: bool,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            Some(provider),
            honor_persisted_model,
            options,
        )
    }

    /// Builds a session from an already loaded config and a resolved model,
    /// preserving the extension-aware provider selection used by the REPL.
    pub fn new_with_config_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        Self::new_with_config_and_resolved_and_options(
            workspace,
            config,
            resolved,
            SessionOptions::default(),
        )
    }

    /// Resolved-model variant with injected session services.
    pub fn new_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_with_config_and_resolved_and_options(
            workspace, config, resolved, options,
        )?;
        Ok(Self::from_host(host))
    }

    pub fn resume(workspace: impl Into<PathBuf>, session_id: &str) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            None,
            true,
            SessionOptions::default(),
        )
    }

    /// Resumes a session with injected services, resolving the model from the
    /// supplied config and environment.
    pub fn resume_with_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            config::resolve_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::resume_host(workspace, config, session_id, resolved, None, true, options)
    }

    pub fn resume_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| std::env::var(key).ok())?;
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            Some(provider),
            true,
            SessionOptions::default(),
        )
    }

    /// Resumes a session with an explicit provider and injected services.
    pub fn resume_with_provider_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            Some(provider),
            true,
            options,
        )
    }

    /// Resumes a session while pinning the caller-selected model (an explicit
    /// CLI `--model` or protocol request model) instead of restoring a
    /// persisted `ModelChange`.
    pub fn resume_with_provider_explicit_model(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| std::env::var(key).ok())?;
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            Some(provider),
            false,
            SessionOptions::default(),
        )
    }

    /// Resumes a session pinned to a caller-selected model with injected
    /// session services.
    pub fn resume_with_provider_explicit_model_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let env_store = options_api_key_store(&options);
        let catalog = catalog_for_options(&config, &options);
        let resolved =
            resolve_explicit_model_with_env(&config, &catalog, &|key| env_store.get(key))?;
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            Some(provider),
            false,
            options,
        )
    }

    /// Resumes a session from an already loaded config and a resolved model,
    /// preserving the extension-aware provider selection used by the REPL.
    pub fn resume_with_config_and_resolved(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            None,
            true,
            SessionOptions::default(),
        )
    }

    /// Resolved-model variant with injected round-trip services.
    pub fn resume_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        Self::resume_host(workspace, config, session_id, resolved, None, true, options)
    }

    /// Resumes a session from an already resolved caller-selected model (for
    /// example an explicit CLI `--model`), which overrides a persisted
    /// `ModelChange`.
    pub fn resume_with_config_and_resolved_explicit_model(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        Self::resume_host(
            workspace,
            config,
            session_id,
            resolved,
            None,
            false,
            SessionOptions::default(),
        )
    }

    /// Resumes a session from a caller-selected resolved model with injected
    /// session services.
    pub fn resume_with_config_and_resolved_explicit_model_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        Self::resume_host(
            workspace, config, session_id, resolved, None, false, options,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_host(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        honor_persisted_model: bool,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::resume_with_resolved_and_options(
            workspace,
            config,
            session_id,
            resolved,
            provider,
            honor_persisted_model,
            options,
        )?;
        Ok(Self::from_host(host))
    }

    /// Asynchronously creates a session with explicit provider and options,
    /// attaching all session and execution contributors before returning.
    pub async fn new_async_with_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host =
            CodingHostSession::new_async_with_options(workspace, config, provider, options).await?;
        Ok(Self::from_host(host))
    }

    /// Asynchronously creates a session from resolved model, explicit provider,
    /// and options.
    pub async fn new_async_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_async_with_provider_and_resolved_and_options(
            workspace, config, resolved, provider, options,
        )
        .await?;
        Ok(Self::from_host(host))
    }

    /// Asynchronously creates a session from loaded config, resolved model, and
    /// options.
    pub async fn new_async_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::new_async_with_config_and_resolved_and_options(
            workspace, config, resolved, options,
        )
        .await?;
        Ok(Self::from_host(host))
    }

    /// Asynchronously resumes a session with resolved model, explicit provider,
    /// and options.
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_async_with_provider_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        honor_persisted_model: bool,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::resume_async_with_resolved_and_options(
            workspace,
            config,
            session_id,
            resolved,
            Some(provider),
            honor_persisted_model,
            options,
        )
        .await?;
        Ok(Self::from_host(host))
    }

    /// Asynchronously resumes a session from loaded config, resolved model, and
    /// options (honoring any persisted model change).
    pub async fn resume_async_with_config_and_resolved_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::resume_async_with_resolved_and_options(
            workspace, config, session_id, resolved, None, true, options,
        )
        .await?;
        Ok(Self::from_host(host))
    }

    /// Asynchronously resumes a session pinned to an explicit resolved model
    /// (ignoring persisted `ModelChange`) with injected options.
    pub async fn resume_async_with_config_and_resolved_explicit_model_and_options(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        resolved: ResolvedModel,
        options: SessionOptions,
    ) -> Result<Self, LoomError> {
        let host = CodingHostSession::resume_async_with_resolved_and_options(
            workspace, config, session_id, resolved, None, false, options,
        )
        .await?;
        Ok(Self::from_host(host))
    }
}
