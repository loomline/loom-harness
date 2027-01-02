# loom-harness Adversarial Review Rubric

Repo-specific high-risk invariants and sibling traps distilled from past
adversarial reviews. Load alongside `AGENTS.md` and relevant playbooks in
`~/.agents/skills/review-lessons/references/`.

## Subagent Isolation, Budgets & Lifecycle

- **Dual-host parity (`loom-subagent` vs `loom-coding-agent`) `[hits: 2]`**: Whenever fixing subagent handle attenuation, `context_budget`, `return_budget`, or spill grants, verify BOTH `loom-coding-agent::SubagentHost` AND `loom-subagent::RuntimeSubagentToolHost` + `ChildExecutionSpec`; never leave `RuntimeSubagentToolHost` fail-open or ignoring `parent_blob_store_resolver` / `definition.return_budget`.
- **Fail-closed non-root `authorize_context_refs` `[hits: 2]`**: Both `SubagentHost::authorize_context_refs_for` and `RuntimeSubagentToolHost::authorize_context_refs` grant ambient authority ONLY when `caller_session_id == root_session_id` (no explicit policy); every untracked non-root caller fails closed with `ErrorKind::Permission`.
- **Trusted `blob_grant` & child task resume `[hits: 2]`**: Child resume allowlists (`seed_policy_from_child_session`) must NEVER scan `Role::Tool`/`Role::Assistant` text for `blob:` handles; authorize only manifest `context_refs`, child entry IDs, structured `Role::User` media artifacts, `EntryKind::TaskNotification.artifact_ref`, and trusted `subagent` `blob_grant` records persisted after `store.append` succeeds. Unify child resume inside `SubagentRuntime` (`ChildResumeSetup`), reconcile orphan running tasks on resume, rely solely on `Started`/`Completed|Failed` for background tracking (no post-await `child_status().is_some()` re-track), and serialize waker pruning under `child_task_wakers` in forward causal order (`active_count -> pending_notification_count -> pending_wake_count -> in_flight_task_wakes -> child_status/ids`, atomic `ids -> wake_eligible`, dropping `TaskWakerGuard` outside the lock).
- **All 4 subagent return paths + single-spill framing `[hits: 2]`**: Foreground delegate, background completion, `report_to_parent`/`send_message`, and failure notifications must ALL narrow `return_budget` by both `definition.return_budget` and `context_manifest.return_budget`, resolve the immediate parent's `BlobStore`, grant spilled blobs to non-root parents, and use `fit_spilled_subagent_payload` so `blob:<H>` always holds the original payload.
- **Subagent resume `context_budget`, microcompact & `SkillLoadCache` `[hits: 1]`**: Resumed children must preserve persisted `metadata.context_manifest.context_budget` (narrowed monotonically across parent/persisted/spec and re-applied on model switch), clamp `keep_recent_tokens` even when `input_budget() == 0`, use `microcompact_tool_batches`, and wrap durable compaction in `CacheClearingCompactionHandler`.

## Extension Host, Leases, Reload & 3-Runtime Parity

- **Mandatory `CallLease` & metadata/execution split `[hits: 3]`**:
  `CompositeHostBuilder::build()` enforces `router.set_require_call_leases(true)`.
  Separate non-executable `ExtensionMetadataView` (`host.metadata()`) from
  live-scoped execution (`scoped_contributions_guarded`); never reuse load-time
  leases after `new_session`/`switch_session`. Every dispatch path (`LazyBusService`,
  `CommandRegistry`, `RuntimeCommandCompleter`, `rebuild_agent`, lifecycle/bus,
  custom points, `invoke_extension_rpc`) must bind fresh live leases, keep
  `Arc<ScopedContributions>` alive across reloads (and inside `LeasedModelProvider`),
  and roll back mixed-adapter failures via `AdapterGeneration::evict_extensions`.
