# loom-harness Adversarial Review Rubric

Repo-specific high-risk invariants and sibling traps distilled from past
adversarial reviews. Load alongside `AGENTS.md` and relevant playbooks in
`~/.agents/skills/review-lessons/references/`.

## Subagent Isolation, Budgets & Lifecycle

- **Dual-host parity (`loom-subagent` vs `loom-coding-agent`) `[hits: 2]`**:
  Whenever fixing subagent handle attenuation, `context_budget`, `return_budget`,
  or spill grants, verify BOTH `loom-coding-agent::SubagentHost` AND
  `loom-subagent::RuntimeSubagentToolHost` + `ChildExecutionSpec`. Never fix
  only `loom-coding-agent` and leave `RuntimeSubagentToolHost` fail-open or
  ignoring `parent_blob_store_resolver` / `definition.return_budget`.
- **Fail-closed non-root `authorize_context_refs` `[hits: 2]`**:
  Both `SubagentHost::authorize_context_refs_for` and
  `RuntimeSubagentToolHost::authorize_context_refs` must grant ambient authority
  ONLY when `caller_session_id == root_session_id` (with no explicit policy);
  every untracked non-root caller fails closed with `ErrorKind::Permission`.
- **Trusted `blob_grant` persistence on resume `[hits: 1]`**:
  Child resume allowlists (`seed_policy_from_child_session`) must NEVER scan
  `Role::Tool` or `Role::Assistant` text for `blob:` handles. Only manifest
  `context_refs`, child entry IDs, structured `Role::User` media artifacts, and
  trusted `EntryKind::Custom { namespace: Some("subagent"), record: "blob_grant" }`
  records written inside `ScopedBlobStore::with_on_put` (after `store.append`
  succeeds, never pre-committed before I/O) may authorize reads.
- **All 4 subagent return paths + single-spill framing `[hits: 2]`**:
  Foreground delegate, background completion, `report_to_parent` /
  `send_message`, and failure notifications must ALL narrow `return_budget` by
  both `definition.return_budget` and `context_manifest.return_budget`, resolve
  the immediate parent's `BlobStore`, grant spilled blobs to non-root parents,
  and avoid double-spilling framed wrappers (use `fit_spilled_subagent_payload`
  so `blob:<H>` always holds the original payload).
- **Subagent resume `context_budget`, microcompact & `SkillLoadCache` `[hits: 1]`**:
  Resumed children must preserve persisted `metadata.context_manifest.context_budget`
  (narrowed monotonically across parent/persisted/spec and re-applied on model
  switch), clamp `keep_recent_tokens` even when `input_budget() == 0`, use batch
  error/handle-preserving `microcompact_tool_batches`, and wrap durable
  compaction in `CacheClearingCompactionHandler`.

## Extension Host, Leases, Reload & 3-Runtime Parity

- **Mandatory `CallLease` on every dispatch & live-session seam `[hits: 2]`**:
  `CompositeHostBuilder::build()` enforces `router.set_require_call_leases(true)`.
  Every host dispatch path — `LazyBusService` dispatcher, `CommandRegistry::execute`,
  `RuntimeCommandCompleter`, `rebuild_agent`, `dispatch_lifecycle_with_leases`,
  `dispatch_bus_with_leases`, custom points, and `invoke_extension_rpc` — must
  mint or bind fresh leases against the *live* `AbiExecutionScope`
  (`scoped_contributions_guarded` / `mint_guarded_leases_with_router`), never
  reusing load-time leases after `new_session` / `switch_session`.
- **Immutable per-call native lease wrappers (`static_lease_wrappers.rs`) `[hits: 2]`**:
  Never store an active `CallLease` in a shared mutable cell on
  `StaticRustAdapter` (races across concurrent scopes and clobbers sibling
  calls). Wrap every native contribution kind (`Tool`, `Hook`, `Middleware`,
  `Command`, `RpcHandler`, `CompactionHandler`, `CustomPointHandler`,
  `InputAdmissionPredicate`) with an immutable per-call `LeasedNativeRouter`
  and forward every defaulted trait method.
