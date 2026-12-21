//! Rust embedding facade over the loom harness crates.
//!
//! This crate is a thin composition layer: it wires [`loom_runtime`] sessions
//! and the [`loom_app_server`] host behind [`EmbeddingBuilder`] without taking
//! ownership of any contract. It never depends on the reference CLI crate;
//! hosts provide their own config, hooks, tools, prompt text, and policy.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use loom_embed::{EmbeddingBuilder, RuntimeConfig};
//! # async fn demo(provider: Arc<dyn loom_core::ModelProvider>) -> Result<(), loom_core::LoomError> {
//! let config = RuntimeConfig {
//!     model: Some("my-model".to_string()),
//!     provider: Some("openai".to_string()),
//!     ..RuntimeConfig::default()
//! };
//! let mut session = EmbeddingBuilder::new("/path/to/workspace")
//!     .with_config(config)
//!     .with_state_dir_name(".my-host")
//!     .with_config_dir("/path/to/config")
//!     .with_provider(provider)
//!     .build_session()?;
//! let _reason = session.run_prompt("hello").await?;
//! # Ok(())
//! # }
//! ```

pub mod builder;
pub mod session;
pub mod ui_bridge;

pub use builder::{Embedding, EmbeddingBuilder, ExtensionHostOption};
pub use session::EmbeddedSession;
pub use ui_bridge::{ExtUiBrokerAdapter, ext_document_to_wire};

pub use loom_app_server::{
    BackendFactory, BackendRequest, ExtensionUiBroker as HostExtensionUiBroker, ServerConfig,
};
pub use loom_artifacts::BlobStore;
pub use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError, ModelProvider,
};
pub use loom_ext::{
    ExtensionHostFactory, ExtensionHostRequest, ExtensionRuntimeHost, ExtensionUiBroker,
};
pub use loom_mcp::OAuthTokenStore;
pub use loom_protocol::{ModelSummary, WorkspaceInfo};
pub use loom_providers::{
    ApiKeyStore, EnvApiKeyStore, MemoryApiKeyStore, ModelCapabilities, ModelCatalog, ModelInfo,
};
pub use loom_resources::{
    DefaultResourceLoader, ResourceLoader, ResourceSet, ResourceSource, Skill, Theme,
};
pub use loom_runtime::SessionEventSink;
pub use loom_runtime::{
    Clock, CommandHandler, PackageValidator, RuntimeConfig, RuntimeHooks, RuntimeSession,
    RuntimeSessionBackend, SessionEventSink as EventSink, SessionOptions, SessionPaths,
    SessionPlanState, SessionServices, SimplePlanState, SystemClock, app_server_factory,
    build_catalog_with_base, model_list_summaries, options_api_key_store,
};
pub use loom_session::{SessionStore, Summarizer};
