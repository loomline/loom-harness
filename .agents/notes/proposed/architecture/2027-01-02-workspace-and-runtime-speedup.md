# Agent Note: Comprehensive Build, CI, TUI, and Runtime Speedup Plan

Status: proposed

## Problem

`loom-harness` has grown to 31 workspace crates (~650k+ LOC including tests)
with 35 integration test binaries and 31 unit-test binaries. Both developer
iteration speed (compile, test, CI) and end-to-end agent turn latency now face
concrete bottlenecks:

1. **Build, test, and CI bottlenecks**
   - `cargo test` executes 66+ test binaries sequentially per binary, leaving CPU
     cores idle on long-tail binaries. `tools/check_changes.py` compensates with
     custom regex polling for hung tests rather than native test-runner timeout
     and concurrency controls.
   - `.github/workflows/checks.yml` runs `cargo clippy --workspace --all-targets --all-features`,
     then runs `cargo test -p loom-protocol --test integration schema::` **without**
     `--all-features` (forcing a redundant feature-unification rebuild), then
     runs `cargo test --workspace --all-features`.
   - The `feature-matrix` job runs 16 sequential `cargo check` invocations
     (`loom-runtime` 7 combinations + `loom-embed` 9 combinations) in one job.
   - No `[profile.ci-test]` (`debug = 0`), `sccache`, `cargo-nextest`, or
     `cargo-hakari` (`workspace-hack`) is configured. Switching between
     `-p <crate>`, `--all-features`, and `--no-default-features` repeatedly
     recompiles shared dependencies (`tokio`, `serde`, `reqwest`, `ring`).
   - `[profile.release]` uses `codegen-units = 1`, and `[profile.dev]` has no
     `build-override` optimization for proc-macros (`serde_derive`, `schemars`).
   - `Cargo.lock` carries duplicate versions of `fancy-regex` (`0.16.2` via
     `syntect` vs `0.21.0` via `jsonschema`) and `base64` (`0.22.1` vs `0.23.1`).
2. **TUI rendering bottlenecks (`loom-tui`)**
   - `loom-tui` already ships DEC mode 2026 synchronized output (`SYNC_BEGIN` /
     `SYNC_END`), inline scrollback via `ScrollRegionUp`, lazy `OnceLock`
     `SyntaxSet`/`ThemeSet` loading with 512 KiB / 10,000-line / 4 KiB-line
     guardrails, and committed-block Markdown caching (`markdown/cache.rs`).
   - However, `crates/loom-tui/Cargo.toml` does not enable `ratatui`'s
     `layout-cache` feature; open fenced code blocks are re-highlighted from
     scratch on every streaming delta (`O(N^2)` in `highlight.rs`); and frame
     scheduling uses a fixed 16 ms interval without 120 FPS coalescing or
     adaptive two-gear (`Smooth` / `CatchUp`) backlog draining.
3. **Agent runtime bottlenecks (`loom-providers`, `loom-session`, `loom-core`)**
   - `loom-providers` constructs standalone `reqwest::Client::new()` instances
     in `provider_core.rs`, `auth.rs`, `transport.rs`, and `catalog/mod.rs`
     instead of sharing a tuned connection pool (`tcp_nodelay`, HTTP/2
     keep-alive, idle pool tuning).
   - OpenAI Responses API uses HTTP SSE only; there is no persistent WebSocket
     transport with prewarm (`generate=false`) and `previous_response_id`
     incremental continuation to cut multi-turn TTFT.
   - `FileSessionStore::write_append_buffer` in `loom-session` synchronously
     opens, writes, and flushes the JSONL file on every commit directly on the
     agent turn critical path.

Crate splitting (such as breaking up the 141k-LOC `loom-tui` monolith) is
explicitly deferred out of this proposal so all gains below land without
disrupting crate boundaries or public import paths.

## Proposal

Execute two tracks in sequence: **Track 1 (Build, Test, and CI)** first to
accelerate all subsequent work, followed by **Track 2 (TUI Rendering and Agent
Runtime)**.

### Track 1: Build, Test, and CI Acceleration

