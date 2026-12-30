# Agent Note: Context management and prompt cache stability remediation

Status: proposed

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
- **Stale `error_evidence` polluted 17 consecutive calls (T20–T36, >8 min)**: A single 86-byte `ENOENT` in T19 stayed re-injected in S3 across T20–T36 because `latest_real_tool_error` (`crates/loom-runtime/src/context/error_evidence.rs:462-538`) only increments `trailing_ok_assistant_turns` on text-only assistant messages (`!any(ToolCall)`), with `retain_turns = 2`.

### Full-workspace defect inventory (19 verified findings)

**P0 — Direct prefix-cache destruction & core invariant violations**
1. **D-01**: Sliding-window microcompact fires every turn above `soft_limit` (`0.75 * input_limit`) for `>= 256` tokens, mutating S2, bumping `context_epoch`, and clearing `epoch_anchor` (`crates/loom-runtime/src/context/projector.rs:891-930`, `crates/loom-session/src/microcompact.rs:495-568`).
2. **D-02**: Hardcoded `DEFAULT_IDLE_CACHE_TTL = 300s` triggers blind microcompaction on idle gaps even when upstream cache is still warm (`projector.rs:40, 902-927`).
3. **D-03**: Sliding-window `limit_context_media` replaces 1 oldest image on every new image past `max_context_images` (5), busting S2 cache and clearing `epoch_anchor` on every image (`crates/loom-session/src/media.rs:72-83`, `projector.rs:934`, `projector_commit.rs:547-557`).
4. **D-04**: `BudgetMiddleware` pushes volatile `<rollout_budget>` into S2 `request.messages` instead of S3 `ephemeral_tail`, causing `EpochSwitchReason::PrefixDiverged` every turn and bypassing `S3BudgetGate` (`crates/loom-coding-agent/src/budget.rs:34-46`).

**P1 — Context pollution, security guardrail gaps, provider cache & telemetry bugs**
5. **D-05**: `error_evidence::latest_real_tool_error` scans across tool loops and prior turns (`error_evidence.rs:462-538`).
6. **D-06**: OpenAI Chat and OpenAI Responses emit S3 `ephemeral_tail` as standalone `role: "user"` turns after `tool`/`function_call_output` (`crates/loom-providers/src/openai/chat/request.rs:149-156, 237-262`, `openai/responses/request.rs:84-101`).
7. **D-07**: OpenAI Chat `cache_control_format` flips prior `user` messages between `String` and `Array` across turns, skips `role: "tool"`, and lacks block/whitespace filtering (`openai/chat/request.rs:146-148, 195-225`, `loom-runtime/src/provider.rs:448-450`).
8. **D-08**: No unified cache retention abstraction; Anthropic hardcodes `5m` TTL without `1h` option, `anthropic-beta` header, or `ephemeral_{5m,1h}_input_tokens` parsing/pricing; OpenAI omits `prompt_cache_retention` (`anthropic/request.rs:133, 161, 311`, `provider.rs:159-162`, `stream.rs:25-49`, `models.rs:36-37`).
9. **D-09**: `RuntimeRequestHook` is registered at `STAGE_DEFAULT` (`0`) rather than final stage (`i32::MAX`), allowing `STAGE_LATE` (`100`) `before_provider_request` hooks to bypass `S3BudgetGate`, `ProvenanceFormatter` escaping, and `prompt_cache_key` (`crates/loom-runtime/src/session/build.rs:751-757`).
10. **D-10**: Subagent child runs omit `RuntimeRequestProjector` and `RuntimeRequestHook` (raw untrusted S3 payloads, unbounded S3), and subagent resume unconditionally mutates canonical working transcripts with a `HashMap<tool_call_id, EntryId>` collision (`crates/loom-coding-agent/src/subagent/child.rs:566-655`).
11. **D-11**: `CompactionThrashState` compares against `soft_limit` (`0.75 * input_limit`) instead of `input_limit`, falsely tripping `ErrorKind::CompactionThrashing` (`crates/loom-runtime/src/session/compaction.rs:973-978, 1140-1146`).
12. **D-12**: `ToolSearchTool.description` embeds mutable group/namespace/deferred counts, mutating an early `tools[]` slot on `rebuild_agent()` and triggering `ToolSchemaChanged` (`crates/loom-runtime/src/tools/tool_search.rs:128-146`).
13. **D-13**: `DynamicContextPromptHook` ignores `profile.exclude_default_components` and `profile.inject_context_files = Some(false)` (`crates/loom-coding-agent/src/host/hooks.rs:498-502, 583-592`).
14. **D-14**: `RuntimeJobExecutor` writes auxiliary job `EntryKind::Usage` into the parent session using raw `context.model`, clobbering parent `latest_usage`, `ctx %`, and `cache %` on `RefreshSnapshot`/`StateChanged` (`crates/loom-runtime/src/extensions/abi_services/jobs.rs:413-422`, `loom-session/src/usage.rs:68-78`).
15. **D-15**: Zero observability for microcompaction / epoch switches in session or journal, and no canonical `missed_tokens` tracking separating true cache misses from denominator dilution (`projector_commit.rs`, `loom-tui/src/view/format.rs:68-82`).

