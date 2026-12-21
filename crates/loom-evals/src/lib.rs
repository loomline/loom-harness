//! Offline evaluation harness built on `loom-testing`'s [`ScriptedProvider`].
//!
//! Scenarios are TOML files describing scripted model responses and assertions
//! about the resulting agent run. No network or runtime is required: the agent
//! loop is driven on `futures::executor::block_on`.

mod error;
mod runner;
mod scenario;
mod tools;

pub use error::EvalError;
pub use runner::{
    ProviderSetup, ScenarioHost, ScenarioResult, collect_toml_files, run_paths, run_paths_with,
    run_scenario, run_scenario_with,
};
pub use scenario::{Expect, ResponseSpec, Scenario, ToolCallSpec, load_scenario, parse_scenario};
pub use tools::{EchoTool, FailTool, builtin_tools};
