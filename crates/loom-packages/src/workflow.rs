//! Reusable package-management use-case workflow for any host frontend.
//!
//! Encapsulates install, update, remove, link, unlink, rollback, inspect,
//! list, and search behind structured operations and reports with an optional
//! capability-diff consent hook.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{PackageError, PackageResult};
use crate::inspect::{PackageInspection, inspect_package_with_validator};
use crate::link::LinkOptions;
use crate::lockfile::LockedPackage;
use crate::manager::{InstallOptions, PackageManager};
use crate::policy::Consent;
use crate::registry::RegistryPackage;
use crate::scope::PackageScope;

/// Structured description of newly requested capabilities needing approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentSummary {
    pub operation: String,
    pub target: String,
    pub scope: PackageScope,
    pub added_capabilities: Vec<String>,
}

/// Host-agnostic package workflow command.
#[derive(Debug, Clone)]
pub enum PackageOperation {
    Install {
        scope: PackageScope,
        source: String,
        options: InstallOptions,
    },
    Update {
        scope: PackageScope,
        name: Option<String>,
        consent: Consent,
    },
    Remove {
        scope: PackageScope,
        name: String,
    },
    Link {
        scope: PackageScope,
        name_or_path: String,
        path: PathBuf,
        options: LinkOptions,
        consent: Consent,
    },
    Unlink {
        scope: PackageScope,
        name: String,
    },
    Rollback {
        scope: PackageScope,
        name: String,
    },
    Inspect {
        path: PathBuf,
    },
    List {
        scope: Option<PackageScope>,
    },
    Search {
        query: String,
    },
}

/// Structured result emitted by [`PackageWorkflow::execute`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PackageReport {
    Installed { package: LockedPackage },
    Updated { packages: Vec<LockedPackage> },
    Removed { package: LockedPackage },
    Linked { package: LockedPackage },
    Unlinked { name: String, removed: bool },
    RolledBack { package: LockedPackage },
    Inspected { inspection: Box<PackageInspection> },
    Listed { packages: Vec<LockedPackage> },
    Searched { packages: Vec<RegistryPackage> },
    ConsentRequired { summary: ConsentSummary },
}

type ConsentHandler = Arc<dyn Fn(&ConsentSummary) -> Consent + Send + Sync>;

/// Reusable orchestration wrapper around [`PackageManager`].
#[derive(Clone)]
pub struct PackageWorkflow {
    manager: Arc<PackageManager>,
    consent_handler: Option<ConsentHandler>,
}

impl PackageWorkflow {
    pub fn new(manager: Arc<PackageManager>) -> Self {
        Self {
            manager,
            consent_handler: None,
        }
    }

    /// Attaches a host-supplied consent hook invoked when an install, update,
    /// or re-link requests new capability tokens. If the returned consent does
    /// not approve every added token, [`PackageReport::ConsentRequired`] is
    /// returned without mutating state.
    pub fn with_consent_handler(
        mut self,
        handler: impl Fn(&ConsentSummary) -> Consent + Send + Sync + 'static,
    ) -> Self {
        self.consent_handler = Some(Arc::new(handler));
        self
    }

    pub fn manager(&self) -> &PackageManager {
        &self.manager
    }

    pub async fn execute(&self, operation: PackageOperation) -> PackageResult<PackageReport> {
        match operation {
            PackageOperation::Install {
                scope,
                source,
                options,
            } => self.install(scope, &source, &options).await,
            PackageOperation::Update {
                scope,
                name,
                consent,
            } => self.update(scope, name.as_deref(), &consent).await,
            PackageOperation::Remove { scope, name } => {
                let package = self.manager.remove(scope, &name)?;
                Ok(PackageReport::Removed { package })
            }
            PackageOperation::Link {
                scope,
                name_or_path,
                path,
                options,
                consent,
            } => self.link(scope, &name_or_path, &path, &options, &consent),
            PackageOperation::Unlink { scope, name } => {
                let removed = self.manager.unlink_local(scope, &name)?;
                Ok(PackageReport::Unlinked { name, removed })
            }
            PackageOperation::Rollback { scope, name } => {
                let package = self.manager.rollback(scope, &name)?;
                Ok(PackageReport::RolledBack { package })
            }
            PackageOperation::Inspect { path } => {
                let inspection = inspect_package_with_validator(
                    &path,
                    &self.manager.config().host_capabilities,
                    self.manager.validator(),
                )?;
                Ok(PackageReport::Inspected {
                    inspection: Box::new(inspection),
                })
            }
            PackageOperation::List { scope } => {
                let packages = match scope {
                    Some(scope) => self.manager.list_scope(scope)?,
                    None => self.manager.list()?,
                };
                Ok(PackageReport::Listed { packages })
            }
            PackageOperation::Search { query } => {
                let packages = self.manager.search(&query).await?;
                Ok(PackageReport::Searched { packages })
            }
        }
    }

