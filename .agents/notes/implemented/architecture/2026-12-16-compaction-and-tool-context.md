# Agent Note: Compaction and tool context

Status: implemented

## Problem

Long agent sessions overflow model context windows, large tool outputs crowd
out conversation history, and fixed tool loadouts make every tool schema and
description visible even when a task needs only a subset. The v2 framework
needs a shared compaction mechanism, output-budget and artifact contracts,
on-demand tool groups, and metadata-first skill loading. This note is a
subsystem record of the
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md). The crate
boundaries below are superseded in part by the
[minimal core redesign](2026-12-16-minimal-core-redesign.md): compaction
middleware/estimators now live in `loom-compaction`, output-budget/blob code in
`loom-artifacts`, and `tool_search` in `loom-runtime`/the coding-agent built-in metadata
layer; `CompactionTrigger`/`CompactionOutcome`, compaction events, `ArtifactRef`,
and `Toolkit` groups stay in `loom-core`.

## Decision

### Compaction middleware

`loom-compaction` owns loop-level compaction control; `CompactionTrigger`,
`CompactionOutcome`, and the compaction `ModelEvent`/`AgentEvent` variants stay
in `loom-core`:

- `CompactionTrigger` (core) is `Threshold { estimated_tokens }`,
  `Overflow { attempt }`, or `Manual`. `CompactionHandler` (in
  `loom-compaction`) asynchronously returns
  `Result<Option<Vec<Message>>, LoomError>` for a trigger; `None` means no
  compaction was available.
- `estimate_request_tokens(&ModelRequest)` estimates chars/4 over the system
  prompt, message text/thinking/tool calls/tool results/hints/custom blocks;
  media blocks contribute flat per-kind token estimates defined in
  `loom-compaction` (`Image` 1200, `Audio` 2000, `Video` 4000, `File` 1000; see
  [Multimodal media contract](2026-12-16-multimodal-media-contract.md)).
- `CompactionMiddleware` (in `loom-compaction`) wraps `model_call`. Defaults are
  one overflow retry and proactive checks enabled, configurable with
  `with_max_overflow_retries` / `with_check_before_call`. Every handler
  invocation emits `ModelEvent::CompactionStart` before and
  `ModelEvent::CompactionEnd { outcome: Compacted | Skipped | Failed, error? }`
  after, which the agent loop maps to `AgentEvent::CompactionStart/End`.
  - Before calling the model it invokes the handler with `Threshold`; if the
    handler returns messages they replace the request messages; an error or
    `None` leaves the request unchanged.
  - It inspects only the first event of the downstream stream. If it is an
    error where `LoomError::is_context_overflow()` is true and attempts remain,
    the handler is called with `Overflow { attempt }`; replacement messages
    update the request and the model call is retried. `Ok(None)` or handler
    error yields the original error.
  - Once any non-error first event is yielded, the remainder of the stream is
    forwarded without retrying so a partial assistant response is never
    replayed.
- Overflow classification lives in `loom-core` `error.rs`:
  `ErrorKind::ContextOverflow` plus `is_context_overflow()`, which also
  recognizes provider error messages containing indicators such as
  `context_length_exceeded`, maximum context length phrases, `too many tokens`,
  `prompt is too long`, and `request too large` (see
  [Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md)).

### Session compaction v2

`crates/loom-session/src/compaction.rs` keeps message summarization as a
session data transform:

- `needs_compaction_with_usage(messages, config, last_input_tokens)` prefers
  effective provider-reported prompt tokens (`Usage::prompt_tokens()`, i.e.
  input plus cache read/creation; the OpenAI adapter normalizes its inclusive
  `prompt_tokens` by subtracting cached tokens) over the character estimate; a
  zero `context_window` disables compaction. `CompactionConfig` carries
  `context_window`, `reserve_ratio` (default 0.2), `keep_turns` (default 2),
  and `keep_recent_tokens` (default 20000; zero disables the token-budget
  fallback).