1. **Adopt `cargo-nextest` with `.config/nextest.toml`**
   - Add `.config/nextest.toml` defining:
     - `slow-timeout = { period = "30s", terminate-after = 2 }` and `retries = 1`
       for CI profiles.
     - Explicit `test-groups` to bound concurrency for timing-sensitive PTY
       (`loom-tui`), `loom-app-server`, and `process_env` integration suites so
       the rest of the workspace runs at full core parallelism without flaking.
   - Update `tools/check_changes.py` to auto-detect `cargo-nextest` and run
     `cargo nextest run` when installed, falling back transparently to
     `cargo test` when absent.
2. **Tune Cargo profiles in root `Cargo.toml`**
   - Add `[profile.ci-test]` inheriting `test` with `debug = 0` (used in CI
     alongside `CARGO_INCREMENTAL=0`) to cut link time and disk footprint across
     66+ test binaries.
   - Add `[profile.dev.build-override] opt-level = 2` to speed up proc-macro
     execution (`serde_derive`, `schemars`, `thiserror`) during dev builds.
   - Change `[profile.release]` `codegen-units` from `1` to `4` (keeping
     `lto = "thin"` and `strip = "symbols"`) for faster release builds with
     negligible runtime impact.
3. **Single-runner CI optimization (`.github/workflows/checks.yml`)**
   - Pass `--all-features` to the `loom-protocol` `schema::` step (or fold it
     into the unified `--all-features` nextest run) to eliminate the redundant
     feature-unification rebuild.
   - Split `feature-matrix` into parallel matrix jobs (`loom-runtime` and
     `loom-embed` concurrently).
   - Enable `sccache` via `mozilla-actions/sccache-action` with GitHub Actions
     cache (`SCCACHE_GHA_ENABLED=true`, `CARGO_INCREMENTAL=0`) across `rust`,
     `feature-matrix`, and `platform`.
   - Add `cargo shear --deny-warnings` to prevent unused dependencies from
     accumulating, and upload `cargo-timing.html` (`--timings`) as a CI artifact
     to track compile-time regressions.
   - Do not hardcode `rustc-wrapper = "sccache"` in repo `.cargo/config.toml`
     so contributors without `sccache` are not broken; document local opt-in
     (`sccache`, `cargo-sweep`, Linux `mold`/`wild`, optional nightly
     `-Z threads=N`).
4. **Add `cargo-hakari` (`workspace-hack`) without splitting business crates**
   - Generate a single `workspace-hack` crate unifying third-party dependency
     features (`tokio`, `serde`, `reqwest`, `ring`, etc.) across all 31 crates
     so `-p <crate>`, `--workspace`, and `--all-features` share one compiled
     dependency graph.
   - Add a CI check (`cargo hakari verify`) and explicitly whitelist the
     generated `workspace-hack` edge in `tools/check_boundaries.py` while
     preserving all harness dependency red lines.
5. **Slim and deduplicate dependencies**
   - Replace `regex` with `regex-lite` in crates that do not need Unicode
     character classes or lookarounds.
   - Audit and align duplicate `base64` / `fancy-regex` dependency versions
     where upstream compatibility permits.

### Track 2: TUI Rendering and Agent Runtime Acceleration

6. **TUI incremental highlighting and frame pacing (`loom-tui`)**
   - Enable `ratatui`'s `layout-cache` feature in `crates/loom-tui/Cargo.toml`.
   - Add an append-only `StreamingCodeHighlighter` in `crates/loom-tui/src/highlight.rs`
     that persists Syntect's `(HighlightState, ParseState)` across completed
     newlines inside open code fences, reducing streaming code highlight cost
     from `O(N^2)` to `O(new_lines)` while keeping existing `OnceLock` lazy
     loading and 512 KiB / 10,000-line / 4 KiB-line guardrails. Invalidate state
     on theme or width revision changes.
   - Upgrade frame scheduling to 120 FPS coalescing (`MIN_FRAME_INTERVAL = 8.33 ms`)
     and add a two-gear adaptive stream chunking policy (`Smooth` 1 line/tick
     under normal load; `CatchUp` batch drain when queue depth >= 8 lines or
     oldest line age >= 120 ms, with hysteresis to prevent flapping).
