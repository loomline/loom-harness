//! Consolidated integration test binary for `loom-script`.

mod abi_adapter;
mod capabilities;
mod command_and_lifecycle_parity;
mod config_injection;
mod custom_points;
mod examples_packages;
mod isolated_parity;
mod lua_parity;
mod lua_stubs;
mod lua_surface_drift;
mod nested_deadline;
mod package_validator;
mod resources;
mod sandbox_and_shutdown;
mod sandbox_limits;
mod settle_boundary_and_complete;
mod stale;
mod suspension;
mod tool_ecosystem_metadata;
mod wire_parity_and_matcher;
mod workflow_runner;
