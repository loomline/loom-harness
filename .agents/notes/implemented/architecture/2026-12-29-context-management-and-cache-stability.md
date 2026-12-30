# Agent Note: Context management and prompt cache stability remediation

Status: implemented

## Problem

Forensic analysis of a live 40-turn session (`input_tokens = 352,099`, `cache_read = 2,712,629`, `cache_creation = 0`) combined with a full-workspace audit of context assembly, compaction, projection, and provider wire encoding revealed systemic defects causing severe prompt-cache instability ("cache oscillating wildly") and multi-turn stale context pollution.

### Forensic evidence (live 40-turn session)

- **Silent sliding-window microcompaction destroyed cached prefixes twice (T18, T34)**:
  - At T18 (`gap = 0s`), crossing `soft_limit = 120k` (`0.75 * 160k`) silently rewrote T7–T12 in S2 with zero journal/session log entry, dropping `cache_read` from `112,128` (`98.3%`) to `18,176` (`32.7%`).
  - At T34 (`gap = 0s`), crossing `120k` again compacted T13–T26, saving only `~15–17k` tokens while invalidating **`67,584` cached tokens** and forcing `69,613` uncached input tokens.
- **Hardcoded 300s idle TTL self-destructed a warm upstream cache (T37 vs. control T7)**:
  - At T7 (`gap = 19m14s`, 4 batches, no microcompact), `cache_read = 16,600 / 17,265` (**`96.1%` hit**), proving upstream cache remained warm past 19 minutes.
  - At T37 (`gap = 17m56s`, raw prompt `118.7k < 120k`), `DEFAULT_IDLE_CACHE_TTL = 300s` (`crates/loom-runtime/src/context/projector.rs:40`) set `ttl_triggered = true`, compacted T28/T30 (`~5k` saved), and destroyed **`39,168` cached tokens** (`97.4% -> 64.1%`).
  - T18 + T34 + T37 alone accounted for **`147,623 / 352,099` (`41.9%`)** of all uncached input tokens in the session.
- **Denominator dilution looked like cache misses (T8–T11)**: `cache_read == prev_tot_p` (`100%` prior-prefix hit), yet single-call `cache %` dropped to `58.2%–74.4%` because parallel file reads added `+12k–21k` new tokens per turn and telemetry did not distinguish true prefix misses from new-token dilution.
- **Stale `error_evidence` polluted 17 consecutive calls (T20–T36, >8 min)**: A single 86-byte `ENOENT` in T19 stayed re-injected in S3 across T20–T36 because `latest_real_tool_error` (`crates/loom-runtime/src/context/error_evidence.rs`) only incremented `trailing_ok_assistant_turns` on text-only assistant messages (`!any(ToolCall)`), with `retain_turns = 2`.

### Defect inventory (19 verified findings)

**P0 — Direct prefix-cache destruction & core invariant violations**
1. **D-01**: Sliding-window microcompact fired every turn above `soft_limit` (`0.75 * input_limit`) for `>= 256` tokens, mutating S2, bumping `context_epoch`, and clearing `epoch_anchor`.
2. **D-02**: Hardcoded `DEFAULT_IDLE_CACHE_TTL = 300s` triggered blind microcompaction on idle gaps even when upstream cache was still warm.
3. **D-03**: Sliding-window `limit_context_media` replaced 1 oldest image on every new image past `max_context_images` (5), busting S2 cache and clearing `epoch_anchor` on every image.
4. **D-04**: `BudgetMiddleware` pushed volatile `<rollout_budget>` into S2 `request.messages` instead of S3 `ephemeral_tail`, causing `EpochSwitchReason::PrefixDiverged` every turn and bypassing `S3BudgetGate`.