- **Atomic reload & shutdown commit before async broker awaits `[hits: 2]`**:
  In `loom-ext-host` (`reload.rs`, `composite.rs`, `services/ui.rs`), keep
  `PreparedReload` armed across all pre-commit async quiesce awaits. Run
  `ScopedUiService::commit_generation_store`, router `sync_generation`,
  admission predicates, and the `active` generation swap synchronously with
  zero `.await` points, disarm `PreparedReload`, and run
  `apply_broker_plan(...).await` strictly post-commit so mid-await cancellation
  never leaves UI/router split-brain.
- **Adapter composition & origin-ordered tool overlay `[hits: 1]`**:
  Never overwrite a caller-supplied `"native"` adapter when adding built-in
  native extensions (`loom-coding-agent/src/host/mod.rs`); compose via
  `PartitionedRuntimeAdapter`. In `loom-runtime/src/tools.rs::overlay_tools`,
  apply `ToolOrigin::Builtin` entries before non-`Builtin` entries so user
  extensions always override built-in extensions regardless of adapter order.
- **3-runtime parity, host-owned suspend IDs & RPC scope policy `[hits: 2]`**:
  `StaticRustAdapter`, `LuaRuntimeAdapter`, and `RpcRuntimeAdapter` must agree
  on `RuntimeSupportMatrix` load-time rejection, data-plane capabilities, and
  conformance behavior. On persistent tool suspension, always derive
  `interaction_id` on the host (never trust plugin-supplied IDs) and fail closed
  on canonical argument-digest verification. `invoke_extension_rpc`
  (`ext/<id>/<method>`) must enforce `ScopePolicyResolver` alongside generation
  and capability checks.

## App-Server Prompt Tracking, TUI Hygiene & Plan Decoupling

- **Cancellation `Drop` guard & reconnect parity on `ExtensionUiShared` `[hits: 3]`**:
  Pair `pending_ui_prompt_count` with an RAII `Drop` guard, update `PendingUi::params.document` in `ExtensionUiShared::update`, and seed `Snapshot::pending_extension_ui` across all four TUI snapshot paths (`from_snapshot_with_renderers`, `apply_opened`, `apply_resync`, `apply_reloaded`) while propagating returned `Effect`s.
- **App-server lock order, pruned subscribers & journal shutdown `[hits: 1]`**:
  Never acquire `ownership.owners` while holding `runtime.shared.state` (`try_load`/`try_subscribe` use `ensure_subscribed_for_runtime`); check `ownership.has_other_subscribers` in `unsubscribe` so pruned slow subscribers cannot tear down healthy shared sessions; fall back to snapshot-only in `try_subscribe` when `1 + replay_params.len() > outbound.capacity()`; send `JournalCommand::Shutdown` before dropping `tx` in `JournalFile::close` so stray sender clones cannot deadlock `blocking_recv`.
- **TUI hygiene, inline commit & lazy-render invariants `[hits: 2]`**:
  Block unmodified printable chars from plugin `KeybindingHint` entries and use `resolve_without_extension_hints` in search/Vim insert; advance whitespace via `char_indices()` + `ch.len_utf8()`. Gate `PasteBurst` out of pager/select modes and hold single-line trailing `Enter` for submit; clear expired `InlineReflowState.due` while streaming to avoid busy-spin; never coalesce/pop cells below `Transcript.committed_cell_count`; hydrate offscreen cells (`ensure_cell_range`) before copy/select and adjust `top_delta` on lazy height changes; enforce `read_only` before input-prefix dispatch and `0o700`/`0o600` + `O_NOFOLLOW` + `Read::take` on clipboard/history files.
- **App-server steer/snapshot/reload parity `[hits: 1]`**:
  Clear tracked steers in `RuntimeState::queued_inputs` on turn completion even when `residual_steers` is empty; read lock-free `cached_active_work()` (not stale `state.active_work`) when `backend.try_lock()` fails in `snapshot_locked`; compare `SubagentHost::ptr_eq` in `register_parent` so reloaded parents reinstall approval bubbling and lifecycle observers; clear `scope_options` during Tier 4 erasure.
