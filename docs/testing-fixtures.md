# Testing fixtures and conformance suites

`loom-testing` provides offline, deterministic test doubles shared by workspace
crates. All tests using them are synchronous or Tokio-based with no network or
live provider calls.

## Fixtures

### `ScriptedProvider`

Wraps queued `Vec<ModelEvent>` response batches and records every accepted
`ModelRequest`.

```rust
let provider = ScriptedProvider::new(vec![vec![ModelEvent::Message(message)]]);
// requests() -> Vec<ModelRequest>; remaining_responses() -> usize
```

`ScriptedProvider::named(name, responses)` sets the provider name. Exhausted
scripts return one retryable `ModelEvent::Error` (`no scripted response`).

### `MemorySessionStore`

Implements `loom_session::SessionStore` with the same validation, branch,
fork, transaction, and error semantics as the file store. Ids are
deterministic (`session-1`, `session-2`, ...) and per-session entry ids are
`entry-1`, `entry-2`, ... . `clone()` shares the same in-memory state.

```rust
let store = MemorySessionStore::new();
let session = store.create()?;
store.append(&session.id, EntryKind::Message { message, stop_reason: None })?;
let entries = store.entries(&session.id)?;
let summaries = store.sessions();
```

### `MemoryBlobStore`

Implements `loom_artifacts::BlobStore` with SHA-256 content keys, matching
`FileBlobStore` normalization, pagination, and errors. `put` returns an
`ArtifactRef` with location `memory://blobs/<sha256>`; reads clamp offsets and
limits like the file store. Clones share state.

### `MockUiBroker`

Implements `loom_ext::abi::UiBrokerBackend` and records every call in order as
`MockUiCall::{Show, Update, Close, Wait, DeclareResource, WithdrawResource}`.

- Request ids are deterministic (`ui-1`, `ui-2`, ...).
- `push_response(ExtensionUiResponse)`, `with_response`, `with_responses`
  script the next waits; `push_show_error` / `with_show_error` / `with_error`
  and `push_wait_error` / `with_wait_error` script failures. With no scripted
  outcome, `wait` resolves to a submitted response with empty values.
- Inspect with `calls()`, `handles()`, `document(&handle)`, `documents()`,
  and `resources()`.
- `declare_resource` / `withdraw_resource` track declared resources.

### Extension entry sinks

`loom-testing` does not itself supply an `EntrySink` because entry semantics
belong to the session layer. Tests in `crates/loom-testing/tests/support/`
show a `SessionEntrySink` over `MemorySessionStore` implementing
`append_entry`, `append_extension_entry`, `append_state`, `read_entries`, and
`session_messages`.

## Conformance suites

- `crates/loom-testing/tests/integration/fixtures.rs` exercises each fixture directly:
  session branch/fork/error behavior, blob pagination and content addressing,
  UI broker scripting/recorded calls, and scripted provider requests/fallback.
- `crates/loom-testing/tests/integration/conformance.rs` checks extension host
  conformance: generation reload and stale handles, session lifecycle and
  scoped child events, UI broker integration, entry sinks, and protocol
  capability parsing.
- `crates/loom-script/tests/integration/conformance.rs` checks the Lua extension surface:
  stale generations after reload, child scope propagation into tools, hooks,
  middleware, and commands, UI broker calls, session entry/state/input
  persistence, model jobs through `ScriptedProvider`, and protocol UI
  capability negotiation.
- `crates/loom-script/tests/integration/examples_packages.rs` loads the example packages
  under `extensions/examples/` and checks their manifests, registrations, and
  behavior.
- `crates/loom-secondary-host/tests/` exercises harness-only secondary-host
  composition without `loom-coding-agent`: scripted `RuntimeSession` turns
  with injected stores and `RuntimeHooks`, a fake `RuntimeAdapter` / `CompositeExtensionHost`, an
  injected-host-disabled path, a `loom-goal` loading smoke under the
  `scripting` feature, and manifest dependency-boundary assertions.

See [Lua extension API](lua-api.md) for the script surface and
[Protocol schema](protocol-schema.md) for wire contracts.
