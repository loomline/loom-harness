use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{AbiExecutionScope, ServiceError, UiBrokerBackend};
use loom_ext::{
    ExtensionUiAction, ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest,
    ExtensionUiResponse, UiDocument, UiResourceDeclaration,
};

/// One recorded broker call, in invocation order.
#[derive(Debug, Clone, PartialEq)]
pub enum MockUiCall {
    Show(ExtensionUiRequest),
    Update(ExtensionUiHandle, UiDocument),
    Close(ExtensionUiHandle, Option<String>),
    Wait(ExtensionUiHandle),
    DeclareResource(UiResourceDeclaration),
    WithdrawResource(String),
}

#[derive(Debug, Clone)]
enum UiScript {
    Response(ExtensionUiResponse),
    ShowError(String),
    WaitError(String),
}

#[derive(Default)]
struct State {
    next_id: u64,
    calls: Vec<MockUiCall>,
    documents: BTreeMap<String, UiDocument>,
    handles: BTreeMap<String, ExtensionUiHandle>,
    closed: BTreeSet<String>,
    pending: BTreeMap<String, UiScript>,
    resources: BTreeMap<String, UiResourceDeclaration>,
    scripts: VecDeque<UiScript>,
}

fn default_response() -> ExtensionUiResponse {
    ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: BTreeMap::new(),
    }
}

fn internal_error(message: String) -> LoomError {
    LoomError::new(ErrorKind::Internal, message)
}

/// Scripted in-memory [`ExtensionUiBroker`] that records every call, assigns
/// deterministic request ids (`ui-1`, `ui-2`, ...), and tracks the latest
/// document per handle. A wait with no scripted outcome resolves to a
/// submitted response with empty values.
#[derive(Clone, Default)]
pub struct MockUiBroker {
    state: Arc<Mutex<State>>,
}

impl MockUiBroker {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Queue a response used by the next `wait` (after a successful `show`).
    pub fn push_response(&self, response: ExtensionUiResponse) {
        self.lock().scripts.push_back(UiScript::Response(response));
    }

    /// Queue a failure for the next `show`.
    pub fn push_show_error(&self, message: impl Into<String>) {
        self.lock()
            .scripts
            .push_back(UiScript::ShowError(message.into()));
    }

    /// Queue a failure for the next `wait`.
    pub fn push_wait_error(&self, message: impl Into<String>) {
        self.lock()
            .scripts
            .push_back(UiScript::WaitError(message.into()));
    }

    pub fn with_response(self, response: ExtensionUiResponse) -> Self {
        self.push_response(response);
        self
    }

    pub fn with_responses(self, responses: impl IntoIterator<Item = ExtensionUiResponse>) -> Self {
        for response in responses {
            self.push_response(response);
        }
        self
    }

    /// Queue a `show` failure (alias for [`Self::push_show_error`]).
    pub fn with_error(self, message: impl Into<String>) -> Self {
        self.push_show_error(message);
        self
    }

    pub fn with_show_error(self, message: impl Into<String>) -> Self {
        self.push_show_error(message);
        self
    }

    pub fn with_wait_error(self, message: impl Into<String>) -> Self {
        self.push_wait_error(message);
        self
    }

    pub fn calls(&self) -> Vec<MockUiCall> {
        self.lock().calls.clone()
    }

    pub fn handles(&self) -> Vec<ExtensionUiHandle> {
        let state = self.lock();
        state
            .handles
            .iter()
            .filter(|(id, _)| !state.closed.contains(*id))
            .map(|(_, handle)| handle.clone())
            .collect()
    }

    pub fn document(&self, handle: &ExtensionUiHandle) -> Option<UiDocument> {
        self.lock().documents.get(&handle.request_id).cloned()
    }

    pub fn documents(&self) -> BTreeMap<String, UiDocument> {
        self.lock().documents.clone()
    }

    pub fn resources(&self) -> Vec<UiResourceDeclaration> {
        self.lock().resources.values().cloned().collect()
    }
}