**P1 — Context pollution, security guardrail gaps, provider cache & telemetry bugs**
5. **D-05**: `error_evidence::latest_real_tool_error` scanned across tool loops and prior turns.
6. **D-06**: OpenAI Chat and OpenAI Responses emitted S3 `ephemeral_tail` as standalone `role: "user"` turns after `tool`/`function_call_output`.
7. **D-07**: OpenAI Chat `cache_control_format` flipped prior `user` messages between `String` and `Array` across turns, skipped `role: "tool"`, and lacked block/whitespace filtering.
8. **D-08**: No unified cache retention abstraction; Anthropic hardcoded `5m` TTL without `1h` option, `anthropic-beta` header, or `ephemeral_{5m,1h}_input_tokens` parsing/pricing; OpenAI omitted `prompt_cache_retention`.
9. **D-09**: `RuntimeRequestHook` was registered at `STAGE_DEFAULT` (`0`) rather than final stage (`i32::MAX`), allowing `STAGE_LATE` (`100`) `before_provider_request` hooks to bypass `S3BudgetGate`, `ProvenanceFormatter` escaping, and `prompt_cache_key`.
10. **D-10**: Subagent child runs omitted `RuntimeRequestProjector` and `RuntimeRequestHook`, and subagent resume unconditionally mutated canonical working transcripts with a `HashMap<tool_call_id, EntryId>` collision.
11. **D-11**: `CompactionThrashState` compared against `soft_limit` (`0.75 * input_limit`) instead of `input_limit`, falsely tripping `ErrorKind::CompactionThrashing`.
12. **D-12**: `ToolSearchTool.description` embedded mutable group/namespace/deferred counts, mutating an early `tools[]` slot on `rebuild_agent()` and triggering `ToolSchemaChanged`.
13. **D-13**: `DynamicContextPromptHook` ignored `profile.exclude_default_components` and `profile.inject_context_files = Some(false)`.
14. **D-14**: `RuntimeJobExecutor` wrote auxiliary job `EntryKind::Usage` into the parent session using raw `context.model`, clobbering parent `latest_usage`, `ctx %`, and `cache %` on `RefreshSnapshot`/`StateChanged`.
15. **D-15**: Zero observability for microcompaction / epoch switches in session or journal, and no canonical `missed_tokens` tracking separating true cache misses from denominator dilution.

**P2 — Boundary, precision & determinism defects**
16. **D-16**: Compaction v2 treated `SubagentNotification` / `TaskNotification` / `BranchSummary` / `ExtensionContent` as user turn boundaries and could cut inside an open `ToolCall -> ToolResult` span; `loom-session` vs. `loom-compaction` budget formulas diverged and omitted `max_output_tokens`/S0/S3.
17. **D-17**: `PRIORITY_ERROR_EVIDENCE` (`95`) collided with `goal_reminder` (`95`) and `S3Category::GoalOrError` water-filled `goal_objective` (`100`) equally; `FailureRecord` hardcoded `*:unknown` origin; `FailureLoopState::select_nudge` burned `max_nudges` before provider acceptance; `PlanRequestContextHook` kept injecting completed plans when inactive; dead duplicate `PlanPromptHook` remained in `prompt.rs`.
18. **D-18**: `McpClient::list_tools`/`list_resources` preserved unsorted server order; `McpResourceTool` description churned in-place; OpenAI Chat stream overwrote `cached_tokens`/`cache_write_tokens`/`completion_tokens` instead of `.max()`; OpenAI whitespace/empty text blocks; Anthropic `merge_extra` lacked a 4-breakpoint guard.
19. **D-19**: `OutputBudgetMiddleware` appended truncation receipt after `max_chars`, failed open on `BlobStore::put` error, and dropped over-budget `ContentBlock::Custom` silently; `PromptSnapshot` double-wrote on turn 1; `CaptureOnAcceptStream` latched on metadata events (`RetryStart`/`CompactionStart`).

## Decision

### Placement gate

- **Layer 1 (`loom-core`)**: Added `HookRegistration::STAGE_FINAL` (`i32::MAX`) and optional request-level `skip_cache_write: bool` hint on `ModelRequest`; kept `ephemeral_tail` structurally separate from `messages`. Zero I/O, tool names, or provider specifics.
- **Layer 2 (`loom-compaction`, `loom-session`, `loom-artifacts`, `loom-mcp`)**: Unified `ContextBudget` threshold math; default-off automatic microcompact + opt-in hysteresis/cost-benefit config; batch hysteresis via `limit_context_media_with_hysteresis`; `UsageOrigin` discriminator on `EntryKind::Usage`; notification-safe Compaction v2 cut points; deterministic `McpClient::list_tools`/`list_resources` sorting; `OutputBudgetMiddleware` receipt budget reservation and fail-closed spill truncation.
- **Layer 3 (`loom-runtime`, `loom-providers`, `loom-protocol`, `loom-app-server`, `loom-tui`)**: Tail-batch `latest_real_tool_error` & `FailureRecord` attribution; `RuntimeRequestHook` pinned to `STAGE_FINAL`; `SessionEvent::ContextEpochSwitched` telemetry; canonical `missed_tokens` cache-miss tracker; `RuntimeJobExecutor` auxiliary usage isolation; `FailureLoopState` post-acceptance nudge accounting; static `ToolSearchTool` / sorted `McpResourceTool` descriptions; OpenAI `role: "developer"` S3 projection (gated on `is_trusted_ephemeral(message)`) & `cache_control_format` stability; unified `CacheRetention::{None, Short, Long}` (Anthropic `5m`/`1h` + dual-tier pricing, OpenAI `prompt_cache_retention: "24h"`); warm-cache compaction summarization (`tools[]` reuse + `skip_cache_write` + thinking omission); protocol/TUI telemetry.
- **Layer 4 (`loom-coding-agent`)**: Migrated `BudgetMiddleware` reminder from S2 to S3 `BudgetRequestContextHook`; wired `RuntimeRequestProjector` + `RuntimeRequestHook` into subagent child runs and fixed resume mutation/`tool_call_id` collision; fixed `DynamicContextPromptHook` profile flags; stopped `PlanRequestContextHook` post-plan injection and deleted unused `PlanPromptHook`.
- **Secondary-host proof (`loom-secondary-host`)**: Harness-only tests (no `loom-coding-agent` dependency) prove every new policy/hook/provider knob is configurable, replaceable, and disableable.

