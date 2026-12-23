//! Reusable base file, edit, search, and shell tools bound to a workspace root.
//!
//! Each tool is individually constructible and supports replaceable execution
//! backends ([`ShellBackend`], [`SearchBackend`]) so hosts can swap out local
//! process execution or filesystem walking without forking the tools.

use std::path::PathBuf;
use std::sync::Arc;

use loom_core::Tool;

pub mod bash;
pub mod diff;
pub mod edit;
pub mod edit_match;
pub mod file_lock;
pub mod glob_tool;
pub mod grep;
pub mod image;
pub mod path;
pub mod read;
pub mod search;
pub mod shell;
pub mod write;

pub use bash::BashTool;
pub use diff::{DiffHunk, FileEditDiff, build_edit_diff};
pub use edit::{EditHunk, EditTool};
pub use edit_match::{MatchMode, MatchedReplacement, match_hunk};
pub use file_lock::with_file_mutation_lock;
pub use glob_tool::GlobTool;
pub use grep::GrepTool;
pub use image::{
    DEFAULT_READ_MAX_IMAGE_BASE64_BYTES, DEFAULT_READ_MAX_IMAGE_DIMENSION,
    DEFAULT_READ_MAX_IMAGE_FILE_BYTES, ImageProcessingConfig, ProcessedImage,
    detect_image_media_type, process_image_bytes,
};
pub use path::{
    atomic_write_file, display_path, resolve_path, truncate_to_bytes, verify_write_target,
};
pub use read::ReadTool;
pub use search::{GlobRequest, GrepRequest, LocalWalkSearchBackend, SearchBackend, glob_to_regex};
pub use shell::{
    LocalShellBackend, ShellBackend, ShellExecOutput, ShellExecRequest, ShellOutputSink,
    ShellStream,
};
pub use write::WriteTool;

/// Configuration for building the standard base tool set (`read`, `write`,
/// `edit`, `bash`, `glob`, `grep`) with optional backend replacement and image
/// processing limits.
#[derive(Clone, Default)]
pub struct BaseToolsConfig {
    pub image_config: ImageProcessingConfig,
    pub shell_backend: Option<Arc<dyn ShellBackend>>,
    pub search_backend: Option<Arc<dyn SearchBackend>>,
}

impl BaseToolsConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_image_config(mut self, image_config: ImageProcessingConfig) -> Self {
        self.image_config = image_config;
        self
    }

    pub fn with_shell_backend(mut self, backend: Arc<dyn ShellBackend>) -> Self {
        self.shell_backend = Some(backend);
        self
    }

    pub fn with_search_backend(mut self, backend: Arc<dyn SearchBackend>) -> Self {
        self.search_backend = Some(backend);
        self
    }
}

/// Construct the six base tools bound to `root` in order: `read`, `write`,
/// `edit`, `bash`, `glob`, `grep`.
pub fn base_tools(root: impl Into<PathBuf>, config: BaseToolsConfig) -> Vec<Arc<dyn Tool>> {
    let root = root.into();
    let shell_backend = config
        .shell_backend
        .unwrap_or_else(|| Arc::new(LocalShellBackend::new()));
    let search_backend = config
        .search_backend
        .unwrap_or_else(|| Arc::new(LocalWalkSearchBackend::new()));
    vec![
        Arc::new(ReadTool::with_image_config(
            root.clone(),
            config.image_config,
        )),
        Arc::new(WriteTool::new(root.clone())),
        Arc::new(EditTool::new(root.clone())),
        Arc::new(BashTool::with_backend(root.clone(), shell_backend)),
        Arc::new(GlobTool::with_backend(
            root.clone(),
            Arc::clone(&search_backend),
        )),
        Arc::new(GrepTool::with_backend(root, search_backend)),
    ]
}

/// Canonical grouping of the base tool names by capability.
pub fn base_tool_groups() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        ("files", &["read", "write", "edit"]),
        ("search", &["glob", "grep"]),
        ("shell", &["bash"]),
    ]
}
