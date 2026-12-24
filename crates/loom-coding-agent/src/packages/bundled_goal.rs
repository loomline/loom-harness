//! Embedded bundled `loom-goal` package definition.

use super::bundled::BundledPackageSpec;

pub(crate) const BUNDLED_GOAL_NAME: &str = "loom-goal";
pub(crate) const BUNDLED_GOAL_VERSION: &str = "0.1.0";

const BUNDLED_GOAL_FILES: &[(&str, &[u8])] = &[
    (
        "manifest.toml",
        include_bytes!("../../../../extensions/loom-goal/manifest.toml"),
    ),
    (
        "config.schema.json",
        include_bytes!("../../../../extensions/loom-goal/config.schema.json"),
    ),
    (
        "main.lua",
        include_bytes!("../../../../extensions/loom-goal/main.lua"),
    ),
];

pub(crate) const SPEC: BundledPackageSpec = BundledPackageSpec {
    name: BUNDLED_GOAL_NAME,
    version: BUNDLED_GOAL_VERSION,
    files: BUNDLED_GOAL_FILES,
};