- Planning keeps the last `keep_turns` user-initiated turns verbatim and
  summarizes older turns (`plan_compaction`, forced variant). When the
  prefix-compacted transcript exceeds `keep_recent_tokens`, planning instead
  walks backward by token estimate and chooses the nearest valid cut (user or
  assistant message backed by an entry, never a tool result). A cut on an
  assistant message splits that user turn: `CompactionPlan` records
  `is_split_turn` and `turn_prefix_messages`, prior history and the turn prefix
  are summarized separately, and the merged summary places the prefix under
  `**Turn Context (split turn):**`. This makes a single oversized turn
  compactable instead of an unrecoverable overflow. Partial compaction
  (`plan_partial_compaction`) keeps its whole-turn target behavior.
- `CompactionOptions` controls `force`, summarizer `instructions`, and
  `partial_target_tokens`. `Summarizer` exposes `summarize`,
  `summarize_with_instructions`, cancellation-aware variants, and a
  `summarize_turn_prefix_with_cancel` hook whose default delegates to the
  ordinary summary call.
- `compact_session_with_options` appends a `Compaction` entry with the
  summary, `replaces_up_to`, `tokens_before`, and inclusive
  `first_kept_entry_id`; empty summaries are rejected with a session error.
  Compaction replacements also emit `ModelEvent::ContextReplaced { messages }`
  from the middleware so the agent's working transcript tracks the compaction.
- `microcompact_messages(messages, &MicroCompactionConfig)` deterministically
  truncates oversized tool results in older turns in memory without writing a
  session entry; `MicroCompactionConfig { keep_turns, max_tool_result_chars }`
  defaults to `keep_turns = 2` and `max_tool_result_chars = 2000`. Messages
  from the last `keep_turns` user turns onward stay intact; older tool results
  (including nested ones) over the limit are replaced by their first
  `max_tool_result_chars` characters plus `\n[truncated]`, keeping nested
  `Media` blocks. `keep_turns = 0` makes every message eligible, and when
  there are fewer turns than `keep_turns` nothing changes.
- Branch helpers: `append_branch_summary`, `branch_since` (messages after an
  ancestor under projection/compaction rules), `branch_messages_within_budget`
  (newest-first token-budget selection returned in chronological order, keeping
  synthetic summaries while under 90% of the budget), `summarize_branch`/
  `summarize_branch_with_budget`, and `fork_with_summary`/
  `fork_with_summary_with_budget` (summarize the abandoned tail into a
  `BranchSummary` entry at the fork point before moving the leaf; see
  [Session v2 schema](2026-12-16-session-v2-schema.md)). The coding agent passes
  `CompactionConfig::input_budget()` when forking.

### Coding-agent compaction handler

`crates/loom-coding-agent/src/compaction.rs` adapts session compaction to the
`CompactionMiddleware` crate contract:

- `CodingCompactionHandler` implements `CompactionHandler`. For `Threshold` it
  loads the session, reads `latest_relevant_usage` (the latest `Usage` since
  the last `Compaction`; a compaction resets it), skips when the latest
  transcript boundary is a compaction with no assistant reply yet
  (`has_unattempted_compaction`), applies `needs_compaction_with_usage`, then
  force-compacts. For `Overflow` it force-compacts and returns the projected
  messages.
- `ProviderSummarizer` builds a plain summarization `ModelRequest` with a
  structured checkpoint system prompt (Goal, Constraints & Preferences,
  Progress, Key Decisions, Next Steps, Critical Context) and a dedicated
  turn-prefix prompt (Original Request, Progress So Far, Context Needed to
  Continue). It renders the transcript as text with thinking omitted and tool
  results truncated to 2000 characters plus a remaining-character count, and it
  rejects error, cancelled, max-token (truncated), empty, and tool-call
  responses.
- `RuntimeSession::run_turn` (with the coding agent's `CodingSession::run_turn`
  delegating) also proactively calls `needs_compaction_with_usage`
  before a turn and force-compacts when triggered. After compaction it builds
  the request projection and applies `loom_session::microcompact_messages` with
  default settings plus `limit_context_media` before recording the prompt
  snapshot and sending the request; the session log keeps the original entries.
- The coding host supplies `CompactionMiddleware` with this handler through
  `RuntimeHooks` middleware slots, positioned after media/retry
  and before the output-budget middleware and external extension middlewares.

### Output budget and blob store

