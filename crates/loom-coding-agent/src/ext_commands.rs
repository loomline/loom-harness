//! Shared `/ext` and `loom ext` request parsing, execution, consent outcomes,
//! and output formatting.

use std::path::{Path, PathBuf};

use loom_core::{ErrorKind, LoomError};
use loom_packages::{
    Consent, InstallOptions, LinkOptions, LockedPackage, PackageError, PackageInspection,
    PackageManager, PackageResult, PackageScope, inspect_package_with_validator,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtRequest {
    List {
        project: bool,
    },
    Search {
        query: String,
        project: bool,
    },
    Install {
        source: String,
        project: bool,
    },
    Remove {
        name: String,
        project: bool,
    },
    Update {
        name: Option<String>,
        project: bool,
    },
    Create {
        name: String,
        dir: Option<String>,
    },
    Test {
        path: String,
    },
    Inspect {
        target: String,
        project: bool,
    },
    Link {
        path: String,
        project: bool,
        developer_mode: bool,
    },
    Unlink {
        name: String,
        project: bool,
    },
    Rollback {
        name: String,
        project: bool,
    },
}

impl ExtRequest {
    pub(crate) fn is_mutation(&self) -> bool {
        !matches!(
            self,
            Self::List { .. }
                | Self::Search { .. }
                | Self::Inspect { .. }
                | Self::Test { .. }
                | Self::Create { .. }
        )
    }

    fn scope(&self) -> PackageScope {
        let project = match self {
            Self::List { project }
            | Self::Search { project, .. }
            | Self::Install { project, .. }
            | Self::Remove { project, .. }
            | Self::Update { project, .. }
            | Self::Inspect { project, .. }
            | Self::Link { project, .. }
            | Self::Unlink { project, .. }
            | Self::Rollback { project, .. } => *project,
            Self::Create { .. } | Self::Test { .. } => false,
        };
        if project {
            PackageScope::Project
        } else {
            PackageScope::User
        }
    }
}

pub(crate) enum OpOutcome {
    Done(String),
    ConsentRequired {
        added: Vec<String>,
        request: ExtRequest,
    },
}

pub(crate) fn repl_usage() -> String {
    [
        "usage: /ext list [--project]",
        "       /ext search <query> [--project]",
        "       /ext install <source|name[@version]> [--project]",
        "       /ext remove <name> [--project]",
        "       /ext update [name] [--project]",
        "       /ext create <name> [dir] ",
        "       /ext test <path>",
        "       /ext inspect <path|name> [--project]",
        "       /ext link <path> --developer-mode [--project|--user]",
        "       /ext unlink <name> [--project]",
        "       /ext rollback <name> [--project]",
    ]
    .join("\n")
}

pub(crate) struct ParsedExtTokens {
    pub(crate) command: Option<String>,
    pub(crate) positional: Vec<String>,
    pub(crate) project: bool,
    pub(crate) developer_mode: bool,
    pub(crate) dir: Option<String>,
}

/// Splits shared `/ext` tokens and flags. `--project` and `--user` are
/// accepted symmetrically; user is the default scope.
pub(crate) fn parse_shared_tokens(tokens: &[String]) -> Result<ParsedExtTokens, String> {
    let mut project = false;
    let mut user = false;
    let mut developer_mode = false;
    let mut dir = None;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        match token.as_str() {
            "--project" => project = true,
            "--user" => user = true,
            "--developer-mode" => developer_mode = true,
            "--dir" | "--path" => {
                let Some(value) = tokens.get(index + 1) else {
                    return Err(format!(
                        "{token} requires a directory path\n{}",
                        repl_usage()
                    ));
                };
                if value.trim().is_empty() || value.starts_with('-') {
                    return Err(format!(
                        "{token} requires a directory path\n{}",
                        repl_usage()
                    ));
                }
                dir = Some(value.clone());
                index += 1;
            }
            other if other.starts_with("--dir=") || other.starts_with("--path=") => {
                let value = other.split_once('=').map(|(_, value)| value).unwrap_or("");
                if value.trim().is_empty() {
                    return Err(format!("--dir requires a directory path\n{}", repl_usage()));
                }
                dir = Some(value.to_string());
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option `{other}`\n{}", repl_usage()));
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }
    if project && user {
        return Err(format!(
            "--project and --user are mutually exclusive\n{}",
            repl_usage()
        ));
    }
    let command = if positional.is_empty() {
        None
    } else {
        Some(positional.remove(0))
    };
    Ok(ParsedExtTokens {
        command,
        positional,
        project,
        developer_mode,
        dir,
    })
}

pub(crate) fn request_from_parsed(parsed: ParsedExtTokens) -> Result<Option<ExtRequest>, String> {
    let Some(command) = parsed.command else {
        if parsed.project || parsed.developer_mode || parsed.dir.is_some() {
            return Err(repl_usage());
        }
        return Ok(None);
    };
    let positional = parsed.positional;
    let project = parsed.project;
    let developer_mode = parsed.developer_mode;
    if developer_mode && command != "link" {
        return Err("--developer-mode is only valid with `link`".to_string());
    }
    if parsed.dir.is_some() && command != "create" {
        return Err("--dir is only valid with `create`".to_string());
    }
    let request = match command.as_str() {
        "list" => {
            if !positional.is_empty() {
                return Err(repl_usage());
            }
            ExtRequest::List { project }
        }
        "search" => {
            if positional.is_empty() {
                return Err("usage: /ext search <query> [--project]".to_string());
            }
            ExtRequest::Search {
                query: positional.join(" "),
                project,
            }
        }
        "install" => {
            if positional.len() != 1 {
                return Err("usage: /ext install <source|name[@version]> [--project]".to_string());
            }
            ExtRequest::Install {
                source: positional[0].clone(),
                project,
            }
        }
        "remove" => {
            if positional.len() != 1 {
                return Err("usage: /ext remove <name> [--project]".to_string());
            }
            ExtRequest::Remove {
                name: positional[0].clone(),
                project,
            }
        }
        "update" => {
            if positional.len() > 1 {
                return Err("usage: /ext update [name] [--project]".to_string());
            }
            ExtRequest::Update {
                name: positional.first().cloned(),
                project,
            }
        }
        "create" => {
            if positional.is_empty() || positional.len() > 2 {
                return Err("usage: /ext create <name> [dir]".to_string());
            }
            if parsed.dir.is_some() && positional.len() == 2 {
                return Err("`create` takes a destination directory once".to_string());
            }
            let dir = parsed.dir.or_else(|| positional.get(1).cloned());
            ExtRequest::Create {
                name: positional[0].clone(),
                dir,
            }
        }
        "test" => {
            if positional.len() != 1 {
                return Err("usage: /ext test <path>".to_string());
            }
            ExtRequest::Test {
                path: positional[0].clone(),
            }
        }
        "inspect" => {
            if positional.len() != 1 {
                return Err("usage: /ext inspect <path|name> [--project]".to_string());
            }
            ExtRequest::Inspect {
                target: positional[0].clone(),
                project,
            }
        }
        "link" => {
            if positional.len() != 1 {
                return Err(
                    "usage: /ext link <path> --developer-mode [--project|--user]".to_string(),
                );
            }
            ExtRequest::Link {
                path: positional[0].clone(),
                project,
                developer_mode,
            }
        }
        "unlink" => {
            if positional.len() != 1 {
                return Err("usage: /ext unlink <name> [--project]".to_string());
            }
            ExtRequest::Unlink {
                name: positional[0].clone(),
                project,
            }
        }
        "rollback" => {
            if positional.len() != 1 {
                return Err("usage: /ext rollback <name> [--project]".to_string());
            }
            ExtRequest::Rollback {
                name: positional[0].clone(),
                project,
            }
        }
        other => {
            return Err(format!("unknown /ext command `{other}`\n{}", repl_usage()));
        }
    };
    Ok(Some(request))
}

pub(crate) fn parse_repl_request(arg: &str) -> Result<Option<ExtRequest>, String> {
    let tokens: Vec<String> = arg.split_whitespace().map(str::to_string).collect();
    let parsed = parse_shared_tokens(&tokens)?;
    request_from_parsed(parsed)
}

fn format_capabilities(capabilities: &[String]) -> String {
    if capabilities.is_empty() {
        "none".to_string()
    } else {
        capabilities.join(", ")
    }
}

fn format_list(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_string()
    } else {
        items.join(", ")
    }
}

fn format_locked(package: &LockedPackage, scope: PackageScope, path: &Path) -> String {
    format!(
        "{} {} {} capabilities={} path={}",
        scope.as_str(),
        package.name,
        package.version,
        format_capabilities(&package.capabilities),
        path.display()
    )
}

fn scope_root(manager: &PackageManager, scope: PackageScope) -> PathBuf {
    match scope {
        PackageScope::User => manager.user_package_dir().to_path_buf(),
        PackageScope::Project => manager.config().project_root.clone(),
    }
}

fn list_packages(manager: &PackageManager, project: bool) -> PackageResult<OpOutcome> {
    let mut lines = Vec::new();
    if project {
        for package in manager.list_scope(PackageScope::Project)? {
            let path = package.effective_dir(manager.package_dir(PackageScope::Project)?);
            lines.push(format_locked(&package, PackageScope::Project, &path));
        }
    } else {
        for package in manager.list_scope(PackageScope::User)? {
            let path = package.effective_dir(manager.user_package_dir());
            lines.push(format_locked(&package, PackageScope::User, &path));
        }
        if manager.config().project_trusted {
            for package in manager.list_scope(PackageScope::Project)? {
                let path = package.effective_dir(manager.package_dir(PackageScope::Project)?);
                lines.push(format_locked(&package, PackageScope::Project, &path));
            }
        }
    }
    if lines.is_empty() {
        lines.push("no packages installed".to_string());
    }
    Ok(OpOutcome::Done(lines.join("\n")))
}

async fn search_packages(
    manager: &PackageManager,
    query: &str,
    project: bool,
) -> PackageResult<OpOutcome> {
    if project {
        manager.package_dir(PackageScope::Project)?;
    }
    let matches = manager.search(query).await?;
    if matches.is_empty() {
        return Ok(OpOutcome::Done(format!("no packages match `{query}`")));
    }
    let lines: Vec<String> = matches
        .into_iter()
        .map(|package| {
            let versions = if package.versions.is_empty() {
                "no versions".to_string()
            } else {
                package
                    .versions
                    .iter()
                    .map(|version| version.version.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            match package.description {
                Some(description) if !description.is_empty() => {
                    format!("{} ({versions}) - {description}", package.name)
                }
                _ => format!("{} ({versions})", package.name),
            }
        })
        .collect();
    Ok(OpOutcome::Done(lines.join("\n")))
}

fn create_scaffold(name: &str, dir: Option<&str>) -> Result<PathBuf, LoomError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid package name `{name}`: use ASCII letters, digits, `-`, and `_`"),
        ));
    }
    let target = match dir {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir()
            .map_err(|error| {
                LoomError::config(format!("failed to determine current directory: {error}"))
            })?
            .join(name),
    };
    if target.exists() {
        return Err(LoomError::config(format!(
            "destination `{}` already exists",
            target.display()
        )));
    }
    std::fs::create_dir_all(&target).map_err(|error| {
        LoomError::config(format!(
            "failed to create package directory `{}`: {error}",
            target.display()
        ))
    })?;
    let manifest = format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"Loom extension package `{name}`\"\nconfig_schema = \"config.schema.json\"\n"
    );
    let main_lua = format!(
        "-- {name} extension package\n-- Register tools, hooks, commands, providers, or resources here.\n"
    );
    let schema =
        "{\n  \"type\": \"object\",\n  \"properties\": {},\n  \"additionalProperties\": false\n}\n";
    let files = [
        ("manifest.toml", manifest),
        ("main.lua", main_lua),
        ("config.schema.json", schema.to_string()),
    ];
    for (file, content) in files {
        std::fs::write(target.join(file), content).map_err(|error| {
            LoomError::config(format!(
                "failed to write `{}`: {error}",
                target.join(file).display()
            ))
        })?;
    }
    Ok(target)
}

