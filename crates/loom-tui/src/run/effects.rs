//! Effect execution against an [`AppClient`] and MIME inference for attachments.

use std::path::Path;

use loom_app_client::{AppClient, ClientError, methods};

pub use super::attach::mime_for_path;
#[cfg(test)]
pub use super::attach::resolve_attachment_path;
use super::attach::{attach_file, attachment_name};

use crate::app::{
    ARTIFACT_PREVIEW_BYTES, OpenedSession, RpcEffect, RpcOutcome, SUBAGENT_HISTORY_LIMIT,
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
        read_only,
    })
}

/// Execute one app-server RPC effect and return its typed outcome.
///
/// Calls [`execute_effect_with_workspace`] with no workspace root so relative
/// attachment paths fall back to the process working directory.
#[cfg(test)]
pub(crate) async fn execute_effect(
    effect: RpcEffect,
    client: &AppClient,
    session_id: &str,
) -> RpcOutcome {
    execute_effect_with_workspace(effect, client, session_id, None).await
}

/// Execute one app-server RPC effect with an optional session workspace root
/// used to resolve relative [`RpcEffect::AttachFile`] paths.
///
/// `session_id` is the session current when the effect was queued. Requests
/// targeting an explicit session id (`Rename`, `DeleteSession`, `OpenSession`)
/// use that id instead. Runner-only and modal-local effects are excluded at
/// compile time by the [`RpcEffect`] type.
pub(crate) async fn execute_effect_with_workspace(
    effect: RpcEffect,
    client: &AppClient,
    session_id: &str,
    workspace: Option<&Path>,
) -> RpcOutcome {
    match effect {
        RpcEffect::OpenSession { target } => {
            RpcOutcome::Opened(open_session(client, &target).await)
        }
        RpcEffect::ReloadTranscript => RpcOutcome::Reloaded {
            session_id: session_id.to_string(),
            result: client.session_load(session_id).await,
        },
        RpcEffect::ResyncTranscript => RpcOutcome::Resynced {
            session_id: session_id.to_string(),
            result: client.session_load(session_id).await,
        },
        RpcEffect::RefreshSnapshot => RpcOutcome::Refreshed {
            session_id: session_id.to_string(),
            result: client.session_load(session_id).await,
        },
        RpcEffect::RefreshCommands => RpcOutcome::Commands {
            session_id: session_id.to_string(),
            result: client.command_list(session_id).await,
        },
        RpcEffect::LoadHistory { before_entry_id } => RpcOutcome::History {
            session_id: session_id.to_string(),
            result: client
                .session_history(session_id, before_entry_id.as_deref(), None)
                .await,
            before_entry_id,
        },
        RpcEffect::LoadSubagentHistory {
            session_id: target,
            load_id,
        } => RpcOutcome::ChildSessionHistory {
            session_id: target.clone(),
            load_id,
            result: client
                .session_history(&target, None, Some(SUBAGENT_HISTORY_LIMIT))
                .await,
        },
        RpcEffect::Prompt {
            prompt_id,
            content,
            behavior,
            record_history: _,
        } => RpcOutcome::Prompt {
            session_id: session_id.to_string(),
            prompt_id,
            result: client.session_prompt(session_id, content, behavior).await,
        },
        RpcEffect::PromptTarget {
            prompt_id,
            session_id: target,
            content,
            behavior,
        } => {
            let parent = (target != session_id).then_some(session_id);
            RpcOutcome::Prompt {
                session_id: session_id.to_string(),
                prompt_id,
                result: client
                    .session_prompt_with_parent(&target, parent, content, behavior)
                    .await,
            }
        }
        RpcEffect::DequeueInput {
            session_id: target,
            input_id,
        } => RpcOutcome::InputDequeued {
            session_id: target.clone(),
            input_id: input_id.clone(),
            result: client.session_dequeue_input(&target, &input_id).await,
        },
        RpcEffect::Cancel => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "cancel",
            result: client.session_cancel(session_id).await.map(|_| ()),
        },
        RpcEffect::CancelSession(target) => {
            let parent = (target != session_id).then_some(session_id);
            RpcOutcome::Mutation {
                session_id: session_id.to_string(),
                label: "cancel subsession",
                result: client
                    .session_cancel_with_parent(&target, parent)
                    .await
                    .map(|_| ()),
            }
        }
        RpcEffect::Compact { instructions } => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "compact",
            result: client
                .session_compact_with_instructions(session_id, instructions)
                .await
                .map(|_| ()),
        },
        RpcEffect::SetModel { model, provider } => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "set model",
            result: client
                .session_set_model_with_provider(session_id, &model, provider.as_deref())
                .await
                .map(|_| ()),
        },
        RpcEffect::SetThinking(level) => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "set thinking",
            result: client
                .session_set_thinking(session_id, &level)
                .await
                .map(|_| ()),
        },
        RpcEffect::SetPermissionMode {
            mode,
            quick_switch_id,
        } => RpcOutcome::PermissionModeSet {
            session_id: session_id.to_string(),
            quick_switch_id,
            result: client
                .session_set_permission_mode(session_id, &mode)
                .await
                .map(|result| result.mode),
        },
        RpcEffect::Rename {
            session_id: target,
            name,
        } => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "rename",
            result: client.session_set_name(&target, &name).await.map(|_| ()),
        },
        RpcEffect::Fork(from) => RpcOutcome::Fork {
            session_id: session_id.to_string(),
            result: client.session_fork(session_id, from.as_deref()).await,
        },
        RpcEffect::ForkWithProfile {
            from_entry_id,
            profile,
        } => RpcOutcome::Fork {
            session_id: session_id.to_string(),
            result: client
                .session_fork_with_profile(session_id, from_entry_id.as_deref(), profile.as_deref())
                .await,
        },
        RpcEffect::LoadTree => RpcOutcome::Tree {
            session_id: session_id.to_string(),
            result: client.session_tree(session_id).await,
        },
        RpcEffect::SwitchLeaf {
            entry_id,
            summarize,
        } => RpcOutcome::SwitchLeaf {
            session_id: session_id.to_string(),
            result: client
                .session_switch_leaf(session_id, &entry_id, summarize)
                .await,
        },
        RpcEffect::DeleteSession(target) => RpcOutcome::Deleted {
            origin_session_id: session_id.to_string(),
            session_id: target.clone(),
            result: client.session_delete(&target).await,
        },
        RpcEffect::LoadSessions { request_id } => RpcOutcome::Sessions {
            session_id: session_id.to_string(),
            request_id,
            result: client.session_list().await,
        },
        RpcEffect::LoadSubsessions { parent_session_id } => RpcOutcome::Subsessions {
            result: client
                .session_list_with_params(loom_app_client::SessionListParams {
                    parent_session_id: Some(parent_session_id.clone()),
                    include_children: Some(true),
                    ..Default::default()
                })
                .await,
            parent_session_id,
        },
        RpcEffect::LoadTriggers {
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
        RpcEffect::CompleteCommand {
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
        RpcEffect::LoadBoards {
            modal_id,
            request_id,
        } => RpcOutcome::BoardList {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            result: client.board_list(session_id).await,
        },
        RpcEffect::LoadBoardRead {
            params,
            modal_id,
            request_id,
        } => RpcOutcome::BoardRead {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            result: client.board_read(params).await,
        },
        RpcEffect::BoardPost {
            board_id,
            sender,
            body,
            reply_to,
            modal_id,
        } => RpcOutcome::BoardPosted {
            session_id: session_id.to_string(),
            modal_id,
            result: client
                .board_post(loom_app_client::BoardPostParams {
                    session_id: session_id.to_string(),
                    board_id,
                    sender,
                    body,
                    reply_to,
                })
                .await,
        },
        RpcEffect::BoardMarkRead {
            board_id,
            member_id,
            last_read_seq,
            modal_id,
        } => RpcOutcome::BoardMarkedRead {
            session_id: session_id.to_string(),
            modal_id,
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
        RpcEffect::LoadArtifacts {
            scope_id,
            modal_id,
            request_id,
        } => RpcOutcome::ArtifactList {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            result: client
                .artifact_list(loom_app_client::ArtifactListParams {
                    session_id: session_id.to_string(),
                    scope_id,
                    kind: None,
                })
                .await,
        },
        RpcEffect::LoadArtifactPreview {
            entry,
            artifact_ref,
            offset,
            append: _,
            modal_id,
            request_id,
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
                session_id: session_id.to_string(),
                modal_id,
                request_id,
                artifact_id,
                result,
            }
        }
        RpcEffect::LoadModels => RpcOutcome::Models {
            session_id: session_id.to_string(),
            result: client.model_list(Some(session_id)).await,
        },
        RpcEffect::ResolveInteraction {
            interaction_id,
            session_id: target_session_id,
            invocation_id,
            operation_id,
            attempt,
            argument_digest,
            resolution,
        } => {
            let effective_session = target_session_id.unwrap_or_else(|| session_id.to_string());
            let result = match (
                invocation_id.filter(|v| !v.trim().is_empty()),
                operation_id.filter(|v| !v.trim().is_empty()),
                attempt,
                argument_digest.filter(|v| !v.trim().is_empty()),
            ) {
                (Some(invocation_id), Some(operation_id), Some(attempt), Some(argument_digest)) => {
                    client
                        .interaction_resolve_params(loom_app_client::InteractionResolveParams {
                            session_id: effective_session,
                            interaction_id: interaction_id.clone(),
                            resolution,
                            invocation_id,
                            operation_id,
                            attempt,
                            argument_digest,
                        })
                        .await
                }
                _ => Err(ClientError::Protocol(format!(
                    "pending interaction '{interaction_id}' is missing required correlation fields"
                ))),
            };
            RpcOutcome::Resolved {
                session_id: session_id.to_string(),
                interaction_id,
                result,
            }
        }
        RpcEffect::ExtensionUiResolve {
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
        RpcEffect::RunCommand { name, arguments } => RpcOutcome::CommandRun {
            session_id: session_id.to_string(),
            name: name.clone(),
            result: client.command_run(session_id, &name, &arguments).await,
        },
        RpcEffect::ListExtensions => RpcOutcome::Extensions {
            session_id: session_id.to_string(),
            result: client.extension_list(session_id).await,
        },
        RpcEffect::ReloadExtensions => RpcOutcome::ExtensionsReloaded {
            session_id: session_id.to_string(),
            result: client.extension_reload(session_id).await,
        },
        RpcEffect::ReloadResources => RpcOutcome::ResourcesReloaded {
            session_id: session_id.to_string(),
            result: client.reload_resources(session_id).await,
        },
        RpcEffect::ContinueSession { recovery_note } => RpcOutcome::Continued {
            session_id: session_id.to_string(),
            result: client
                .session_continue(session_id, recovery_note.as_deref())
                .await,
        },
        RpcEffect::ContinueTarget {
            session_id: target,
            recovery_note,
        } => RpcOutcome::Continued {
            session_id: target.clone(),
            result: client
                .session_continue(&target, recovery_note.as_deref())
                .await,
        },
        RpcEffect::TaskList { session_id: target } => RpcOutcome::TaskList {
            session_id: target.clone(),
            result: client.task_list(&target).await,
        },
        RpcEffect::TaskReadOutput {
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
        RpcEffect::TaskStop {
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
        RpcEffect::TaskSendInput {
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
        RpcEffect::AttachFile { path } => attach_file(client, session_id, path, workspace).await,
        RpcEffect::FileSearch { search_id, query } => {
            let result = client.files_search(&search_id, &query, None).await;
            RpcOutcome::FileSearch {
                search_id,
                query,
                result,
            }
        }
        RpcEffect::FileSearchCancel { search_id } => {
            let result = client.files_search_cancel(&search_id).await;
            RpcOutcome::FileSearchCancelled { search_id, result }
        }
    }
}

/// Report an RPC effect that failed before reaching the wire, such as one
/// attempted while its connection is disconnected or resubscribing.
///
/// The outcome mirrors [`execute_effect_with_workspace`] so pending-switch
/// counters and per-effect handlers observe the same variant they would after
/// a real call.
pub(crate) fn failure_outcome(
    effect: RpcEffect,
    session_id: &str,
    error: ClientError,
) -> RpcOutcome {
    match effect {
        RpcEffect::OpenSession { .. } => RpcOutcome::Opened(Err(error)),
        RpcEffect::ReloadTranscript => RpcOutcome::Reloaded {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::ResyncTranscript => RpcOutcome::Resynced {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::RefreshSnapshot => RpcOutcome::Refreshed {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::RefreshCommands => RpcOutcome::Commands {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::LoadHistory { before_entry_id } => RpcOutcome::History {
            session_id: session_id.to_string(),
            before_entry_id,
            result: Err(error),
        },
        RpcEffect::LoadSubagentHistory {
            session_id,
            load_id,
        } => RpcOutcome::ChildSessionHistory {
            session_id,
            load_id,
            result: Err(error),
        },
        RpcEffect::Prompt { prompt_id, .. } | RpcEffect::PromptTarget { prompt_id, .. } => {
            RpcOutcome::Prompt {
                session_id: session_id.to_string(),
                prompt_id,
                result: Err(error),
            }
        }
        RpcEffect::DequeueInput {
            session_id: target,
            input_id,
        } => RpcOutcome::InputDequeued {
            session_id: target,
            input_id,
            result: Err(error),
        },
        RpcEffect::Cancel => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "cancel",
            result: Err(error),
        },
        RpcEffect::CancelSession(_) => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "cancel subsession",
            result: Err(error),
        },
        RpcEffect::Compact { .. } => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "compact",
            result: Err(error),
        },
        RpcEffect::SetModel { .. } => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "set model",
            result: Err(error),
        },
        RpcEffect::SetThinking(_) => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "set thinking",
            result: Err(error),
        },
        RpcEffect::SetPermissionMode {
            quick_switch_id, ..
        } => RpcOutcome::PermissionModeSet {
            session_id: session_id.to_string(),
            quick_switch_id,
            result: Err(error),
        },
        RpcEffect::Rename { .. } => RpcOutcome::Mutation {
            session_id: session_id.to_string(),
            label: "rename",
            result: Err(error),
        },
        RpcEffect::Fork(_) | RpcEffect::ForkWithProfile { .. } => RpcOutcome::Fork {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::LoadTree => RpcOutcome::Tree {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::SwitchLeaf { .. } => RpcOutcome::SwitchLeaf {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::DeleteSession(target) => RpcOutcome::Deleted {
            origin_session_id: session_id.to_string(),
            session_id: target,
            result: Err(error),
        },
        RpcEffect::LoadSessions { request_id } => RpcOutcome::Sessions {
            session_id: session_id.to_string(),
            request_id,
            result: Err(error),
        },
        RpcEffect::LoadSubsessions { parent_session_id } => RpcOutcome::Subsessions {
            parent_session_id,
            result: Err(error),
        },
        RpcEffect::LoadTriggers { session_id, query } => RpcOutcome::Triggers {
            session_id,
            query,
            result: Err(error),
        },
        RpcEffect::CompleteCommand {
            session_id,
            command,
            prefix,
        } => RpcOutcome::CommandCompletions {
            session_id,
            command,
            prefix,
            result: Err(error),
        },
        RpcEffect::LoadBoards {
            modal_id,
            request_id,
        } => RpcOutcome::BoardList {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            result: Err(error),
        },
        RpcEffect::LoadBoardRead {
            modal_id,
            request_id,
            ..
        } => RpcOutcome::BoardRead {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            result: Err(error),
        },
        RpcEffect::BoardPost { modal_id, .. } => RpcOutcome::BoardPosted {
            session_id: session_id.to_string(),
            modal_id,
            result: Err(error),
        },
        RpcEffect::BoardMarkRead {
            board_id, modal_id, ..
        } => RpcOutcome::BoardMarkedRead {
            session_id: session_id.to_string(),
            modal_id,
            board_id,
            result: Err(error),
        },
        RpcEffect::LoadArtifacts {
            modal_id,
            request_id,
            ..
        } => RpcOutcome::ArtifactList {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            result: Err(error),
        },
        RpcEffect::LoadArtifactPreview {
            entry,
            modal_id,
            request_id,
            ..
        } => RpcOutcome::ArtifactPreview {
            session_id: session_id.to_string(),
            modal_id,
            request_id,
            artifact_id: entry.artifact_id,
            result: Err(error),
        },
        RpcEffect::LoadModels => RpcOutcome::Models {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::ResolveInteraction { interaction_id, .. } => RpcOutcome::Resolved {
            session_id: session_id.to_string(),
            interaction_id,
            result: Err(error),
        },
        RpcEffect::ExtensionUiResolve {
            session_id,
            request_id,
            ..
        } => RpcOutcome::ExtensionUiResolved {
            session_id,
            request_id,
            result: Err(error),
        },
        RpcEffect::RunCommand { name, .. } => RpcOutcome::CommandRun {
            session_id: session_id.to_string(),
            name,
            result: Err(error),
        },
        RpcEffect::ListExtensions => RpcOutcome::Extensions {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::ReloadExtensions => RpcOutcome::ExtensionsReloaded {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::ReloadResources => RpcOutcome::ResourcesReloaded {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::ContinueSession { .. } => RpcOutcome::Continued {
            session_id: session_id.to_string(),
            result: Err(error),
        },
        RpcEffect::ContinueTarget { session_id, .. } => RpcOutcome::Continued {
            session_id,
            result: Err(error),
        },
        RpcEffect::TaskList { session_id } => RpcOutcome::TaskList {
            session_id,
            result: Err(error),
        },
        RpcEffect::TaskReadOutput {
            session_id,
            task_id,
            ..
        } => RpcOutcome::TaskOutput {
            session_id,
            task_id,
            result: Err(error),
        },
        RpcEffect::TaskStop {
            session_id,
            task_id,
            ..
        } => RpcOutcome::TaskStopped {
            session_id,
            task_id,
            result: Err(error),
        },
        RpcEffect::TaskSendInput {
            session_id,
            task_id,
            ..
        } => RpcOutcome::TaskInputSent {
            session_id,
            task_id,
            result: Err(error),
        },
        RpcEffect::AttachFile { path } => RpcOutcome::Attachment {
            session_id: session_id.to_string(),
            name: attachment_name(&path),
            result: Err(error),
        },
        RpcEffect::FileSearch { search_id, query } => RpcOutcome::FileSearch {
            search_id,
            query,
            result: Err(error),
        },
        RpcEffect::FileSearchCancel { search_id } => RpcOutcome::FileSearchCancelled {
            search_id,
            result: Err(error),
        },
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
            RpcEffect::PromptTarget {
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
                session_id,
                prompt_id: 9,
                result: Ok(_),
            } if session_id == "parent-1"
        ));

        let cancel_outcome = execute_effect(
            RpcEffect::CancelSession("child-1".to_string()),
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
