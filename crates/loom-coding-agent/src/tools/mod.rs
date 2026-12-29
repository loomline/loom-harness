//! Built-in coding tools bound to a workspace root.

use std::path::PathBuf;
use std::sync::Arc;

use loom_core::Tool;

use crate::permission::PlanModeState;

pub mod ask_user;
pub mod plan;
pub mod timeout;
pub mod tool_search;

pub use loom_tools::{bash, edit, file_lock, glob_tool, grep, image, read, write};

pub use crate::subagent::CodingDelegateTool as DelegateTool;
pub use ask_user::AskUserTool;
pub use loom_subagent::{
    DEFINE_SUBAGENT_TOOL_NAME, DefineSubagentTool, LIST_SUBAGENTS_TOOL_NAME, ListSubagentsTool,
    SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, SendMessageTool, StopSubagentTool,
};
pub use loom_tools::{
    BashTool, EditHunk, EditTool, GlobTool, GrepTool, ImageProcessingConfig, ReadTool, WriteTool,
    display_path, resolve_path, with_file_mutation_lock,
};
pub use plan::{EnterPlanModeTool, ExitPlanModeTool};
pub use timeout::TimeoutTool;
pub use tool_search::{
    ToolSearchTool, toolkit_with_tool_search, toolkit_with_tool_search_with_origins,
    toolkit_with_tool_search_with_origins_policy,
};

/// Base agent tools bound to a workspace root, in order: read, write, edit,
/// bash, glob, grep. Non-minimal capabilities such as plan mode are
/// contributed by built-in extensions.
pub fn base_builtin_tools(root: impl Into<PathBuf>) -> Vec<Arc<dyn Tool>> {
    base_builtin_tools_with_image_config(root, ImageProcessingConfig::default())
}

/// Like [`base_builtin_tools`], configuring the image byte limit accepted by
/// the read tool.
pub fn base_builtin_tools_with_image_limit(
    root: impl Into<PathBuf>,
    read_max_image_bytes: usize,
) -> Vec<Arc<dyn Tool>> {
    let default = ImageProcessingConfig::default();
    let config = ImageProcessingConfig {
        max_file_bytes: default.max_file_bytes.min(read_max_image_bytes),
        max_base64_bytes: read_max_image_bytes,
        ..default
    };
    base_builtin_tools_with_image_config(root, config)
}

/// Like [`base_builtin_tools`], configuring full image validation, resize, and
/// base64 budget limits for the read tool.
pub fn base_builtin_tools_with_image_config(
    root: impl Into<PathBuf>,
    image_config: ImageProcessingConfig,
) -> Vec<Arc<dyn Tool>> {
    base_builtin_tools_with_config(
        root,
        loom_tools::BaseToolsConfig::new().with_image_config(image_config),
    )
}

/// Like [`base_builtin_tools`], configuring full [`loom_tools::BaseToolsConfig`]
/// (file/shell/search backends, workspace confinement, and image limits).
pub fn base_builtin_tools_with_config(
    root: impl Into<PathBuf>,
    config: loom_tools::BaseToolsConfig,
) -> Vec<Arc<dyn Tool>> {
    loom_tools::base_tools(root, config)
}

/// Build an [`ImageProcessingConfig`] from `[media]` settings.
pub fn image_config_from_media(media: &crate::config::MediaSettings) -> ImageProcessingConfig {
    let max_base64_bytes = media.resolved_read_max_image_base64_bytes();
    let max_file_bytes = match media.read_max_image_bytes {
        Some(limit) if limit < loom_tools::DEFAULT_READ_MAX_IMAGE_FILE_BYTES => limit,
        _ => loom_tools::DEFAULT_READ_MAX_IMAGE_FILE_BYTES.max(max_base64_bytes),
    };
    ImageProcessingConfig {
        max_file_bytes,
        max_dimension: media.resolved_read_max_image_dimension(),
        max_base64_bytes,
    }
}

/// All default tools bound to a workspace root, in order: read, write, edit,
/// bash, glob, grep, enter_plan_mode, exit_plan_mode. Kept as a convenience
/// over the base tools plus plan mode; sessions assemble plan mode through the
/// built-in extension layer instead.
pub fn builtin_tools(root: impl Into<PathBuf>, plan: PlanModeState) -> Vec<Arc<dyn Tool>> {
    builtin_tools_with_image_config(root, plan, ImageProcessingConfig::default())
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

/// Like [`builtin_tools`], configuring full image processing limits.
pub fn builtin_tools_with_image_config(
    root: impl Into<PathBuf>,
    plan: PlanModeState,
    image_config: ImageProcessingConfig,
) -> Vec<Arc<dyn Tool>> {
    let mut tools = base_builtin_tools_with_image_config(root, image_config);
    tools.push(Arc::new(EnterPlanModeTool::new(plan.clone())));
    tools.push(Arc::new(ExitPlanModeTool::new(plan)));
    tools
}
