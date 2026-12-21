# Agent Note: Structured errors, panic isolation and single-owner retry

Status: implemented

## Problem

Error handling in the v2 baseline collapsed almost everything into six stringly
`LoomError` variants (`Provider`, `Tool`, `Session`, `Cancel`, `Config`,
`ContextOverflow`). Auth failures, rate limits, network faults, malformed
streams and timeouts were indistinguishable except by parsing message text;
provider retries lived inside adapters and covered only the send phase; a
panicking tool, hook or provider unwound the whole run; MCP errors were
unclassified; and the event stream carried no retry, compaction or tool-update
signals. The surrounding design baseline is
[Loom harness v2 architecture](2026-12-16-loom-harness-v2.md);
media-specific errors are described in
[Multimodal media contract](2026-12-16-multimodal-media-contract.md) and the
wire-level error codes in
[App-server protocol](2026-12-16-app-server-protocol.md). The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) partially
supersedes this note: `LoomError` no longer has an `http_status` field (status
travels in `details.http_status`), HTTP `Retry-After` parsing moved to
`loom-providers::retry_after`, and structured output moved to
`loom-structured`.

## Decision

### Structured error type

`LoomError` is a structured struct (the 0.1.0 v2 baseline permitted the
breaking migration):

```rust
pub struct LoomError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub provider_code: Option<String>,
    pub phase: Option<ErrorPhase>,
    pub details: Option<serde_json::Value>,
}
```

HTTP status is not a dedicated field; providers and MCP attach it under
`details.http_status` using `loom_providers::attach_http_status` /
`HTTP_STATUS_DETAIL_KEY` (and read it back with `http_status_of`).

- `ErrorKind` (16 variants, snake_case): `auth | permission | invalid_request |
  not_found | rate_limit | upstream | network | timeout | context_overflow |
  unsupported_media | tool_error | tool_timeout | cancelled | config | session |
  internal`.
- `ErrorPhase` (10 variants): `setup | transport | stream | tool | hook |
  middleware | compaction | session | protocol | unknown`.
- `ErrorKind::default_retryable()` is true for `rate_limit`, `upstream`,
  `network`, and `timeout` only.
- `is_context_overflow()` keeps the explicit `ContextOverflow` kind and retains
  the message heuristic for `upstream`, `invalid_request`, and `internal`.
- Constructors `new(kind, message)` plus `provider`, `tool`, `session`,
  `config`, `context_overflow`, `cancel`, and chainable `with_*` builders fill
  the fields; `pub type ErrorInfo = LoomError` is the protocol-facing alias. The
  whole workspace is migrated. `Display` renders only `message`.

### Panic isolation

`loom-core/src/guard.rs` wraps tool, hook, middleware and provider/hook futures
with `futures::FutureExt::catch_unwind` + `AssertUnwindSafe` (core stays
tokio-free).

- A panicking tool becomes an `is_error` tool result with `internal` kind and
  phase `tool`; the loop continues (the `after_tool_call` hook is skipped for
  that call).
- A panicking hook, middleware or provider becomes `AgentEvent::Error` with
  `internal` kind and ends the run with reason `error`.

### Single-owner retry

- Core `RetryMiddleware` (`loom-core/src/retry.rs`) sits at `model_call`, outer
  to `CompactionMiddleware`.
- `RetryConfig { max_retries, initial_backoff, max_backoff, jitter }` defaults to
  3 retries, 500 ms initial backoff, 30 s max backoff, jitter on.
- `CompactionMiddleware` can emit leading `CompactionStart`/`CompactionEnd`
  metadata (and the internal `ContextReplaced` event after a replacement)
  before the provider's first event; `RetryMiddleware` buffers those metadata
  events while inspecting the first event, retries only when that first
  non-metadata event is a retryable `Error` and nothing has been emitted,
  discards the failed attempt's buffered metadata, and forwards the final
  attempt's metadata. Once any content/delta is emitted the error is forwarded
  and never retried.
- Backoff is exponential with ±25% jitter; a server-supplied `retry_after_ms` is
  honored verbatim (clamped to `max_backoff`) without jitter. The sleep is
  cancellation-aware: cancelling during backoff yields `RetryEnd { outcome: cancelled }`
  followed by an `Error` with kind `cancelled`.
- `loom-providers::retry_after::parse_retry_after` (with `parse_http_date`)
  accepts integer and fractional delta-seconds plus HTTP-date values
  (IMF-fixdate, RFC 850, asctime) with a dependency-free date parser; core
  `RetryMiddleware` only honors the resulting `retry_after_ms`.
- Emits `ModelEvent::RetryStart { attempt, delay_ms, reason }` and
  `ModelEvent::RetryEnd { attempt, outcome: succeeded | exhausted | cancelled }`,
  mapped to `AgentEvent::RetryStart` / `RetryEnd`.
