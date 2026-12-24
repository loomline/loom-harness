//! Embedded bundled `loom-swarm` package definition.

use super::bundled::BundledPackageSpec;

pub(crate) const BUNDLED_SWARM_NAME: &str = "loom-swarm";
pub(crate) const BUNDLED_SWARM_VERSION: &str = "0.1.0";

const BUNDLED_SWARM_FILES: &[(&str, &[u8])] = &[
    (
        "manifest.toml",
        include_bytes!("../../../../extensions/loom-swarm/manifest.toml"),
    ),
    (
        "config.schema.json",
        include_bytes!("../../../../extensions/loom-swarm/config.schema.json"),
    ),
    (
        "main.lua",
        include_bytes!("../../../../extensions/loom-swarm/main.lua"),
    ),
    (
        "agents/swarm-worker.md",
        include_bytes!("../../../../extensions/loom-swarm/agents/swarm-worker.md"),
    ),
    (
        "agents/swarm-verifier.md",
        include_bytes!("../../../../extensions/loom-swarm/agents/swarm-verifier.md"),
    ),
    (
        "agents/swarm-monitor.md",
        include_bytes!("../../../../extensions/loom-swarm/agents/swarm-monitor.md"),
    ),
];

pub(crate) const SPEC: BundledPackageSpec = BundledPackageSpec {
    name: BUNDLED_SWARM_NAME,
    version: BUNDLED_SWARM_VERSION,
    files: BUNDLED_SWARM_FILES,
};
