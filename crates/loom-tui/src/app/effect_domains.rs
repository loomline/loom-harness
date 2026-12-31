//! Typed domain partitions for [`Effect`].
//!
//! [`Effect`] remains the flat enum emitted by pure `AppState` transitions.
//! Before any runner or RPC worker executes an effect, [`Effect::into_classified`]
//! splits it exhaustively into:
//! - [`RpcEffect`]: wire operations executed against an `AppClient`.
//! - [`LocalEffect`]: modal-local state transitions handled synchronously by `AppState`.
//! - [`RunnerEffect`]: shell/tab/terminal lifecycle actions owned by the runner.
//!
//! Because `EffectScheduler`, `execute_effect_with_workspace`, and
//! `failure_outcome` accept [`RpcEffect`] exclusively, passing a local or
//! runner-only effect to the RPC worker is a compile-time error.

use std::collections::BTreeMap;
use std::path::PathBuf;

use loom_app_client::{
    ArtifactRef, BoardReadParams, ExtensionUiAction, InteractionResolution, NamedArtifactEntry,
};
use loom_protocol::{PromptContent, StreamingBehavior};
use serde_json::Value as JsonValue;

use crate::term::TerminalMode;

use super::effects::{Effect, SessionTarget};
use super::modals::CloseTabChoice;

/// Side effect classified by owning execution layer.
#[derive(Debug, Clone, PartialEq)]
pub enum ClassifiedEffect {
    /// Wire operation executed by the app-server client worker.
    Rpc(RpcEffect),
    /// Modal-local action handled synchronously by `AppState`.
    Local(LocalEffect),
    /// Shell, tab, clipboard, or terminal lifecycle action owned by the runner.
    Runner(RunnerEffect),
}

/// Wire effect executed against an `AppClient`.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcEffect {
    OpenSession {
        target: SessionTarget,
    },
    ReloadTranscript,
    ResyncTranscript,
    RefreshSnapshot,
    RefreshCommands,
    LoadSubagentHistory {
        session_id: String,
        load_id: u64,
    },
    LoadHistory {
        before_entry_id: Option<String>,
    },
    Prompt {
        prompt_id: u64,
        content: Vec<PromptContent>,
        behavior: StreamingBehavior,
        record_history: bool,
    },
    PromptTarget {
        prompt_id: u64,
        session_id: String,
        content: Vec<PromptContent>,
        behavior: StreamingBehavior,
    },
    DequeueInput {
        session_id: String,
        input_id: String,
    },
    Cancel,
    CancelSession(String),
    Compact {
        instructions: Option<String>,
    },
    SetModel {
        model: String,
        provider: Option<String>,
    },
    SetThinking(String),
    SetPermissionMode {
        mode: String,
        quick_switch_id: Option<u64>,
    },
    Fork(Option<String>),
    ForkWithProfile {
        from_entry_id: Option<String>,
        profile: Option<String>,
    },
    LoadTree,
    SwitchLeaf {
        entry_id: String,
        summarize: bool,
    },
    Rename {
        session_id: String,
        name: String,
    },
    DeleteSession(String),
    LoadSessions {
        request_id: u64,
    },
    LoadSubsessions {
        parent_session_id: String,
    },
    LoadTriggers {
        session_id: String,
        query: Option<String>,
    },
    CompleteCommand {
        session_id: String,
        command: String,
        prefix: String,
    },
    LoadBoards {
        modal_id: u64,
        request_id: u64,
    },
    LoadBoardRead {
        params: BoardReadParams,
        modal_id: u64,
        request_id: u64,
    },
    BoardPost {
        board_id: String,
        sender: Option<String>,
        body: String,
        reply_to: Option<u64>,
        modal_id: u64,
    },
    BoardMarkRead {
        board_id: String,
        member_id: String,
        last_read_seq: u64,
        modal_id: u64,
    },
    LoadArtifacts {
        scope_id: Option<String>,
        modal_id: u64,
        request_id: u64,
    },
    LoadArtifactPreview {
        entry: NamedArtifactEntry,
        artifact_ref: Option<Box<ArtifactRef>>,
        offset: u64,
        append: bool,
        modal_id: u64,
        request_id: u64,
    },
    TaskList {
        session_id: String,
    },
    TaskReadOutput {
        session_id: String,
        task_id: String,
        offset: Option<u64>,
    },
    TaskStop {
        session_id: String,
        task_id: String,
        reason: Option<String>,
    },
    TaskSendInput {
        session_id: String,
        task_id: String,
        input: String,
    },
    LoadModels,
    ResolveInteraction {
        interaction_id: String,
        session_id: Option<String>,
        invocation_id: Option<String>,
        operation_id: Option<String>,
        attempt: Option<u32>,
        argument_digest: Option<String>,
        resolution: InteractionResolution,
    },
    ExtensionUiResolve {
        session_id: String,
        request_id: String,
        action: ExtensionUiAction,
        action_id: Option<String>,
        values: BTreeMap<String, JsonValue>,
    },
    RunCommand {
        name: String,
        arguments: String,
    },
    ListExtensions,
    ReloadExtensions,
    ReloadResources,
    ContinueSession {
        recovery_note: Option<String>,
    },
    ContinueTarget {
        session_id: String,
        recovery_note: Option<String>,
    },
    AttachFile {
        path: PathBuf,
    },
    FileSearch {
        search_id: String,
        query: String,
    },
    FileSearchCancel {
        search_id: String,
    },
}

