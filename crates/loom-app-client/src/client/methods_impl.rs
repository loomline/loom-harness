use std::collections::BTreeMap;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_core::{CommitSeq, InteractionResolution, PendingInteraction};
use loom_protocol::board::{
    ArtifactListParams, ArtifactListResult, BoardListParams, BoardListResult, BoardMarkReadParams,
    BoardMarkReadResult, BoardPostParams, BoardPostResult, BoardReadParams, BoardReadResult,
};
use loom_protocol::methods;
use loom_protocol::params::{
    ArtifactReadParams, AttachmentAbortParams, AttachmentBeginParams, AttachmentChunkParams,
    AttachmentCommitParams, CommandCompleteParams, CommandListParams, CommandRunParams,
    ExtensionListParams, ExtensionReloadParams, FileSearchCancelParams, FileSearchParams,
    InteractionResolveParams, ModelListParams, PromptContent, ResourceReloadParams,
    SessionCancelParams, SessionCompactParams, SessionContinueParams, SessionCreateParams,
    SessionDeleteParams, SessionDequeueInputParams, SessionForkParams, SessionHistoryParams,
    SessionLoadParams, SessionPromptParams, SessionReadParams, SessionSetLabelParams,
    SessionSetModelParams, SessionSetNameParams, SessionSetPermissionModeParams,
    SessionSetThinkingParams, SessionSubscribeParams, SessionSwitchLeafParams, SessionTreeParams,
    SessionUnsubscribeParams, StreamingBehavior,
};
use loom_protocol::results::{
    ArtifactReadResult, AttachmentAbortResult, AttachmentBeginResult, AttachmentBeginState,
    AttachmentChunkResult, AttachmentCommitResult, CommandCompleteResult, CommandListResult,
    CommandRunResult, ExtensionListResult, ExtensionReloadResult, FileSearchCancelResult,
    FileSearchResult, InteractionResolveResult, ModelListResult, ResourceReloadResult,
    SessionCancelResult, SessionCompactResult, SessionContinueResult, SessionDeleteResult,
    SessionDequeueInputResult, SessionForkResult, SessionHistoryResult, SessionIdResult,
    SessionListResult, SessionLoadResult, SessionPromptResult, SessionReadResult,
    SessionSetLabelResult, SessionSetModelResult, SessionSetNameResult,
    SessionSetPermissionModeResult, SessionSetThinkingResult, SessionSubscribeResult,
    SessionSwitchLeafResult, SessionTreeResult, SessionUnsubscribeResult,
};
use loom_protocol::tasks::{
    TaskListParams, TaskListResult, TaskReadOutputParams, TaskReadOutputResult,
    TaskSendInputParams, TaskSendInputResult, TaskStopParams, TaskStopResult,
};
use loom_protocol::triggers::{TriggerListParams, TriggerListResult};
use loom_protocol::ui::{
    ExtensionUiAction, ExtensionUiResolveParams, ExtensionUiResolveResult,
    ExtensionUiResourceMessageParams, ExtensionUiResourceMessageResult,
};
use loom_protocol::ui_descriptors::UiResourceMessage;
use serde_json::Value;
use uuid::Uuid;

use crate::cursor::SessionCursor;
use crate::error::ClientError;

use super::{AppClient, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_CHUNK_BYTES, MAX_ATTACHMENT_CHUNKS};

impl AppClient {
    pub async fn model_list(
        &self,
        session_id: Option<&str>,
    ) -> Result<ModelListResult, ClientError> {
        match session_id {
            Some(session_id) => {
                self.request_typed(
                    methods::MODEL_LIST,
                    Some(&ModelListParams {
                        session_id: Some(session_id.to_string()),
                    }),
                )
                .await
            }
            None => {
                self.request_typed::<ModelListParams, ModelListResult>(methods::MODEL_LIST, None)
                    .await
            }
        }
    }

    pub async fn session_create(
        &self,
        model: Option<String>,
    ) -> Result<SessionIdResult, ClientError> {
        match model {
            Some(model) => {
                self.request_typed(
                    methods::SESSION_CREATE,
                    Some(&SessionCreateParams {
                        model: Some(model),
                        cwd: None,
                        profile: None,
                    }),
                )
                .await
            }
            None => {
                self.request_typed::<SessionCreateParams, SessionIdResult>(
                    methods::SESSION_CREATE,
                    None,
                )
                .await
            }
        }
    }

