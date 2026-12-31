//! Process-global environment / cwd integration tests for `loom-mcp`.
//!
//! Isolated from `tests/integration/main.rs` so mutating process-wide
//! environment variables or working directory cannot race with concurrent tests.

mod stdio_hardening;
