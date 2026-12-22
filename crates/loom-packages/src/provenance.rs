//! Publisher provenance records attached to a lockfile entry.
//!
//! Signatures and attestations establish publisher identity and provenance
//! claims only. They are not a security review, grant no capabilities, and
//! never alter or bypass capability-diff [`crate::Consent`]. Validation here
//! is structural: every signature and attestation must bind to the package's
//! content digest and remain within bounded sizes.

use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::digest::validate_digest_format;
use crate::error::{PackageError, PackageResult, config_error};
use crate::lockfile::LockedPackage;

/// Maximum size of an encoded detached signature.
pub const MAX_SIGNATURE_BYTES: usize = 16 * 1024;
/// Maximum serialized size of an attestation statement.
pub const MAX_ATTESTATION_STATEMENT_BYTES: usize = 64 * 1024;
/// Signature algorithms accepted by the structural validator.
pub const SUPPORTED_SIGNATURE_ALGORITHMS: &[&str] = &["ed25519", "sigstore", "minisign"];

const MAX_IDENTIFIER_BYTES: usize = 512;

/// Host-injectable verifier called whenever a lockfile entry carries
/// provenance metadata (including linked packages whose `digest` is `None`).
pub trait ProvenanceVerifier: Send + Sync {
    fn verify(
        &self,
        package: &LockedPackage,
        digest: Option<&str>,
        provenance: &PackageProvenance,
    ) -> Result<(), LoomError>;
}

/// Default provenance verifier that checks structural bounds and binds
/// signatures/attestations to the package digest when present.
#[derive(Debug, Default, Clone, Copy)]
pub struct StructuralProvenanceVerifier;

impl ProvenanceVerifier for StructuralProvenanceVerifier {
    fn verify(
        &self,
        _package: &LockedPackage,
        digest: Option<&str>,
        provenance: &PackageProvenance,
    ) -> Result<(), LoomError> {
        match digest {
            Some(digest) => validate_provenance(provenance, digest),
            None => validate_provenance_structure(provenance),
        }
        .map_err(PackageError::into_loom_error)
    }
}

/// Provenance metadata recorded for a package digest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<DetachedSignature>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attestations: Vec<Attestation>,
}

/// Detached signature over a package content digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedSignature {
    pub algorithm: String,
    pub key_id: String,
    pub signature: String,
    pub signed_digest: String,
}

/// Sigstore-style or SLSA-style attestation bound to a package digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    pub kind: String,
    pub subject_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate_type: Option<String>,
    #[serde(default)]
    pub statement: Value,
}

/// Validates provenance structure and binds every signature and attestation to
/// `package_digest`. Provenance does not affect capability consent.
pub fn validate_provenance(
    provenance: &PackageProvenance,
    package_digest: &str,
) -> PackageResult<()> {
    validate_digest_format(package_digest)?;
    validate_provenance_inner(provenance, Some(package_digest))
}

/// Validates provenance structure without requiring a tree digest (used for
/// linked developer packages that have no lockfile digest).
pub fn validate_provenance_structure(provenance: &PackageProvenance) -> PackageResult<()> {
    validate_provenance_inner(provenance, None)
}

fn validate_provenance_inner(
    provenance: &PackageProvenance,
    package_digest: Option<&str>,
) -> PackageResult<()> {
    if let Some(publisher) = &provenance.publisher {
        let publisher = publisher.trim();
        if publisher.is_empty() {
            return Err(config_error("provenance publisher must not be empty"));
        }
        if publisher.len() > MAX_IDENTIFIER_BYTES {
            return Err(config_error(format!(
                "provenance publisher exceeds {MAX_IDENTIFIER_BYTES} bytes"
            )));
        }
    }
    for signature in &provenance.signatures {
        validate_signature(signature, package_digest)?;
    }
    for attestation in &provenance.attestations {
        validate_attestation(attestation, package_digest)?;
    }
    Ok(())
}

fn validate_signature(
    signature: &DetachedSignature,
    package_digest: Option<&str>,
) -> PackageResult<()> {
    if signature.algorithm.trim().is_empty() {
        return Err(config_error(
            "provenance signature algorithm must not be empty",
        ));
    }
    if !SUPPORTED_SIGNATURE_ALGORITHMS.contains(&signature.algorithm.as_str()) {
        return Err(config_error(format!(
            "unsupported provenance signature algorithm `{}`",
            signature.algorithm
        )));
    }
    if signature.key_id.trim().is_empty() {
        return Err(config_error(
            "provenance signature key_id must not be empty",
        ));
    }
    if signature.key_id.len() > MAX_IDENTIFIER_BYTES {
        return Err(config_error(format!(
            "provenance signature key_id exceeds {MAX_IDENTIFIER_BYTES} bytes"
        )));
    }
    if signature.signature.trim().is_empty() {
        return Err(config_error("provenance signature must not be empty"));
    }
    if signature.signature.len() > MAX_SIGNATURE_BYTES {
        return Err(config_error(format!(
            "provenance signature exceeds {MAX_SIGNATURE_BYTES} bytes"
        )));
    }
    validate_digest_format(&signature.signed_digest)?;
    if let Some(package_digest) = package_digest
        && signature.signed_digest != package_digest
    {
        return Err(config_error(format!(
            "provenance signature signed_digest `{}` does not match package digest `{package_digest}`",
            signature.signed_digest
        )));
    }
    Ok(())
}

fn validate_attestation(
    attestation: &Attestation,
    package_digest: Option<&str>,
) -> PackageResult<()> {
    if attestation.kind.trim().is_empty() {
        return Err(config_error(
            "provenance attestation kind must not be empty",
        ));
    }
    if attestation.kind.len() > MAX_IDENTIFIER_BYTES {
        return Err(config_error(format!(
            "provenance attestation kind exceeds {MAX_IDENTIFIER_BYTES} bytes"
        )));
    }
    validate_digest_format(&attestation.subject_digest)?;
    if let Some(package_digest) = package_digest
        && attestation.subject_digest != package_digest
    {
        return Err(config_error(format!(
            "provenance attestation subject_digest `{}` does not match package digest `{package_digest}`",
            attestation.subject_digest
        )));
    }
    if let Some(predicate_type) = &attestation.predicate_type {
        if predicate_type.trim().is_empty() {
            return Err(config_error(
                "provenance attestation predicate_type must not be empty",
            ));
        }
        if predicate_type.len() > MAX_IDENTIFIER_BYTES {
            return Err(config_error(format!(
                "provenance attestation predicate_type exceeds {MAX_IDENTIFIER_BYTES} bytes"
            )));
        }
    }
    let statement_bytes = serde_json::to_vec(&attestation.statement)
        .map_err(|error| LoomError::config(format!("invalid provenance statement: {error}")))?;
    if statement_bytes.len() > MAX_ATTESTATION_STATEMENT_BYTES {
        return Err(config_error(format!(
            "provenance attestation statement exceeds {MAX_ATTESTATION_STATEMENT_BYTES} bytes"
        )));
    }
    Ok(())
}
