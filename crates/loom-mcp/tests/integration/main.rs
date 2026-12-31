//! Consolidated integration test binary for `loom-mcp`.

mod common;

mod client_hardening;
mod client_mock;
mod config;
mod http_sse_streaming;
mod http_transport;
mod oauth_store;
mod reconnect;
mod resources;
mod stdio_transport;
mod tool_adapter;