### Shipped remediation (6 slices)

1. **S3 `error_evidence` & `BudgetMiddleware` S2-to-S3 migration** (`D-04`, `D-05`, `D-17`):
   - `latest_real_tool_error` inspects only the immediately-preceding contiguous `Role::Tool` run at the tail of `messages` (breaks on first non-`Role::Tool`; skips `synthetic: true`; preserves `ErrorEvidenceConfig.enabled` / `without_error_evidence()`).
   - Preserves actual `FailureRecord` origin attribution (`tool:<name>`, `ext:<id>`, `delegation:<id>`, `provider:<name>`).
   - Lowers `PRIORITY_ERROR_EVIDENCE` to `90` and protects `priority >= 100` goals before trimming `90..99` reminders/errors in `S3BudgetGate`.
   - Moves `BudgetMiddleware`'s `<rollout_budget>` reminder out of `request.messages` into a `BudgetRequestContextHook` emitting an S3 `ContextItem`.
   - Splits `FailureLoopState::select_nudge` (read-only) from `record_nudge_sent` (post-acceptance commit); stops `PlanRequestContextHook` when `active == false`; removes dead `PlanPromptHook`.

2. **Immutable-prefix default, opt-in hysteresis microcompact, opt-in idle TTL & batch media cap** (`D-01`, `D-02`, `D-03`, `D-16` partial):
   - Defaults `MicrocompactConfig.auto_pressure_enabled = false` and `idle_cache_ttl = None`, keeping S2 immutable until durable Compaction v2.
   - When a host explicitly opts in (`auto_pressure_enabled = true`), enforces hysteresis + cache cost-benefit gating: default pressure ratio `0.85 * input_limit`, `effective_min_savings = max(8_000, 0.15 * input_limit)`, payoff check `savings * cache_payoff_turns (3) >= invalidated_cached_tokens` (unless `pressure >= 0.92 * input_limit`), post-commit batch cooldown, and `current_s3` included in `effective_pressure`. Opt-in `idle_cache_ttl` also enforces the elevated `min_savings_tokens` gate.
   - Replaces per-image media eviction with batch hysteresis via `loom_session::limit_context_media_with_hysteresis` and `RuntimeHooks::with_media_hysteresis_slack(usize)` (no separate `MediaCapConfig` struct): freezes between `max_context_images` (5) and `max_context_images + slack` (8) and batch-evicts back to 5 on overflow or when piggybacking on an already-triggered `Microcompact` epoch.

3. **Epoch observability, auxiliary usage isolation & `missed_tokens` cache telemetry** (`D-14`, `D-15`):
   - Emits structured `SessionEvent::ContextEpochSwitched` events whenever `ProjectionCommitMiddleware` switches epoch (`epoch_id`, `reason`, token before/after/saved estimates, compacted batches, omitted media delta, invalidated prefix estimate). There is no separate `MicrocompactApplied` event; microcompact metrics live directly on `SessionEvent::ContextEpochSwitched`.
   - Adds `#[serde(default)] pub origin: UsageOrigin` to `EntryKind::Usage`, where `UsageOrigin::Auxiliary { job_id: Option<String> }` identifies auxiliary job calls. `RuntimeJobExecutor` tags auxiliary usage and records provider-resolved `message.model`; `loom_session::latest_usage` filters strictly to `UsageOrigin::Main`.
   - Tracks canonical cache misses: `missed_tokens = min(prev_prompt_tokens, curr_prompt_tokens).saturating_sub(cache_read)` with a `1,024`-token noise floor, sticky `reported_cache`, reset on `Compaction`/`BranchSummary` (not model switch), and a structured diagnostic event when `missed_tokens >= 20_000`.
   - Extends `ContextUsage` in `loom-protocol` with optional additive `session_cache_read_tokens`, `session_prompt_tokens`, `prev_prompt_tokens`, `missed_cache_tokens`, and `session_missed_cache_tokens`; surfaces cumulative and prefix-retention clarity in `loom-tui`.

