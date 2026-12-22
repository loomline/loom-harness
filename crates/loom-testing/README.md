# loom-testing

Offline, deterministic test doubles shared by workspace crates:

- `ScriptedProvider`: queued `ModelEvent` batches plus recorded `ModelRequest`s.
- `MemorySessionStore`: in-memory `loom_session::SessionStore` with
  deterministic ids and file-store branch/fork/error semantics.
- `MemoryBlobStore`: in-memory content-addressed `loom_artifacts::BlobStore`
  using SHA-256 keys and `memory://blobs/<sha256>` locations.
- `MockUiBroker`: scripted `loom_ext::abi::UiBrokerBackend` recording calls,
  deterministic request ids, responses/errors, and declared resources.
- `MockUiCall`: recorded broker call variants for assertions.

See [`docs/testing-fixtures.md`](../../docs/testing-fixtures.md) for usage and
the conformance suites (`tests/fixtures.rs`, `tests/conformance.rs`, and
`crates/loom-script/tests/conformance.rs`).