    /// Create a session scoped to an explicit workspace directory.
    pub async fn session_create_in_cwd(
        &self,
        model: Option<String>,
        cwd: Option<&str>,
    ) -> Result<SessionIdResult, ClientError> {
        self.request_typed(
            methods::SESSION_CREATE,
            Some(&SessionCreateParams {
                model,
                cwd: cwd.map(str::to_string),
                profile: None,
            }),
        )
        .await
    }

    /// Create a session with full parameters (including optional `profile`).
    pub async fn session_create_with_params(
        &self,
        params: SessionCreateParams,
    ) -> Result<SessionIdResult, ClientError> {
        self.request_typed(methods::SESSION_CREATE, Some(&params))
            .await
    }

    pub async fn session_load(&self, session_id: &str) -> Result<SessionLoadResult, ClientError> {
        self.request_typed(
            methods::SESSION_LOAD,
            Some(&SessionLoadParams {
                session_id: session_id.to_string(),
                cwd: None,
            }),
        )
        .await
    }

    /// Load a session with an optional expected workspace directory.
    pub async fn session_load_in_cwd(
        &self,
        session_id: &str,
        cwd: Option<&str>,
    ) -> Result<SessionLoadResult, ClientError> {
        self.request_typed(
            methods::SESSION_LOAD,
            Some(&SessionLoadParams {
                session_id: session_id.to_string(),
                cwd: cwd.map(str::to_string),
            }),
        )
        .await
    }

    pub async fn session_subscribe(
        &self,
        session_id: &str,
        after: Option<&SessionCursor>,
    ) -> Result<SessionSubscribeResult, ClientError> {
        let params = SessionSubscribeParams {
            session_id: session_id.to_string(),
            after_seq: after.map(|cursor| cursor.seq),
            log_epoch: after.map(|cursor| cursor.log_epoch),
        };
        self.request_typed(methods::SESSION_SUBSCRIBE, Some(&params))
            .await
    }

