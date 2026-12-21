# loom-embed

Rust embedding facade over the loom harness crates. It composes `loom-runtime`
sessions and the app-server host behind an injectable builder without
depending on the reference CLI crate. Contracts stay owned by their crates:
this crate is a thin composition and re-export layer.

- [Embedding guide](../../docs/embedding.md)
- [App-server protocol](../../docs/protocol.md)
- Alternate application example: `cargo run -p loom-embed --example alternate_app -- --workspace DIR --config-dir DIR --state-dir .my-host --offline "prompt"` (the host must choose an explicit state directory name; `--state-dir` is required)
