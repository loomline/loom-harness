//! Embedded bundled `loom-teamwork` package definition.

use super::bundled::BundledPackageSpec;

pub(crate) const BUNDLED_TEAMWORK_NAME: &str = "loom-teamwork";
pub(crate) const BUNDLED_TEAMWORK_VERSION: &str = "0.1.0";

const BUNDLED_TEAMWORK_FILES: &[(&str, &[u8])] = &[
    (
        "manifest.toml",
        include_bytes!("../../../../extensions/loom-teamwork/manifest.toml"),
    ),
    (
        "config.schema.json",
        include_bytes!("../../../../extensions/loom-teamwork/config.schema.json"),
    ),
    (
        "main.lua",
        include_bytes!("../../../../extensions/loom-teamwork/main.lua"),
    ),
    (
        "agents/teamwork-sentinel.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-sentinel.md"),
    ),
    (
        "agents/teamwork-orchestrator.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-orchestrator.md"),
    ),
    (
        "agents/teamwork-explorer.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-explorer.md"),
    ),
    (
        "agents/teamwork-worker.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-worker.md"),
    ),
    (
        "agents/teamwork-critic.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-critic.md"),
    ),
    (
        "agents/teamwork-challenger.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-challenger.md"),
    ),
    (
        "agents/teamwork-auditor.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-auditor.md"),
    ),
    (
        "agents/teamwork-success-auditor.md",
        include_bytes!("../../../../extensions/loom-teamwork/agents/teamwork-success-auditor.md"),
    ),
];

pub(crate) const SPEC: BundledPackageSpec = BundledPackageSpec {
    name: BUNDLED_TEAMWORK_NAME,
    version: BUNDLED_TEAMWORK_VERSION,
    files: BUNDLED_TEAMWORK_FILES,
};