- **Harness boundaries & `PlanExtension` hygiene `[hits: 1]`**:
  Keep zero `plan` / coding-agent concepts in harness crates (enforced by
  `PLAN_MODE_FORBIDDEN_CRATES` and `EXT_ALLOWED_DEPS` in
  `tools/check_boundaries.py`). Coding-agent-only `mode:plan` capability and
  `plan_mode` scope metadata belong strictly in `loom-coding-agent/src/host/`.
  `PlanExtension` (`builtins/plan_ext/`) must serialize async state+UI sync on
  `sync_lock`, confine writes against `..` + symlinks + `O_NOFOLLOW`, and reset
  session state cleanly across `new_session` / `switch_session`.

## Trait Wrapper Delegation Parity

- **`Tool` & extension adapter decorators `[hits: 2]`**:
  Any new defaulted method on `loom_core::Tool` (`result_compactability`,
  `annotations`, `execution_mode`, `timeout`), `CommandHandler`
  (`supports_completion`), or `AdapterGeneration` (`with_call_leases`,
  `dispatch_bus_with_leases`, `dispatch_lifecycle_with_leases`) must be audited
  across all wrappers (`TimeoutTool`, `GuardedTool`, `DisambiguatedTool`,
  `static_lease_wrappers.rs`, `PartitionedRuntimeAdapter`) and tested with the
  wrapper explicitly enabled.

## Core Loop, Compaction & Toolkit Migration

- **Post-commit compaction cancel parity `[hits: 2]`**:
  Keep cancellation checks strictly pre-commit (inside `append_transaction` for
  both `loom-session` and `AbiCompactionHandlerAdapter`, never post-commit in
  `CodingCompactionHandler` or `RuntimeCompactionHandler`). In `CompactionMiddleware`,
  yield `CompactionEnd(Compacted)` + `ContextReplaced` synchronously BEFORE
  `hooks.emit(CompactAfter).await`; drain post-commit cleanup in `RetryMiddleware`
  and `Agent::next_or_cancel` ONLY while `context_replaced_for_reprojection && !saw_assistant_content`.
  Always test with genuinely async-yielding (`Poll::Pending`/barrier) `CompactAfter` hooks.
- **Steer queue correlation & hook-injected user persistence `[hits: 1]`**:
  `SteerHandle` / `SteerRouter` correlate entries by monotonic `(core_id, seq)`,
  reconcile `discarded_ids` on claimed/emptied steers, and preserve FIFO `seq`
  order across close/drop. `RunHandle::shutdown` must be once-only (`shutdown_done`).
  Keep `UserMessagePhase` (`InitialPrompt`/`Steer`/`HookInjected`) in sync
  across both `loom-runtime/src/session/turn.rs` and `loom-coding-agent/src/subagent/child.rs`.
- **`Toolkit::migrate_state_from_filtered` & live origin filtering `[hits: 1]`**:
  Skip superseded dynamic entries whose owning group is now a base group, drop
  dynamic groups whose tools were all filtered out, require `prev_known_groups.is_empty()`
  in the early-return guard, use `fetch_max` on `catalog_generation`, and reject
  unloaded extension / disabled MCP dynamic origins in `build.rs` (`allow_migrated_dynamic_tool`).

## Artifacts, Skill Cache & Security Erasure

- **`OutputBudgetMiddleware` fail-safe `[hits: 1]`**:
  On serialization or `BlobStore::put` error, `apply_output_budget` must return
  the full untruncated content intact (across `None`, object, and non-object
  `structured_output` plus mixed blocks) and attach `output_budget_spill_error`.
- **Deferred `SkillLoadCache` commit & shutdown clear `[hits: 1]`**:
  `SkillTool` defers `cache.record` via `Context::on_result_delivered`;
  `PostDeliveryCallbacks::run` must fire ONLY in `tool_batch.rs` / `agent/mod.rs`
  after `commit_outcome` succeeds and right at `ToolExecutionEnd` delivery (never
  inside `execute_tool_call_inner`), and `RuntimeSession::shutdown` must clear
  `skill_load_cache` even when injected/shared.
