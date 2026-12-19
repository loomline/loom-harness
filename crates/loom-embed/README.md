# loom-embed

Rust embedding facade for the loom coding agent. It composes the harness crates
and `loom-coding-agent` runtime behind an injectable builder for sessions and
the app-server host. Contracts stay owned by their crates: this crate is a thin
composition and re-export layer.

- [Embedding guide](../../docs/embedding.md)
- [App-server protocol](../../docs/protocol.md)
- Alternate application example: `cargo run -p loom-embed --example alternate_app -- --workspace DIR --config-dir DIR --offline "prompt"`
