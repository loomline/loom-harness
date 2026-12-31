//! Consolidated integration test binary for `loom-goal-tests`.

#[path = "../../../../crates/loom-coding-agent/tests/app_server_support/mod.rs"]
mod app_server_support;
mod goal_support;
#[path = "../../../../crates/loom-coding-agent/tests/subagent_support/mod.rs"]
mod subagent_support;

mod goal_app_server;
mod goal_branches;
mod goal_flows;
mod goal_loading;
mod goal_state;
mod goal_subagent;
mod goal_verifier;