4. **S0/S3 security guardrails, subagent parity & tool determinism** (`D-09`, `D-10`, `D-12`, `D-13`, `D-18` partial):
   - Registers `RuntimeRequestHook` at `HookRegistration::STAGE_FINAL` (`i32::MAX`) so no `STAGE_LATE` hook can bypass `S3BudgetGate`, `ProvenanceFormatter` escaping, or `prompt_cache_key`.
   - Wires `RuntimeRequestProjector` and `RuntimeRequestHook` into subagent child runs; removes unconditional canonical transcript mutation on subagent resume and uses position-aware `microcompact_tool_batches_with_positions`.
   - Honors `profile.exclude_default_components` and `profile.inject_context_files` in `DynamicContextPromptHook`.
   - Sorts `McpClient::list_tools` by `name` and `list_resources` by `uri`; keeps `ToolSearchTool.description` static (no mutable live counts) and sorts `McpResourceTool.description`.

5. **Provider wire encoding & unified `CacheRetention` upgrade** (`D-06`, `D-07`, `D-08`, `D-18` partial):
   - Projects text-only S3 `ephemeral_tail` as `role: "developer"` on OpenAI Responses and OpenAI Chat only when `compat.supports_developer_role == true`, `!has_media` (text-only), **and** `is_trusted_ephemeral(message)` (`crates/loom-providers/src/shared.rs`), falling back to merged `role: "user"` otherwise. Anthropic retains its S2-anchored `cache_control` + merged trailing `user` message.
   - Stabilizes OpenAI Chat `cache_control_format` (always emits `Value::Array` for text `user` messages when enabled, supports `role: "tool"` breakpoints where compatible, skips `image_url`/whitespace parts), uses `.max()` in OpenAI Chat stream usage aggregation, and filters whitespace-only text blocks consistently.
   - Adds unified `CacheRetention::{None, Short, Long}` (default `Short`): `Long` enables Anthropic `ttl: "1h"` + `anthropic-beta: extended-cache-ttl-2025-04-11` + `ephemeral_{5m,1h}_input_tokens` parsing and dual-tier `ModelPricing`, and OpenAI `prompt_cache_retention: "24h"` where supported.
   - Supports `skip_cache_write` on Anthropic (shifting the moving `cache_control` breakpoint one non-system message earlier) and guards `merge_extra` against exceeding Anthropic's 4-breakpoint cap.

6. **Compaction v2 precision, warm-cache summarization, thrash guard & `OutputBudgetMiddleware` hardening** (`D-11`, `D-16`, `D-19`):
   - Compares `CompactionThrashState` against `input_limit_tokens()` instead of `soft_limit_tokens()`.
   - Unifies `loom-session` / `loom-compaction` budget math (including `max_output_tokens`, `S0`, and `S3`).
   - Passes the main loop's identical `tools[]` prefix and `skip_cache_write = true` (Anthropic) to compaction summarization calls so summarization hits the warm prefix cache without writing a throwaway cache entry, and omits historical `Thinking` blocks from compaction serialization.
   - Excludes `SubagentNotification`, `TaskNotification`, `BranchSummary`, and `ExtensionContent` from Compaction v2 user turn boundaries and forbids cuts inside open `ToolCall -> ToolResult` spans.
   - Reserves truncation receipt length inside `OutputBudgetMiddleware`'s `max_chars`, fails closed on `BlobStore::put` errors, emits an explicit marker for omitted `ContentBlock::Custom`, deduplicates turn-1 `PromptSnapshot`, and latches `CaptureOnAcceptStream` only on real provider acceptance events.

Related notes: partially supersedes [Context engineering system](./2026-12-23-context-engineering-system.md) (microcompaction defaults, idle TTL, static `ToolSearchTool` description, OpenAI `developer` S3 projection, `CacheRetention` 1h/24h, batch media hysteresis, `STAGE_FINAL`, warm-cache summarizer); related to [Environment error handling](../../proposed/architecture/2026-12-27-environment-error-handling.md).

