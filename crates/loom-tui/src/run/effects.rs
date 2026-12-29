//! Effect execution against an [`AppClient`] and MIME inference for attachments.

use std::path::{Path, PathBuf};

use loom_app_client::{AppClient, ClientError, MAX_ATTACHMENT_BYTES, methods};

use crate::app::{
    ARTIFACT_PREVIEW_BYTES, Effect, OpenedSession, RpcOutcome, SUBAGENT_HISTORY_LIMIT,
    SessionTarget,
};

/// Open a session for [`SessionTarget`].
///
/// New sessions are created with `session/create` and then subscribed with
/// `session/subscribe`; resumed sessions are subscribed directly. Both paths
/// read the initial snapshot from the subscribe response. Optional
/// `command/list` and `model/list` calls run only when the server advertised
/// them, and capability-disabled or failed listings degrade to empty lists
pub(crate) async fn open_session(
    client: &AppClient,
    target: &SessionTarget,
) -> Result<OpenedSession, ClientError> {
    let read_only = matches!(target, SessionTarget::ReadOnly(_));
    let subscribed = match target {
        SessionTarget::New { model } => {
            let created = client.session_create(model.clone()).await?;
            client.session_subscribe(&created.session_id, None).await?
        }
        SessionTarget::NewWithProfile { model, profile } => {
            let created = client
                .session_create_with_params(loom_app_client::SessionCreateParams {
                    model: model.clone(),
                    cwd: None,
                    profile: Some(profile.clone()),
                })
                .await?;
            client.session_subscribe(&created.session_id, None).await?
        }
        SessionTarget::Resume(session_id) => client.session_subscribe(session_id, None).await?,
        SessionTarget::ReadOnly(session_id) => {
            let read = client.session_read(session_id).await?;
            loom_app_client::SessionSubscribeResult {
                snapshot: read.snapshot,
                replayed: false,
            }
        }
    };
    let snapshot = subscribed.snapshot;
    let session_id = snapshot.session_id.clone();
    let capabilities = client.server_capabilities().unwrap_or_default();
    let (commands, command_diagnostics) =
        if !read_only && capabilities.supports_method(methods::COMMAND_LIST) {
            client
                .command_list(&session_id)
                .await
                .map(|result| (result.commands, result.diagnostics))
                .unwrap_or_default()
        } else {
            (Vec::new(), Vec::new())
        };
    let models = if !read_only && capabilities.supports_method(methods::MODEL_LIST) {
        client
            .model_list(Some(&session_id))
            .await
            .map(|result| result.models)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(OpenedSession {
        session_id,
        snapshot: Box::new(snapshot),
        commands,
        command_diagnostics,
        models,
        capabilities,
    })
}

/// Execute one app-server effect and return its typed outcome.
///
/// Calls [`execute_effect_with_workspace`] with no workspace root so relative
/// attachment paths fall back to the process working directory.
#[cfg(test)]
pub(crate) async fn execute_effect(
    effect: Effect,
    client: &AppClient,
    session_id: &str,
) -> RpcOutcome {
    execute_effect_with_workspace(effect, client, session_id, None).await
}

/// Execute one app-server effect with an optional session workspace root used
/// to resolve relative [`Effect::AttachFile`] paths.
///
/// `session_id` is the session current when the effect was queued. Requests
/// targeting an explicit session id (`Rename`, `DeleteSession`, `OpenSession`)
/// use that id instead. Shell and terminal lifecycle effects (`OpenSessionInNewTab`,
/// `CloseTab`, `SetTerminalMode`, `CopySelection`, `OpenExternalEditor`,
/// `Suspend`, `Quit`) are owned by the runner and are reported as an error if
/// passed here.
pub(crate) async fn execute_effect_with_workspace(
    effect: Effect,
    client: &AppClient,
    session_id: &str,
    workspace: Option<&Path>,
) -> RpcOutcome {
    match effect {
        Effect::OpenSession { target } => RpcOutcome::Opened(open_session(client, &target).await),
        Effect::ReloadTranscript => RpcOutcome::Reloaded(client.session_load(session_id).await),
        Effect::ResyncTranscript => RpcOutcome::Resynced {
            session_id: session_id.to_string(),
            result: client.session_load(session_id).await,
        },
        Effect::RefreshSnapshot => RpcOutcome::Refreshed(client.session_load(session_id).await),
        Effect::RefreshCommands => RpcOutcome::Commands {
            session_id: session_id.to_string(),
            result: client.command_list(session_id).await,
        },
        Effect::LoadHistory { before_entry_id } => RpcOutcome::History {
            session_id: session_id.to_string(),
            result: client
                .session_history(session_id, before_entry_id.as_deref(), None)
                .await,
            before_entry_id,
        },
        Effect::LoadSubagentHistory {
            session_id: target,
            load_id,
        } => RpcOutcome::ChildSessionHistory {
            session_id: target.clone(),
            load_id,
            result: client
                .session_history(&target, None, Some(SUBAGENT_HISTORY_LIMIT))
                .await,
        },
        Effect::Prompt {
            prompt_id,
            content,
            behavior,
        } => RpcOutcome::Prompt {
            prompt_id,
            result: client.session_prompt(session_id, content, behavior).await,
        },
        Effect::PromptTarget {
            prompt_id,
            session_id: target,
            content,
            behavior,
        } => {
            let parent = (target != session_id).then_some(session_id);
            RpcOutcome::Prompt {
                prompt_id,
                result: client
                    .session_prompt_with_parent(&target, parent, content, behavior)
                    .await,
            }
        }
        Effect::DequeueInput {
            session_id: target,
            input_id,
        } => RpcOutcome::InputDequeued {
            session_id: target.clone(),
            input_id: input_id.clone(),
            result: client.session_dequeue_input(&target, &input_id).await,
        },
        Effect::Cancel => RpcOutcome::Mutation {
            label: "cancel",
            result: client.session_cancel(session_id).await.map(|_| ()),
        },
        Effect::CancelSession(target) => {
            let parent = (target != session_id).then_some(session_id);
            RpcOutcome::Mutation {
                label: "cancel subsession",
                result: client
                    .session_cancel_with_parent(&target, parent)
                    .await
                    .map(|_| ()),
            }
        }
        Effect::Compact { instructions } => RpcOutcome::Mutation {
            label: "compact",
            result: client
                .session_compact_with_instructions(session_id, instructions)
                .await
                .map(|_| ()),
        },
        Effect::SetModel { model, provider } => RpcOutcome::Mutation {
            label: "set model",
            result: client
                .session_set_model_with_provider(session_id, &model, provider.as_deref())
                .await
                .map(|_| ()),
        },
        Effect::SetThinking(level) => RpcOutcome::Mutation {
            label: "set thinking",
            result: client
                .session_set_thinking(session_id, &level)
                .await
                .map(|_| ()),
        },
        Effect::SetPermissionMode(mode) => RpcOutcome::Mutation {
            label: "set permission mode",
            result: client
                .session_set_permission_mode(session_id, &mode)
                .await
                .map(|_| ()),
        },
        Effect::Rename {
            session_id: target,
            name,
        } => RpcOutcome::Mutation {
            label: "rename",
            result: client.session_set_name(&target, &name).await.map(|_| ()),
        },
        Effect::Fork(from) => {
            RpcOutcome::Fork(client.session_fork(session_id, from.as_deref()).await)
        }
        Effect::ForkWithProfile {
            from_entry_id,
            profile,
        } => RpcOutcome::Fork(
            client
                .session_fork_with_profile(session_id, from_entry_id.as_deref(), profile.as_deref())
                .await,
        ),
        Effect::LoadTree => RpcOutcome::Tree {
            session_id: session_id.to_string(),
            result: client.session_tree(session_id).await,
        },
        Effect::SwitchLeaf {
            entry_id,
            summarize,
        } => RpcOutcome::SwitchLeaf {
            session_id: session_id.to_string(),
            result: client
                .session_switch_leaf(session_id, &entry_id, summarize)
                .await,
        },
        Effect::DeleteSession(target) => RpcOutcome::Deleted {
            session_id: target.clone(),
            result: client.session_delete(&target).await,
        },
        Effect::LoadSessions => RpcOutcome::Sessions(client.session_list().await),
        Effect::LoadSubsessions { parent_session_id } => RpcOutcome::Subsessions {
            result: client
                .session_list_with_params(loom_app_client::SessionListParams {
                    parent_session_id: Some(parent_session_id.clone()),
                    include_children: Some(true),
                })
                .await,
            parent_session_id,
        },
        Effect::LoadTriggers {
            session_id: target,
            query,
        } => RpcOutcome::Triggers {
            session_id: target.clone(),
            result: client
                .trigger_list(loom_app_client::TriggerListParams {
                    session_id: target,
                    prefix: Some("@".to_string()),
                    query: query.clone(),
                })
                .await,
            query,
        },
        Effect::CompleteCommand {
            session_id: target,
            command,
            prefix,
        } => RpcOutcome::CommandCompletions {
            session_id: target.clone(),
            command: command.clone(),
            prefix: prefix.clone(),
            result: client
                .command_complete(&target, &command, &prefix, None)
                .await,
        },
        Effect::LoadBoards => RpcOutcome::BoardList(client.board_list(session_id).await),
        Effect::LoadBoardRead(params) => RpcOutcome::BoardRead(client.board_read(params).await),
        Effect::BoardPost {
            board_id,
            sender,
            body,
            reply_to,
        } => RpcOutcome::BoardPosted(
            client
                .board_post(loom_app_client::BoardPostParams {
                    session_id: session_id.to_string(),
                    board_id,
                    sender,
                    body,
                    reply_to,
                })
                .await,
        ),
        Effect::BoardMarkRead {
            board_id,
            member_id,
            last_read_seq,
        } => RpcOutcome::BoardMarkedRead {
            board_id: board_id.clone(),
            result: client
                .board_mark_read(loom_app_client::BoardMarkReadParams {
                    session_id: session_id.to_string(),
                    board_id,
                    member_id,
                    last_read_seq,
                })
                .await,
        },
        Effect::LoadArtifacts { scope_id } => RpcOutcome::ArtifactList(
            client
                .artifact_list(loom_app_client::ArtifactListParams {
                    session_id: session_id.to_string(),
                    scope_id,
                    kind: None,
                })
                .await,
        ),
        Effect::LoadArtifactPreview {
            entry,
            artifact_ref,
            offset,
            append: _,
        } => {
            let artifact_id = entry.artifact_id.clone();
            let resolved_ref = artifact_ref
                .map(|boxed| *boxed)
                .unwrap_or_else(|| entry.artifact_ref());
            let result = client
                .artifact_read(loom_app_client::ArtifactReadParams {
                    artifact_ref: resolved_ref,
                    offset: usize::try_from(offset).unwrap_or(usize::MAX),
                    limit: ARTIFACT_PREVIEW_BYTES,
                })
                .await;
            RpcOutcome::ArtifactPreview {
                artifact_id,
                result,
            }
        }
        Effect::LoadModels => RpcOutcome::Models(client.model_list(Some(session_id)).await),
        Effect::ResolveInteraction {
            interaction_id,
            session_id: target_session_id,
            invocation_id,
            operation_id,
            attempt,
            argument_digest,
            resolution,
        } => {
            let effective_session = target_session_id.unwrap_or_else(|| session_id.to_string());
            RpcOutcome::Resolved {
                interaction_id: interaction_id.clone(),
                result: client
                    .interaction_resolve_params(loom_app_client::InteractionResolveParams {
                        session_id: effective_session,
                        interaction_id,
                        resolution,
                        invocation_id,
                        operation_id,
                        attempt,
                        argument_digest,
                    })
                    .await,
            }
        }
        Effect::ExtensionUiResolve {
            session_id: target,
            request_id,
            action,
            action_id,
            values,
        } => {
            let result = client
                .extension_ui_resolve_with_action_id(
                    &target,
                    &request_id,
                    action,
                    action_id,
                    values,
                )
                .await;
            RpcOutcome::ExtensionUiResolved {
                session_id: target,
                request_id,
                result,
            }
        }
        Effect::RunCommand { name, arguments } => RpcOutcome::CommandRun {
            session_id: session_id.to_string(),
            name: name.clone(),
            result: client.command_run(session_id, &name, &arguments).await,
        },
        Effect::ListExtensions => RpcOutcome::Extensions(client.extension_list(session_id).await),
        Effect::ReloadExtensions => {
            RpcOutcome::ExtensionsReloaded(client.extension_reload(session_id).await)
        }
        Effect::ReloadResources => RpcOutcome::ResourcesReloaded {
            session_id: session_id.to_string(),
            result: client.reload_resources(session_id).await,
        },
        Effect::ContinueSession { recovery_note } => RpcOutcome::Continued {
            session_id: session_id.to_string(),
            result: client
                .session_continue(session_id, recovery_note.as_deref())
                .await,
        },
        Effect::ContinueTarget {
            session_id: target,
            recovery_note,
        } => RpcOutcome::Continued {
            session_id: target.clone(),
            result: client
                .session_continue(&target, recovery_note.as_deref())
                .await,
        },
        Effect::TaskList { session_id: target } => RpcOutcome::TaskList {
            session_id: target.clone(),
            result: client.task_list(&target).await,
        },
        Effect::TaskReadOutput {
            session_id: target,
            task_id,
            offset,
        } => RpcOutcome::TaskOutput {
            session_id: target.clone(),
            task_id: task_id.clone(),
            result: client
                .task_read_output(loom_app_client::TaskReadOutputParams {
                    session_id: target,
                    task_id,
                    offset,
                    max_bytes: None,
                })
                .await,
        },
        Effect::TaskStop {
            session_id: target,
            task_id,
            reason,
        } => RpcOutcome::TaskStopped {
            session_id: target.clone(),
            task_id: task_id.clone(),
            result: client
                .task_stop(loom_app_client::TaskStopParams {
                    session_id: target,
                    task_id,
                    reason,
                })
                .await,
        },
        Effect::TaskSendInput {
            session_id: target,
            task_id,
            input,
        } => RpcOutcome::TaskInputSent {
            session_id: target.clone(),
            task_id: task_id.clone(),
            result: client
                .task_send_input(loom_app_client::TaskSendInputParams {
                    session_id: target,
                    task_id,
                    input,
                })
                .await,
        },
        Effect::AttachFile { path } => attach_file(client, session_id, path, workspace).await,
        Effect::FileSearch { search_id, query } => {
            let result = client.files_search(&search_id, &query, None).await;
            RpcOutcome::FileSearch {
                search_id,
                query,
                result,
            }
        }
        Effect::FileSearchCancel { search_id } => {
            let result = client.files_search_cancel(&search_id).await;
            RpcOutcome::FileSearchCancelled { search_id, result }
        }
        Effect::OpenSessionInNewTab { .. }
        | Effect::CloseTab { .. }
        | Effect::JumpPendingApproval(_)
        | Effect::ToggleSidePanel(_)
        | Effect::OpenSidePanel(_)
        | Effect::DismissSubsession(_)
        | Effect::SetTerminalMode(_)
        | Effect::SetTranscriptPager(_)
        | Effect::CopySelection(_)
        | Effect::PasteClipboardImage
        | Effect::OpenExternalEditor
        | Effect::Suspend
        | Effect::Quit => RpcOutcome::Error {
            context: "effect",
            error: ClientError::Protocol(
                "lifecycle effect must be handled by the runner".to_string(),
            ),
        },
    }
}

/// Report an effect that failed before reaching the wire, such as one
/// attempted while its connection is disconnected or resubscribing.
///
/// The outcome mirrors [`execute_effect`] so pending-switch counters and
/// per-effect handlers observe the same variant they would after a real call.
pub(crate) fn failure_outcome(effect: Effect, session_id: &str, error: ClientError) -> RpcOutcome {
    match effect {
        Effect::OpenSession { .. } => RpcOutcome::Opened(Err(error)),
        Effect::ReloadTranscript => RpcOutcome::Reloaded(Err(error)),
        Effect::ResyncTranscript => RpcOutcome::Resynced {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        Effect::RefreshSnapshot => RpcOutcome::Refreshed(Err(error)),
        Effect::RefreshCommands => RpcOutcome::Commands {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        Effect::LoadHistory { before_entry_id } => RpcOutcome::History {
            session_id: session_id.to_string(),
            before_entry_id,
            result: Err(error),
        },
        Effect::LoadSubagentHistory {
            session_id,
            load_id,
        } => RpcOutcome::ChildSessionHistory {
            session_id,
            load_id,
            result: Err(error),
        },
        Effect::Prompt { prompt_id, .. } | Effect::PromptTarget { prompt_id, .. } => {
            RpcOutcome::Prompt {
                prompt_id,
                result: Err(error),
            }
        }
        Effect::DequeueInput {
            session_id: target,
            input_id,
        } => RpcOutcome::InputDequeued {
            session_id: target,
            input_id,
            result: Err(error),
        },
        Effect::Cancel => RpcOutcome::Mutation {
            label: "cancel",
            result: Err(error),
        },
        Effect::CancelSession(_) => RpcOutcome::Mutation {
            label: "cancel subsession",
            result: Err(error),
        },
        Effect::Compact { .. } => RpcOutcome::Mutation {
            label: "compact",
            result: Err(error),
        },
        Effect::SetModel { .. } => RpcOutcome::Mutation {
            label: "set model",
            result: Err(error),
        },
        Effect::SetThinking(_) => RpcOutcome::Mutation {
            label: "set thinking",
            result: Err(error),
        },
        Effect::SetPermissionMode(_) => RpcOutcome::Mutation {
            label: "set permission mode",
            result: Err(error),
        },
        Effect::Rename { .. } => RpcOutcome::Mutation {
            label: "rename",
            result: Err(error),
        },
        Effect::Fork(_) | Effect::ForkWithProfile { .. } => RpcOutcome::Fork(Err(error)),
        Effect::LoadTree => RpcOutcome::Tree {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        Effect::SwitchLeaf { .. } => RpcOutcome::SwitchLeaf {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        Effect::DeleteSession(session_id) => RpcOutcome::Deleted {
            session_id,
            result: Err(error),
        },
        Effect::LoadSessions => RpcOutcome::Sessions(Err(error)),
        Effect::LoadSubsessions { parent_session_id } => RpcOutcome::Subsessions {
            parent_session_id,
            result: Err(error),
        },
        Effect::LoadTriggers { session_id, query } => RpcOutcome::Triggers {
            session_id,
            query,
            result: Err(error),
        },
        Effect::CompleteCommand {
            session_id,
            command,
            prefix,
        } => RpcOutcome::CommandCompletions {
            session_id,
            command,
            prefix,
            result: Err(error),
        },
        Effect::LoadBoards => RpcOutcome::BoardList(Err(error)),
        Effect::LoadBoardRead(_) => RpcOutcome::BoardRead(Err(error)),
        Effect::BoardPost { .. } => RpcOutcome::BoardPosted(Err(error)),
        Effect::BoardMarkRead { board_id, .. } => RpcOutcome::BoardMarkedRead {
            board_id,
            result: Err(error),
        },
        Effect::LoadArtifacts { .. } => RpcOutcome::ArtifactList(Err(error)),
        Effect::LoadArtifactPreview { entry, .. } => RpcOutcome::ArtifactPreview {
            artifact_id: entry.artifact_id,
            result: Err(error),
        },
        Effect::LoadModels => RpcOutcome::Models(Err(error)),
        Effect::ResolveInteraction { interaction_id, .. } => RpcOutcome::Resolved {
            interaction_id,
            result: Err(error),
        },
        Effect::ExtensionUiResolve {
            session_id,
            request_id,
            ..
        } => RpcOutcome::ExtensionUiResolved {
            session_id,
            request_id,
            result: Err(error),
        },
        Effect::RunCommand { name, .. } => RpcOutcome::CommandRun {
            session_id: session_id.to_string(),
            name,
            result: Err(error),
        },
        Effect::ListExtensions => RpcOutcome::Extensions(Err(error)),
        Effect::ReloadExtensions => RpcOutcome::ExtensionsReloaded(Err(error)),
        Effect::ReloadResources => RpcOutcome::ResourcesReloaded {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        Effect::ContinueSession { .. } => RpcOutcome::Continued {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        Effect::ContinueTarget { session_id, .. } => RpcOutcome::Continued {
            session_id,
            result: Err(error),
        },
        Effect::TaskList { session_id } => RpcOutcome::TaskList {
            session_id,
            result: Err(error),
        },
        Effect::TaskReadOutput {
            session_id,
            task_id,
            ..
        } => RpcOutcome::TaskOutput {
            session_id,
            task_id,
            result: Err(error),
        },
        Effect::TaskStop {
            session_id,
            task_id,
            ..
        } => RpcOutcome::TaskStopped {
            session_id,
            task_id,
            result: Err(error),
        },
        Effect::TaskSendInput {
            session_id,
            task_id,
            ..
        } => RpcOutcome::TaskInputSent {
            session_id,
            task_id,
            result: Err(error),
        },
        Effect::AttachFile { path } => RpcOutcome::Attachment {
            name: attachment_name(&path),
            result: Err(error),
        },
        Effect::FileSearch { search_id, query } => RpcOutcome::FileSearch {
            search_id,
            query,
            result: Err(error),
        },
        Effect::FileSearchCancel { search_id } => RpcOutcome::FileSearchCancelled {
            search_id,
            result: Err(error),
        },
        Effect::OpenSessionInNewTab { .. }
        | Effect::CloseTab { .. }
        | Effect::JumpPendingApproval(_)
        | Effect::ToggleSidePanel(_)
        | Effect::OpenSidePanel(_)
        | Effect::DismissSubsession(_)
        | Effect::SetTerminalMode(_)
        | Effect::SetTranscriptPager(_)
        | Effect::CopySelection(_)
        | Effect::PasteClipboardImage
        | Effect::OpenExternalEditor
        | Effect::Suspend
        | Effect::Quit => RpcOutcome::Error {
            context: "effect",
            error,
        },
    }
}

/// Resolve an attachment path against `workspace` when `path` is relative.
pub fn resolve_attachment_path(path: &Path, workspace: Option<&Path>) -> PathBuf {
    if path.is_relative()
        && let Some(workspace) = workspace
        && !workspace.as_os_str().is_empty()
    {
        return workspace.join(path);
    }
    path.to_path_buf()
}

async fn open_attachment_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    opts.open(path).await
}

async fn attach_file(
    client: &AppClient,
    session_id: &str,
    path: PathBuf,
    workspace: Option<&Path>,
) -> RpcOutcome {
    use tokio::io::AsyncReadExt as _;

    let resolved = resolve_attachment_path(&path, workspace);
    let name = attachment_name(&resolved);
    let mime = mime_for_path(&resolved);
    // Open first (non-blocking on Unix so a FIFO/device never hangs open) and
    // inspect metadata on the opened handle to eliminate metadata-to-open TOCTOU.
    let file = match open_attachment_file(&resolved).await {
        Ok(file) => file,
        Err(error) => {
            return RpcOutcome::Attachment {
                name,
                result: Err(ClientError::Transport(format!(
                    "read {}: {error}",
                    resolved.display()
                ))),
            };
        }
    };
    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(error) => {
            return RpcOutcome::Attachment {
                name,
                result: Err(ClientError::Transport(format!(
                    "read {}: {error}",
                    resolved.display()
                ))),
            };
        }
    };
    if !metadata.is_file() {
        return RpcOutcome::Attachment {
            name,
            result: Err(ClientError::Transport(format!(
                "read {}: not a regular file",
                resolved.display()
            ))),
        };
    }
    if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
        return RpcOutcome::Attachment {
            name,
            result: Err(ClientError::Transport(format!(
                "attachment {} exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes ({} bytes)",
                resolved.display(),
                metadata.len()
            ))),
        };
    }
    let mut bytes = Vec::new();
    let max_read = (MAX_ATTACHMENT_BYTES as u64).saturating_add(1);
    if let Err(error) = file.take(max_read).read_to_end(&mut bytes).await {
        return RpcOutcome::Attachment {
            name,
            result: Err(ClientError::Transport(format!(
                "read {}: {error}",
                resolved.display()
            ))),
        };
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return RpcOutcome::Attachment {
            name,
            result: Err(ClientError::Transport(format!(
                "attachment {} exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes",
                resolved.display()
            ))),
        };
    }
    let result = client
        .upload_attachment(session_id, &name, mime, &bytes)
        .await;
    RpcOutcome::Attachment { name, result }
}

fn attachment_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "attachment".to_string())
}

/// Infer a media type from a file path's extension.
///
/// Unknown or missing extensions map to `application/octet-stream`. Matching
/// is case-insensitive.
pub fn mime_for_path(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        Some("opus") => "audio/opus",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{ClientConfig, PromptContent, StreamingBehavior, connect_stream};
    use loom_protocol::{read_frame, write_frame};
    use serde_json::{Value, json};
    use tokio::io::BufReader;

    #[tokio::test]
    async fn prompt_target_and_cancel_session_send_parent_session_id() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server_io);
            let mut reader = BufReader::new(read);
            while let Ok(Some(frame)) = read_frame(&mut reader, 1024 * 1024).await {
                let req: Value = serde_json::from_slice(&frame).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap().to_string();
                let params = req.get("params").cloned().unwrap_or(Value::Null);
                let result = match method.as_str() {
                    methods::INITIALIZE => json!({
                        "server_info": {"name": "mock", "version": "0.1.0"},
                        "protocol_version": 1,
                        "capabilities": {"methods": [methods::SESSION_PROMPT, methods::SESSION_CANCEL]}
                    }),
                    methods::SESSION_PROMPT => {
                        let _ = seen_tx.send((method, params));
                        json!({"turn_id": null, "queued": true})
                    }
                    methods::SESSION_CANCEL => {
                        let _ = seen_tx.send((method, params));
                        json!({"status": "cancelling"})
                    }
                    _ => json!({}),
                };
                let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
                write_frame(&mut write, &serde_json::to_string(&resp).unwrap())
                    .await
                    .unwrap();
            }
        });

        let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
            .await
            .unwrap();
        let prompt_outcome = execute_effect(
            Effect::PromptTarget {
                prompt_id: 9,
                session_id: "child-1".to_string(),
                content: vec![PromptContent::Text {
                    text: "ping".to_string(),
                }],
                behavior: StreamingBehavior::Steer,
            },
            &client,
            "parent-1",
        )
        .await;
        assert!(matches!(
            prompt_outcome,
            crate::app::RpcOutcome::Prompt {
                prompt_id: 9,
                result: Ok(_),
            }
        ));

        let cancel_outcome = execute_effect(
            Effect::CancelSession("child-1".to_string()),
            &client,
            "parent-1",
        )
        .await;
        assert!(matches!(
            cancel_outcome,
            crate::app::RpcOutcome::Mutation { result: Ok(()), .. }
        ));

        let (prompt_method, prompt_params) = seen_rx.recv().await.unwrap();
        assert_eq!(prompt_method, methods::SESSION_PROMPT);
        assert_eq!(prompt_params["session_id"], "child-1");
        assert_eq!(prompt_params["parent_session_id"], "parent-1");

        let (cancel_method, cancel_params) = seen_rx.recv().await.unwrap();
        assert_eq!(cancel_method, methods::SESSION_CANCEL);
        assert_eq!(cancel_params["session_id"], "child-1");
        assert_eq!(cancel_params["parent_session_id"], "parent-1");

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn open_session_read_only_only_calls_session_read() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server_io);
            let mut reader = BufReader::new(read);
            while let Ok(Some(frame)) = read_frame(&mut reader, 1024 * 1024).await {
                let req: Value = serde_json::from_slice(&frame).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap().to_string();
                let _ = seen_tx.send(method.clone());
                let result = match method.as_str() {
                    methods::INITIALIZE => json!({
                        "server_info": {"name": "mock", "version": "0.1.0"},
                        "protocol_version": 1,
                        "capabilities": {
                            "methods": [
                                methods::SESSION_READ,
                                methods::COMMAND_LIST,
                                methods::MODEL_LIST
                            ]
                        }
                    }),
                    methods::SESSION_READ => json!({
                        "snapshot": {
                            "session_id": "cold-1",
                            "log_epoch": 0,
                            "seq": 0,
                            "status": "idle",
                            "info": {},
                            "messages": [],
                            "pending_interactions": []
                        }
                    }),
                    methods::COMMAND_LIST => json!({ "commands": [] }),
                    methods::MODEL_LIST => json!({ "models": [] }),
                    _ => json!({}),
                };
                let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
                write_frame(&mut write, &serde_json::to_string(&resp).unwrap())
                    .await
                    .unwrap();
            }
        });

        let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
            .await
            .unwrap();
        client.initialize().await.unwrap();
        let opened = open_session(&client, &SessionTarget::ReadOnly("cold-1".to_string()))
            .await
            .unwrap();
        assert_eq!(opened.session_id, "cold-1");
        assert!(opened.commands.is_empty());
        assert!(opened.models.is_empty());

        drop(client);
        server.abort();
        let _ = server.await;
        let mut methods_called = Vec::new();
        while let Ok(method) = seen_rx.try_recv() {
            methods_called.push(method);
        }
        assert_eq!(
            methods_called,
            vec![methods::INITIALIZE, methods::SESSION_READ],
            "read-only open must not call command/list or model/list"
        );
    }
}