    pub async fn session_unsubscribe(
        &self,
        session_id: &str,
    ) -> Result<SessionUnsubscribeResult, ClientError> {
        self.request_typed(
            methods::SESSION_UNSUBSCRIBE,
            Some(&SessionUnsubscribeParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn session_resume(
        &self,
        cursor: &SessionCursor,
    ) -> Result<SessionSubscribeResult, ClientError> {
        self.request_typed(methods::SESSION_RESUME, Some(&cursor.resume()))
            .await
    }

    pub async fn session_prompt(
        &self,
        session_id: &str,
        content: Vec<PromptContent>,
        streaming_behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, ClientError> {
        self.session_prompt_with_options(session_id, content, streaming_behavior, None, None)
            .await
    }

    /// Sends a prompt with optional idempotency key and optimistic revision check.
    pub async fn session_prompt_with_options(
        &self,
        session_id: &str,
        content: Vec<PromptContent>,
        streaming_behavior: StreamingBehavior,
        client_request_id: Option<String>,
        expected_revision: Option<CommitSeq>,
    ) -> Result<SessionPromptResult, ClientError> {
        let params = SessionPromptParams {
            session_id: session_id.to_string(),
            parent_session_id: None,
            content,
            streaming_behavior,
            client_request_id,
            expected_revision,
        };
        self.request_typed(methods::SESSION_PROMPT, Some(&params))
            .await
    }

    /// Sends a prompt targeting a parent-hosted subsession without opening it
    /// as a standalone session.
    pub async fn session_prompt_with_parent(
        &self,
        session_id: &str,
        parent_session_id: Option<&str>,
        content: Vec<PromptContent>,
        streaming_behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, ClientError> {
        let params = SessionPromptParams {
            session_id: session_id.to_string(),
            parent_session_id: parent_session_id.map(str::to_string),
            content,
            streaming_behavior,
            client_request_id: None,
            expected_revision: None,
        };
        self.request_typed(methods::SESSION_PROMPT, Some(&params))
            .await
    }

    pub async fn session_dequeue_input(
        &self,
        session_id: &str,
        input_id: &str,
    ) -> Result<SessionDequeueInputResult, ClientError> {
        self.request_typed(
            methods::SESSION_DEQUEUE_INPUT,
            Some(&SessionDequeueInputParams {
                session_id: session_id.to_string(),
                input_id: input_id.to_string(),
            }),
        )
        .await
    }

    pub async fn session_read(&self, session_id: &str) -> Result<SessionReadResult, ClientError> {
        self.request_typed(
            methods::SESSION_READ,
            Some(&SessionReadParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn session_continue(
        &self,
        session_id: &str,
        recovery_note: Option<&str>,
    ) -> Result<SessionContinueResult, ClientError> {
        self.request_typed(
            methods::SESSION_CONTINUE,
            Some(&SessionContinueParams {
                session_id: session_id.to_string(),
                recovery_note: recovery_note.map(str::to_string),
                client_request_id: None,
                expected_revision: None,
            }),
        )
        .await
    }

    pub async fn session_cancel(
        &self,
        session_id: &str,
    ) -> Result<SessionCancelResult, ClientError> {
        self.session_cancel_with_parent(session_id, None).await
    }

    /// Cancels an active turn, optionally routing through `parent_session_id`
    /// for a parent-hosted subsession without opening it as a standalone session.
    pub async fn session_cancel_with_parent(
        &self,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> Result<SessionCancelResult, ClientError> {
        self.request_typed(
            methods::SESSION_CANCEL,
            Some(&SessionCancelParams {
                session_id: session_id.to_string(),
                parent_session_id: parent_session_id.map(str::to_string),
            }),
        )
        .await
    }

    pub async fn session_compact(
        &self,
        session_id: &str,
    ) -> Result<SessionCompactResult, ClientError> {
        self.session_compact_with_instructions(session_id, None)
            .await
    }

    pub async fn session_compact_with_instructions(
        &self,
        session_id: &str,
        instructions: Option<String>,
    ) -> Result<SessionCompactResult, ClientError> {
        self.request_typed(
            methods::SESSION_COMPACT,
            Some(&SessionCompactParams {
                session_id: session_id.to_string(),
                instructions,
                client_request_id: None,
                expected_revision: None,
            }),
        )
        .await
    }

    pub async fn session_list(&self) -> Result<SessionListResult, ClientError> {
        self.request_typed::<(), SessionListResult>(methods::SESSION_LIST, None)
            .await
    }

    /// Lists sessions filtered by optional `parent_session_id` or
    /// `include_children`.
    pub async fn session_list_with_params(
        &self,
        params: loom_protocol::params::SessionListParams,
    ) -> Result<SessionListResult, ClientError> {
        self.request_typed(methods::SESSION_LIST, Some(&params))
            .await
    }

    pub async fn session_set_model(
        &self,
        session_id: &str,
        model: &str,
    ) -> Result<SessionSetModelResult, ClientError> {
        self.session_set_model_with_provider(session_id, model, None)
            .await
    }

    /// Switches the active model, optionally pinned to `provider` to
    /// disambiguate identical model ids across providers.
    pub async fn session_set_model_with_provider(
        &self,
        session_id: &str,
        model: &str,
        provider: Option<&str>,
    ) -> Result<SessionSetModelResult, ClientError> {
        self.session_set_model_with_default(session_id, model, provider, false)
            .await
    }

    /// Switches the active model with optional provider pinning and default
    /// persistence request.
    pub async fn session_set_model_with_default(
        &self,
        session_id: &str,
        model: &str,
        provider: Option<&str>,
        save_as_default: bool,
    ) -> Result<SessionSetModelResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_MODEL,
            Some(&SessionSetModelParams {
                session_id: session_id.to_string(),
                model: model.to_string(),
                provider: provider.map(str::to_string),
                save_as_default,
            }),
        )
        .await
    }

    pub async fn session_set_permission_mode(
        &self,
        session_id: &str,
        mode: &str,
    ) -> Result<SessionSetPermissionModeResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_PERMISSION_MODE,
            Some(&SessionSetPermissionModeParams {
                session_id: session_id.to_string(),
                mode: mode.to_string(),
            }),
        )
        .await
    }

    pub async fn session_set_thinking(
        &self,
        session_id: &str,
        level: &str,
    ) -> Result<SessionSetThinkingResult, ClientError> {
        self.session_set_thinking_with_default(session_id, level, false)
            .await
    }

    /// Sets the active thinking level with an optional request to persist it
    /// as the default.
    pub async fn session_set_thinking_with_default(
        &self,
        session_id: &str,
        level: &str,
        save_as_default: bool,
    ) -> Result<SessionSetThinkingResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_THINKING,
            Some(&SessionSetThinkingParams {
                session_id: session_id.to_string(),
                level: level.to_string(),
                save_as_default,
            }),
        )
        .await
    }

    pub async fn session_fork(
        &self,
        session_id: &str,
        from_entry_id: Option<&str>,
    ) -> Result<SessionForkResult, ClientError> {
        self.session_fork_with_profile(session_id, from_entry_id, None)
            .await
    }

    /// Forks a session with an optional host-defined profile name.
    pub async fn session_fork_with_profile(
        &self,
        session_id: &str,
        from_entry_id: Option<&str>,
        profile: Option<&str>,
    ) -> Result<SessionForkResult, ClientError> {
        let params = SessionForkParams {
            session_id: session_id.to_string(),
            from_entry_id: from_entry_id.map(str::to_string),
            profile: profile.map(str::to_string),
            client_request_id: None,
            expected_revision: None,
        };
        self.request_typed(methods::SESSION_FORK, Some(&params))
            .await
    }

    pub async fn session_tree(&self, session_id: &str) -> Result<SessionTreeResult, ClientError> {
        let params = SessionTreeParams {
            session_id: session_id.to_string(),
        };
        self.request_typed(methods::SESSION_TREE, Some(&params))
            .await
    }

    pub async fn session_history(
        &self,
        session_id: &str,
        before_entry_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<SessionHistoryResult, ClientError> {
        let params = SessionHistoryParams {
            session_id: session_id.to_string(),
            before_entry_id: before_entry_id.map(str::to_string),
            limit,
        };
        self.request_typed(methods::SESSION_HISTORY, Some(&params))
            .await
    }

    pub async fn session_switch_leaf(
        &self,
        session_id: &str,
        entry_id: &str,
        summarize: bool,
    ) -> Result<SessionSwitchLeafResult, ClientError> {
        let params = SessionSwitchLeafParams {
            session_id: session_id.to_string(),
            entry_id: entry_id.to_string(),
            summarize,
            client_request_id: None,
            expected_revision: None,
        };
        self.request_typed(methods::SESSION_SWITCH_LEAF, Some(&params))
            .await
    }

    pub async fn session_set_name(
        &self,
        session_id: &str,
        name: &str,
    ) -> Result<SessionSetNameResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_NAME,
            Some(&SessionSetNameParams {
                session_id: session_id.to_string(),
                name: name.to_string(),
                client_request_id: None,
                expected_revision: None,
            }),
        )
        .await
    }

    /// Sets or clears a label on a specific entry in `session_id`.
    pub async fn session_set_label(
        &self,
        session_id: &str,
        entry_id: &str,
        label: Option<&str>,
    ) -> Result<SessionSetLabelResult, ClientError> {
        self.session_set_label_checked(session_id, entry_id, label, None)
            .await
    }

    /// Sets or clears a label on a specific entry with an optional optimistic
    /// concurrency check against `expected_revision`.
    pub async fn session_set_label_checked(
        &self,
        session_id: &str,
        entry_id: &str,
        label: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<SessionSetLabelResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_LABEL,
            Some(&SessionSetLabelParams {
                session_id: session_id.to_string(),
                entry_id: entry_id.to_string(),
                label: label.map(str::to_string),
                expected_revision,
            }),
        )
        .await
    }

    pub async fn session_delete(
        &self,
        session_id: &str,
    ) -> Result<SessionDeleteResult, ClientError> {
        self.request_typed(
            methods::SESSION_DELETE,
            Some(&SessionDeleteParams {
                session_id: session_id.to_string(),
                client_request_id: None,
                expected_revision: None,
            }),
        )
        .await
    }

    /// Resolves a pending interaction using caller-supplied authoritative params.
    pub async fn interaction_resolve_params(
        &self,
        params: InteractionResolveParams,
    ) -> Result<InteractionResolveResult, ClientError> {
        self.request_typed(methods::INTERACTION_RESOLVE, Some(&params))
            .await
    }

    /// Resolves a pending interaction forwarding its authoritative
    /// `session_id`, `invocation_id`, `operation_id`, `attempt`, and
    /// `argument_digest`. Fails closed if any correlation field is missing or
    /// empty.
    pub async fn interaction_resolve_for(
        &self,
        interaction: &PendingInteraction,
        resolution: InteractionResolution,
    ) -> Result<InteractionResolveResult, ClientError> {
        let session_id = interaction
            .session_id
            .clone()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                ClientError::Protocol(format!(
                    "pending interaction '{}' is missing authoritative session_id",
                    interaction.id
                ))
            })?;
        let invocation_id = interaction
            .invocation_id
            .clone()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                ClientError::Protocol(format!(
                    "pending interaction '{}' is missing authoritative invocation_id",
                    interaction.id
                ))
            })?;
        let operation_id = interaction
            .operation_id
            .clone()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                ClientError::Protocol(format!(
                    "pending interaction '{}' is missing authoritative operation_id",
                    interaction.id
                ))
            })?;
        let attempt = interaction.attempt.ok_or_else(|| {
            ClientError::Protocol(format!(
                "pending interaction '{}' is missing authoritative attempt",
                interaction.id
            ))
        })?;
        let argument_digest = interaction
            .argument_digest
            .clone()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                ClientError::Protocol(format!(
                    "pending interaction '{}' is missing authoritative argument_digest",
                    interaction.id
                ))
            })?;
        self.interaction_resolve_params(InteractionResolveParams {
            session_id,
            interaction_id: interaction.id.clone(),
            resolution,
            invocation_id,
            operation_id,
            attempt,
            argument_digest,
        })
        .await
    }

    pub async fn attachment_begin(
        &self,
        params: AttachmentBeginParams,
    ) -> Result<AttachmentBeginResult, ClientError> {
        self.request_typed(methods::ATTACHMENT_BEGIN, Some(&params))
            .await
    }

    pub async fn attachment_chunk(
        &self,
        params: AttachmentChunkParams,
    ) -> Result<AttachmentChunkResult, ClientError> {
        self.request_typed(methods::ATTACHMENT_CHUNK, Some(&params))
            .await
    }

    pub async fn attachment_commit(
        &self,
        upload_id: &str,
    ) -> Result<AttachmentCommitResult, ClientError> {
        self.request_typed(
            methods::ATTACHMENT_COMMIT,
            Some(&AttachmentCommitParams {
                upload_id: upload_id.to_string(),
            }),
        )
        .await
    }

    pub async fn attachment_abort(
        &self,
        upload_id: &str,
    ) -> Result<AttachmentAbortResult, ClientError> {
        self.request_typed(
            methods::ATTACHMENT_ABORT,
            Some(&AttachmentAbortParams {
                upload_id: upload_id.to_string(),
            }),
        )
        .await
    }

    pub async fn artifact_read(
        &self,
        params: ArtifactReadParams,
    ) -> Result<ArtifactReadResult, ClientError> {
        self.request_typed(methods::ARTIFACT_READ, Some(&params))
            .await
    }

    /// Lists indexed named artifacts visible to `params.session_id`.
    pub async fn artifact_list(
        &self,
        params: ArtifactListParams,
    ) -> Result<ArtifactListResult, ClientError> {
        self.request_typed(methods::ARTIFACT_LIST, Some(&params))
            .await
    }

    /// Lists live and retained detached background tasks for `session_id`.
    pub async fn task_list(&self, session_id: &str) -> Result<TaskListResult, ClientError> {
        self.request_typed(
            methods::TASK_LIST,
            Some(&TaskListParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    /// Reads incremental output for one detached background task.
    pub async fn task_read_output(
        &self,
        params: TaskReadOutputParams,
    ) -> Result<TaskReadOutputResult, ClientError> {
        self.request_typed(methods::TASK_READ_OUTPUT, Some(&params))
            .await
    }

    /// Requests cancellation/termination of one detached background task.
    pub async fn task_stop(&self, params: TaskStopParams) -> Result<TaskStopResult, ClientError> {
        self.request_typed(methods::TASK_STOP, Some(&params)).await
    }

    /// Sends input bytes to an interactive running background task.
    pub async fn task_send_input(
        &self,
        params: TaskSendInputParams,
    ) -> Result<TaskSendInputResult, ClientError> {
        self.request_typed(methods::TASK_SEND_INPUT, Some(&params))
            .await
    }

    /// Lists shared collaboration boards visible to `session_id`.
    pub async fn board_list(&self, session_id: &str) -> Result<BoardListResult, ClientError> {
        self.request_typed(
            methods::BOARD_LIST,
            Some(&BoardListParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    /// Reads posts, unread cursor metadata, and mention adjacency for a board.
    pub async fn board_read(
        &self,
        params: BoardReadParams,
    ) -> Result<BoardReadResult, ClientError> {
        self.request_typed(methods::BOARD_READ, Some(&params)).await
    }

    /// Appends a new post to a shared collaboration board.
    pub async fn board_post(
        &self,
        params: BoardPostParams,
    ) -> Result<BoardPostResult, ClientError> {
        self.request_typed(methods::BOARD_POST, Some(&params)).await
    }

    /// Persists a member's read cursor for a shared collaboration board.
    pub async fn board_mark_read(
        &self,
        params: BoardMarkReadParams,
    ) -> Result<BoardMarkReadResult, ClientError> {
        self.request_typed(methods::BOARD_MARK_READ, Some(&params))
            .await
    }

    pub async fn command_list(&self, session_id: &str) -> Result<CommandListResult, ClientError> {
        self.request_typed(
            methods::COMMAND_LIST,
            Some(&CommandListParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn command_run(
        &self,
        session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, ClientError> {
        self.request_typed(
            methods::COMMAND_RUN,
            Some(&CommandRunParams {
                session_id: session_id.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
                client_request_id: None,
            }),
        )
        .await
    }

    pub async fn command_complete(
        &self,
        session_id: &str,
        command: &str,
        prefix: &str,
        limit: Option<usize>,
    ) -> Result<CommandCompleteResult, ClientError> {
        self.request_typed(
            methods::COMMAND_COMPLETE,
            Some(&CommandCompleteParams {
                session_id: session_id.to_string(),
                command: command.to_string(),
                prefix: prefix.to_string(),
                limit,
            }),
        )
        .await
    }

    pub async fn extension_list(
        &self,
        session_id: &str,
    ) -> Result<ExtensionListResult, ClientError> {
        self.request_typed(
            methods::EXTENSION_LIST,
            Some(&ExtensionListParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn extension_reload(
        &self,
        session_id: &str,
    ) -> Result<ExtensionReloadResult, ClientError> {
        self.request_typed(
            methods::EXTENSION_RELOAD,
            Some(&ExtensionReloadParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn reload_resources(
        &self,
        session_id: &str,
    ) -> Result<ResourceReloadResult, ClientError> {
        self.request_typed(
            methods::RESOURCE_RELOAD,
            Some(&ResourceReloadParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    /// Resolves a pending server-initiated extension UI request. Returns
    /// `resolved: false` for unknown, already-resolved, or wrong-session ids.
    pub async fn extension_ui_resolve(
        &self,
        session_id: &str,
        request_id: &str,
        action: ExtensionUiAction,
        values: BTreeMap<String, Value>,
    ) -> Result<ExtensionUiResolveResult, ClientError> {
        self.extension_ui_resolve_with_action_id(session_id, request_id, action, None, values)
            .await
    }

    /// Resolves a pending server-initiated extension UI request with an
    /// optional explicit `action_id` matching one of the document's `actions`.
    pub async fn extension_ui_resolve_with_action_id(
        &self,
        session_id: &str,
        request_id: &str,
        action: ExtensionUiAction,
        action_id: Option<String>,
        values: BTreeMap<String, Value>,
    ) -> Result<ExtensionUiResolveResult, ClientError> {
        let params = ExtensionUiResolveParams {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
            action,
            action_id,
            values,
        };
        self.request_typed(methods::EXTENSION_UI_RESOLVE, Some(&params))
            .await
    }

    /// Sends a validated `ui://` resource message to the owning extension.
    pub async fn extension_ui_resource_message(
        &self,
        session_id: &str,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<ExtensionUiResourceMessageResult, ClientError> {
        let params = ExtensionUiResourceMessageParams {
            session_id: session_id.to_string(),
            uri: uri.to_string(),
            message,
        };
        self.request_typed(methods::EXTENSION_UI_RESOURCE_MESSAGE, Some(&params))
            .await
    }

    /// Searches workspace file paths for `query` under `search_id`. The server
    /// returns ranked workspace-relative matches bounded by `limit` (default
    /// 50, maximum 200).
    pub async fn files_search(
        &self,
        search_id: &str,
        query: &str,
        limit: Option<u32>,
    ) -> Result<FileSearchResult, ClientError> {
        let params = FileSearchParams {
            search_id: search_id.to_string(),
            query: query.to_string(),
            limit,
        };
        self.request_typed(methods::FILES_SEARCH, Some(&params))
            .await
    }

    /// Lists host-supplied trigger/mention completion groups for `session_id`.
    pub async fn trigger_list(
        &self,
        params: TriggerListParams,
    ) -> Result<TriggerListResult, ClientError> {
        self.request_typed(methods::TRIGGER_LIST, Some(&params))
            .await
    }

    /// Cancels an in-flight `files/search`; returns `cancelled: false` when
    /// the id is unknown or already finished.
    pub async fn files_search_cancel(
        &self,
        search_id: &str,
    ) -> Result<FileSearchCancelResult, ClientError> {
        self.request_typed(
            methods::FILES_SEARCH_CANCEL,
            Some(&FileSearchCancelParams {
                search_id: search_id.to_string(),
            }),
        )
        .await
    }

    /// Uploads an attachment through `attachment/begin`, `attachment/chunk`,
    /// and `attachment/commit`. On a mid-upload error it sends a best-effort
    /// `attachment/abort` before returning the original error.
    pub async fn upload_attachment(
        &self,
        session_id: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<AttachmentCommitResult, ClientError> {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(ClientError::Protocol(format!(
                "attachment exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes"
            )));
        }
        let total_chunks = bytes.len().div_ceil(MAX_ATTACHMENT_CHUNK_BYTES).max(1);
        if total_chunks > MAX_ATTACHMENT_CHUNKS {
            return Err(ClientError::Protocol(format!(
                "attachment requires {total_chunks} chunks; maximum is {MAX_ATTACHMENT_CHUNKS}"
            )));
        }
        let begin = self
            .attachment_begin(AttachmentBeginParams {
                upload_id: Uuid::new_v4().simple().to_string(),
                session_id: session_id.to_string(),
                name: name.to_string(),
                mime: mime.to_string(),
                total_bytes: bytes.len(),
                total_chunks,
                sha256: sha256_hex(bytes),
            })
            .await?;
        let upload_id = begin.upload_id;
        if begin.state == AttachmentBeginState::Committed {
            return match begin.attachment_ref {
                Some(attachment_ref) => Ok(AttachmentCommitResult { attachment_ref }),
                None => Err(ClientError::Protocol(
                    "server returned committed upload without attachment ref".to_string(),
                )),
            };
        }
        let first_chunk = begin.next_chunk_index.unwrap_or(0);
        let upload = async {
            for chunk_index in first_chunk..total_chunks {
                let start = (chunk_index * MAX_ATTACHMENT_CHUNK_BYTES).min(bytes.len());
                let end = (start.saturating_add(MAX_ATTACHMENT_CHUNK_BYTES)).min(bytes.len());
                let data_base64 = STANDARD.encode(&bytes[start..end]);
                self.attachment_chunk(AttachmentChunkParams {
                    upload_id: upload_id.clone(),
                    chunk_index,
                    data_base64,
                })
                .await?;
            }
            self.attachment_commit(&upload_id).await
        }
        .await;
        match upload {
            Ok(result) => Ok(result),
            Err(error) => {
                let _ = self.attachment_abort(&upload_id).await;
                Err(error)
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
