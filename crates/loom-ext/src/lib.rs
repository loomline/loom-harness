//! Pure, zero-I/O microkernel extension ABI for loom-harness.
//!
//! This crate defines the language-agnostic extension contracts shared across
//! native Rust extensions, scripting runtimes, out-of-process RPC adapters, and
//! host orchestrators. It carries no filesystem, network, Tokio runtime, layout,
//! session, or resource-loading dependencies: hosts own discovery, persistence,
//! and runtime lifecycle while implementing the traits declared in [`abi`].
//!
//! Both `loom_ext::abi::*` and `loom_ext::*` expose the same pure ABI surface.
//!
//! # Modules
//!
//! - [`abi::origin`]: Validated extension identifiers and explicit origin variants.
//! - [`abi::capability`]: Capability tokens, host capability sets, and grants.
//! - [`abi::manifest`]: Language-agnostic TOML manifest parsing, schema validation,
//!   version ranges, compatibility checks, and topological ordering.
//! - [`abi::scope`]: Execution scopes and fail-closed per-scope capability policies.
//! - [`abi::service`]: Structured host-service dispatch and standard service traits.
//! - [`abi::contribution`]: Typed extension contributions and open custom slots.
//! - [`abi::adapter`]: Unified async [`RuntimeAdapter`] and [`AdapterGeneration`].
//! - [`abi::policy`]: Declarative host-owned [`BuiltinPolicy`] and disable sets.
//! - [`abi::runtime_types`]: Runtime settings, wake inputs, and session-control requests.

pub mod abi;

pub use abi::*;
