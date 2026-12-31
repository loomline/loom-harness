//! Process-global environment / cwd integration tests for `loom-coding-agent`.
//!
//! Isolated from `tests/integration/main.rs` so mutating process-wide
//! environment variables or working directory cannot race with concurrent tests.

#[path = "../app_server_support/mod.rs"]
mod app_server_support;
mod env_guard;

mod app_server_approvals;
mod app_server_commands;
mod app_server_components;
#[cfg(feature = "scripting")]
mod bundled_goal;
mod extension_trust;
mod onboarding_integration;
mod session_contributors;
#[cfg(feature = "scripting")]
mod session_services;
mod tui_connections;
mod tui_frontend;
