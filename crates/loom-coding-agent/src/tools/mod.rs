//! Built-in coding tools bound to a workspace root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_core::Tool;

use crate::permission::PlanModeState;

pub mod ask_user;
pub mod bash;
pub mod delegate;
pub mod edit;
pub mod file_lock;
pub mod glob_tool;
pub mod grep;
pub mod plan;
pub mod read;
pub mod send_message;
pub mod stop_subagent;
pub mod timeout;
pub mod tool_search;
pub mod write;

pub use ask_user::AskUserTool;
pub use bash::BashTool;
pub use delegate::DelegateTool;
pub(crate) use delegate::delegate_description;
pub use edit::EditTool;
pub use file_lock::with_file_mutation_lock;
pub use glob_tool::GlobTool;
pub use grep::GrepTool;
pub use loom_subagent::{RESPOND_TO_COORDINATOR_TOOL_NAME, RespondToCoordinatorTool};
pub use plan::{EnterPlanModeTool, ExitPlanModeTool};
pub use read::ReadTool;
pub use send_message::{SEND_MESSAGE_TOOL_NAME, SendMessageTool};
pub use stop_subagent::{STOP_SUBAGENT_TOOL_NAME, StopSubagentTool};
pub use timeout::TimeoutTool;
pub use tool_search::{
    ToolSearchTool, toolkit_with_tool_search, toolkit_with_tool_search_with_origins,
    toolkit_with_tool_search_with_origins_policy,
};
pub use write::WriteTool;

/// Base agent tools bound to a workspace root, in order: read, write, edit,
/// bash, glob, grep. Non-minimal capabilities such as plan mode are
/// contributed by built-in extensions.
pub fn base_builtin_tools(root: impl Into<PathBuf>) -> Vec<Arc<dyn Tool>> {
    base_builtin_tools_with_image_limit(root, crate::config::DEFAULT_READ_MAX_IMAGE_BYTES)
}

/// Like [`base_builtin_tools`], configuring the image byte limit accepted by
/// the read tool.
pub fn base_builtin_tools_with_image_limit(
    root: impl Into<PathBuf>,
    read_max_image_bytes: usize,
) -> Vec<Arc<dyn Tool>> {
    let root = root.into();
    vec![
        Arc::new(ReadTool::with_max_image_bytes(
            root.clone(),
            read_max_image_bytes,
        )),
        Arc::new(WriteTool::new(root.clone())),
        Arc::new(EditTool::new(root.clone())),
        Arc::new(BashTool::new(root.clone())),
        Arc::new(GlobTool::new(root.clone())),
        Arc::new(GrepTool::new(root)),
    ]
}

/// All default tools bound to a workspace root, in order: read, write, edit,
/// bash, glob, grep, enter_plan_mode, exit_plan_mode. Kept as a convenience
/// over the base tools plus plan mode; sessions assemble plan mode through the
/// built-in extension layer instead.
pub fn builtin_tools(root: impl Into<PathBuf>, plan: PlanModeState) -> Vec<Arc<dyn Tool>> {
    builtin_tools_with_image_limit(root, plan, crate::config::DEFAULT_READ_MAX_IMAGE_BYTES)
}

/// Like [`builtin_tools`], configuring the image byte limit accepted by the
/// read tool.
pub fn builtin_tools_with_image_limit(
    root: impl Into<PathBuf>,
    plan: PlanModeState,
    read_max_image_bytes: usize,
) -> Vec<Arc<dyn Tool>> {
    let mut tools = base_builtin_tools_with_image_limit(root, read_max_image_bytes);
    tools.push(Arc::new(EnterPlanModeTool::new(plan.clone())));
    tools.push(Arc::new(ExitPlanModeTool::new(plan)));
    tools
}

/// Resolve a user-supplied path: relative paths join `root`, absolute paths
/// are used as-is.
pub(crate) fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    }
}

/// Render a path relative to the workspace root when it lies under it, else
/// display it as-is.
pub(crate) fn display_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}
