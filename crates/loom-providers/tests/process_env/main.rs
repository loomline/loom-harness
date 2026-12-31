//! Process-global environment / cwd integration tests for `loom-providers`.
//!
//! Isolated from `tests/integration/main.rs` so mutating process-wide
//! environment variables or working directory cannot race with concurrent tests.

mod extensibility;
