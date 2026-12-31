//! Process-global environment / cwd integration tests for `loom-embed`.
//!
//! Isolated from `tests/integration/main.rs` so mutating process-wide
//! environment variables or working directory cannot race with concurrent tests.

#[cfg(all(feature = "app-server", feature = "mcp"))]
mod embedding;
