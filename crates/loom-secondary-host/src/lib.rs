//! Offline fixture crate for a secondary host composed from harness crates.
//!
//! The integration tests build host sessions from `loom-runtime`, `loom-ext`,
//! `loom-testing`, and `loom-layout` without depending on `loom-coding-agent`
//! or `loom-script`, using harness-only extension host fixtures.
