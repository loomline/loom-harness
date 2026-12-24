//! Embedded bundled `loom-boost` package definition.

use super::bundled::BundledPackageSpec;

pub(crate) const BUNDLED_BOOST_NAME: &str = "loom-boost";
pub(crate) const BUNDLED_BOOST_VERSION: &str = "0.1.0";

const BUNDLED_BOOST_FILES: &[(&str, &[u8])] = &[
    (
        "manifest.toml",
        include_bytes!("../../../../extensions/loom-boost/manifest.toml"),
    ),
    (
        "config.schema.json",
        include_bytes!("../../../../extensions/loom-boost/config.schema.json"),
    ),
    (
        "main.lua",
        include_bytes!("../../../../extensions/loom-boost/main.lua"),
    ),
    (
        "agents/boost-implementer.md",
        include_bytes!("../../../../extensions/loom-boost/agents/boost-implementer.md"),
    ),
    (
        "agents/boost-challenger.md",
        include_bytes!("../../../../extensions/loom-boost/agents/boost-challenger.md"),
    ),
    (
        "agents/boost-verifier.md",
        include_bytes!("../../../../extensions/loom-boost/agents/boost-verifier.md"),
    ),
    (
        "workflows/boost.lua",
        include_bytes!("../../../../extensions/loom-boost/workflows/boost.lua"),
    ),
];

pub(crate) const SPEC: BundledPackageSpec = BundledPackageSpec {
    name: BUNDLED_BOOST_NAME,
    version: BUNDLED_BOOST_VERSION,
    files: BUNDLED_BOOST_FILES,
};
