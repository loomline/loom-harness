//! Process-global environment / cwd integration tests for `loom-packages`.
//!
//! Isolated from `tests/integration/main.rs` so mutating process-wide
//! environment variables or working directory cannot race with concurrent tests.

#[path = "../integration/support/mod.rs"]
mod support;

mod registry;
