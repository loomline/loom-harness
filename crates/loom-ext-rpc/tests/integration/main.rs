//! Consolidated integration test binary for `loom-ext-rpc`.

mod common;

mod abi_adapter;
mod config_and_events;
mod handshake_and_tools;
mod lease_cancel_and_stream;
mod lifecycle;
mod middleware_capabilities;
mod resources_and_discovery;
mod rpc_parity;
mod service_invoke_isolation;
mod settle_boundary_and_complete;
mod suspension;
mod wire_parity_and_matcher;