- **Immutable per-call native lease wrappers (`static_lease_wrappers.rs`) `[hits: 3]`**:
  Never store an active `CallLease` in a shared mutable cell on
  `StaticRustAdapter` (races across concurrent scopes and clobbers sibling
  calls). Wrap every native contribution kind with immutable task-local
  wrappers (`static_lease_wrappers.rs`, forwarding every defaulted trait
  method including `Middleware::allows_retry_attempt_increment`); always route
  `dispatch_lifecycle`/`dispatch_bus` through `FixedLeaseNativeRouter` (even
  when `leases.is_empty()`) so nested dispatch never leaks or clobbers outer
  task-local leases. Route every active/scoped contribution path through
  `finalize_accepted_contributions` so `FilteredPointMiddleware` wraps
  middlewares alongside `wrap_contribution_hooks`.
- **Atomic reload & shutdown commit before async broker awaits `[hits: 2]`**:
  In `loom-ext-host` (`reload.rs`, `composite/*`, `participant.rs`, `services/ui.rs`),
  keep `PreparedReload` armed across pre-commit `on_quiesce` awaits. Run
  `GenerationParticipant::on_commit_sync`, router `sync_generation`, and the
  `active` generation swap synchronously with zero `.await` points, disarm
  `PreparedReload`, and run `on_post_commit` strictly post-commit.
- **Adapter composition & origin-ordered tool overlay `[hits: 2]`**:
  Never overwrite a caller-supplied `"native"` adapter when adding built-in
  native extensions (`loom-coding-agent/src/host/assembly.rs`); compose via
  `PartitionedRuntimeAdapter` (and shut down `p_gen` if `secondary.load_generation`
  fails). In `loom-runtime/src/tools.rs::overlay_tools`, apply `ToolOrigin::Builtin`
  before non-`Builtin` entries; preserve host `extra:*` middleware onion order
  after extension middlewares in `build.rs`.
- **3-runtime parity, handle/transport isolation & Lua sandbox `[hits: 4]`**:
  `StaticRustAdapter`, `LuaRuntimeAdapter`, and `RpcRuntimeAdapter` must agree
  on `RuntimeSupportMatrix`, `set_generation_leases`, and conformance. Enforce
  `(session_id, extension, generation)` ownership on `ExtensionUiHandle` across
  `ui_handler`/`ui_bridge`/`ExtensionUiShared`, overwrite client `session_id` on
  `ui://` RPCs, and scope `ScopedJobService` by `(session, ext, job_id)`. On
  `RpcAsyncTransport`, mint unique wire `call_id`s from transport `next_id`,
  keep deterministic `host_call_id` for suspend/nested-tool tracking (with
  `session_id`-filtered fallback), and guard one-way `NotifyCallEntry` lifetimes
  with RAII drop guards. Keep Lua sandboxed (no `io`/`debug`/`string.dump`/
  `package.searchpath`/`searchers[2]`, text-only `load`, 64 MiB limit), re-check
  `shutdown` after publishing `ActiveCancelSlotGuard`, buffer non-reentrant
  commands in `router_pump`, and reset/rehydrate bundled Lua state on `session_start`.

## App-Server Prompt Tracking, TUI Hygiene & Plan Decoupling

- **Cancellation `Drop` guard & reconnect parity on `ExtensionUiShared` `[hits: 3]`**:
  Pair `pending_ui_prompt_count` with an RAII `Drop` guard, update `PendingUi::params.document` in `ExtensionUiShared::update`, and seed `Snapshot::pending_extension_ui` across all four TUI snapshot paths (`from_snapshot_with_renderers`, `apply_opened`, `apply_resync`, `apply_reloaded`) while propagating returned `Effect`s.
- **App-server exclusive ops, lock order, timers & shutdown `[hits: 3]`**:
  Never acquire `ownership.owners` while holding `runtime.shared.state`; check
  `ownership.has_other_subscribers` (filtering closed/cancelled) in `unsubscribe`,
  use `close_session_direct` to avoid cross-runtime close leaks, and encapsulate
  `RuntimeOwnership::ParentHostedChild` teardown. Serialize exclusive session
  ops via single `SessionExclusiveOp` + `ExclusiveOpGuard` (never scattered busy
  bools), defer idle reclaim while active, cancel on teardown/`session_delete`,
  coalesce `session/set_name` via `claim_idempotent`, tag `SessionTimers` with
  `TimerKind::{Grace, Idle}`, and send `JournalCommand::Shutdown` before dropping `tx`.
