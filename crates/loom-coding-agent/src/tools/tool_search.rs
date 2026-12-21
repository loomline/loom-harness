//! Re-exports the runtime-owned `tool_search` implementation so existing
//! coding-agent imports keep one behavior contract with secondary hosts.

pub use loom_runtime::tools::tool_search::{
    ToolSearchTool, toolkit_with_tool_search, toolkit_with_tool_search_with_origins,
    toolkit_with_tool_search_with_origins_policy,
};
