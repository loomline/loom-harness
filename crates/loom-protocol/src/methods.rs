//! Method and notification name constants for the app-server protocol.

pub const INITIALIZE: &str = "initialize";

pub const MODEL_LIST: &str = "model/list";

pub const SESSION_CREATE: &str = "session/create";
pub const SESSION_LOAD: &str = "session/load";
pub const SESSION_READ: &str = "session/read";
pub const SESSION_SUBSCRIBE: &str = "session/subscribe";
pub const SESSION_UNSUBSCRIBE: &str = "session/unsubscribe";
pub const SESSION_RESUME: &str = "session/resume";
pub const SESSION_CONTINUE: &str = "session/continue";
pub const SESSION_PROMPT: &str = "session/prompt";
pub const SESSION_DEQUEUE_INPUT: &str = "session/dequeue_input";
pub const SESSION_CANCEL: &str = "session/cancel";
pub const SESSION_COMPACT: &str = "session/compact";
pub const SESSION_LIST: &str = "session/list";
pub const SESSION_SET_MODEL: &str = "session/set_model";
pub const SESSION_SET_PERMISSION_MODE: &str = "session/set_permission_mode";
pub const SESSION_SET_THINKING: &str = "session/set_thinking";
pub const SESSION_FORK: &str = "session/fork";
pub const SESSION_TREE: &str = "session/tree";
pub const SESSION_HISTORY: &str = "session/history";
pub const SESSION_SWITCH_LEAF: &str = "session/switch_leaf";
pub const SESSION_SET_NAME: &str = "session/set_name";
pub const SESSION_SET_LABEL: &str = "session/set_label";
pub const SESSION_DELETE: &str = "session/delete";

pub const INTERACTION_RESOLVE: &str = "interaction/resolve";

pub const ATTACHMENT_BEGIN: &str = "attachment/begin";
pub const ATTACHMENT_CHUNK: &str = "attachment/chunk";
pub const ATTACHMENT_COMMIT: &str = "attachment/commit";
pub const ATTACHMENT_ABORT: &str = "attachment/abort";

pub const ARTIFACT_READ: &str = "artifact/read";
pub const ARTIFACT_LIST: &str = "artifact/list";

pub const TASK_LIST: &str = "task/list";
pub const TASK_READ_OUTPUT: &str = "task/read_output";
pub const TASK_STOP: &str = "task/stop";
pub const TASK_SEND_INPUT: &str = "task/send_input";

pub const BOARD_LIST: &str = "board/list";
pub const BOARD_READ: &str = "board/read";
pub const BOARD_POST: &str = "board/post";
pub const BOARD_MARK_READ: &str = "board/mark_read";

pub const COMMAND_LIST: &str = "command/list";
pub const COMMAND_RUN: &str = "command/run";
pub const COMMAND_COMPLETE: &str = "command/complete";
pub const RESOURCE_RELOAD: &str = "resource/reload";
pub const EXTENSION_LIST: &str = "extension/list";
pub const EXTENSION_RELOAD: &str = "extension/reload";

pub const EXTENSION_UI_RESOLVE: &str = "extension/ui/resolve";
pub const EXTENSION_UI_RESOURCE_MESSAGE: &str = "extension/ui/resource_message";

pub const FILES_SEARCH: &str = "files/search";
pub const FILES_SEARCH_CANCEL: &str = "files/search/cancel";

pub const TRIGGER_LIST: &str = "trigger/list";

/// Server-to-client notification carrying a [`crate::SessionEventParams`].
pub const SESSION_EVENT: &str = "session/event";
/// Server-to-client notification carrying [`crate::ExtensionUiShowParams`].
pub const EXTENSION_UI_SHOW: &str = "extension/ui/show";
/// Server-to-client notification carrying [`crate::ExtensionUiUpdateParams`].
pub const EXTENSION_UI_UPDATE: &str = "extension/ui/update";
/// Server-to-client notification carrying [`crate::ExtensionUiCloseParams`].
pub const EXTENSION_UI_CLOSE: &str = "extension/ui/close";

/// Every request method the protocol defines, in a stable order. Advertised in
/// `initialize` capabilities so clients can feature-detect methods.
pub const ALL: &[&str] = &[
    INITIALIZE,
    MODEL_LIST,
    SESSION_CREATE,
    SESSION_LOAD,
    SESSION_READ,
    SESSION_SUBSCRIBE,
    SESSION_UNSUBSCRIBE,
    SESSION_RESUME,
    SESSION_CONTINUE,
    SESSION_PROMPT,
    SESSION_DEQUEUE_INPUT,
    SESSION_CANCEL,
    SESSION_COMPACT,
    SESSION_LIST,
    SESSION_SET_MODEL,
    SESSION_SET_PERMISSION_MODE,
    SESSION_SET_THINKING,
    SESSION_FORK,
    SESSION_TREE,
    SESSION_HISTORY,
    SESSION_SWITCH_LEAF,
    SESSION_SET_NAME,
    SESSION_SET_LABEL,
    SESSION_DELETE,
    INTERACTION_RESOLVE,
    ATTACHMENT_BEGIN,
    ATTACHMENT_CHUNK,
    ATTACHMENT_COMMIT,
    ATTACHMENT_ABORT,
    ARTIFACT_READ,
    ARTIFACT_LIST,
    TASK_LIST,
    TASK_READ_OUTPUT,
    TASK_STOP,
    TASK_SEND_INPUT,
    BOARD_LIST,
    BOARD_READ,
    BOARD_POST,
    BOARD_MARK_READ,
    COMMAND_LIST,
    COMMAND_RUN,
    COMMAND_COMPLETE,
    RESOURCE_RELOAD,
    EXTENSION_LIST,
    EXTENSION_RELOAD,
    EXTENSION_UI_RESOLVE,
    EXTENSION_UI_RESOURCE_MESSAGE,
    FILES_SEARCH,
    FILES_SEARCH_CANCEL,
    TRIGGER_LIST,
];
