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

## Trait Wrapper Delegation Parity

- **`Tool` decorators `[hits: 1]`**:
  Any new defaulted method on `loom_core::Tool` (such as `result_compactability`,
  `annotations`, `execution_mode`, `timeout`) must be audited across all wrapper
  implementations (`TimeoutTool`, `GuardedTool`, `DisambiguatedTool`, etc.) and
  tested with the wrapper explicitly enabled.

## Feature Gates & Build Hygiene

- **No-default-features & test naming**:
  Verify `loom-runtime` compiles cleanly without optional features when
  re-exporting helpers, keep all `.rs` files <= 1000 non-comment/non-blank lines
  (`python tools/check_file_size.py`), verify `python tools/check_boundaries.py`,
  and name all tests strictly by behavior/invariant (zero phase/slice/version
  labels).