#[async_trait]
impl ExtensionUiBroker for MockUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let mut state = self.lock();
        state.calls.push(MockUiCall::Show(request.clone()));
        let script = state
            .scripts
            .pop_front()
            .unwrap_or_else(|| UiScript::Response(default_response()));
        if let UiScript::ShowError(message) = script {
            return Err(internal_error(message));
        }
        let request_id = loop {
            state.next_id += 1;
            let candidate = format!("ui-{}", state.next_id);
            if !state.handles.contains_key(&candidate) {
                break candidate;
            }
        };
        let handle = ExtensionUiHandle {
            request_id: request_id.clone(),
            extension: request.extension,
            generation: request.generation,
        };
        state.documents.insert(request_id.clone(), request.document);
        state.handles.insert(request_id.clone(), handle.clone());
        state.pending.insert(request_id, script);
        Ok(handle)
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        let mut state = self.lock();
        state
            .calls
            .push(MockUiCall::Update(handle.clone(), document.clone()));
        if !state.handles.contains_key(&handle.request_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("unknown ui request: {}", handle.request_id),
            ));
        }
        if state.closed.contains(&handle.request_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("ui request is closed: {}", handle.request_id),
            ));
        }
        state.documents.insert(handle.request_id.clone(), document);
        Ok(())
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        let mut state = self.lock();
        state.calls.push(MockUiCall::Close(handle.clone(), reason));
        if !state.handles.contains_key(&handle.request_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("unknown ui request: {}", handle.request_id),
            ));
        }
        if !state.closed.insert(handle.request_id.clone()) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("ui request is closed: {}", handle.request_id),
            ));
        }
        state.documents.remove(&handle.request_id);
        state.pending.remove(&handle.request_id);
        Ok(())
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        let mut state = self.lock();
        state.calls.push(MockUiCall::Wait(handle.clone()));
        if !state.handles.contains_key(&handle.request_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("unknown ui request: {}", handle.request_id),
            ));
        }
        if state.closed.contains(&handle.request_id) {
            return Err(LoomError::new(
                ErrorKind::NotFound,
                format!("ui request is closed: {}", handle.request_id),
            ));
        }
        match state.pending.get(&handle.request_id) {
            Some(UiScript::WaitError(message)) => Err(internal_error(message.clone())),
            Some(UiScript::Response(response)) => Ok(response.clone()),
            Some(UiScript::ShowError(_)) | None => Ok(default_response()),
        }
    }

    async fn declare_resource(&self, declaration: UiResourceDeclaration) -> Result<(), LoomError> {
        let mut state = self.lock();
        state
            .calls
            .push(MockUiCall::DeclareResource(declaration.clone()));
        state.resources.insert(declaration.uri.clone(), declaration);
        Ok(())
    }

    async fn withdraw_resource(&self, uri: &str) -> Result<(), LoomError> {
        let mut state = self.lock();
        state
            .calls
            .push(MockUiCall::WithdrawResource(uri.to_string()));
        state.resources.remove(uri);
        Ok(())
    }
}

fn map_ui_error(error: LoomError) -> ServiceError {
    match error.kind {
        ErrorKind::NotFound => ServiceError::NotFound(error.message),
        ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        ErrorKind::Cancelled => ServiceError::Cancelled,
        _ => ServiceError::Internal(error.message),
    }
}

#[async_trait]
impl UiBrokerBackend for MockUiBroker {
    async fn show(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        request: ExtensionUiRequest,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        ExtensionUiBroker::show(self, request)
            .await
            .map_err(map_ui_error)
    }

    async fn update(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), ServiceError> {
        ExtensionUiBroker::update(self, handle, document)
            .await
            .map_err(map_ui_error)
    }

    async fn close(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), ServiceError> {
        ExtensionUiBroker::close(self, handle, reason)
            .await
            .map_err(map_ui_error)
    }

    async fn wait(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        handle: &ExtensionUiHandle,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        ExtensionUiBroker::wait(self, handle)
            .await
            .map_err(map_ui_error)
    }

    async fn declare_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        ExtensionUiBroker::declare_resource(self, declaration)
            .await
            .map_err(map_ui_error)
    }

    async fn withdraw_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        uri: &str,
    ) -> Result<(), ServiceError> {
        ExtensionUiBroker::withdraw_resource(self, uri)
            .await
            .map_err(map_ui_error)
    }
}
