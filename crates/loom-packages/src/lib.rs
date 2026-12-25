//! Extension package installation, updating, locking, and registry discovery.
//!
//! Packages are materialized from local directories, git repositories, or
//! SHA-256-verified `.tar.gz` archives (directly or through a static JSON
//! registry index), validated against `loom-ext` manifests and host
//! capabilities, installed into a scope (`<root>/<name>/<version>/`), and
//! recorded in a deterministic lockfile with a content-addressed tree digest.
//!
//! # Scopes and trust
//!
//! The caller supplies user and project roots through [`PackageConfig`].
//! Project-scope operations fail closed with a permission error unless
//! `project_trusted` is set. Package management never touches permission
//! rules; packages cannot grant themselves tool execution permissions.
//!
//! Package capability validation, consent, static inspection, lockfile
//! digests, and provenance records are trust decisions and attribution
//! metadata, not a sandbox or OS-level confinement. Installed extensions run as
//! trusted code with the host process's privileges; only install trusted
//! packages, and isolate untrusted code at the OS or container level.
//!
//! # Capability consent
//!
//! Fresh installs auto-grant the manifest's declared capabilities after they
//! pass the host capability check. Installing over an existing lock entry or
//! updating a package fails closed with [`PackageError::ConsentRequired`]
//! when the new manifest adds capability tokens beyond the previously
//! granted set, unless the caller supplies an explicit [`Consent`].
//! Provenance records never alter consent.
//!
//! # Lockfile
//!
//! Each scope has a JSON lockfile (`packages.lock`) with a fixed schema
//! version and packages kept in sorted, deterministic order. Entries record
//! content digests, declarative dependencies, optional publisher provenance,
//! one previous rollback generation, and developer-mode local links. Writes
//! are atomic (sibling temp file plus rename).

mod bundled;
mod digest;
mod discovery;
mod error;
mod fsutil;
mod http;
mod inspect;
mod link;
mod lockfile;
mod manager;
mod package;
mod policy;
mod provenance;
mod registry;
mod rollback;
mod scope;
mod scope_lock;
mod source;
mod workflow;

pub use bundled::materialize_bundled_package;
pub use digest::{package_tree_digest, package_tree_manifest};
pub use discovery::{
    DiscoveredPackage, DiscoveryDiagnostic, PackageDiscoveryReport, PackageExtensionSource,
};
pub use error::{PackageError, PackageResult};
pub use inspect::{
    PackageInspection, inspect_package, inspect_package_with_options,
    inspect_package_with_validator,
};
pub use link::{LinkOptions, verify_and_intersect_capabilities};
pub use lockfile::{LOCKFILE_VERSION, LockedPackage, Lockfile, PackageGeneration};
pub use manager::{InstallOptions, PackageConfig, PackageManager};
pub use package::{
    PackageValidationOptions, PackageValidator, ValidatedPackage, is_resource_only_package,
    parse_subagent_definition, validate_declared_resources,
    validate_declared_resources_with_options,
};
pub use policy::{Consent, check_consent, ensure_scope_trusted, granted_capabilities};
pub use provenance::{
    Attestation, DetachedSignature, MAX_ATTESTATION_STATEMENT_BYTES, MAX_SIGNATURE_BYTES,
    PackageProvenance, ProvenanceVerifier, SUPPORTED_SIGNATURE_ALGORITHMS,
    StructuralProvenanceVerifier, validate_provenance, validate_provenance_structure,
};
pub use registry::{RegistryIndex, RegistryPackage, RegistrySource, RegistryVersion};
pub use scope::PackageScope;
pub use source::{
    DEFAULT_GIT_TIMEOUT, MaterializedSource, ResolvedSource, SourceOrigin, SourceSpec, materialize,
    materialize_with_git_timeout,
};
pub use workflow::{ConsentSummary, PackageOperation, PackageReport, PackageWorkflow};