- Provider adapters (Anthropic, OpenAI Chat Completions, and OpenAI Responses)
  have no internal retry loop: `loom-providers/src/errors.rs` makes a single
  attempt (`send_once`) and classifies failures as `retryable`,
  `retry_after_ms`, HTTP status under `details.http_status`, `provider_code`,
  and `phase`. HTTP 401/403 → `auth`, 408 → `timeout`, 429 → `rate_limit` with
  `retry_after_ms`, 404 → `not_found`, other 4xx → `invalid_request`, 5xx →
  `upstream`; transport errors → `network`/`timeout`; stream parse errors →
  `upstream`/`internal` with phase `stream`; `provider_code` comes from
  `error.code` or `error.type`; overflow responses are reclassified to
  `context_overflow`. The Responses adapter uses the same single-attempt
  classification and `openai-responses` provider name.
- Coding-agent layered TOML gains `[retry]` (`max_retries`, `initial_backoff_ms`,
  `max_backoff_ms`, `jitter`) resolved to `RetryConfig`; the defaults match
  core.

### Tool errors, timeouts and streaming updates

- `ToolResult` carries `error: Option<LoomError>` (skipped when `None`); the
  model still sees the text content. Protocol `tool_end` exposes the structured
  error.
- Timeouts: coding-agent `[tools]` has `default_timeout_ms` and a per-tool
  `timeouts` map applied through a `TimeoutTool` wrapper; per-tool override wins
  over the default, and `None` leaves the tool's own declared timeout in place.
  MCP adds a configurable request timeout (default `DEFAULT_REQUEST_TIMEOUT_MS`
  = 120 000 ms in `loom-mcp`, settable via `McpClient::with_request_timeout` and
  `StdioConfig`/`HttpConfig::with_request_timeout`) exposed through
  `McpToolAdapter::timeout()` so the loop's existing timeout path applies.
- MCP error classification: JSON-RPC tool errors → non-retryable `tool_error`
  with phase `protocol`, `provider_code` and `details`; malformed responses →
  `internal` phase `protocol`; transport failures → `network`/`timeout`;
  HTTP status mapping matches the provider rules (including 429 `retry_after`);
  MCP image/audio results become `Media` blocks.
- `ToolContext { call_id, tool_name, cancel, updates: Option<ToolUpdateSender> }`
  with `emit_update(Value)`; `AgentEvent::ToolExecutionUpdate` is emitted by the
  loop for both sequential and parallel calls (terminal results stay in source
  order). Bash streams `stdout_delta`/`stderr_delta` updates coalesced over
  ~30 ms windows (flush at 16 KiB); MCP forwards matching
  `notifications/progress` via `ProgressSink` / `Transport::request_with_progress`
  as `ctx.emit_update({"kind":"progress","data":...})`. Protocol `tool_update`
  events are transient: they carry the current durable `seq` without advancing
  it, are never persisted, and are never replayed.
- Terminal tool output passes through the output budget with artifact storage;
  app-server `tool_end` carries `truncated { total_bytes, ref }` parsed from the
  output-budget note and previews oversized text blocks to 32 KiB head+tail.

### Compaction lifecycle events

`ModelEvent::CompactionStart/End { trigger, outcome: compacted | skipped | failed, error? }`
map to `AgentEvent::CompactionStart` / `CompactionEnd`;
`CompactionTrigger` gains `Manual`. Overflow recovery remains the existing one
compact-and-retry attempt in `CompactionMiddleware`; the coding agent uses the
default `check_before_call` enabled. `session/compact` emits a manual
start/end pair synchronously.

### Structured output errors

`loom_structured::run_structured<T>` (`loom-structured`) retries schema
validation failures up to `MAX_ATTEMPTS = 3` (the initial attempt plus two
retries with a schema-error feedback user message). Provider, middleware, and
hook errors surface as-is and are not retried by this loop; cancellation
returns a cancelled error; ending by max turns returns `tool_error`; exhausted
validation returns `invalid_request` with the attempt count and last validation
error. When the model answers with text instead of calling `final_answer`, the
text is parsed as raw JSON, a fenced code block, or the slice from the first
`{` to the last `}`.

### Wire error codes

- Standard JSON-RPC: `-32700 parse error`, `-32600 invalid request`,
  `-32601 method not found`, `-32602 invalid params`, `-32603 internal error`.
- Domain codes: `-32001 not_initialized`, `-32002 session_not_found`,
  `-32003 invalid_state`, `-32004 cancelled`, `-32005 timed_out`,
  `-32006 unsupported_media`, `-32007 attachment_error`, `-32008 storage_error`.