**P2 — Boundary, precision & determinism defects**
16. **D-16**: Compaction v2 treats `SubagentNotification` / `TaskNotification` / `BranchSummary` / `ExtensionContent` as user turn boundaries and can cut inside an open `ToolCall -> ToolResult` span; `loom-session` vs. `loom-compaction` budget formulas diverge and omit `max_output_tokens`/S0/S3 (`crates/loom-session/src/compaction.rs:40-108, 143-349, 413-425`, `projector.rs:866, 900`).
17. **D-17**: `PRIORITY_ERROR_EVIDENCE` (`95`) collides with `goal_reminder` (`95`) and `S3Category::GoalOrError` water-fills `goal_objective` (`100`) equally; `FailureRecord` hardcodes `*:unknown` origin; `FailureLoopState::select_nudge` burns `max_nudges` before provider acceptance; `PlanRequestContextHook` keeps injecting up to 2,000 chars of completed plan when inactive; dead duplicate `PlanPromptHook` in `prompt.rs`.
18. **D-18**: `McpClient::list_tools`/`list_resources` preserve unsorted server order; `McpResourceTool` description churns in-place; OpenAI Chat stream overwrites `cached_tokens`/`cache_write_tokens`/`completion_tokens` instead of `.max()` and can emit bogus `100%` when `prompt_tokens` is absent; OpenAI whitespace/empty text blocks; Anthropic `merge_extra` lacks a 4-breakpoint guard.
19. **D-19**: `OutputBudgetMiddleware` appends truncation receipt after `max_chars`, fails open on `BlobStore::put` error, and drops over-budget `ContentBlock::Custom` silently; `PromptSnapshot` double-writes on turn 1; `CaptureOnAcceptStream` latches on metadata events (`RetryStart`/`CompactionStart`).

## Proposal

### Placement gate

- **Layer 1 (`loom-core`)**: Add `HookRegistration::STAGE_FINAL` (`i32::MAX`) and optional request-level `skip_cache_write: bool` hint on `ModelRequest`; keep `ephemeral_tail` structurally separate from `messages`. Zero I/O, tool names, or provider specifics.
- **Layer 2 (`loom-compaction`, `loom-session`, `loom-artifacts`, `loom-mcp`)**: Unified `ContextBudget` threshold math; default-off automatic microcompact + opt-in hysteresis/cost-benefit config; batch hysteresis `MediaCapConfig`; `UsageOrigin` discriminator on `EntryKind::Usage`; notification-safe Compaction v2 cut points; deterministic `McpClient::list_tools`/`list_resources` sorting; `OutputBudgetMiddleware` receipt budget reservation and fail-closed spill truncation.
- **Layer 3 (`loom-runtime`, `loom-providers`, `loom-protocol`, `loom-app-server`, `loom-tui`)**: Tail-batch `latest_real_tool_error` & `FailureRecord` attribution; `RuntimeRequestHook` pinned to `STAGE_FINAL`; `ContextEpochSwitched` / `MicrocompactApplied` events; canonical `missed_tokens` cache-miss tracker; `RuntimeJobExecutor` auxiliary usage isolation; `FailureLoopState` post-acceptance nudge accounting; static `ToolSearchTool` / sorted `McpResourceTool` descriptions; OpenAI `role: "developer"` S3 projection & `cache_control_format` stability; unified `CacheRetention::{None, Short, Long}` (Anthropic `5m`/`1h` + dual-tier pricing, OpenAI `prompt_cache_retention: "24h"`); warm-cache compaction summarization (`tools[]` reuse + `skip_cache_write` + thinking omission); protocol/TUI telemetry.
- **Layer 4 (`loom-coding-agent`)**: Migrate `BudgetMiddleware` reminder from S2 to S3 `BudgetRequestContextHook`; wire `RuntimeRequestProjector` + `RuntimeRequestHook` into subagent child runs and fix resume mutation/`tool_call_id` collision; fix `DynamicContextPromptHook` profile flags; stop `PlanRequestContextHook` post-plan injection and delete unused `PlanPromptHook`.
- **Secondary-host proof (`loom-secondary-host`)**: Harness-only tests (no `loom-coding-agent` dependency) proving every new policy/hook/provider knob is configurable, replaceable, and disableable.