- **Tier 4 Security Erasure atomicity & parity `[hits: 1]`**:
  `RuntimeSession::erase_for_security` must check `is_session_idle()` and run
  `store.preflight_erasure(...)` BEFORE deleting blobs, audit partial multi-blob
  failures, and clear `skill_load_cache` + `reset_context_epoch(SecurityErasure)`
  BEFORE `restore_activation_from_store_and_rebuild()`. `loom-session/src/erasure.rs`
  must scrub companion `OperationOutcome`/`PendingInteraction`/`SuspensionRecord`
  for both `ToolCall` and `ToolResult` IDs and redact state-machine variants in
  place. Audit every `impl BlobStore` (`erase` + Unix dir `sync_all`) and
  `impl SessionStore` (`preflight_erasure` + `erase_entries`) wrapper.

## S3 Budget, Provenance & Context Files

- **S3 metadata alignment & transactional budgeting (`s3_budget.rs`, `s3_compress.rs`) `[hits: 1]`**:
  Keep `ephemeral_tail` and `ephemeral_tail_meta` aligned via
  `normalize_ephemeral_tail_with_meta` (including when disabled and at
  `start_model_stream`). Probe compression/truncation on clones, short-circuit
  when actual tokens already fit, split binary search (`false` -> `lo = mid + 1`,
  over-budget -> `hi = mid - 1`), drop one lowest-priority item per Step-5
  iteration when `fair_share < envelope_tokens`, and set `was_trimmed` only
  when `probe != original`.
- **S2/S3 provenance completeness & `context_files.rs` `openat` safety `[hits: 1]`**:
  Preserve per-`ToolResult` provenance in `normalize_request_messages`, fold
  `ContentBlock::Hint` and recurse nested `ToolResult` inside `DefaultProvenanceFormatter`,
  record only `after - before` formatted S2 block digests, and format partial
  mixes per block (`format_unformatted_s2_message`). In `context_files.rs`,
  traverse every relative directory via `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
  with bounded `Read::take(cap + 1)`.
- **Projector commit, epoch anchors & `ContextBudget` validation `[hits: 2]`**:
  In `ProjectionCommitMiddleware`, take fresh `staged_projection` before
  `retry_attempt > 0` fallback, commit `ProjectionLedger` and emit `ContextReport`
  once on provider acceptance (setting `notified = true` before observer calls),
  defer S0 comparison to commit in staged mode, preserve `frozen_overrides` on
  post-projector S0 bumps, and call `discard_staged()` / `clear_epoch_anchor()` /
  `reset_for_session_switch()` across turn end, compaction, model switch (incl.
  `SessionModelSwitchHandle`), `reset_to_new_session` (+ `model_switch_slot.take`),
  and `switch_session` (which must also reset `self.toolkit`/`activated_tools`
  and load target persisted activation when `session_id != old_id`). Enforce
  `validated_context_budget()` on serde load + every rebuild / `switch_model` /
  `SessionModelSwitchHandle` / reload path, and wire projector anchor + `max_tokens`
  into manual `ops.rs::compact_with_options_and_cancel`.

- **Trust normalization, validate-before-persist & live sync `[hits: 1]`**:
  `ProjectTrustStore` resolves deepest existing ancestor + lexically normalizes `..` before `ancestors()` walks; `/trust` validates/applies live config before writing `trust.json`; `apply_runtime_config` applies MCP trust before one `rebuild_agent()` and appends `ModelChange` last; live trust toggles refresh `SubagentContext.mcp_servers_snapshot`; `/setup` propagates load errors and checks `explicit_api_key_store` so `ChainedApiKeyStore` never misclassifies `credentials.toml` as env vars.

## Feature Gates & Build Hygiene

- **Feature matrix, file-size & test naming `[hits: 2]`**:
  Verify `loom-runtime` and `loom-embed` compile cleanly across their feature
  matrix (`--no-default-features`, single optional features, `--all-features`)
  when adding feature-gated helpers or tests, keep all `.rs` files <= 1000
  non-comment/non-blank lines (`python3 tools/check_file_size.py`), verify
  `python3 tools/check_boundaries.py`, and name tests strictly by
  behavior/invariant (zero phase/slice/version labels).
