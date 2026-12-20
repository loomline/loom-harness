//! Offline fixture crate for a secondary host composed from harness crates.
//!
//! The integration tests build a host session from `loom-runtime`, `loom-ext`,
//! `loom-testing`, and `loom-layout` without depending on `loom-coding-agent`.
//! The optional `scripting` feature enables the Lua host loading smoke test
//! for the bundled `loom-goal` package.