### Implementation slices (6 independent, verifiable increments)

1. **Slice 1 — S3 `error_evidence` & `BudgetMiddleware` S2-to-S3 migration** (`D-04`, `D-05`, `D-17`):
   - Restrict `latest_real_tool_error` to the immediately-preceding contiguous `Role::Tool` run at the tail of `messages` (break on first non-`Role::Tool`; skip `synthetic: true`; preserve `ErrorEvidenceConfig.enabled` / `without_error_evidence()`).
   - Preserve actual `FailureRecord` origin attribution (`tool:<name>`, `ext:<id>`, `delegation:<id>`, `provider:<name>`).
   - Lower `PRIORITY_ERROR_EVIDENCE` to `90` and protect `priority >= 100` goals before trimming `90..99` reminders/errors in `S3BudgetGate`.
   - Move `BudgetMiddleware`'s `<rollout_budget>` reminder out of `request.messages` into a `BudgetRequestContextHook` emitting an S3 `ContextItem`.
   - Split `FailureLoopState::select_nudge` (read-only) from `record_nudge_sent` (post-acceptance commit); stop `PlanRequestContextHook` when `active == false`; remove dead `PlanPromptHook`.

2. **Slice 2 — Immutable-prefix default, opt-in hysteresis microcompact, opt-in idle TTL & batch media cap** (`D-01`, `D-02`, `D-03`, `D-16` partial):
   - Default `MicrocompactConfig.auto_pressure_enabled = false` and `idle_cache_ttl = None`, keeping S2 100% immutable until durable Compaction v2 (matching the immutable-prefix consensus observed in `codex`, `pi`, and `ZCode`'s opt-in design).
   - When a host explicitly opts in (`auto_pressure_enabled = true`), enforce hysteresis + cache cost-benefit gating: default pressure ratio `0.85 * input_limit`, `effective_min_savings = max(8_000, 0.15 * input_limit)`, payoff check `savings * cache_payoff_turns (3) >= invalidated_cached_tokens` (unless `pressure >= 0.92 * input_limit`), post-commit batch cooldown, and `current_s3` included in `effective_pressure`. Opt-in `idle_cache_ttl` must also pass the elevated `min_savings_tokens` gate.
   - Replace per-image media eviction with batch hysteresis (`max_context_images = 5`, `media_hysteresis_slack = 3`, high-water mark `8` -> batch evict back to `5`, or piggyback on an already-triggered `Microcompact` epoch).

3. **Slice 3 — Epoch observability, auxiliary usage isolation & `missedTokens` cache telemetry** (`D-14`, `D-15`):
   - Emit structured `ContextEpochSwitched` / `MicrocompactApplied` journal/diagnostic events whenever `ProjectionCommitMiddleware` switches epoch (`epoch_id`, `reason`, `tokens_before_est`, `tokens_after_est`, `saved_tokens_est`, `compacted_batches`, `omitted_media_delta`, `invalidated_prefix_tokens_est`).
   - Add `#[serde(default)] pub origin: UsageOrigin` (`Main` | `Auxiliary`) to `EntryKind::Usage`; have `RuntimeJobExecutor` tag `UsageOrigin::Auxiliary` and record provider-resolved `message.model`; filter `loom_session::latest_usage` strictly to `UsageOrigin::Main`.
   - Add canonical cache-miss tracking (adapted from `pi`'s `cache-stats.ts`): `missed_tokens = min(prev_prompt_tokens, curr_prompt_tokens).saturating_sub(cache_read)` with a `1,024`-token noise floor, sticky `reported_cache`, reset on `Compaction`/`BranchSummary` (not model switch), and a structured diagnostic event when `missed_tokens >= 20_000`.
   - Extend `ContextUsage` in `loom-protocol` with optional additive `session_cache_read_tokens`, `session_prompt_tokens`, `prev_prompt_tokens`, and `missed_cache_tokens`; surface cumulative and prefix-retention clarity in `loom-tui`.

4. **Slice 4 — S0/S3 security guardrails, subagent parity & tool determinism** (`D-09`, `D-10`, `D-12`, `D-13`, `D-18` partial):
   - Register `RuntimeRequestHook` at `HookRegistration::STAGE_FINAL` (`i32::MAX`) so no `STAGE_LATE` hook can bypass `S3BudgetGate`, `ProvenanceFormatter` escaping, or `prompt_cache_key`.
   - Wire `RuntimeRequestProjector` and `RuntimeRequestHook` into subagent child runs; remove unconditional canonical transcript mutation on subagent resume and replace `index_tool_result_entry_ids` with position-aware `microcompact_tool_batches_with_positions`.
   - Honor `profile.exclude_default_components` and `profile.inject_context_files` in `DynamicContextPromptHook`.
   - Sort `McpClient::list_tools` by `name` and `list_resources` by `uri`; remove mutable live counts from `ToolSearchTool.description` and unsorted resource lists from `McpResourceTool.description`.

5. **Slice 5 — Provider wire encoding & unified `CacheRetention` upgrade** (`D-06`, `D-07`, `D-08`, `D-18` partial):
   - Project text-only S3 `ephemeral_tail` as `role: "developer"` on OpenAI Responses and OpenAI Chat (when `compat.supports_developer_role == true`), falling back to merged `role: "user"` for media-bearing S3 items or `supports_developer_role == false`. Keep Anthropic's existing S2-anchored `cache_control` + merged trailing `user` message.
   - Stabilize OpenAI Chat `cache_control_format` (always emit `Value::Array` for text `user` messages when enabled, support `role: "tool"` breakpoints where compatible, skip `image_url`/whitespace parts), use `.max()` in OpenAI Chat stream usage aggregation with a `raw_prompt_tokens` guard, and filter whitespace-only text blocks consistently.
   - Introduce unified `CacheRetention::{None, Short, Long}` (default `Short`): `Long` enables Anthropic `ttl: "1h"` + `anthropic-beta: extended-cache-ttl-2025-04-11` + `ephemeral_{5m,1h}_input_tokens` parsing and dual-tier `ModelPricing`, and OpenAI `prompt_cache_retention: "24h"` where supported.
   - Add `skip_cache_write` support on Anthropic (shifting the moving `cache_control` breakpoint one non-system message earlier) and guard `merge_extra` against exceeding Anthropic's 4-breakpoint cap.

6. **Slice 6 — Compaction v2 precision, warm-cache summarization, thrash guard & `OutputBudgetMiddleware` hardening** (`D-11`, `D-16`, `D-19`):
   - Fix `CompactionThrashState` to compare against `input_limit_tokens()` instead of `soft_limit_tokens()`.
   - Unify `loom-session` / `loom-compaction` budget math (including `max_output_tokens`, `S0`, and `S3`).
   - Pass the main loop's identical `tools[]` prefix and `skip_cache_write = true` (Anthropic) to compaction summarization calls so summarization hits the warm prefix cache without writing a throwaway cache entry, and omit historical `Thinking` blocks from compaction serialization.
   - Exclude `SubagentNotification`, `TaskNotification`, `BranchSummary`, and `ExtensionContent` from Compaction v2 user turn boundaries and forbid cuts inside open `ToolCall -> ToolResult` spans.
   - Reserve truncation receipt length inside `OutputBudgetMiddleware`'s `max_chars`, fail closed on `BlobStore::put` errors, emit an explicit marker for omitted `ContentBlock::Custom`, deduplicate turn-1 `PromptSnapshot`, and latch `CaptureOnAcceptStream` only on real provider acceptance events.

Related notes: [Context engineering system](./2026-12-23-context-engineering-system.md), [Environment error handling](./2026-12-27-environment-error-handling.md).

## Alternatives considered

1. **Keep automatic pressure-based microcompact enabled by default with hysteresis gating**: Rejected after benchmarking `codex` (no request-time microcompact), `pi` (no automatic microcompact), and `ZCode` (opt-in `enabled = false`). Defaulting to an immutable S2 prefix until durable Compaction v2 eliminates self-inflicted cache busts while keeping the upgraded hysteresis + cost-benefit microcompact available as an opt-in capability.
2. **Raise `DEFAULT_IDLE_CACHE_TTL` to 30–60 minutes instead of defaulting to `None`**: Rejected because upstream TTL varies across providers and proxies (5m, 1h, implicit proxy caching verified warm at 19m14s+ in T7). Wall-clock guessing without host opt-in risks self-inflicted cache invalidations.
3. **Disable caching (`CacheRetention::None`) on compaction summarization calls**: Rejected in favor of reusing the live `tools[]` prefix with `skip_cache_write = true` (adapted from `ZCode` and `codex`), which achieves warm-prefix cache hits on summarization input without writing a throwaway cache entry.
4. **Replace TUI footer `cache XX%` with cumulative session hit rate only**: Rejected because smoothing masks sudden single-call regressions; keeping single-call accuracy alongside `missed_tokens` diagnostics (`>= 20k` threshold, `1,024` noise floor) and cumulative/prefix-retention fields gives full observability.
5. **Add active background cache warming (`pi`), rapid-refill compaction breakers (`ZCode`), annotation-driven file-ops lists (`pi`), or UUIDv5 synthetic IDs (`codex`) in this effort**: Deferred out of scope to keep remediation tightly focused on verified P0/P1/P2 defects.

## Acceptance criteria

- **Slice 1**: Regression tests verify `latest_real_tool_error` surfaces errors only in the trailing `Role::Tool` batch (including parallel mixed batches), clears on subsequent successful tool batches or new user turns, preserves `FailureRecord` attribution, keeps `PRIORITY_GOAL > goal_reminder > PRIORITY_ERROR_EVIDENCE`, routes `BudgetRequestContextHook` through S3 with zero `PrefixDiverged`, prevents aborted requests from burning `FailureLoopState` nudges, and stops `PlanRequestContextHook` when inactive.
- **Slice 2**: Regression tests verify default sessions perform zero automatic pressure or idle-TTL microcompaction; opt-in microcompact blocks net-negative harvests (replaying T34) and allows high-yield harvests with cooldown; media capping freezes between 5 and 8 images and batch-evicts to 5 on the 9th image.
- **Slice 3**: Regression tests verify `ContextEpochSwitched` events are recorded on every epoch transition, `RuntimeJobExecutor` auxiliary usage never alters parent `latest_usage`/`ctx %`/`cache %`, and `missed_tokens` ignores `<= 1,024` alignment jitter while flagging `>= 20,000` true misses (zero miss on denominator-dilution turns).
- **Slice 4**: Regression tests verify a `STAGE_LATE` `before_provider_request` hook cannot bypass `RuntimeRequestHook` (`STAGE_FINAL`), subagent runs enforce `S3BudgetGate` and `ProvenanceFormatter` without mutating canonical resume transcripts or colliding `tool_call_id`s, `DynamicContextPromptHook` respects profile flags, and `McpClient`/`ToolSearchTool`/`McpResourceTool` preserve deterministic `tools[]` ordering and schemas.
- **Slice 5**: Provider wire tests verify OpenAI Responses/Chat project text-only S3 as `role: "developer"` (with media and `supports_developer_role = false` fallback), OpenAI Chat `cache_control_format` keeps stable array shape across turns, stream usage uses `.max()`, unified `CacheRetention::Long` emits Anthropic `1h` TTL + beta header + dual-tier pricing and OpenAI `prompt_cache_retention: "24h"`, and `skip_cache_write` shifts the Anthropic moving breakpoint one message earlier.
- **Slice 6**: Regression tests verify `CompactionThrashState` uses `input_limit`, compaction summarization reuses `tools[]` with `skip_cache_write` and omits `Thinking` blocks, notifications never split `ToolCall -> ToolResult` spans, `OutputBudgetMiddleware` stays within `max_chars` and fails closed on spill error, and `CaptureOnAcceptStream` ignores metadata events.
- **Secondary-host & workspace gates**: `loom-secondary-host` proves every new harness seam without `loom-coding-agent`; `python tools/check_changes.py --all` passes (`fmt`, `clippy`, workspace tests, `verify_agent_notes`, `check_file_size`, `check_boundaries`).

## Risks

- **Higher memory/token growth before durable compaction when automatic microcompact defaults to off**: Without automatic microcompact, read-heavy sessions reach durable Compaction v2 sooner instead of silently trimming old tool outputs at 75%. Mitigated by execution-time `OutputBudgetMiddleware` truncation (32 KiB cap), warm-cache Compaction v2 summarization (`skip_cache_write` + identical `tools[]`), and opt-in hysteresis microcompact for hosts that explicitly prefer pre-compaction trimming.
- **Third-party OpenAI-compatible gateways rejecting `role: "developer"` or `prompt_cache_retention`**: Mitigated by gating `role: "developer"` on `compat.supports_developer_role` (falling back to merged `role: "user"`) and gating `prompt_cache_retention` on explicit `CacheRetention::Long` + model/compat support.
- **Anthropic `1h` TTL write-cost multiplier (2.0x vs. 1.25x)**: Mitigated by keeping `CacheRetention::Short` (`5m`) as the default and accurately parsing `ephemeral_1h_input_tokens` with `cache_write_1h_per_million` pricing so cost telemetry reflects actual spend.
- **Compaction `skip_cache_write` + `tools[]` reuse on tiny/custom summarizer models**: If a host configures a separate lightweight summarizer model different from the main session model, reusing the main prefix will not hit cache anyway; `skip_cache_write` remains safe because it only avoids writing a throwaway entry, and hosts can still override summarizer retention via config.