fn format_inspection(inspection: &PackageInspection) -> String {
    let provenance = match &inspection.provenance {
        Some(provenance) => {
            serde_json::to_string(provenance).unwrap_or_else(|_| "unavailable".to_string())
        }
        None => "none".to_string(),
    };
    let source = inspection.source.as_deref().unwrap_or("none");
    let mut lines = vec![
        format!("package: {} {}", inspection.name, inspection.version),
        format!("root: {}", inspection.root.display()),
        format!(
            "manifest: entry={} api_version={} description={}",
            inspection.entry.as_deref().unwrap_or("none"),
            inspection.api_version.as_deref().unwrap_or("default"),
            inspection.description.as_deref().unwrap_or("none")
        ),
        format!(
            "capabilities: {}",
            format_capabilities(&inspection.capabilities)
        ),
        format!("requires: {}", format_list(&inspection.requires)),
        format!("skills: {}", format_list(&inspection.skills)),
        format!("prompts: {}", format_list(&inspection.prompts)),
        format!("themes: {}", format_list(&inspection.themes)),
        format!("subagents: {}", format_list(&inspection.subagents)),
        format!(
            "resource_filters: {}",
            format_list(&inspection.resource_filters)
        ),
        format!(
            "metadata: homepage={} repository={} license={} changelog={}",
            inspection.metadata.homepage.as_deref().unwrap_or("none"),
            inspection.metadata.repository.as_deref().unwrap_or("none"),
            inspection.metadata.license.as_deref().unwrap_or("none"),
            inspection.metadata.changelog.as_deref().unwrap_or("none"),
        ),
        format!(
            "host_compat: min={} max={} max_api={}",
            inspection
                .host_compat
                .as_ref()
                .and_then(|compat| compat.min_host_version.as_deref())
                .unwrap_or("none"),
            inspection
                .host_compat
                .as_ref()
                .and_then(|compat| compat.max_host_version.as_deref())
                .unwrap_or("none"),
            inspection
                .host_compat
                .as_ref()
                .and_then(|compat| compat.max_api_version.as_deref())
                .unwrap_or("none"),
        ),
        format!("depends_on: {}", format_list(&inspection.depends_on)),
        format!(
            "config_schema: {}",
            inspection.config_schema.as_deref().unwrap_or("none")
        ),
        format!("digest: {}", inspection.digest),
        format!("source: {source}"),
        format!("provenance: {provenance}"),
    ];
    if let Some(linked) = inspection.linked {
        lines.push(format!("linked: {linked}"));
    }
    lines.join("\n")
}