`loom-artifacts` defines `OutputBudgetConfig { max_output_chars }`,
`Artifact { tool_call_id, tool_name, content }`, async `BlobStore { put(bytes)
-> ArtifactRef, read(ref, offset, limit) -> Vec<u8> }`,
`apply_output_budget`, and `OutputBudgetMiddleware`; `ArtifactRef { id,
location, bytes, sha256: Option<String> }` stays in `loom-core` (`artifact.rs`).
`apply_output_budget` takes `Option<&dyn BlobStore>`:

- keeps a result unchanged when its budgeted blocks total at most the cap;
- otherwise truncates `Text` and `Hint` blocks head-first on character
  boundaries while preserving non-text blocks (`Custom` consumes budget;
  media, thinking, and tool calls count zero);
- stores the serialized `Artifact` JSON through the configured store (or
  records the store error as note text) and appends a truncation note naming
  shown/total chars and the artifact id, location, and size; without a store
  the note omits artifact details.

`loom-artifacts/src/file.rs` implements `FileBlobStore`:
content-addressed files under workspace `.loom/blobs/<sha256>` written
atomically (temp file + rename) with dedupe, returning an `ArtifactRef` with
id/location/bytes/sha256; reads accept offset/limit. The coding agent uses it
as its `blob_store` and enables output budget truncation when
`output_budget_chars` is configured and positive.

### Toolkit, tool groups, and `tool_search`

`crates/loom-core/src/toolkit.rs` implements dynamic visibility:

- `ToolGroup { name, description, tools, default_active }` declares named tool
  sets; `Toolkit::new(tools, groups)` keeps ungrouped tools always active.
- `Toolkit` reports `groups`, `active_tools`, `active_definitions`,
  `is_tool_active`, `active_groups`, group metadata, and activation methods;
  unknown group names return a config-kind `LoomError` (`LoomError::config`).
- `ToolSearchTool` and `toolkit_with_tool_search` live in `loom-runtime`
  (`crates/loom-runtime/src/tools/tool_search.rs`) and are wired by
  `RuntimeSession`; the coding agent re-exports them. `ToolSearchTool` uses
  `ExecutionMode::Sequential` because it mutates shared activation state. It
  matches the lowercase query as a substring against group name/description and
  tool name/description, activates matching groups, and reports matched groups
  and newly activated tools (or available groups when nothing matched).
  Injection skips an existing `tool_search` tool, so a same-name extension
  registration wins. The agent snapshots active tools once per tool batch, so
  new tools appear on the next model turn.
- The coding agent defines builtin groups `files`, `search`, `shell`, and
  `planning` (default-active unless `[tools].active_groups` names a subset;
  unknown group names are rejected as config errors) and passes the toolkit to
  the agent; active definitions feed the system prompt and provider tool list.
  MCP servers contribute deferred `mcp:<server>` groups that start inactive.

### Resources, skills, and prompt templates

`crates/loom-resources` provides:

- `load_resources(workspace, config_dir, project_trusted)` reads user skills
  from `config_dir/skills/<name>/SKILL.md` (frontmatter requires `name` and
  `description`, name is a single token without whitespace or slashes) and
  templates from `config_dir/prompts/*.md`. Project resources under
  `workspace/.loom/skills` and `workspace/.loom/prompts` load only when
  `project_trusted` is true; project entries override user entries by name.
  Symbolic links in resource directories (skill dirs, `SKILL.md`, templates)
  are rejected with collected errors. `trust_project` itself comes only from
  the user config layer; project config cannot grant it. Malformed resources
  become collected `ResourceError`s; `ResourceSet` is sorted (deterministic)
  and exposes `skills_metadata_body()` and `is_empty` (based on
  skills/templates only).
- Skill metadata is injected into the system prompt as `- name: description`
  lines; `SkillTool` (tool name `skill`, schema `{ name }`) loads the full body
  by name and errors on unknown names.
- `PromptTemplate::render` replaces `{{key}}` placeholders from a map and
  leaves unmatched placeholders; `PromptTemplate::render_args` replaces
  positional placeholders from a whitespace-separated argument string (`$1`..
  `$9`, `${N}`, and `${N:-default}`, empty when missing) and leaves other `$`
  text untouched.
