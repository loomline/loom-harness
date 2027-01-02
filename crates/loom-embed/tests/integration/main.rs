//! Consolidated integration test binary for `loom-embed`.

#[cfg(feature = "app-server")]
mod app_server;
mod boundaries;
mod context_engineering;
#[cfg(all(feature = "extensions", feature = "scripting"))]
mod cross_runtime_conformance;
#[cfg(all(feature = "app-server", feature = "tools", feature = "tasks"))]
mod execution_contributors;
#[cfg(all(feature = "extensions", feature = "packages"))]
mod extension_host;
#[cfg(all(feature = "scripting", feature = "app-server"))]
mod extension_ui;
#[cfg(all(feature = "app-server", feature = "extensions"))]
mod hooks_factory_and_wake_errors;
mod in_memory_and_capabilities;
mod model_rewrite_exports;
#[cfg(feature = "app-server")]
mod multi_client_reconnect;
#[cfg(all(feature = "scripting", feature = "extensions"))]
mod multi_runtime_composite;
mod provider_factory;
mod session_persistence;
mod settled;
mod virtual_backends;