- `error.data = ErrorInfo`. Runtime agent/model/tool failures travel as session
  events (`error`, `tool_end`), not as JSON-RPC error responses. App-server
  durable journal write failures are deliberately ignored so a replay-cache
  failure never breaks the live event stream or turns into a protocol error.

## Alternatives considered

**Keep the six stringly variants and wrap at the protocol boundary.** The core
library would keep its untyped errors while every adapter and consumer
re-classified strings, duplicating heuristics and making retry decisions depend
on message text. Restructuring once at the source gives one taxonomy for core
events, session persistence and the wire.

**Two-layer retries (provider adapter plus agent middleware), as in pi.**
Independent retry budgets compound (e.g. 3 × 3 attempts) and make backoff,
cancellation and event reporting impossible to reason about. One owner in core
middleware keeps classification in adapters and policy in one place.

**Safe-anchor mid-stream resume, as in ZCode.** Resuming a partially emitted
model stream requires provider-specific anchors and risks duplicating partial
output. This design explicitly refuses to retry after any content is emitted;
mid-stream recovery stays deferred.

**Panic = abort the process.** A single buggy tool taking down the whole agent
process is unacceptable for a long-lived app-server. Isolating panics per tool
call converts a crash into a visible error result.

**Per-tool retry inside the loop.** Retrying tool executions generically can
duplicate side effects (writes, shell commands). Tool failures become error
results; only model calls with zero emitted content are retried automatically.

## Consequences

- Every failure carries machine-readable classification from the adapter,
  through core events, into session entries and the wire, at the cost of a
  workspace-wide `LoomError` migration and review vigilance against
  misclassified constructors.
- String heuristics for overflow remain at the adapter boundary until providers
  expose reliable codes; they can misclassify novel error text.
- Panic catching relies on `AssertUnwindSafe`; poisoned shared state inside a
  tool is not rolled back and may surface as later errors.
- Removing adapter retries means a custom `ModelProvider` must classify errors
  correctly to be retried at all.
- Coalescing high-frequency tool output (~30 ms windows) trades latency for
  frame volume; slow consumers still exert backpressure up the stream.
- `RetryMiddleware` buffering leading compaction metadata means a retried call
  whose compaction metadata was emitted by the failed attempt does not replay
  those events; only the final attempt's metadata reaches consumers.
- Tool updates are best-effort transient signals; consumers that disconnect
  mid-tool see only the persisted transcript and terminal `tool_end`.
- The 1000-line Rust file-size ratchet limited growth in `agent.rs` and core
  tests; new logic lives in `guard.rs`, `retry.rs`, `tool_exec.rs`,
  `tool_batch.rs`, `tool_validate.rs`, and `streaming_json.rs`.

## Verification

- `crates/loom-core/tests/error_taxonomy.rs` covers `LoomError` fields,
  `ErrorKind`/`ErrorPhase` round-trips, and `is_context_overflow`.
- `crates/loom-core/tests/panic_isolation.rs` covers panicking tools (error
  result, loop continues) and panicking hooks/providers (error event, run ends).
- `crates/loom-core/tests/retry_middleware.rs` covers retry budgets, backoff
  and `retry_after_ms` handling, cancellation during backoff, no retry after
  content, metadata buffering, and `RetryStart`/`RetryEnd` events;
  `crates/loom-providers/tests/retry_after.rs` covers Retry-After and HTTP-date
  parsing.
- `crates/loom-core/tests/tool_streaming.rs`, `streaming_json.rs`,
  `tool_validate.rs`, and `preflight_and_hooks.rs` cover tool updates,
  streaming argument parsing, argument validation, and preflight/after-hook
  behavior; `crates/loom-compaction/tests/compaction_events.rs` covers
  compaction lifecycle events.
- `crates/loom-providers/tests/error_classification.rs` covers single-attempt
  HTTP/transport/stream classification and `openai_responses.rs` covers the
  Responses adapter's mapping and errors;
  `crates/loom-structured/tests/structured_output.rs` covers native/fallback
  structured output and validation retries.
- `crates/loom-coding-agent/tests/retry_pipeline.rs`, `timeouts.rs`,
  `custom_providers.rs`, and `config_settings.rs` cover `[retry]`, `[tools]`,
  `[media]`, and custom provider kind wiring.
- `crates/loom-mcp` tests cover request timeout and error classification;
  `crates/loom-coding-agent/tests/bash_streaming.rs` covers Bash deltas.

## Deferred

- Mid-stream resume and safe-anchor retry after partial content.
- Provider-specific structured overflow codes to replace message heuristics.
- Tool-level automatic retry.
- Automatic 401 token refresh/retry in the model loop; auth failures remain
  explicit errors while provider OAuth refresh is exposed programmatically.