## Alternatives considered

1. **Keep automatic pressure-based microcompact enabled by default with hysteresis gating**: Rejected after benchmarking `codex` (no request-time microcompact), `pi` (no automatic microcompact), and `ZCode` (opt-in `enabled = false`). Defaulting to an immutable S2 prefix until durable Compaction v2 eliminates self-inflicted cache busts while keeping the upgraded hysteresis + cost-benefit microcompact available as an opt-in capability.
2. **Raise `DEFAULT_IDLE_CACHE_TTL` to 30–60 minutes instead of defaulting to `None`**: Rejected because upstream TTL varies across providers and proxies (5m, 1h, implicit proxy caching verified warm at 19m14s+ in T7). Wall-clock guessing without host opt-in risks self-inflicted cache invalidations.
3. **Disable caching (`CacheRetention::None`) on compaction summarization calls**: Rejected in favor of reusing the live `tools[]` prefix with `skip_cache_write = true` (adapted from `ZCode` and `codex`), which achieves warm-prefix cache hits on summarization input without writing a throwaway cache entry.
4. **Replace TUI footer `cache XX%` with cumulative session hit rate only**: Rejected because smoothing masks sudden single-call regressions; keeping single-call accuracy alongside `missed_tokens` diagnostics (`>= 20k` threshold, `1,024` noise floor) and cumulative/prefix-retention fields gives full observability.
5. **Add active background cache warming (`pi`), rapid-refill compaction breakers (`ZCode`), annotation-driven file-ops lists (`pi`), or UUIDv5 synthetic IDs (`codex`) in this effort**: Deferred out of scope to keep remediation tightly focused on verified P0/P1/P2 defects.

## Consequences

- **Higher memory/token growth before durable compaction when automatic microcompact defaults to off**: Read-heavy sessions reach durable Compaction v2 sooner instead of silently trimming old tool outputs at 75%. Mitigated by execution-time `OutputBudgetMiddleware` truncation, warm-cache Compaction v2 summarization (`skip_cache_write` + identical `tools[]`), and opt-in hysteresis microcompact for hosts that prefer pre-compaction trimming.
- **Stable prefixes and honest cache telemetry**: Eliminating silent pressure/TTL microcompaction, per-image eviction, mutable `ToolSearchTool` counts, and S2 `<rollout_budget>` injection keeps S0–S2 byte-stable across turns, while `SessionEvent::ContextEpochSwitched` and `session_missed_cache_tokens` separate true prefix misses from denominator dilution.
- **Trusted `developer` role boundary**: Gating OpenAI `role: "developer"` S3 projection on `is_trusted_ephemeral(message)` ensures untrusted external content cannot be elevated to developer instructions, while `compat.supports_developer_role` provides fallback to merged `role: "user"` for gateways lacking `developer` support.
- **Anthropic `1h` TTL write-cost multiplier (2.0x vs. 1.25x)**: Mitigated by keeping `CacheRetention::Short` (`5m`) as the default and accurately parsing `ephemeral_1h_input_tokens` with `cache_write_1h_per_million` pricing so cost telemetry reflects actual spend.
- **Compaction `skip_cache_write` + `tools[]` reuse on custom summarizer models**: If a host configures a separate lightweight summarizer model different from the main session model, reusing the main prefix will not hit cache anyway; `skip_cache_write` remains safe because it avoids writing a throwaway entry.

## Verification

- Harness and unit tests cover tail-batch `latest_real_tool_error`, `FailureRecord` attribution, `BudgetRequestContextHook` S3 routing, default-off microcompact and opt-in hysteresis/cost-benefit gating, `limit_context_media_with_hysteresis` batch eviction, `SessionEvent::ContextEpochSwitched` persistence/streaming, `UsageOrigin::Auxiliary { job_id }` isolation, `session_missed_cache_tokens` accounting, `STAGE_FINAL` ordering, subagent projector parity, `is_trusted_ephemeral` developer-role gating, `CacheRetention::Long`, `skip_cache_write`, `CompactionThrashState`, notification-safe Compaction v2 cuts, `OutputBudgetMiddleware` receipt reservation/fail-closed spill, and `CaptureOnAcceptStream`.
- `loom-secondary-host` verifies harness-level configurability and disableability without `loom-coding-agent` (`context_observability.rs`, `context_projector.rs`, `context_engineering_e2e.rs`).