- **TUI hygiene, terminal lifecycle & editor invariants `[hits: 4]`**:
  Block unmodified printable chars from plugin `KeybindingHint` entries, route
  modals via compile-time `ModalAction` + `KeyMap::resolve_modal()`, keep
  `read_only_effect_label` exhaustive over `Effect` (no `_ => None`), persist
  `AppState.opened_read_only`, and use `resolve_without_extension_hints` in
  search/Vim insert; advance whitespace via `char_indices()` + `ch.len_utf8()`. Gate `PasteBurst` out of pager/select modes, clear expired `InlineReflowState.due`/`scrollbar_timer_armed` on non-Fullscreen/mode switch, never pop below `committed_cell_count`, hydrate offscreen cells (`ensure_cell_range`) before copy/select, and enforce `read_only` before input-prefix dispatch. Close/drain/drop `rx` BEFORE `handle.join()` in `UnixStdinStream::stop_reader()`, cap `paste_buf` and discard oversized OSC/DCS/APC until BEL/ST, keep `open_external_url` strictly `http(s)://`-only, neutralize `Osc9` `4;`/`9;` prefixes, avoid hardcoded app IDs in `encode_osc7501`, preserve `transcript_pager_active` across `restore()`/`reenter()`, and avoid `EnableMouseCapture` (`?1003h`) on non-Windows. Commit `/settings` mode switches only in `Runner` (never eagerly), keep all `UiPreferences` synced across `AppState`/`apply_preferences`/`snapshot_preferences`/`/tree`, route every Vim/paste/escape-flush mutation through `Composer::edit_editor` (clearing `insert_capture` on Readline/`Alt+Backspace`), pass live render `width` into `ScrollTarget::resolve_line`, merge `older.tool_images` in `prepend_messages`, bound math recursion/base64 before decode, and enforce `0o700`/`0o600` + `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `is_file()` + `Read::take` on clipboard/editor temp files.
- **Session metadata, labels, idempotency & mutability guards `[hits: 2]`**:
  Store entry labels under `ENTRY_LABEL_KEY_PREFIX` (`entry_label:`, never `bookmark:`), expose `SessionTreeNode.user_label` separately from preview `label`, exclude `"session_metadata"` in `is_internal_plumbing_kind`, guard both live and cold `session/set_label`/`session/set_name` with `is_deleting` + atomic `store.commit_batch(..., expected_revision, ...)`, and fail closed on unsupported `session/list` `scope`/invalid `sort` (capping query/scan bytes to active-path visible `Message` text) and unsupported `save_as_default: true` before loading/mutating sessions. Refresh live `SessionInfo.name` from branch-aware `SessionMetadata` (`session`/`name`) on `switch_leaf`/snapshot/`command_run`, check `ServerIdempotencyCache` across cold/live transitions and post-lock, coalesce concurrent `session/delete` retries with token-owned `DeletingGuard`, prioritize `is_killed()` over `!interactive` in `ensure_cold_mutable`, and guard `board/*`, `task/*`, `attachment/begin`, and `session/continue` (plus `compacting`/`branch_op_cancel`/closed states).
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
- **Permission matchers, symlink confinement & read-only shell `[hits: 2]`**:
  Resolve paths left-to-right via `loom-policy::try_resolve_path_with_symlinks`
  (fail-closed on `..` escaping symlink/workspace) across policy, `loom-tools`,
  and `PlanModeState::write_plan_file_confined`. Evaluate secondary rule matchers
  (`SessionGrantCache`, `PermissionRuleApproval`, `PermissionRuleMatcher`) on a
  cloned request with `mode = DONT_ASK`, `is_read_only = false`, and
  `annotations.read_only_hint = false`, and never hand-roll REPL matchers. Gate
  `ProtocolPermissionBroker::remembered_approvals` on `approval_mode != UserOnce`,
  return `NoopRememberedApproval` when `RuntimeApprovalRecorder` records into
  `self.live`, and evaluate `LivePermissionSource` subagent checks via
  `PolicySnapshot` (`widen_ask = false`). Classify compound read-only shell
  segments from raw slices (`is_read_only`), reject chained `cd`, allowlist
  wrapper flags (`time`), and reject GNU/git bundled short/late/long-prefix flags
  (`git grep -nO`/`--op*`, `git diff-* --output`, `sort --out*`/`--compress*`,
  `sed` post-positional `-*`). Serialize `set_mode_atomic` + `SessionInfo` updates,
  sync `RuntimeSession.permission_mode` on rebuild/switch, pass live `state.mode`
  to overlays, and delegate `permission_mode_switch_handle` on wrapper backends.
- **Branch ops, child steer media & TUI reconnect fencing `[hits: 3]`**:
  Reject `session/compact` and `session/unsubscribe` while `branch_op_cancel`
  is set; avoid eager `emit_user_message_locked` on wake steers; authorize
  `MediaSource::Artifact` handles against `caller_session_id` via
  `authorize_context_refs_for` BEFORE granting/steering in
  `SubagentHost::steer_child_input`; run `collect_pending_child_interactions`
  after `ensure_subscribed_for_runtime` (before parent `shared.state` lock);
  publish `EffectScheduler::set_connection_gen` before inserting replacement
  clients; buffer `ExtensionUiUpdate`/`Close` in `PendingOpenBuffers`; carry
  `session_id` on every `RpcOutcome` and preserve approval correlation fields
  on quick-switch actions (correlating `PendingQuickSwitchApproval` 1:1 via
  `quick_switch_id`, routing quick-switch `SetPermissionMode` on the control
  lane, and pruning on `InteractionResolved`); enforce `read_only` across slash
  commands, keybindings, and modal effects; gate all `file_search` cancel paths
  without blocking `TRIGGER_LIST`.
- **`EmbeddingBuilder` single-store precedence `[hits: 1]`**:
  Honor `options.extensions_disabled` and pre-populated `options.extension_host`
  in `EmbeddingBuilder::session_options` and `derived_capabilities` whenever
  `self.extension_host` is `None`.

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

- **`OutputBudgetMiddleware` fail-closed bounds `[hits: 2]`**: Reserve receipt budget so `preview + receipt <= max_chars` (with compact `\n[output truncated; blob:<id>]` fallback preserving full SHA-256 handles); on serialization or `BlobStore::put` error, fail closed (`<= max_chars` with `[output truncated; artifact spill failed: ...]`) while attaching `output_budget_spill_error` (`truncated: true`), and emit bounded markers for omitted `ContentBlock::Custom`.
- **Deferred `SkillLoadCache` commit & shutdown clear `[hits: 1]`**: `SkillTool` defers `cache.record` via `Context::on_result_delivered`; `PostDeliveryCallbacks::run` fires ONLY in `tool_batch.rs`/`agent/mod.rs` after `commit_outcome` right at `ToolExecutionEnd`, and `RuntimeSession::shutdown` clears `skill_load_cache` even when shared.
- **Tier 4 Security Erasure & async store parity `[hits: 2]`**: `erase_for_security` checks `is_session_idle()` and `store.preflight_erasure(...)` BEFORE deleting blobs, audits partial failures, and clears `skill_load_cache` + `reset_context_epoch(SecurityErasure)` BEFORE `restore_activation_from_store_and_rebuild()`. `erasure.rs` scrubs companion `OperationOutcome`/`PendingInteraction`/`SuspensionRecord` for `ToolCall`+`ToolResult` IDs and redacts in place; audit every `BlobStore` (`erase` + Unix dir `sync_all`) and `SessionStore` wrapper (in `AsyncFileSessionStore`, `preflight_erasure` fails closed post-shutdown, barriers await in-flight `shutdown_signal`, `SignalSender::drop` wakes waiters, and write errors isolate per path).

## S3 Budget, Provenance & Context Files

- **S3 trust gating, priority/dedupe isolation & wire roles `[hits: 2]`**: Keep `ephemeral_tail` and `ephemeral_tail_meta` aligned via `normalize_ephemeral_tail_with_meta` (including disabled & `start_model_stream`); probe on clones, short-circuit if actual tokens fit, split binary search (`false` -> `lo = mid + 1`, over-budget -> `hi = mid - 1`), partition Step-5 `GoalOrError` by priority tier, and set `was_trimmed` only when `probe != original`. Clamp `Untrusted`/unprovenanced S3 priority to `<= 50`, namespace `dedupe_key` by trust bit, require `ContextTrust::Trusted` in `FailureLoopState::record_nudge_sent` and for OpenAI Chat/Responses S3 `role: "developer"` projection (`Untrusted`/`None`/media -> `"user"`).
- **S2/S3 provenance, wire caching & `context_files.rs` `openat` safety `[hits: 2]`**: Preserve per-`ToolResult` provenance in `normalize_request_messages`, fold `ContentBlock::Hint` and recurse nested `ToolResult` in `DefaultProvenanceFormatter`, record only `after - before` digests, and format partial mixes per block. Under OpenAI Chat `cache_control_format`, emit canonical `Array` content on both `user` and `tool` messages; count/strip top-level `body["cache_control"]` in Anthropic's 4-breakpoint guard; validate `ProviderSummarizer::project_warm_prefix_messages` strictly against orphan/mismatched `ToolResult` and blank/duplicate `ToolCall` before skipping flattened fallback. Traverse every relative dir via `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` with bounded `Read::take(cap + 1)`.
- **Projector commit, cache trackers, `prompt_capture` & child parity `[hits: 3]`**: In `ProjectionCommitMiddleware`, take fresh `staged_projection` before `retry_attempt > 0` fallback, commit `ProjectionLedger` and emit `ContextReport` once on provider acceptance (`notified = true` before observers), defer S0 comparison to commit in staged mode, preserve `frozen_overrides`, and reset `discard_staged()`/`clear_epoch_anchor()`/`reset_for_session_switch()`/`prompt_capture.reset()` (capturing the turn snapshot before lazy MCP rebuilds in `turn.rs`) and stale `s3_estimated_tokens` across transitions (including `ChildModelHandles::apply_model_change` limits/anchor/cache-prefix). Seed `CacheMissTracker` via full replay `cache_miss_tracker(&session)` (never snapshot penultimate `prev_prompt_tokens`) across resume/`switch_session`/`switch_leaf` (only resetting on `DurableCompaction` in projector), and acquire `shared.state` before draining in `flush_context_events`. Enforce `validated_context_budget()` on serde load + every rebuild/switch/reload path.
- **Trust normalization, validate-before-persist & live sync `[hits: 1]`**: `ProjectTrustStore` resolves deepest existing ancestor + lexically normalizes `..` before `ancestors()`; `/trust` validates/applies live config before writing `trust.json`; `apply_runtime_config` applies MCP trust before one `rebuild_agent()` and appends `ModelChange` last; live trust toggles refresh `SubagentContext.mcp_servers_snapshot`; `/setup` propagates load errors and checks `explicit_api_key_store`.

## Feature Gates & Build Hygiene

- **Feature matrix, CI parity, lexical roots, file-size & test naming `[hits: 4]`**: Gate every feature-dependent integration test module with `#[cfg(feature = "...")]` in `tests/integration/main.rs` (or `tests/process_env/main.rs`, never standalone `tests/*.rs` or `Cargo.toml` `[[test]]`) and verify `loom-runtime`/`loom-embed` across `--no-default-features`, single features, and `--all-features`. In CI/tooling, install `sccache` before `Swatinem/rust-cache` whenever `RUSTC_WRAPPER=sccache` is set, and emit `cargo test -p loom-embed --doc --all-features` (with `--profile ci-test` in CI) alongside `cargo-nextest`. Guard empty normalized `"."`/`"./"` roots in lexical confinement (`lexical_within_root`), keep `.rs` files <= 1000 lines (`check_file_size.py`), verify `check_boundaries.py`, and name tests strictly by behavior/invariant (zero phase/slice/version labels).
