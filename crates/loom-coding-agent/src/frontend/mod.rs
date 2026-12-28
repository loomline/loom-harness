//! Thin frontends layered over the coding-agent runtime: terminal UI, line
//! REPL, headless CLI, `/ext` CLI, rendering, and the app-server process entry.
//!
//! Runtime modules (`session`, `config`, `tools`, `extensions`, `builtins`,
//! `mcp`, `packages`, `permission`, `prompt`) never depend on these modules.

pub mod agents_cli;
pub mod app_server;
pub mod cli;
pub mod cli_args;
pub mod connections;
pub mod ext_cli;
pub use crate::ext_commands;
pub mod headless;
pub mod project_onboarding;
pub mod render;
pub mod repl;
pub(crate) mod repl_ui;
pub mod setup_cli;
pub mod trust_cli;
pub mod tui;
pub mod tui_history;

pub mod tool_renderers;
pub mod welcome;
