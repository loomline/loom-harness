//! Consolidated integration test binary for `loom-runtime`.

#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod extension_support;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod seam_support;
mod session_support;

#[cfg(feature = "extensions")]
mod abi_services;
#[cfg(feature = "app-server")]
mod app_server_protocol;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod atomic_extension_reload;
mod branch_persistence;
mod capability_health;
mod command_registry;
mod compaction_and_error_report;
mod compaction_extension_invariants;
mod compaction_suffix_and_hooks;
#[cfg(feature = "app-server")]
mod composable_contributors;
mod composite_catalog_routing;
mod config_and_revocation;
mod config_catalog;
mod context_and_prompt;
mod context_budget_s3;
mod context_budget_validation;
mod context_cache_policy;
#[cfg(feature = "extensions")]
mod context_observability_and_usage;
mod context_pressure_and_telemetry;
mod context_projection;
mod context_projection_invariants;
mod context_projector_standalone;
mod context_provenance_antiloop;
mod context_tools;
mod context_window_alignment;
#[cfg(feature = "extensions")]
mod custom_resources_hardening;
#[cfg(feature = "app-server")]
mod custom_resources_themes_model_switch;
mod error_evidence;
mod error_evidence_tail_batch;
mod execution_persistence;
#[cfg(feature = "extensions")]
mod extension_jobs_write_failure;
#[cfg(feature = "packages")]
mod extensions_packages;
#[cfg(feature = "extensions")]
mod extensions_session;
mod input_media_preflight;
mod loop_guard_lifecycle;
mod mcp_catalog_generation;
#[cfg(feature = "mcp")]
mod mcp_commands;
#[cfg(feature = "mcp")]
mod mcp_config;
#[cfg(feature = "mcp")]
mod mcp_lifecycle;
#[cfg(feature = "mcp")]
mod mcp_manager;
#[cfg(feature = "mcp")]
mod mcp_oauth;
#[cfg(feature = "mcp")]
mod mcp_session;
#[cfg(feature = "app-server")]
mod model_provider_switch;
#[cfg(feature = "packages")]
mod package_skill_integrity;
#[cfg(all(feature = "extensions", feature = "mcp"))]
mod paths_and_services;
mod permission_live_and_grants;
mod project_trust_store;
mod provider;
mod rebuild_lease_hygiene;
mod replay_safe_continuation;
mod resource_reload;
#[cfg(all(feature = "extensions", feature = "app-server"))]
mod run_lifecycle;
#[cfg(feature = "app-server")]
mod runtime_app_server;
#[cfg(all(
    feature = "extensions",
    feature = "packages",
    feature = "mcp",
    feature = "app-server"
))]
mod runtime_capabilities;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod runtime_extension_host;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod runtime_extension_runtime;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod runtime_extension_session;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod runtime_extension_turn;
mod runtime_lifecycle_hooks_and_usage;
mod runtime_tasks_bridge;
mod security_erasure;
mod security_erasure_partial;
mod session_basic;
mod session_cancel;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod session_extensions;
#[cfg(feature = "extensions")]
mod session_log_live_events;
mod session_model;
mod session_ops;
mod session_permissions;
mod session_prompt;
mod session_resume;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod session_seams_extensions;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod session_seams_lifecycle;
#[cfg(all(
    feature = "extensions",
    feature = "packages",
    feature = "mcp",
    feature = "app-server"
))]
mod session_seams_mcp_path;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod session_seams_rebuild;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod session_seams_reset;
#[cfg(all(feature = "extensions", feature = "packages", feature = "app-server"))]
mod session_seams_selection;
mod settle_boundary;
mod skill_cache_delivery_and_shutdown;
#[cfg(all(feature = "extensions", feature = "packages"))]
mod skills_layered_precedence;
mod skills_runtime;
mod skills_snapshot_lifecycle;
mod summarizer;
mod summarizer_lineage;
mod summarizer_provenance;
mod suspension_effective_arguments;
#[cfg(feature = "app-server")]
mod suspension_resume;
mod suspension_resume_invariants;
mod tool_search;
mod tool_search_bm25;
mod tools_middleware_permission;
mod turn_timing;
#[cfg(all(feature = "app-server", feature = "extensions"))]
mod ui_bridge_isolation;
mod unconfigured_provider;
#[cfg(all(feature = "app-server", feature = "tasks"))]
mod wake_isolation_and_idle;
mod workdir_permission;