/// Synchronous modal-local action consumed by `AppState` inside dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEffect {
    JumpPendingApproval(Option<String>),
    ToggleSidePanel(String),
    OpenSidePanel(String),
    DismissSubsession(String),
}

/// Shell, tab, clipboard, or terminal lifecycle action owned by the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerEffect {
    OpenSessionInNewTab { target: SessionTarget },
    CloseTab { choice: CloseTabChoice },
    PasteClipboardImage,
    SetTerminalMode(TerminalMode),
    SetTranscriptPager(bool),
    CopySelection(String),
    OpenExternalEditor,
    Suspend,
    Quit,
}

impl Effect {
    /// Classify this effect into its owning execution domain.
    pub fn into_classified(self) -> ClassifiedEffect {
        match self {
            Self::OpenSession { target } => {
                ClassifiedEffect::Rpc(RpcEffect::OpenSession { target })
            }
            Self::ReloadTranscript => ClassifiedEffect::Rpc(RpcEffect::ReloadTranscript),
            Self::ResyncTranscript => ClassifiedEffect::Rpc(RpcEffect::ResyncTranscript),
            Self::RefreshSnapshot => ClassifiedEffect::Rpc(RpcEffect::RefreshSnapshot),
            Self::RefreshCommands => ClassifiedEffect::Rpc(RpcEffect::RefreshCommands),
            Self::LoadSubagentHistory {
                session_id,
                load_id,
            } => ClassifiedEffect::Rpc(RpcEffect::LoadSubagentHistory {
                session_id,
                load_id,
            }),
            Self::LoadHistory { before_entry_id } => {
                ClassifiedEffect::Rpc(RpcEffect::LoadHistory { before_entry_id })
            }
            Self::Prompt {
                prompt_id,
                content,
                behavior,
                record_history,
            } => ClassifiedEffect::Rpc(RpcEffect::Prompt {
                prompt_id,
                content,
                behavior,
                record_history,
            }),
            Self::PromptTarget {
                prompt_id,
                session_id,
                content,
                behavior,
            } => ClassifiedEffect::Rpc(RpcEffect::PromptTarget {
                prompt_id,
                session_id,
                content,
                behavior,
            }),
            Self::DequeueInput {
                session_id,
                input_id,
            } => ClassifiedEffect::Rpc(RpcEffect::DequeueInput {
                session_id,
                input_id,
            }),
            Self::Cancel => ClassifiedEffect::Rpc(RpcEffect::Cancel),
            Self::CancelSession(session_id) => {
                ClassifiedEffect::Rpc(RpcEffect::CancelSession(session_id))
            }
            Self::Compact { instructions } => {
                ClassifiedEffect::Rpc(RpcEffect::Compact { instructions })
            }
            Self::SetModel { model, provider } => {
                ClassifiedEffect::Rpc(RpcEffect::SetModel { model, provider })
            }
            Self::SetThinking(level) => ClassifiedEffect::Rpc(RpcEffect::SetThinking(level)),
            Self::SetPermissionMode {
                mode,
                quick_switch_id,
            } => ClassifiedEffect::Rpc(RpcEffect::SetPermissionMode {
                mode,
                quick_switch_id,
            }),
            Self::Fork(entry_id) => ClassifiedEffect::Rpc(RpcEffect::Fork(entry_id)),
            Self::ForkWithProfile {
                from_entry_id,
                profile,
            } => ClassifiedEffect::Rpc(RpcEffect::ForkWithProfile {
                from_entry_id,
                profile,
            }),
            Self::LoadTree => ClassifiedEffect::Rpc(RpcEffect::LoadTree),
            Self::SwitchLeaf {
                entry_id,
                summarize,
            } => ClassifiedEffect::Rpc(RpcEffect::SwitchLeaf {
                entry_id,
                summarize,
            }),
            Self::Rename { session_id, name } => {
                ClassifiedEffect::Rpc(RpcEffect::Rename { session_id, name })
            }
            Self::DeleteSession(session_id) => {
                ClassifiedEffect::Rpc(RpcEffect::DeleteSession(session_id))
            }
            Self::LoadSessions { request_id } => {
                ClassifiedEffect::Rpc(RpcEffect::LoadSessions { request_id })
            }
            Self::LoadSubsessions { parent_session_id } => {
                ClassifiedEffect::Rpc(RpcEffect::LoadSubsessions { parent_session_id })
            }
            Self::LoadTriggers { session_id, query } => {
                ClassifiedEffect::Rpc(RpcEffect::LoadTriggers { session_id, query })
            }
            Self::CompleteCommand {
                session_id,
                command,
                prefix,
            } => ClassifiedEffect::Rpc(RpcEffect::CompleteCommand {
                session_id,
                command,
                prefix,
            }),
            Self::LoadBoards {
                modal_id,
                request_id,
            } => ClassifiedEffect::Rpc(RpcEffect::LoadBoards {
                modal_id,
                request_id,
            }),
            Self::LoadBoardRead {
                params,
                modal_id,
                request_id,
            } => ClassifiedEffect::Rpc(RpcEffect::LoadBoardRead {
                params,
                modal_id,
                request_id,
            }),
            Self::BoardPost {
                board_id,
                sender,
                body,
                reply_to,
                modal_id,
            } => ClassifiedEffect::Rpc(RpcEffect::BoardPost {
                board_id,
                sender,
                body,
                reply_to,
                modal_id,
            }),
            Self::BoardMarkRead {
                board_id,
                member_id,
                last_read_seq,
                modal_id,
            } => ClassifiedEffect::Rpc(RpcEffect::BoardMarkRead {
                board_id,
                member_id,
                last_read_seq,
                modal_id,
            }),
            Self::LoadArtifacts {
                scope_id,
                modal_id,
                request_id,
            } => ClassifiedEffect::Rpc(RpcEffect::LoadArtifacts {
                scope_id,
                modal_id,
                request_id,
            }),
            Self::LoadArtifactPreview {
                entry,
                artifact_ref,
                offset,
                append,
                modal_id,
                request_id,
            } => ClassifiedEffect::Rpc(RpcEffect::LoadArtifactPreview {
                entry,
                artifact_ref,
                offset,
                append,
                modal_id,
                request_id,
            }),
            Self::TaskList { session_id } => {
                ClassifiedEffect::Rpc(RpcEffect::TaskList { session_id })
            }
            Self::TaskReadOutput {
                session_id,
                task_id,
                offset,
            } => ClassifiedEffect::Rpc(RpcEffect::TaskReadOutput {
                session_id,
                task_id,
                offset,
            }),
            Self::TaskStop {
                session_id,
                task_id,
                reason,
            } => ClassifiedEffect::Rpc(RpcEffect::TaskStop {
                session_id,
                task_id,
                reason,
            }),
            Self::TaskSendInput {
                session_id,
                task_id,
                input,
            } => ClassifiedEffect::Rpc(RpcEffect::TaskSendInput {
                session_id,
                task_id,
                input,
            }),
            Self::LoadModels => ClassifiedEffect::Rpc(RpcEffect::LoadModels),
            Self::ResolveInteraction {
                interaction_id,
                session_id,
                invocation_id,
                operation_id,
                attempt,
                argument_digest,
                resolution,
            } => ClassifiedEffect::Rpc(RpcEffect::ResolveInteraction {
                interaction_id,
                session_id,
                invocation_id,
                operation_id,
                attempt,
                argument_digest,
                resolution,
            }),
            Self::ExtensionUiResolve {
                session_id,
                request_id,
                action,
                action_id,
                values,
            } => ClassifiedEffect::Rpc(RpcEffect::ExtensionUiResolve {
                session_id,
                request_id,
                action,
                action_id,
                values,
            }),
            Self::RunCommand { name, arguments } => {
                ClassifiedEffect::Rpc(RpcEffect::RunCommand { name, arguments })
            }
            Self::ListExtensions => ClassifiedEffect::Rpc(RpcEffect::ListExtensions),
            Self::ReloadExtensions => ClassifiedEffect::Rpc(RpcEffect::ReloadExtensions),
            Self::ReloadResources => ClassifiedEffect::Rpc(RpcEffect::ReloadResources),
            Self::ContinueSession { recovery_note } => {
                ClassifiedEffect::Rpc(RpcEffect::ContinueSession { recovery_note })
            }
            Self::ContinueTarget {
                session_id,
                recovery_note,
            } => ClassifiedEffect::Rpc(RpcEffect::ContinueTarget {
                session_id,
                recovery_note,
            }),
            Self::AttachFile { path } => ClassifiedEffect::Rpc(RpcEffect::AttachFile { path }),
            Self::FileSearch { search_id, query } => {
                ClassifiedEffect::Rpc(RpcEffect::FileSearch { search_id, query })
            }
            Self::FileSearchCancel { search_id } => {
                ClassifiedEffect::Rpc(RpcEffect::FileSearchCancel { search_id })
            }
            Self::JumpPendingApproval(target) => {
                ClassifiedEffect::Local(LocalEffect::JumpPendingApproval(target))
            }
            Self::ToggleSidePanel(target) => {
                ClassifiedEffect::Local(LocalEffect::ToggleSidePanel(target))
            }
            Self::OpenSidePanel(target) => {
                ClassifiedEffect::Local(LocalEffect::OpenSidePanel(target))
            }
            Self::DismissSubsession(target) => {
                ClassifiedEffect::Local(LocalEffect::DismissSubsession(target))
            }
            Self::OpenSessionInNewTab { target } => {
                ClassifiedEffect::Runner(RunnerEffect::OpenSessionInNewTab { target })
            }
            Self::CloseTab { choice } => {
                ClassifiedEffect::Runner(RunnerEffect::CloseTab { choice })
            }
            Self::PasteClipboardImage => {
                ClassifiedEffect::Runner(RunnerEffect::PasteClipboardImage)
            }
            Self::SetTerminalMode(mode) => {
                ClassifiedEffect::Runner(RunnerEffect::SetTerminalMode(mode))
            }
            Self::SetTranscriptPager(active) => {
                ClassifiedEffect::Runner(RunnerEffect::SetTranscriptPager(active))
            }
            Self::CopySelection(text) => {
                ClassifiedEffect::Runner(RunnerEffect::CopySelection(text))
            }
            Self::OpenExternalEditor => ClassifiedEffect::Runner(RunnerEffect::OpenExternalEditor),
            Self::Suspend => ClassifiedEffect::Runner(RunnerEffect::Suspend),
            Self::Quit => ClassifiedEffect::Runner(RunnerEffect::Quit),
        }
    }
}