7. **Shared HTTP connection pool (`loom-providers`, Step 1)**
   - Introduce a reusable, route-aware HTTP client pool (building on
     `TransportConfig::build_client`) configured with `tcp_nodelay(true)`,
     `http2_keep_alive_interval`, and tuned `pool_idle_timeout`.
   - Thread the shared `reqwest::Client` through `ProviderSpec`,
     `provider_core.rs`, `auth.rs`, `transport.rs`, and `catalog/mod.rs` so
     provider requests, auth refreshes, and catalog lookups reuse warm TCP/TLS
     and HTTP/2 connections.
   - Secondary hosts retain full control to inject a custom `reqwest::Client` or
     override `TransportConfig`.
8. **Non-blocking background session writer (`loom-session`)**
   - Introduce a bounded `tokio::sync::mpsc` background writer task (modeled on
     Codex's `RolloutRecorder`) for file-backed session persistence so
     non-`PowerLoss` commits offload JSONL serialization and disk writes off the
     agent turn critical path.
   - Preserve strong ordering and read-after-write consistency via an explicit
     flush barrier before reads, `DurabilityLevel::PowerLoss` commits, and
     graceful shutdown.
   - Keep synchronous `FileSessionStore` available so secondary hosts can opt
     into synchronous commits or inject a custom `SessionStore`.
9. **Optional OpenAI Responses WebSocket v2 + Prewarm (`loom-providers`, Step 2)**
   - Add an opt-in, feature- or config-gated persistent WebSocket transport for
     OpenAI Responses API supporting `generate=false` prewarm,
     `previous_response_id` incremental continuation, sticky routing headers,
     and automatic cooldown fallback to HTTP SSE.
   - Keep `RetryMiddleware` as the sole retry owner: the WebSocket transport
     performs a single attempt per request and surfaces structured `LoomError`
     failures cleanly.
10. **Critical-path turn timing (`loom-core` / `loom-runtime`)**
    - Emit structured `tracing` spans/fields for per-turn phase timing (`TTFT`,
      `stream`, `preflight`, `tool_exec`, `session_io`) without installing any
      tracing subscriber or adding I/O to `loom-core`.

## Layer Ownership and Secondary-Host Composability

| Work item | Owning layer | Secondary-host enable / replace / disable |
|---|---|---|
| `nextest`, profiles, CI, `cargo-hakari`, `regex-lite` | Workspace tooling & CI | Transparent to downstream crates; `workspace-hack` is workspace-internal |
| `layout-cache`, `StreamingCodeHighlighter`, adaptive chunking | `loom-tui` (generic TUI crate) | Consumed only by hosts using `loom-tui`; headless hosts unaffected |
| Shared HTTP pool & optional Responses WebSocket | `loom-providers` (capability crate) | Configured/replaced via `ProviderSpec` / `TransportConfig`; WebSocket opt-in with SSE fallback |
| Async background session writer | `loom-session` (capability crate) | Composable `SessionStore` implementation; hosts can use sync `FileSessionStore` or custom store |
| Critical-path timing spans | `loom-core` / `loom-runtime` | Pure `tracing` spans; hosts choose whether to subscribe/export |

No coding-agent assumptions, `.loom` paths, or hardcoded tool names enter any
harness crate.

## Alternatives considered

- **Splitting `loom-tui` (141k LOC) and `loom-runtime` (111k LOC) immediately**:
  Rejected for this phase to avoid broad module churn and import-path disruption
  while lower-risk tooling, caching, and runtime wins are still untapped.
  Splitting `loom-tui` remains a follow-up option if `cargo-timing.html` still
  shows frontend serialization dominating incremental builds after Track 1.
- **Adopting Bazel + Remote Build Execution (as in Codex)**: Rejected. Codex
  justifies maintaining dual `BUILD.bazel` and `Cargo.toml` files across ~180
  crates and RBE clusters; for a 31-crate Cargo workspace, `cargo-nextest` +
  `sccache` + `cargo-hakari` captures most of the gain at a fraction of the
  maintenance cost.
- **Banning workspace crate features (as in Codex)**: Rejected. `loom-runtime`
  and `loom-embed` intentionally expose optional features so external secondary
  hosts can disable unused capabilities. `cargo-hakari` eliminates feature
  thrashing without sacrificing composability.
- **Multi-runner `cargo-nextest` archive-once / shard-many in CI**: Rejected for
  now. Single-runner nextest + `[profile.ci-test]` (`debug = 0`) + `sccache`
  avoids GitHub Actions artifact upload/download latency and extra runner
  complexity; sharding can be added later if test execution time alone exceeds
  ~3–5 minutes.
- **Keeping synchronous-only `FileSessionStore` writes**: Rejected. Even with a
  reused `BufWriter<File>`, synchronous commits keep serialization and kernel
  write/flush calls on the turn critical path. An async background writer with
  explicit flush barriers removes disk latency from interactive turns while
  preserving `PowerLoss` durability when requested.
- **Building OpenAI Responses WebSocket before shared HTTP pooling**: Rejected.
  Shared HTTP pooling benefits every provider immediately with zero new protocol
  dependencies, whereas WebSocket transport is provider-specific and carries
  higher protocol and fallback complexity.

## Acceptance criteria

- **Track 1 (Build / Test / CI)**
  - `cargo nextest run --workspace --all-features` passes cleanly with
    `.config/nextest.toml` test groups and zero flaky PTY/process-env failures.
  - `tools/check_changes.py` runs `cargo nextest` when present and falls back to
    `cargo test` when absent; `python -m unittest discover -s tools/tests -p 'test_*.py'`
    passes.
  - `checks.yml` runs `schema::` with `--all-features`, runs `loom-runtime` and
    `loom-embed` feature matrices in parallel, uses `[profile.ci-test]` +
    `sccache` + `cargo shear --deny-warnings`, and uploads `cargo-timing.html`.
  - `cargo hakari verify` and `python tools/check_boundaries.py` both pass.
  - Measured wall-clock improvement recorded from `cargo-timing.html` and CI run
    durations before vs. after Track 1.
- **Track 2 (TUI / Runtime)**
  - `loom-tui` enables `ratatui/layout-cache`, passes deterministic regression
    tests verifying `StreamingCodeHighlighter` output matches full-block
    highlighting across incremental deltas and resets on theme/width changes,
    and passes Smooth/CatchUp adaptive chunking tests.
  - `loom-providers` tests verify shared `reqwest::Client` reuse across
    provider/auth/catalog paths and custom client injection without
    `loom-coding-agent`.
  - `loom-session` tests verify async background writer ordering,
    read-after-write barrier, `DurabilityLevel::PowerLoss` sync guarantee, and
    clean shutdown drain without `loom-coding-agent`.
  - Optional OpenAI Responses WebSocket transport passes offline wire-level
    tests covering prewarm, `previous_response_id`, and SSE fallback without
    `loom-coding-agent`.

## Risks

- **Tail-record loss on hard crash in async session writer**: Non-`PowerLoss`
  commits buffered in the background `mpsc` channel may be lost if the process
  is `SIGKILL`ed before the writer drains. Mitigated by enforcing explicit flush
  barriers on `PowerLoss` commits, reads, and graceful shutdown, and keeping
  synchronous `FileSessionStore` available.
- **`cargo-hakari` drift**: Adding or updating dependencies without re-running
  `cargo hakari generate` will fail CI. Mitigated by clear failure output in
  `cargo hakari verify` and documenting the command in `AGENTS.md`.
- **Syntect incremental state desync**: If theme, color depth, or fence language
  changes mid-stream without invalidating cached `(HighlightState, ParseState)`,
  code styling will drift. Mitigated by keying cached state on theme revision,
  color depth, and language token, with parity tests against full-block
  highlighting.
- **WebSocket transport complexity and dependency weight**: Adding
  `tokio-tungstenite` increases compile surface and introduces connection
  lifecycle edge cases. Mitigated by gating it behind a feature/config flag,
  delivering shared HTTP pooling first, and enforcing automatic cooldown
  fallback to HTTP SSE.
