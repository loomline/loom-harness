//! Legacy compatibility wrapper re-exporting pure capability contracts from
//! [`crate::abi::capability`] with `ExtensionManifest` support.

use loom_core::LoomError;

pub use crate::abi::capability::*;
use crate::manifest::ExtensionManifest;

impl CapabilityGrant {
    pub fn from_manifest(
        manifest: &ExtensionManifest,
        host: &HostCapabilities,
    ) -> Result<Self, LoomError> {
        Self::from_requirements(manifest.requires.iter().map(String::as_str), host).map_err(
            |error| {
                if error.message.starts_with("missing requirement:") {
                    LoomError::config(format!("extension `{}`: {}", manifest.name, error.message))
                } else {
                    error
                }
            },
        )
    }
}
