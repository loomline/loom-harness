//! `/mcp` command handling.

use std::path::{Path, PathBuf};

use loom_core::LoomError;

use super::McpCommandOutcome;
use super::config::{
    McpServerConfig, add_user_server, config_error, load_mcp_file, remove_user_server,
    set_user_server_disabled, validate_server_names,
};
use super::manager::McpManager;

fn config_snapshot(path: &Path) -> Result<Option<Vec<u8>>, LoomError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(config_error(format!(
            "failed to read MCP config `{}`: {error}",
            path.display()
        ))),
    }
}

fn restore_config(path: &Path, previous: &Option<Vec<u8>>) -> std::io::Result<()> {
    match previous {
        Some(bytes) => std::fs::write(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

impl McpManager {
    /// Reloads settings after a config file mutation; a reload failure must not
    /// leave a config file that breaks later sessions, so restore the snapshot.
    fn reload_or_restore(
        &mut self,
        path: &Path,
        previous: &Option<Vec<u8>>,
    ) -> Result<(), LoomError> {
        match self.reload() {
            Ok(()) => Ok(()),
            Err(error) => match restore_config(path, previous) {
                Ok(()) => Err(error),
                Err(restore_error) => Err(config_error(format!(
                    "{error}; failed to restore MCP config `{}`: {restore_error}",
                    path.display()
                ))),
            },
        }
    }

    /// Path of the trusted project config defining `name`, if any. Project
    /// entries override user entries, so edits must target this file.
    fn project_server_path(&self, name: &str) -> Result<Option<PathBuf>, LoomError> {
        if !self.project_trusted() {
            return Ok(None);
        }
        let Some(path) = self.project_config_path() else {
            return Ok(None);
        };
        let path = path.to_path_buf();
        match load_mcp_file(&path)? {
            Some(settings) if settings.servers.contains_key(name) => Ok(Some(path)),
            _ => Ok(None),
        }
    }

    fn ensure_file_backed(&self) -> Result<(), LoomError> {
        if matches!(self.config(), crate::mcp::McpConfig::Settings(_)) {
            return Err(config_error(
                "MCP settings are injected; file-backed /mcp commands are unavailable",
            ));
        }
        Ok(())
    }

    /// Handle `/mcp [list|connect|add|remove|disable|enable|reload]`.
    pub async fn handle_command(&mut self, arg: &str) -> Result<McpCommandOutcome, LoomError> {
        let arg = arg.trim();
        let (sub, rest) = match arg.split_once(char::is_whitespace) {
            Some((sub, rest)) => (sub, rest.trim()),
            None => (arg, ""),
        };
        match sub {
            "" | "list" => {
                // In Eager mode preserve connecting on list; in OnDemand and
                // Background modes never force-connect idle servers.
                let changed = if self.connect_policy() == super::McpConnectPolicy::Eager {
                    self.ensure_ready().await
                } else {
                    self.poll_ready_nonblocking()
                };
                Ok(McpCommandOutcome {
                    output: self.status_text(),
                    changed,
                })
            }
            "connect" => self.command_connect(rest).await,
            "reload" => {
                let reconnect_names = self.reload_diff()?;
                match self.connect_policy() {
                    super::McpConnectPolicy::Eager => {
                        let _ = self.ensure_ready().await;
                    }
                    super::McpConnectPolicy::Background => {
                        let _ = self.poll_ready_nonblocking();
                    }
                    super::McpConnectPolicy::OnDemand => {
                        if !reconnect_names.is_empty() {
                            let cancel = loom_core::CancellationToken::new();
                            let _ = self.connect_servers(&reconnect_names, &cancel).await;
                        }
                    }
                }
                let hint = self
                    .config_hint_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "configured MCP sources".to_string());
                Ok(McpCommandOutcome {
                    output: format!("reloaded MCP servers from {hint}\n{}", self.status_text()),
                    changed: true,
                })
            }
            "add" => self.command_add(rest).await,
            "remove" => self.command_remove(rest).await,
            "disable" => self.command_set_disabled(rest, true).await,
            "enable" => self.command_set_disabled(rest, false).await,
            other => Err(config_error(format!(
                "unknown /mcp subcommand: {other}; usage: /mcp [list|connect [name]|add <name> <json>|remove <name>|disable <name>|enable <name>|reload]"
            ))),
        }
    }

    async fn command_connect(&mut self, rest: &str) -> Result<McpCommandOutcome, LoomError> {
        let name = rest.trim();
        let cancel = loom_core::CancellationToken::new();
        let changed = if name.is_empty() {
            self.connect_all(&cancel).await
        } else {
            if !self.settings().servers.contains_key(name) {
                return Err(config_error(format!("unknown MCP server: {name}")));
            }
            self.connect_servers(&[name.to_string()], &cancel).await
        };
        Ok(McpCommandOutcome {
            output: self.status_text(),
            changed,
        })
    }

    async fn command_add(&mut self, rest: &str) -> Result<McpCommandOutcome, LoomError> {
        let (name, json) = rest
            .split_once(char::is_whitespace)
            .map(|(name, json)| (name.trim(), json.trim()))
            .filter(|(name, json)| !name.is_empty() && !json.is_empty())
            .ok_or_else(|| config_error("usage: /mcp add <name> <json>"))?;
        let config: McpServerConfig = serde_json::from_str(json).map_err(|error| {
            config_error(format!("invalid MCP server `{name}` config: {error}"))
        })?;
        self.ensure_file_backed()?;
        if let Some(project_path) = self.project_server_path(name)? {
            return Err(config_error(format!(
                "MCP server `{name}` is defined in project config `{}`; edit or remove it there",
                project_path.display()
            )));
        }
        let Some(path) = self.user_config_path().map(Path::to_path_buf) else {
            return Err(config_error(format!(
                "no user config directory configured; cannot add MCP server `{name}`"
            )));
        };
        // Validate against the effective merged settings (user plus trusted
        // project) so a namespace collision with a project server is rejected
        // before the user file is written.
        let mut candidate = self.settings().clone();
        candidate.servers.insert(name.to_string(), config.clone());
        validate_server_names(&candidate)?;
        let previous = config_snapshot(&path)?;
        let replaced = add_user_server(&path, name, &config)?;
        self.reload_or_restore(&path, &previous)?;
        let _ = self.ensure_ready().await;
        let action = if replaced { "replaced" } else { "added" };
        Ok(McpCommandOutcome {
            output: format!(
                "{action} MCP server `{name}` in {}\n{}",
                path.display(),
                self.status_text()
            ),
            changed: true,
        })
    }

    async fn command_remove(&mut self, rest: &str) -> Result<McpCommandOutcome, LoomError> {
        let name = rest.trim();
        if name.is_empty() {
            return Err(config_error("usage: /mcp remove <name>"));
        }
        self.ensure_file_backed()?;
        if !self.settings().servers.contains_key(name) {
            return Err(config_error(format!("unknown MCP server: {name}")));
        }
        if !self.base_settings().servers.contains_key(name)
            && self.extension_servers().contains_key(name)
        {
            return Ok(McpCommandOutcome {
                output: format!(
                    "MCP server `{name}` is contributed by an extension, not in user config; nothing removed"
                ),
                changed: false,
            });
        }
        let Some(path) = self.user_config_path().map(Path::to_path_buf) else {
            return Ok(McpCommandOutcome {
                output: format!(
                    "MCP server `{name}` is defined in project config, not in user config; nothing removed"
                ),
                changed: false,
            });
        };
        let previous = config_snapshot(&path)?;
        let removed = remove_user_server(&path, name)?;
        if !removed {
            return Ok(McpCommandOutcome {
                output: format!(
                    "MCP server `{name}` is defined in project config, not in {}; nothing removed",
                    path.display()
                ),
                changed: false,
            });
        }
        self.reload_or_restore(&path, &previous)?;
        let _ = self.ensure_ready().await;
        Ok(McpCommandOutcome {
            output: format!(
                "removed MCP server `{name}` from {}\n{}",
                path.display(),
                self.status_text()
            ),
            changed: true,
        })
    }

    async fn command_set_disabled(
        &mut self,
        rest: &str,
        disabled: bool,
    ) -> Result<McpCommandOutcome, LoomError> {
        let name = rest.trim();
        if name.is_empty() {
            return Err(config_error("usage: /mcp disable|enable <name>"));
        }
        let Some(effective) = self.settings().servers.get(name).cloned() else {
            return Err(config_error(format!("unknown MCP server: {name}")));
        };
        self.ensure_file_backed()?;
        let path = match self.project_server_path(name)? {
            Some(path) => path,
            None => self
                .user_config_path()
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    config_error(format!(
                        "no user config directory configured; cannot modify MCP server `{name}`"
                    ))
                })?,
        };
        let previous = config_snapshot(&path)?;
        set_user_server_disabled(&path, name, disabled, Some(&effective))?;
        self.reload_or_restore(&path, &previous)?;
        let _ = self.ensure_ready().await;
        let applied = self
            .settings()
            .servers
            .get(name)
            .is_some_and(|config| config.disabled == disabled);
        if !applied {
            let state = if disabled { "enabled" } else { "disabled" };
            return Err(config_error(format!(
                "MCP server `{name}` remains {state} after editing {}; check for a conflicting config entry",
                path.display()
            )));
        }
        let verb = if disabled { "disabled" } else { "enabled" };
        Ok(McpCommandOutcome {
            output: format!(
                "{verb} MCP server `{name}` in {}\n{}",
                path.display(),
                self.status_text()
            ),
            changed: true,
        })
    }
}