    pub async fn install(
        &self,
        scope: PackageScope,
        source: &str,
        options: &InstallOptions,
    ) -> PackageResult<PackageReport> {
        match self.manager.install(scope, source, options).await {
            Ok(package) => Ok(PackageReport::Installed { package }),
            Err(PackageError::ConsentRequired { added }) => {
                let summary = ConsentSummary {
                    operation: "install".to_string(),
                    target: source.to_string(),
                    scope,
                    added_capabilities: added,
                };
                let Some(merged) = self.prompt_consent(options.consent(), &summary) else {
                    return Ok(PackageReport::ConsentRequired { summary });
                };
                let retry_options = options.clone().with_consent(merged);
                match self.manager.install(scope, source, &retry_options).await {
                    Ok(package) => Ok(PackageReport::Installed { package }),
                    Err(PackageError::ConsentRequired { added }) => {
                        Ok(PackageReport::ConsentRequired {
                            summary: ConsentSummary {
                                operation: "install".to_string(),
                                target: source.to_string(),
                                scope,
                                added_capabilities: added,
                            },
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    pub async fn update(
        &self,
        scope: PackageScope,
        name: Option<&str>,
        consent: &Consent,
    ) -> PackageResult<PackageReport> {
        match self.manager.update(scope, name, consent).await {
            Ok(packages) => Ok(PackageReport::Updated { packages }),
            Err(PackageError::ConsentRequired { added }) => {
                let target = name.unwrap_or("*").to_string();
                let summary = ConsentSummary {
                    operation: "update".to_string(),
                    target: target.clone(),
                    scope,
                    added_capabilities: added,
                };
                let Some(merged) = self.prompt_consent(consent, &summary) else {
                    return Ok(PackageReport::ConsentRequired { summary });
                };
                match self.manager.update(scope, name, &merged).await {
                    Ok(packages) => Ok(PackageReport::Updated { packages }),
                    Err(PackageError::ConsentRequired { added }) => {
                        Ok(PackageReport::ConsentRequired {
                            summary: ConsentSummary {
                                operation: "update".to_string(),
                                target,
                                scope,
                                added_capabilities: added,
                            },
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    pub fn link(
        &self,
        scope: PackageScope,
        name_or_path: &str,
        path: &std::path::Path,
        options: &LinkOptions,
        consent: &Consent,
    ) -> PackageResult<PackageReport> {
        match self
            .manager
            .link_local(scope, name_or_path, path, options, consent)
        {
            Ok(package) => Ok(PackageReport::Linked { package }),
            Err(PackageError::ConsentRequired { added }) => {
                let summary = ConsentSummary {
                    operation: "link".to_string(),
                    target: name_or_path.to_string(),
                    scope,
                    added_capabilities: added,
                };
                let Some(merged) = self.prompt_consent(consent, &summary) else {
                    return Ok(PackageReport::ConsentRequired { summary });
                };
                match self
                    .manager
                    .link_local(scope, name_or_path, path, options, &merged)
                {
                    Ok(package) => Ok(PackageReport::Linked { package }),
                    Err(PackageError::ConsentRequired { added }) => {
                        Ok(PackageReport::ConsentRequired {
                            summary: ConsentSummary {
                                operation: "link".to_string(),
                                target: name_or_path.to_string(),
                                scope,
                                added_capabilities: added,
                            },
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn prompt_consent(&self, existing: &Consent, summary: &ConsentSummary) -> Option<Consent> {
        let handler = self.consent_handler.as_ref()?;
        let response = handler(summary);
        let merged = existing.merge(&response);
        if merged.approves(&summary.added_capabilities) {
            Some(merged)
        } else {
            None
        }
    }
}
