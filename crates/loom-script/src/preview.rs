//! Side-effect-free sinks for previewing a candidate extension generation.
//!
//! Preview runs the same script load path as a live load so candidate
//! registrations, including subagent definitions, are visible for validation
//! before any live generation is built or swapped. Host state writes are
//! replaced with inert acknowledgements so a preview neither mutates the live
//! session nor fails scripts whose load-time code touches a host sink.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ContentBlock, LoomError, Message, MessageProvenance, ToolResult};
use loom_ext::{
    BusSink, CacheSink, EntrySink, ExecutionScope, ExtensionContentVisibility, ExtensionReadEntry,
    ExtensionStateStatus, ExtensionUiAction, ExtensionUiBroker, ExtensionUiHandle,
    ExtensionUiRequest, ExtensionUiResponse, Generation, ModelCompleteRequest, ModelJobSink,
    NestedToolExecutor, NestedToolRequest, RuntimeInputRequest, RuntimeInputSink,
    SessionBookmarkInfo, SessionControlSink, UiDescriptor, UiDescriptorSink, UiDocument,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration,
};
use serde_json::Value;

use crate::ExtensionOptions;

#[derive(Default)]
struct PreviewSink;

impl EntrySink for PreviewSink {
    fn append_entry(&self, _namespace: &str, _data: Value) -> Result<String, LoomError> {
        Ok("preview-entry".to_string())
    }

    fn append_extension_entry(
        &self,
        _extension: &str,
        _namespace: &str,
        _data: Value,
    ) -> Result<String, LoomError> {
        Ok("preview-entry".to_string())
    }

    fn append_state(
        &self,
        _extension: &str,
        _key: &str,
        _value: Value,
        _status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        Ok("preview-state".to_string())
    }

    fn read_entries(
        &self,
        _extension: &str,
        _namespace: Option<&str>,
        _after: Option<&str>,
    ) -> Result<Vec<ExtensionReadEntry>, LoomError> {
        Ok(Vec::new())
    }

    fn session_messages(&self, _extension: &str) -> Result<Vec<Message>, LoomError> {
        Ok(Vec::new())
    }

    fn append_extension_content(
        &self,
        _extension: &str,
        _custom_type: &str,
        _visibility: ExtensionContentVisibility,
        _provenance: MessageProvenance,
        _content: Vec<ContentBlock>,
    ) -> Result<String, LoomError> {
        Ok("preview-content".to_string())
    }

    fn set_session_name(&self, _extension: &str, _name: &str) -> Result<String, LoomError> {
        Ok("preview-session".to_string())
    }

    fn clear_session_name(&self, _extension: &str) -> Result<String, LoomError> {
        Ok("preview-session".to_string())
    }

    fn add_session_label(&self, _extension: &str, _label: &str) -> Result<String, LoomError> {
        Ok("preview-label".to_string())
    }

    fn remove_session_label(&self, _extension: &str, _label: &str) -> Result<String, LoomError> {
        Ok("preview-label".to_string())
    }

    fn set_session_bookmark(
        &self,
        _extension: &str,
        _entry_id: &str,
        _label: Option<&str>,
    ) -> Result<String, LoomError> {
        Ok("preview-bookmark".to_string())
    }

    fn remove_session_bookmark(
        &self,
        _extension: &str,
        _entry_id: &str,
    ) -> Result<String, LoomError> {
        Ok("preview-bookmark".to_string())
    }

    fn append_session_metadata(
        &self,
        _extension: &str,
        _namespace: &str,
        _key: &str,
        _value: Value,
    ) -> Result<String, LoomError> {
        Ok("preview-metadata".to_string())
    }

    fn remove_session_metadata(
        &self,
        _extension: &str,
        _namespace: &str,
        _key: &str,
    ) -> Result<String, LoomError> {
        Ok("preview-metadata".to_string())
    }

    fn read_session_name(&self, _extension: &str) -> Result<Option<String>, LoomError> {
        Ok(None)
    }

    fn read_session_labels(&self, _extension: &str) -> Result<Vec<String>, LoomError> {
        Ok(Vec::new())
    }

    fn read_session_bookmarks(
        &self,
        _extension: &str,
    ) -> Result<Vec<SessionBookmarkInfo>, LoomError> {
        Ok(Vec::new())
    }

    fn read_session_metadata(
        &self,
        _extension: &str,
        _namespace: &str,
    ) -> Result<BTreeMap<String, Value>, LoomError> {
        Ok(BTreeMap::new())
    }
}

impl CacheSink for PreviewSink {
    fn cache_get(&self, _extension: &str, _key: &str) -> Result<Option<Value>, LoomError> {
        Ok(None)
    }

    fn cache_set(&self, _extension: &str, _key: &str, _value: &Value) -> Result<(), LoomError> {
        Ok(())
    }

    fn cache_delete(&self, _extension: &str, _key: &str) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn cache_list(&self, _extension: &str) -> Result<Vec<String>, LoomError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl BusSink for PreviewSink {
    async fn publish(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _topic: &str,
        _payload: Value,
        _scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError> {
        Ok(())
    }
}

impl RuntimeInputSink for PreviewSink {
    fn request_input(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: RuntimeInputRequest,
    ) -> Result<String, LoomError> {
        Ok("preview-input".to_string())
    }
}

impl ModelJobSink for PreviewSink {
    fn submit_model_complete(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        Ok("preview-job".to_string())
    }

    fn cancel_job(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _job_id: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }
}

impl SessionControlSink for PreviewSink {
    fn is_idle(&self) -> bool {
        true
    }

    fn wait_for_idle(&self, _timeout: std::time::Duration) -> bool {
        true
    }

    fn abort(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Ok(())
    }

    fn compact(
        &self,
        _extension: &str,
        _generation: Generation,
        _instructions: Option<&str>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn fork(
        &self,
        _extension: &str,
        _generation: Generation,
        _entry_id: Option<&str>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn switch_session(
        &self,
        _extension: &str,
        _generation: Generation,
        _session_id: &str,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn navigate_tree(
        &self,
        _extension: &str,
        _generation: Generation,
        _entry_id: &str,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn reload(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Ok(())
    }

    fn shutdown(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Ok(())
    }
}

impl UiDescriptorSink for PreviewSink {
    fn set_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _descriptor: UiDescriptor,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn remove_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _id: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn set_render_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn remove_render_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _kind: UiRenderKind,
        _custom_type: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn clear(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Ok(())
    }
}

#[async_trait]
impl ExtensionUiBroker for PreviewSink {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        Ok(ExtensionUiHandle {
            request_id: "preview-ui".to_string(),
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        Ok(ExtensionUiResponse {
            action: ExtensionUiAction::Cancelled,
            values: BTreeMap::new(),
        })
    }

    async fn declare_resource(&self, _declaration: UiResourceDeclaration) -> Result<(), LoomError> {
        Ok(())
    }

    async fn withdraw_resource(&self, _uri: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

#[async_trait]
impl NestedToolExecutor for PreviewSink {
    async fn execute_tool(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        Ok(ToolResult::text(""))
    }
}

pub(crate) fn install_preview_sinks(options: &mut ExtensionOptions) {
    let sink = Arc::new(PreviewSink);
    options.entry_sink = Some(sink.clone());
    options.ui_broker = Some(sink.clone());
    options.ui_descriptor_sink = Some(sink.clone());
    options.input_sink = Some(sink.clone());
    options.model_job_sink = Some(sink.clone());
    options.nested_tool_executor = Some(sink.clone());
    options.session_control_sink = Some(sink.clone());
    options.bus_sink = Some(sink.clone());
    options.cache_sink = Some(sink);
}
