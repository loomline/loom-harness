//! Dependency-boundary guard for secondary host composition.

const SECONDARY_HOST_MANIFEST: &str = include_str!("../Cargo.toml");
const RUNTIME_MANIFEST: &str = include_str!("../../loom-runtime/Cargo.toml");
const EMBED_MANIFEST: &str = include_str!("../../loom-embed/Cargo.toml");

#[test]
fn secondary_host_composes_harness_crates_without_coding_agent() {
    assert!(
        !SECONDARY_HOST_MANIFEST.contains("loom-coding-agent"),
        "loom-secondary-host must not depend on loom-coding-agent"
    );
    for dependency in [
        "loom-runtime",
        "loom-ext",
        "loom-testing",
        "loom-core",
        "loom-layout",
    ] {
        assert!(
            SECONDARY_HOST_MANIFEST.contains(dependency),
            "loom-secondary-host must depend on {dependency}"
        );
    }
    assert!(
        SECONDARY_HOST_MANIFEST
            .contains("loom-script = { path = \"../loom-script\", optional = true }"),
        "loom-script must stay optional for the Lua goal fixture"
    );
}

#[test]
fn runtime_and_embed_do_not_depend_on_coding_agent() {
    assert!(
        !RUNTIME_MANIFEST.contains("loom-coding-agent"),
        "loom-runtime must not depend on the reference CLI crate"
    );
    assert!(
        !EMBED_MANIFEST.contains("loom-coding-agent"),
        "loom-embed must compose harness crates without depending on loom-coding-agent"
    );
}

#[test]
fn runtime_has_no_script_host_dependency() {
    assert!(
        !RUNTIME_MANIFEST.contains("loom-script"),
        "loom-runtime must stay free of the Lua script host"
    );
}