- The coding agent loads resources with `config_dir` and `config.trust_project`;
  it appends `SkillTool` only when skills exist and exposes skill names to
  extension capabilities. The REPL runs a template as `/<name> [args]` via
  `render_args`, and `/init` sends a fixed prompt asking the model to create or
  update the workspace `AGENTS.md`.
- Context instruction files live in `crates/loom-coding-agent/src/context_files.rs`:
  `AGENTS.md` files from the user config directory and workspace ancestors
  (outermost first, deduplicated) render under `# <path>` headers into a
  `context` section capped at 32 KiB with `\n[context truncated]`; the nearest
  `SYSTEM.md` replaces the default `role`/`guidelines` sections and the nearest
  `APPEND_SYSTEM.md` becomes `system_append`. Symlinks and non-regular files
  are ignored. `ContextPromptHook::on_system_prompt` re-applies these sections
  on every model call so edits apply to a running session.

## Verification

- Core: `crates/loom-core/tests/` covers `media_input.rs`,
  `tool_streaming.rs`, `toolkit.rs`, `tool_validate.rs`, and
  `streaming_json.rs`.
- Compaction: `crates/loom-compaction/tests/compaction_middleware.rs` and
  `compaction_events.rs`.
- Artifacts: `crates/loom-artifacts/tests/output_budget.rs`.
- Session: `crates/loom-session/tests/compaction_v2.rs`, `microcompact.rs`,
  `media.rs`, and `branch_summary.rs`.
- Resources: `crates/loom-resources/tests/resources.rs`, `skill_tool.rs`, and
  `bundled.rs`.
- Coding agent: session and integration tests exercise compaction wiring,
  toolkit groups, artifacts, skills, context instruction files, prompt
  templates, packages, and `/init` (`context_files.rs`,
  `session_features.rs`, `prompt_sections.rs`, `tool_search.rs`, `packages.rs`,
  and related integration tests). All fixtures are offline.

## Alternatives considered

**Put compaction algorithms in core, only in the app, or keep loop control in
core.** Rejected: trigger/overflow loop control belongs in a dedicated
`loom-compaction` middleware crate, summarization belongs in `loom-session`,
and the app supplies the handler and summarizer; `loom-core` keeps only the
trigger/outcome event contracts.

**Keep the system prompt in the transcript with pi-style section diff events.**
Rejected: request-time assembly with change-driven `PromptSnapshot` entries
avoids session bloat and keeps prompt state out of the model-visible chain.

**Implement output truncation in the app.** Rejected: truncation and
artifact-reference formatting are part of the tool-result contract consumed by
the loop and live in `loom-artifacts`; only the `BlobStore` I/O stays
host-provided.

**Keep all tools always visible, or expose only a static allowlist.** Rejected:
grouped on-demand activation with `tool_search` keeps the prompt small while
letting the model discover related tools; ungrouped tools stay always active.

**Inject full skill bodies into the system prompt.** Rejected: metadata-first
loading with a `Skill` tool keeps the prompt compact and loads bodies only when
needed; project resources stay trust-gated.

## Consequences

- Compaction is testable in isolation: session algorithms are pure data
  transforms, while retry behavior (including no retry after partial output)
  is covered as middleware behavior.
- Two proactive triggers exist (middleware threshold check and coding-agent
  pre-turn usage check); both are idempotent and guard against re-summarizing
  a freshly compacted transcript.
- Large tool outputs survive as content-addressed blobs on disk when the app
  configures a budget and blob store, instead of being lost to truncation.
  Request-time microcompaction is a separate, in-memory reduction: older tool
  results are shortened in the request projection only, never in the session
  log.
- On-demand tool activation is visible one turn later by design; tools that
  mutate group state must be sequential, and mutating workspace tools still
  declare sequential execution explicitly.
- Resource loading is deterministic and non-fatal on malformed files, with
  trust gating protecting project-local skills and templates. Package-bundled
  and extension-registered skills/templates layer above disk resources
  (disk < package < extension).
- Splitting compaction, artifacts, structured output, and subagent runtime into
  separate crates keeps `loom-core` light, at the cost of coordinating more
  crates and middleware ordering in the coding agent.
