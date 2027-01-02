//! App-server frontend entry: wires stdio, the durable journal, the async
//! file session store, model listing, and the coding-agent backend factory.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::{AsyncBackendFactory, BackendFactory, ServerConfig};
use loom_core::LoomError;
use loom_protocol::WorkspaceInfo;
use loom_session::{AsyncFileSessionStore, SessionStore};

use crate::app_server::{
    CodingArtifactListProvider, CodingBoardProvider, SubagentHostRegistry,
    app_server_factory_async_with_registry, app_server_factory_with_registry,
};
use crate::artifacts::FileBlobStore;
use crate::config::{self, Config};
use crate::session::{SessionOptions, sessions_dir};

pub(crate) fn attach_default_async_store(
    options: &mut SessionOptions,
    workspace: &Path,
) -> Option<AsyncFileSessionStore> {
    if options.session_store.is_some() {
        return None;
    }
    let async_store = AsyncFileSessionStore::new(sessions_dir(workspace));
    options.session_store = Some(Arc::new(async_store.clone()));
    Some(async_store)
}

pub(crate) async fn finish_async_store(
    store: Option<AsyncFileSessionStore>,
    result: Result<(), LoomError>,
) -> Result<(), LoomError> {
    if let Some(store) = store
        && let Err(error) = store.shutdown().await
    {
        tracing::warn!(
            error = %error,
            "failed to flush async session store during shutdown"
        );
        if result.is_ok() {
            return Err(error);
        }
    }
    result
}

fn build_server_config(
    workspace: &Path,
    config: &Config,
    explicit_store: Option<Arc<dyn SessionStore>>,
) -> (
    ServerConfig,
    SubagentHostRegistry,
    Option<AsyncFileSessionStore>,
) {
    let catalog = config::build_catalog(config);
    let runtime_config = config.runtime_config();
    let models: loom_app_server::server::ModelListSource =
        Arc::new(move || loom_runtime::model_list_summaries_with_config(&catalog, &runtime_config));
    let sessions_dir = sessions_dir(workspace);
    let journal_dir = sessions_dir.join("journal");
    let (store, owned_async_store): (Arc<dyn SessionStore>, Option<AsyncFileSessionStore>) =
        match explicit_store {
            Some(store) => (store, None),
            None => {
                let async_store = AsyncFileSessionStore::new(sessions_dir);
                (Arc::new(async_store.clone()), Some(async_store))
            }
        };
    let layout = config::workspace_layout(workspace);
    let blobs: Arc<dyn loom_artifacts::BlobStore> = Arc::new(FileBlobStore::for_layout(&layout));
    let state_dir = layout.state_dir();
    let board_provider = Arc::new(CodingBoardProvider::for_state_dir(
        &state_dir,
        store.clone(),
    ));
    let artifact_list_provider = Arc::new(CodingArtifactListProvider::for_state_dir(
        &state_dir,
        blobs.clone(),
    ));
    let ownership = Arc::new(loom_app_server::SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let session_list_decorator: loom_app_server::SessionListDecorator =
        Arc::new(|session, entry| {
            entry.relationship = crate::subagent::session_parent_id(session).map(|parent| {
                loom_protocol::results::SessionRelationship {
                    parent_session_id: Some(parent),
                    kind: Some("subagent".to_string()),
                }
            });
        });
    let configured_mode = config.permission_mode.clone();
    let capabilities = loom_app_server::BackendCapabilities {
        boards: true,
        artifact_list: true,
        tasks: true,
        media: vec![loom_core::MediaKind::Image, loom_core::MediaKind::File],
        permission_mode_descriptors: crate::permission_modes::coding_permission_mode_descriptors(
            configured_mode.as_deref(),
        ),
        ..loom_app_server::BackendCapabilities::default()
    };
    let server_config = ServerConfig::new(blobs)
        .with_capabilities(capabilities)
        .with_attachment_processor(Arc::new(
            crate::attachments::CodingAttachmentProcessor::new(),
        ))
        .with_ownership(ownership)
        .with_journal_dir(journal_dir)
        .with_store(store)
        .with_models(models)
        .with_workspace(workspace_info(workspace))
        .with_ignored_search_names([layout.state_dir_name()])
        .with_session_list_decorator(session_list_decorator)
        .with_live_session_decorator(registry.live_session_decorator())
        .with_trigger_provider(registry.trigger_provider())
        .with_board_provider(board_provider)
        .with_artifact_list_provider(artifact_list_provider);
    (server_config, registry, owned_async_store)
}

/// Build the server configuration and synchronous backend factory shared by
/// the stdio app-server and in-process frontends.
pub fn app_server_components(workspace: PathBuf, config: Config) -> (ServerConfig, BackendFactory) {
    let (server_config, registry, owned_async_store) =
        build_server_config(&workspace, &config, None);
    let mut options = SessionOptions::default().with_allow_unconfigured_provider(true);
    if let Some(store) = owned_async_store {
        options = options.with_session_store(Arc::new(store));
    }
    let factory = app_server_factory_with_registry(workspace, config, None, options, registry);
    (server_config, factory)
}

/// Build the server configuration and asynchronous backend factory configured
/// with caller-supplied [`SessionOptions`] (including async session and
/// execution contributors).
pub fn app_server_components_with_contributors(
    workspace: PathBuf,
    config: Config,
    options: SessionOptions,
) -> (ServerConfig, AsyncBackendFactory) {
    let (server_config, factory, _owned_async_store) =
        build_app_server_parts_with_contributors(workspace, config, options);
    (server_config, factory)
}

pub(crate) fn build_app_server_parts_with_contributors(
    workspace: PathBuf,
    config: Config,
    mut options: SessionOptions,
) -> (
    ServerConfig,
    AsyncBackendFactory,
    Option<AsyncFileSessionStore>,
) {
    let explicit_store = options.session_store.clone();
    let (server_config, registry, owned_async_store) =
        build_server_config(&workspace, &config, explicit_store);
    if let Some(store) = &owned_async_store {
        options = options.with_session_store(Arc::new(store.clone()));
    }
    let options = options.with_allow_unconfigured_provider(true);
    let factory =
        app_server_factory_async_with_registry(workspace, config, None, options, registry);
    (server_config, factory, owned_async_store)
}

fn workspace_info(workspace: &Path) -> WorkspaceInfo {
    let name = workspace
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    WorkspaceInfo {
        root: workspace.display().to_string(),
        name,
    }
}

/// Serve the JSON-RPC app-server protocol over stdin/stdout until EOF.
pub async fn run_app_server(workspace: PathBuf, config: Config) -> Result<(), LoomError> {
    run_app_server_with_options(workspace, config, SessionOptions::default()).await
}

/// Serve the JSON-RPC app-server protocol over stdin/stdout until EOF with
/// host-supplied [`SessionOptions`] and async contributors.
pub async fn run_app_server_with_options(
    workspace: PathBuf,
    config: Config,
    options: SessionOptions,
) -> Result<(), LoomError> {
    // stdout carries only protocol frames in app-server mode.
    let (server_config, factory, owned_async_store) =
        build_app_server_parts_with_contributors(workspace, config, options);
    let result = loom_app_server::serve_async(
        tokio::io::stdin(),
        tokio::io::stdout(),
        server_config,
        factory,
    )
    .await;
    finish_async_store(owned_async_store, result).await
}
