use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_app_server::{ApprovalRecorder, BackendFactory, BackendRequest, ServerConfig, serve};
use loom_core::{AgentInput, LoomError};
use loom_protocol::results::{CommandInfo, CommandRunResult, ExtensionInfo, ResourceReloadResult};
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiResourceDeclaration};
use loom_protocol::{ContextUsage, SessionInfo, SessionUsageSummary};
use loom_session::{FileSessionStore, SessionStore};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::backend::{RunBehavior, SharedHooks, TestBackend};
use super::client::TestClient;
use super::extension_ui;
use super::store::MemoryBlobStore;

pub struct TestEnv {
    _tmp: TempDir,
    sessions_root: PathBuf,
    pub blobs: Arc<MemoryBlobStore>,
    pub hooks: Arc<SharedHooks>,
    pub requests: Arc<Mutex<Vec<BackendRequest>>>,
    pub factory: BackendFactory,
    pub model: Option<String>,
}

impl TestEnv {
    pub fn new(behaviors: Vec<RunBehavior>) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let sessions_root = tmp.path().join("sessions");
        let hooks = Arc::new(SharedHooks {
            behaviors: Mutex::new(VecDeque::from(behaviors)),
            inputs: Mutex::new(Vec::new()),
            steers: Arc::new(Mutex::new(Vec::new())),
            approvals: Mutex::new(Vec::new()),
            user_input_results: Mutex::new(Vec::new()),
            compacts: Mutex::new(VecDeque::new()),
            compact_calls: Mutex::new(0),
            compact_gate: Mutex::new(None),
            usage_summary: Mutex::new(None),
            commands: Mutex::new(Vec::new()),
            commands_changed: Mutex::new(false),
            command_results: Mutex::new(VecDeque::new()),
            command_runs: Mutex::new(Vec::new()),
            extensions: Mutex::new((0, Vec::new())),
            extension_reload_result: Mutex::new(false),
            extension_reloads: Mutex::new(0),
            resource_reload_results: Mutex::new(VecDeque::new()),
            resource_reloads: Mutex::new(0),
            session_idle: Mutex::new(true),
            session_info: Mutex::new(None),
            context_window: Mutex::new(None),
            context_usage: Mutex::new(None),
            thinking_level: Mutex::new(None),
            set_thinking_calls: Mutex::new(Vec::new()),
            set_thinking_error: Mutex::new(None),
            approval_recorder: Mutex::new(None),
            plan_active: Mutex::new(false),
            plan_contents: Mutex::new(None),
            switch_leaf_calls: Mutex::new(Vec::new()),
            extension_ui: extension_ui::ExtensionUiHooks::default(),
            ui_state: Mutex::new((Vec::new(), Vec::new())),
            ui_update: Mutex::new(None),
            ui_resources: Mutex::new(Vec::new()),
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model = Some("test-model".to_string());
        let factory_hooks = hooks.clone();
        let factory_requests = requests.clone();
        let factory_root = sessions_root.clone();
        let factory_model = model.clone();
        let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
            factory_requests.lock().unwrap().push(request.clone());
            let store = Arc::new(FileSessionStore::new(factory_root.clone()));
            let session_id = match &request.session_id {
                Some(id) => {
                    store.load(id)?;
                    id.clone()
                }
                None => store.create()?.id,
            };
            let model = request.model.clone().or_else(|| factory_model.clone());
            Ok(Box::new(TestBackend {
                session_id,
                store,
                model,
                broker: None,
                user_input_broker: None,
                extension_ui_broker: None,
                hooks: factory_hooks.clone(),
            }))
        });
        Self {
            _tmp: tmp,
            sessions_root,
            blobs: Arc::new(MemoryBlobStore::default()),
            hooks,
            requests,
            factory,
            model,
        }
    }

    pub fn server_config(&self) -> ServerConfig {
        let mut config = ServerConfig::new(self.blobs.clone());
        config.server_name = "loom-app-server-test".to_string();
        config
    }

    pub fn store(&self) -> FileSessionStore {
        FileSessionStore::new(self.sessions_root.clone())
    }

    pub fn push_behavior(&self, behavior: RunBehavior) {
        self.hooks.behaviors.lock().unwrap().push_back(behavior);
    }

    pub fn push_compact(&self, result: Result<bool, LoomError>) {
        self.hooks.compacts.lock().unwrap().push_back(result);
    }

    pub fn set_compact_gate(&self, started: Arc<Notify>, release: Arc<Notify>) {
        *self.hooks.compact_gate.lock().unwrap() = Some((started, release));
    }

    pub fn inputs(&self) -> Vec<AgentInput> {
        self.hooks.inputs.lock().unwrap().clone()
    }

    pub fn set_usage_summary(&self, summary: Option<SessionUsageSummary>) {
        *self.hooks.usage_summary.lock().unwrap() = summary;
    }

    pub fn set_commands(&self, commands: Vec<CommandInfo>) {
        *self.hooks.commands.lock().unwrap() = commands;
    }

    pub fn set_commands_changed(&self, changed: bool) {
        *self.hooks.commands_changed.lock().unwrap() = changed;
    }

    pub fn push_command_result(&self, result: Result<String, LoomError>) {
        self.hooks
            .command_results
            .lock()
            .unwrap()
            .push_back(result.map(CommandRunResult::display));
    }

    pub fn push_command_run_result(&self, result: Result<CommandRunResult, LoomError>) {
        self.hooks.command_results.lock().unwrap().push_back(result);
    }

    pub fn command_runs(&self) -> Vec<(String, String, String)> {
        self.hooks.command_runs.lock().unwrap().clone()
    }

    pub fn switch_leaf_calls(&self) -> Vec<(String, bool)> {
        self.hooks.switch_leaf_calls.lock().unwrap().clone()
    }

    pub fn set_extensions(&self, generation: u64, extensions: Vec<ExtensionInfo>) {
        *self.hooks.extensions.lock().unwrap() = (generation, extensions);
    }

    pub fn set_extension_reload_result(&self, reloaded: bool) {
        *self.hooks.extension_reload_result.lock().unwrap() = reloaded;
    }

    pub fn extension_reloads(&self) -> usize {
        *self.hooks.extension_reloads.lock().unwrap()
    }

    pub fn push_resource_reload_result(&self, result: Result<ResourceReloadResult, LoomError>) {
        self.hooks
            .resource_reload_results
            .lock()
            .unwrap()
            .push_back(result);
    }

    pub fn resource_reloads(&self) -> usize {
        *self.hooks.resource_reloads.lock().unwrap()
    }

    pub fn set_session_idle(&self, idle: bool) {
        *self.hooks.session_idle.lock().unwrap() = idle;
    }

    pub fn set_session_info(&self, info: Option<SessionInfo>) {
        *self.hooks.session_info.lock().unwrap() = info;
    }

    pub fn set_context_window(&self, window: Option<u64>) {
        *self.hooks.context_window.lock().unwrap() = window;
    }

    pub fn set_context_usage(&self, usage: Option<ContextUsage>) {
        *self.hooks.context_usage.lock().unwrap() = usage;
    }

    pub fn set_thinking_level(&self, level: Option<&str>) {
        *self.hooks.thinking_level.lock().unwrap() = level.map(str::to_string);
    }

    pub fn set_thinking_error(&self, error: Option<LoomError>) {
        *self.hooks.set_thinking_error.lock().unwrap() = error;
    }

    pub fn set_approval_recorder(&self, recorder: Option<Arc<dyn ApprovalRecorder>>) {
        *self.hooks.approval_recorder.lock().unwrap() = recorder;
    }

    pub fn set_plan(&self, active: bool, contents: Option<&str>) {
        *self.hooks.plan_active.lock().unwrap() = active;
        *self.hooks.plan_contents.lock().unwrap() = contents.map(str::to_string);
    }

    pub fn set_ui_state(
        &self,
        descriptors: Vec<UiDescriptor>,
        render_descriptors: Vec<UiRenderDescriptor>,
    ) {
        *self.hooks.ui_state.lock().unwrap() = (descriptors, render_descriptors);
    }

    pub fn set_ui_update(
        &self,
        descriptors: Vec<UiDescriptor>,
        render_descriptors: Vec<UiRenderDescriptor>,
    ) {
        *self.hooks.ui_update.lock().unwrap() = Some((descriptors, render_descriptors));
    }

    pub fn set_ui_resources(&self, resources: Vec<UiResourceDeclaration>) {
        *self.hooks.ui_resources.lock().unwrap() = resources;
    }
}

pub type ServerHandle = JoinHandle<Result<(), LoomError>>;

pub fn spawn_server_with(
    env: &TestEnv,
    config: ServerConfig,
    duplex_bytes: usize,
) -> (TestClient, ServerHandle) {
    let (server_io, client_io) = tokio::io::duplex(duplex_bytes);
    let (server_read, server_write) = tokio::io::split(server_io);
    let factory = env.factory.clone();
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (TestClient::new(client_io), handle)
}

pub fn spawn_server(env: &TestEnv) -> (TestClient, ServerHandle) {
    spawn_server_with(env, env.server_config(), 64 * 1024)
}
