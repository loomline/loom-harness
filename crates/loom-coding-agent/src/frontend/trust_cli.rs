//! `loom trust` CLI subcommand for inspecting and managing persistent project
//! trust decisions stored in `<config_dir>/trust.json`.

use std::path::{Path, PathBuf};

use loom_runtime::TrustEntry;

use crate::config::{Config, default_config_dir, default_trust_store};
use crate::frontend::project_onboarding::scan_project_trust_inventory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustCliError {
    Usage(String),
    Failed(String),
}

pub fn usage() -> &'static str {
    "usage: loom trust [status [path] | add [path] | revoke [path] | list]"
}

/// Run `loom trust` using the default user config directory and current cwd.
pub fn run_trust(args: &[String]) -> Result<(), TrustCliError> {
    let config_dir = default_config_dir()
        .ok_or_else(|| TrustCliError::Failed("could not locate user config directory".into()))?;
    let cwd = std::env::current_dir().map_err(|error| {
        TrustCliError::Failed(format!("failed to determine current directory: {error}"))
    })?;
    let output = run_trust_with_config_dir(args, &config_dir, &cwd)?;
    if !output.is_empty() {
        println!("{output}");
    }
    Ok(())
}

/// Testable implementation parameterized by explicit `config_dir` and `cwd`.
pub fn run_trust_with_config_dir(
    args: &[String],
    config_dir: &Path,
    cwd: &Path,
) -> Result<String, TrustCliError> {
    let store = default_trust_store(Some(config_dir))
        .ok_or_else(|| TrustCliError::Failed("could not initialize trust store".into()))?;

    let first = args.first().map(String::as_str);
    match first {
        None | Some("status") => {
            if args.len() > 2 {
                return Err(TrustCliError::Usage(
                    "too many arguments for `status`".into(),
                ));
            }
            let target = resolve_target_path(args.get(1).map(String::as_str), cwd);
            let canonical = canonical_or_self(&target);
            let user_config_trusted = user_config_grants_trust(config_dir);
            let entry = store
                .get_entry(&canonical)
                .map_err(|error| TrustCliError::Failed(error.to_string()))?;
            let status = match (user_config_trusted, entry) {
                (true, _) => "trusted (config)".to_string(),
                (
                    false,
                    Some(TrustEntry {
                        path,
                        trusted: true,
                    }),
                ) => {
                    if path == canonical {
                        "trusted".to_string()
                    } else {
                        format!("trusted via {}", path.display())
                    }
                }
                (
                    false,
                    Some(TrustEntry {
                        path,
                        trusted: false,
                    }),
                ) => {
                    if path == canonical {
                        "untrusted (denied)".to_string()
                    } else {
                        format!("untrusted (denied via {})", path.display())
                    }
                }
                (false, None) => "untrusted".to_string(),
            };
            let inv = scan_project_trust_inventory(&canonical);
            if inv.has_any() {
                Ok(format!(
                    "workspace: {}\ntrust: {status}\nresources: {}",
                    canonical.display(),
                    inv.summary()
                ))
            } else {
                Ok(format!(
                    "workspace: {}\ntrust: {status}",
                    canonical.display()
                ))
            }
        }
        Some("-h") | Some("--help") => Ok(usage().to_string()),
        Some("add") => {
            if args.len() > 2 {
                return Err(TrustCliError::Usage("too many arguments for `add`".into()));
            }
            let target = resolve_target_path(args.get(1).map(String::as_str), cwd);
            let canonical = canonical_or_self(&target);
            store
                .set(&canonical, true)
                .map_err(|error| TrustCliError::Failed(error.to_string()))?;
            Ok(format!("trusted {}", canonical.display()))
        }
        Some("revoke") => {
            if args.len() > 2 {
                return Err(TrustCliError::Usage(
                    "too many arguments for `revoke`".into(),
                ));
            }
            let target = resolve_target_path(args.get(1).map(String::as_str), cwd);
            let canonical = canonical_or_self(&target);
            let removed = store
                .remove(&canonical)
                .map_err(|error| TrustCliError::Failed(error.to_string()))?;
            let remaining = store
                .get_entry(&canonical)
                .map_err(|error| TrustCliError::Failed(error.to_string()))?;
            let mut message = match remaining {
                Some(TrustEntry {
                    path: parent,
                    trusted: true,
                }) => {
                    store
                        .set(&canonical, false)
                        .map_err(|error| TrustCliError::Failed(error.to_string()))?;
                    format!(
                        "revoked trust for {} (explicit deny overrides trusted parent {})",
                        canonical.display(),
                        parent.display()
                    )
                }
                Some(TrustEntry {
                    path,
                    trusted: false,
                }) if !removed => format!(
                    "{} is already untrusted (denied via {})",
                    canonical.display(),
                    path.display()
                ),
                _ if removed => format!("revoked trust for {}", canonical.display()),
                _ => format!("{} was not trusted", canonical.display()),
            };
            if user_config_grants_trust(config_dir) {
                message.push_str(
                    "\nnote: user config.toml sets trust_project = true, which overrides trust.json",
                );
            }
            Ok(message)
        }
        Some("list") => {
            if args.len() > 1 {
                return Err(TrustCliError::Usage("too many arguments for `list`".into()));
            }
            let entries = store
                .list()
                .map_err(|error| TrustCliError::Failed(error.to_string()))?;
            if entries.is_empty() {
                return Ok("no project trust entries recorded".to_string());
            }
            let lines: Vec<String> = entries
                .into_iter()
                .map(|entry| {
                    let label = if entry.trusted { "trusted" } else { "denied " };
                    format!("{label}  {}", entry.path.display())
                })
                .collect();
            Ok(lines.join("\n"))
        }
        Some(other) => Err(TrustCliError::Usage(format!(
            "unknown subcommand `{other}`"
        ))),
    }
}

fn resolve_target_path(raw: Option<&str>, cwd: &Path) -> PathBuf {
    match raw {
        Some(value) => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        }
        None => cwd.to_path_buf(),
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn user_config_grants_trust(config_dir: &Path) -> bool {
    let user_path = config_dir.join("config.toml");
    Config::load_file(&user_path)
        .ok()
        .flatten()
        .is_some_and(|cfg| cfg.trust_project)
}
