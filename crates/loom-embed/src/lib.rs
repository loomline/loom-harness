//! Rust embedding facade for the loom coding agent.
//!
//! This crate is a thin composition layer: it wires the coding-agent session
//! constructors, app-server host, protocol, providers, resources, and stores
//! behind [`EmbeddingBuilder`] without moving ownership of any contract out of
//! the underlying crates. Hosts that need the wire protocol directly can use
//! [`loom_app_server`] and [`loom_app_client`]; hosts that need only a session
//! can use the builder to create or resume one.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use loom_embed::EmbeddingBuilder;
//! # async fn demo(provider: Arc<dyn loom_core::ModelProvider>) -> Result<(), loom_core::LoomError> {
//! let mut session = EmbeddingBuilder::new("/path/to/workspace")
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

pub use builder::{Embedding, EmbeddingBuilder};
pub use session::EmbeddedSession;
pub use ui_bridge::{ExtUiBrokerAdapter, ext_document_to_wire};

pub use loom_app_server::{
    BackendFactory, BackendRequest, ExtensionUiBroker as HostExtensionUiBroker, ServerConfig,
};
pub use loom_artifacts::BlobStore;
pub use loom_coding_agent::SessionEventSink as EventSink;
pub use loom_coding_agent::app_server::CodingSessionBackend;
pub use loom_coding_agent::{
    Clock, CodingSession, Config, ExtensionHostOption, SessionEventSink, SessionOptions,
    SessionServices, SystemClock, model_list_summaries,
};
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
pub use loom_session::{SessionStore, Summarizer};
