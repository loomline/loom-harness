//! App-server frontend entry: wires stdio, the durable journal, the file
//! session store, model listing, and the coding-agent backend factory.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::{BackendFactory, ServerConfig};
use loom_core::LoomError;
use loom_protocol::WorkspaceInfo;
use loom_session::{FileSessionStore, SessionStore};

use crate::app_server::{
    CodingArtifactListProvider, CodingBoardProvider, SubagentHostRegistry,
    app_server_factory_with_registry,
};
use crate::artifacts::FileBlobStore;
use crate::config::{self, Config};
use crate::session::{SessionOptions, sessions_dir};

/// Build the server configuration and backend factory shared by the stdio
/// app-server and in-process frontends (such as the TUI). Both paths see the
/// same model catalog, session store, durable journal, blob store, and backend
/// factory so embedded servers behave identically to `--app-server`.
pub fn app_server_components(workspace: PathBuf, config: Config) -> (ServerConfig, BackendFactory) {
    let catalog = config::build_catalog(&config);
    let runtime_config = config.runtime_config();
    let models: loom_app_server::server::ModelListSource =
        Arc::new(move || loom_runtime::model_list_summaries_with_config(&catalog, &runtime_config));
    let sessions_dir = sessions_dir(&workspace);
    let journal_dir = sessions_dir.join("journal");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir));
    let layout = config::workspace_layout(&workspace);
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
        permission_mode_descriptors: coding_permission_mode_descriptors(configured_mode.as_deref()),
        ..loom_app_server::BackendCapabilities::default()
    };
    let server_config = ServerConfig::new(blobs)
        .with_capabilities(capabilities)
        .with_ownership(ownership)
        .with_journal_dir(journal_dir)
        .with_store(store)
        .with_models(models)
        .with_workspace(workspace_info(&workspace))
        .with_ignored_search_names([layout.state_dir_name()])
        .with_session_list_decorator(session_list_decorator)
        .with_live_session_decorator(registry.live_session_decorator())
        .with_trigger_provider(registry.trigger_provider())
        .with_board_provider(board_provider)
        .with_artifact_list_provider(artifact_list_provider);
    let factory = app_server_factory_with_registry(
        workspace,
        config,
        None,
        SessionOptions::default().with_allow_unconfigured_provider(true),
        registry,
    );
    (server_config, factory)
}

fn coding_permission_mode_descriptors(
    configured_mode: Option<&str>,
) -> Vec<loom_protocol::PermissionModeDescriptor> {
    use loom_protocol::{PermissionMode, PermissionModeDescriptor, PermissionModeRisk};
    let configured = configured_mode
        .map(str::trim)
        .filter(|mode| !mode.is_empty());
    let badge_for = |id: &str| (configured == Some(id)).then(|| "From settings".to_string());
    vec![
        PermissionModeDescriptor {
            id: PermissionMode::DEFAULT.to_string(),
            label: Some("Request Review".to_string()),
            description: Some("Ask before editing files or running commands.".to_string()),
            risk: Some(PermissionModeRisk::Low),
            badge: badge_for(PermissionMode::DEFAULT),
            disabled_reason: None,
        },
        PermissionModeDescriptor {
            id: PermissionMode::ACCEPT_EDITS.to_string(),
            label: Some("Accept Edits".to_string()),
            description: Some(
                "Automatically allow file edits; ask before running commands.".to_string(),
            ),
            risk: Some(PermissionModeRisk::Low),
            badge: badge_for(PermissionMode::ACCEPT_EDITS),
            disabled_reason: None,
        },
        PermissionModeDescriptor {
            id: PermissionMode::DONT_ASK.to_string(),
            label: Some("Auto".to_string()),
            description: Some(
                "Allow matching policy rules automatically; deny others without asking."
                    .to_string(),
            ),
            risk: Some(PermissionModeRisk::Medium),
            badge: badge_for(PermissionMode::DONT_ASK),
            disabled_reason: None,
        },
        PermissionModeDescriptor {
            id: PermissionMode::BYPASS.to_string(),
            label: Some("Turbo (Bypass)".to_string()),
            description: Some("Run all tool calls without approval restrictions.".to_string()),
            risk: Some(PermissionModeRisk::High),
            badge: badge_for(PermissionMode::BYPASS),
            disabled_reason: None,
        },
    ]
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
    // stdout carries only protocol frames in app-server mode.
    let (server_config, factory) = app_server_components(workspace, config);
    loom_app_server::serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        server_config,
        factory,
    )
    .await
}