fn inspect_path(path: &Path, manager: &PackageManager) -> PackageResult<PackageInspection> {
    inspect_package_with_validator(
        path,
        &manager.config().host_capabilities,
        manager.validator(),
    )
}

fn inspect_installed(
    manager: &PackageManager,
    name: &str,
    project: bool,
) -> PackageResult<PackageInspection> {
    let scopes: Vec<PackageScope> = if project {
        vec![PackageScope::Project]
    } else if manager.config().project_trusted {
        vec![PackageScope::User, PackageScope::Project]
    } else {
        vec![PackageScope::User]
    };
    for scope in scopes {
        let packages = manager.list_scope(scope)?;
        if let Some(entry) = packages.iter().find(|entry| entry.name == name) {
            let root = scope_root(manager, scope);
            let dir = entry.effective_dir(&root);
            let inspection = inspect_path(&dir, manager)?.with_lock_metadata(
                Some(entry.source.clone()),
                entry.provenance.clone(),
                entry.linked,
            );
            return Ok(inspection);
        }
    }
    Err(LoomError::new(
        ErrorKind::NotFound,
        format!("package `{name}` is not installed"),
    )
    .into())
}

/// Runs one package request with the supplied consent. Returns
/// [`OpOutcome::ConsentRequired`] carrying the request again when newly added
/// capabilities were not all approved.
pub(crate) async fn execute_request(
    manager: &PackageManager,
    request: ExtRequest,
    consent: Consent,
) -> Result<OpOutcome, LoomError> {
    let original = request.clone();
    let scope = request.scope();
    let outcome: PackageResult<OpOutcome> = match request {
        ExtRequest::List { project } => list_packages(manager, project),
        ExtRequest::Search { query, project } => search_packages(manager, &query, project).await,
        ExtRequest::Install { source, .. } => {
            let options = InstallOptions::new().with_consent(consent);
            manager
                .install(scope, &source, &options)
                .await
                .map(|package| {
                    let root = scope_root(manager, scope);
                    let path = package.installed_dir(&root);
                    OpOutcome::Done(format!(
                        "installed {} {} ({}) at {}",
                        package.name,
                        package.version,
                        scope.as_str(),
                        path.display()
                    ))
                })
        }
        ExtRequest::Remove { name, .. } => manager.remove(scope, &name).map(|package| {
            OpOutcome::Done(format!("removed {} ({})", package.name, scope.as_str()))
        }),
        ExtRequest::Update { name, .. } => manager
            .update(scope, name.as_deref(), &consent)
            .await
            .map(|updated| {
                if updated.is_empty() {
                    OpOutcome::Done("nothing to update".to_string())
                } else {
                    let root = scope_root(manager, scope);
                    let lines: Vec<String> = updated
                        .iter()
                        .map(|package| {
                            let path = package.installed_dir(&root);
                            format!(
                                "updated {} {} ({}) at {}",
                                package.name,
                                package.version,
                                scope.as_str(),
                                path.display()
                            )
                        })
                        .collect();
                    OpOutcome::Done(lines.join("\n"))
                }
            }),
        ExtRequest::Create { name, dir } => create_scaffold(&name, dir.as_deref())
            .map(|path| {
                OpOutcome::Done(format!(
                    "created {} at {}",
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&name),
                    path.display()
                ))
            })
            .map_err(PackageError::from),
        ExtRequest::Test { path } => {
            let path = path.strip_prefix("local:").unwrap_or(&path);
            inspect_path(Path::new(path), manager).map(|inspection| {
                OpOutcome::Done(format!(
                    "valid package {} {}\n{}",
                    inspection.name,
                    inspection.version,
                    format_inspection(&inspection)
                ))
            })
        }
        ExtRequest::Inspect { target, project } => {
            let target_path = target.strip_prefix("local:").unwrap_or(&target);
            let candidate = Path::new(target_path);
            let inspection = if candidate.is_dir() {
                inspect_path(candidate, manager)?
            } else {
                inspect_installed(manager, target_path, project)?
            };
            Ok(OpOutcome::Done(format_inspection(&inspection)))
        }
        ExtRequest::Link {
            path,
            developer_mode,
            ..
        } => {
            let path = path.strip_prefix("local:").unwrap_or(&path);
            let options = LinkOptions::new().with_developer_mode(developer_mode);
            manager
                .link_local(scope, path, Path::new(path), &options, &consent)
                .map(|entry| {
                    OpOutcome::Done(format!(
                        "linked {} {} ({}) from {}",
                        entry.name,
                        entry.version,
                        scope.as_str(),
                        entry.local_path.as_deref().unwrap_or(path)
                    ))
                })
        }
        ExtRequest::Unlink { name, .. } => manager.unlink_local(scope, &name).and_then(|removed| {
            if removed {
                Ok(OpOutcome::Done(format!(
                    "unlinked {} ({})",
                    name,
                    scope.as_str()
                )))
            } else {
                Err(LoomError::new(
                    ErrorKind::NotFound,
                    format!(
                        "package `{name}` is not linked in the {} scope",
                        scope.as_str()
                    ),
                )
                .into())
            }
        }),
        ExtRequest::Rollback { name, .. } => manager.rollback(scope, &name).map(|entry| {
            let root = scope_root(manager, scope);
            let path = entry.installed_dir(&root);
            OpOutcome::Done(format!(
                "rolled back {} to {} ({}) at {}",
                entry.name,
                entry.version,
                scope.as_str(),
                path.display()
            ))
        }),
    };
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(PackageError::ConsentRequired { added }) => Ok(OpOutcome::ConsentRequired {
            added,
            request: original,
        }),
        Err(error) => Err(error.into_loom_error()),
    }
}
