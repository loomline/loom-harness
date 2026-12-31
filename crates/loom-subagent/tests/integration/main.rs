//! Consolidated integration test binary for `loom-subagent`.

mod support;

mod background;
mod background_bounds;
mod budget;
mod context_manifest;
mod context_manifest_attenuation;
mod definitions;
mod execution_isolation;
mod extension_isolation;
mod extension_registration;
mod host_integration;
mod input_media_forwarding;
mod lifecycle_races;
mod limits_and_timeout;
mod notifications;
mod parent_child;
mod return_budget;
mod runtime_hardening;
mod runtime_publication;
mod send_input_false_steer;
mod settings;
mod subagent_runtime;
mod tool_filter;
mod workflow_executor;
