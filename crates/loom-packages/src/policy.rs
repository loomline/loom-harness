//! Capability policy: scope trust and update consent.
//!
//! Host-supported capabilities are checked during package validation by
//! `CapabilityGrant::from_abi_manifest`; this module covers the additional
//! package-manager policy: project trust and consent for capabilities added by
//! an update or by installing over an existing lock entry.

use std::collections::BTreeSet;

use loom_ext::abi::CapabilityGrant;

use crate::error::{PackageError, PackageResult, permission_error};
use crate::scope::PackageScope;

/// Explicit approval for capability tokens that an install/update would add
/// compared with the previously recorded grant.
///
/// The default grants nothing, so non-interactive callers fail closed with
/// [`PackageError::ConsentRequired`] when a package expands its requirements.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Consent {
    approved: BTreeSet<String>,
    accept_all: bool,
}

impl Consent {
    pub fn new() -> Self {
        Self::default()
    }

    /// Approves the listed tokens (ignored unless they are actually newly
    /// added).
    pub fn approve<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for token in tokens {
            self.approved.insert(token.as_ref().to_string());
        }
        self
    }

    /// Approves any newly added capabilities. Only use for an explicit
    /// user-provided `--yes`-style flag.
    pub fn accept_all() -> Self {
        Self {
            approved: BTreeSet::new(),
            accept_all: true,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.approved.is_empty() && !self.accept_all
    }

    /// True when every newly added token was explicitly approved.
    pub fn approves(&self, added: &[String]) -> bool {
        self.accept_all || added.iter().all(|token| self.approved.contains(token))
    }

    /// Combines two consent sets, preserving `accept_all` and every approved
    /// token from both inputs.
    pub fn merge(&self, other: &Self) -> Self {
        let mut approved = self.approved.clone();
        approved.extend(other.approved.iter().cloned());
        Self {
            approved,
            accept_all: self.accept_all || other.accept_all,
        }
    }
}

/// Project-scope operations fail closed unless the project is trusted.
pub fn ensure_scope_trusted(scope: PackageScope, project_trusted: bool) -> PackageResult<()> {
    if scope == PackageScope::Project && !project_trusted {
        return Err(permission_error(
            "project-scope package operations require a trusted project (`trust_project = true`)",
        ));
    }
    Ok(())
}

/// Capabilities that always require explicit consent even on first install.
pub const PRIVILEGED_CAPABILITIES: &[&str] = &[
    loom_ext::abi::MCP_REGISTER,
    loom_ext::abi::MODEL_REQUEST,
    loom_ext::abi::SESSION_HANDOFF,
];

/// True when `token` must be explicitly consented on a fresh install:
/// anything outside [`loom_ext::abi::STANDARD_CAPABILITIES`] or listed in
/// [`PRIVILEGED_CAPABILITIES`].
pub fn requires_first_install_consent(token: &str) -> bool {
    !loom_ext::abi::STANDARD_CAPABILITIES.contains(&token)
        || PRIVILEGED_CAPABILITIES.contains(&token)
}

/// Capability tokens that require consent for this install or update.
/// On a fresh install (`previous` is `None`), privileged capabilities beyond
/// `STANDARD_CAPABILITIES` (and those in [`PRIVILEGED_CAPABILITIES`]) require
/// explicit consent. On upgrade, every newly added capability requires consent.
pub(crate) fn added_capabilities(
    previous: Option<&[String]>,
    new_capabilities: &[String],
) -> Vec<String> {
    let mut added: Vec<String> = match previous {
        None => new_capabilities
            .iter()
            .filter(|token| requires_first_install_consent(token))
            .cloned()
            .collect(),
        Some(previous) => {
            let previous: BTreeSet<&str> = previous.iter().map(String::as_str).collect();
            new_capabilities
                .iter()
                .filter(|token| !previous.contains(token.as_str()))
                .cloned()
                .collect()
        }
    };
    added.sort();
    added.dedup();
    added
}

/// Checks that installing `new_capabilities` over `previous` does not add
/// unapproved capabilities (or unapproved privileged capabilities on first
/// install).
pub fn check_consent(
    previous: Option<&[String]>,
    new_capabilities: &[String],
    consent: &Consent,
) -> PackageResult<()> {
    let added = added_capabilities(previous, new_capabilities);
    if added.is_empty() || consent.approves(&added) {
        Ok(())
    } else {
        Err(PackageError::ConsentRequired { added })
    }
}

/// Sorted, deduplicated capability tokens granted to a validated package.
pub fn granted_capabilities(grant: &CapabilityGrant) -> Vec<String> {
    let mut tokens: Vec<String> = grant.tokens().iter().map(str::to_string).collect();
    tokens.sort();
    tokens.dedup();
    tokens
}
