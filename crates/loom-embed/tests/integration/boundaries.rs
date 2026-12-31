//! Dependency-boundary guard for the embedding facade and generic runtime.

const EMBED_MANIFEST: &str = include_str!("../../Cargo.toml");
const RUNTIME_MANIFEST: &str = include_str!("../../../loom-runtime/Cargo.toml");

#[test]
fn embed_does_not_depend_on_reference_cli() {
    assert!(
        !EMBED_MANIFEST.contains("loom-coding-agent"),
        "loom-embed must compose harness crates without depending on loom-coding-agent"
    );
}

#[test]
fn runtime_does_not_depend_on_script_host_or_reference_cli() {
    assert!(
        !RUNTIME_MANIFEST.contains("loom-script"),
        "loom-runtime must stay free of the Lua script host"
    );
    assert!(
        !RUNTIME_MANIFEST.contains("loom-coding-agent"),
        "loom-runtime must not depend on the reference CLI crate"
    );
}
