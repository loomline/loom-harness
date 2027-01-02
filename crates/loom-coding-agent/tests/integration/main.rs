//! Consolidated integration test binary for `loom-coding-agent`.

#[path = "../app_server_support/mod.rs"]
mod app_server_support;
mod extension_ecosystem_common;
mod host_assembly_support;
mod session_metadata_common;
#[path = "../subagent_support/mod.rs"]
mod subagent_support;
mod tui_goal_support;
mod tui_support;

mod app_server_attachment_processing;
mod app_server_e2e;
mod app_server_errors;
mod app_server_flows;
mod app_server_history;
mod app_server_subsession_control;
mod app_server_subsessions;
mod app_server_usage;
mod app_server_user_messages;
mod ask_user;
mod async_session_store;
mod attachments;
mod backend_methods;
mod background_tasks;
mod bash_streaming;
mod builtin_replacement_policy;
mod builtins;
#[cfg(feature = "scripting")]
mod builtins_scripting;
#[cfg(feature = "scripting")]
mod bundled_boost;
#[cfg(feature = "scripting")]
mod bundled_swarm;
#[cfg(feature = "scripting")]
mod bundled_swarm_session;
#[cfg(feature = "scripting")]
mod bundled_teamwork;
#[cfg(feature = "scripting")]
mod bundled_teamwork_guards;
mod cli_overrides;
mod collapse_host_assembly;
mod commands_and_child_media;
mod compaction_cancel;
mod compaction_host_and_subagent_hooks;
mod compaction_summary_hooks;
mod config;
mod config_settings;
mod context_files;
mod context_s0_plan_compaction;
mod custom_providers;
mod e2e;
mod e2e_resume_fork;
mod e2e_tools;
mod ext_cli;
mod ext_repl;
mod extension_config;
#[cfg(feature = "scripting")]
mod extension_ecosystem_bus;
#[cfg(feature = "scripting")]
mod extension_ecosystem_cache;
#[cfg(feature = "scripting")]
mod extension_ecosystem_ephemeral;
#[cfg(feature = "scripting")]
mod extension_ecosystem_jobs;
#[cfg(feature = "scripting")]
mod extension_ecosystem_session;
mod extension_host;
#[cfg(feature = "scripting")]
mod extension_runtime_app_server;
mod extension_runtime_integration;
#[cfg(feature = "scripting")]
mod extension_runtime_scope;
#[cfg(feature = "scripting")]
mod extension_runtime_settled;
#[cfg(feature = "scripting")]
mod extension_ui;
#[cfg(feature = "scripting")]
mod extension_ui_descriptors;
#[cfg(feature = "scripting")]
mod extension_ui_descriptors_app_server;
mod file_mutation_lock;
mod headless;
mod headless_cli;
mod image_read;
mod mcp_config;
mod mcp_manager;
mod mcp_session;
mod media_pipeline;
#[cfg(feature = "scripting")]
mod model_provider_hooks;
mod native_builtins_abi;
mod packages;
mod permission_rules;
mod permissions_plan;
mod permissions_plan_ext;
mod plan_extension;
mod preturn_compaction_events;
mod project_trust_integration;
mod prompt_sections;
mod prompt_snapshot_effective;
mod provider_base_url_env;
#[cfg(feature = "scripting")]
mod provider_headers;
mod provider_request_flavor;
mod provider_switching;
mod repl;
mod repl_approval_display;
mod repl_e2e;
#[cfg(feature = "scripting")]
mod resources_discovery;
mod resume_thinking;
mod retry_pipeline;
#[cfg(feature = "scripting")]
mod scripting;
#[cfg(feature = "scripting")]
mod scripting_entries;
mod session;
#[cfg(feature = "scripting")]
mod session_content;
mod session_features;
mod session_integration;
#[cfg(feature = "scripting")]
mod session_metadata_content;
mod session_tool_finalization;
mod session_tree_switch;
mod skills_commands_and_config;
mod skills_compat;
mod subagent_background;
mod subagent_bindings;
mod subagent_budget;
mod subagent_child_events;
mod subagent_context_derivation;
mod subagent_context_lifecycle;
mod subagent_definitions;
mod subagent_delegate;
mod subagent_extension_definitions;
mod subagent_finalization;
mod subagent_host;
mod subagent_live_permissions;
mod subagent_manifest_isolation;
mod subagent_messaging;
mod subagent_model_rewrite;
mod subagent_parallel;
mod subagent_records;
mod subagent_send_outcomes;
mod subagent_skills;
mod subagent_slice1b;
mod subagent_slice2;
mod subagent_task_isolation;
mod subagent_worktree;
mod thinking_cost;
mod timeouts;
#[cfg(feature = "scripting")]
mod tool_ecosystem_session;
mod tool_renderers;
mod tool_search;
mod tools;
mod tools_bom;
mod tui_e2e;
mod tui_expansion_e2e;
#[cfg(feature = "scripting")]
mod tui_goal_e2e;
mod vim_config;
mod virtual_backends_and_shell;
