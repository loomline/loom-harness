# loom-harness

Library-first Rust agent harness framework: a pi-style minimal agent loop plus
provider-agnostic message, tool, event, hook, middleware, permission, and
context contracts. `loom-core` owns the loop and contracts; support crates own
extensions, packages, artifacts, compaction, structured output, subagents,
providers, session storage, MCP, protocol, and the app-server host; the
reference CLI is `loom-coding-agent`.

## Architectural North Star

This repository is a microkernel + plugin agent harness for many future applications; `loom-coding-agent` is only one reference host, never the product center.

- Default to plugin or host wiring: implement new features as extensions (`loom-ext` / `loom-ext-host` / packages / Lua / RPC), injectable host services, or reference-app wiring before changing harness crates; touch `loom-core` only when a minimal loop invariant or provider-agnostic contract genuinely cannot be expressed outside it.
- Placement gate before coding: for every non-trivial feature or fix, decide and state which layer owns it—(1) `loom-core` microkernel contract, (2) optional capability crate or extension ABI, (3) generic host/protocol (`loom-runtime`, `loom-protocol`, `loom-app-server`, `loom-embed`), or (4) reference app (`loom-coding-agent`) / external secondary host—and justify why a lower layer is required.
- Keep the microkernel and harness domain-agnostic: never add coding-agent concepts (coding workflows, git/bash assumptions, plan-mode internals, CLI flags, `.loom` default paths, coding prompts, or hardcoded tool names) to `loom-core`, `loom-ext`, `loom-ext-host`, `loom-runtime`, `loom-protocol`, `loom-app-server`, `loom-embed`, or `loom-tui`.
- Every harness capability must be composable: a secondary host outside this repo must be able to enable, replace, configure, or completely disable it through public traits, descriptors, registries, or extension points without forking or patching harness crates.
- Prefer extension mechanisms over special cases: if a host needs custom tools, commands, hooks, middleware, UI descriptors, RPC methods, permission modes, or metadata, add or reuse a generic extension/descriptor seam rather than adding a built-in special case.
- Fix at the owning layer: when a bug hits `loom-coding-agent` because of a broken harness invariant, fix it in the owning harness crate with a harness-level test instead of patching around it in `loom-coding-agent`.
- Prove secondary-host usability: any new harness contract or extension seam must ship tests that exercise it without `loom-coding-agent` (in the owning crate, `loom-embed`, or `loom-secondary-host`), including disable/replace behavior when applicable.
- Reject convenience coupling: if a shortcut simplifies `loom-coding-agent` by weakening plugin boundaries, adding implicit defaults, or leaking app assumptions into harness crates, stop and choose the decoupled design (or ask the user if trade-offs exist).

## Conversational Style

- Keep answers short and concise.
- No emojis in commits, issues, PR comments, or code.
- No fluff or cheerful filler text. Technical prose only, be direct.
- Use concise, clear, simple language. Define unavoidable jargon before using it.
- Explain non-trivial designs and problems as: problem, concrete example or short trace, then solution. State why the solution is necessary and distinguish it from optional complexity.
- Prefer concrete behavior and small illustrations over abstract summaries, dense terminology, or unexplained lists of changes.
- When the user asks a question, answer it first before making edits or running implementation commands.
- When responding to user feedback or an analysis, explicitly say whether you agree or disagree before saying what you changed.

## Code Quality

- Read files in full before wide-ranging changes, before editing files you have not fully inspected, and when asked to investigate or audit. Do not rely on search snippets for broad changes.
- Before recommending a fix design, check how sibling implementations (other adapters, providers, commands, crates) handle the same concern, and follow that pattern. If you deviate, say why.
- Tests first: every fix ships a regression test that fails without it.
- Do not preserve backward compatibility unless the user asks for it.
- Always ask before removing functionality or code that appears intentional.
- Never remove or downgrade code to fix errors from outdated deps; upgrade the dep instead.
- Code, comments, and docs are English.
- Comments state why and the constraint, not what the next line does; durable rationale lives in `.agents/notes/`.
- `CLAUDE.md` is a symlink to `AGENTS.md` and `.claude` points at `.agents`; edit through the real paths.

## Git

Multiple sessions may share this working tree, each modifying different files.
Do not destroy work outside your own changes.

- Never commit or push unless the user asks.
- Only commit files YOU changed in THIS session. Stage explicit paths (`git add <path1> <path2>`); never `git add -A` or `git add .`. Run `git status` before committing and verify only your files are staged.
- Commit message format: `{feat,fix,docs,refactor,test}[(<scope>)]: <subject>`, optionally followed by body lines. Scope is the crate or area touched (for example `loom-core`, `loom-providers`, `coding-agent`); omit it for cross-crate changes. Subject is concise imperative English, no emoji. Do not list Claude as collaborator or co-author.
- Before committing, run `python tools/check_changes.py` for the checks that match the changed files, or `--all` for every CI gate. Fix every failure before committing.
- When a commit closes an issue, include `fixes #<number>` or `closes #<number>` in the message, repeating the keyword per issue (`closes #1, closes #2` closes only the first).
- Never run `git reset --hard`, `git checkout .`, `git clean -fd`, `git stash`, `git commit --no-verify`; never force push.
- On rebase conflicts, resolve only files you modified; if a conflict is in a file you did not modify, abort and ask the user.

## Reviews

- When reviewers (subagents or other sessions) report while others are still reviewing, do not summarize or relay their findings piecemeal. Wait until every report is in, then give one report that covers all of them.
- Before reporting a change as done, re-read the final diff (or every changed file) top to bottom as a stranger would. Passing tests and checks are necessary, not sufficient.
- Before finishing any feature or fix, verify and state: (1) owning layer and why it is not a plugin/host concern, (2) how an external secondary host enables, replaces, or disables it without `loom-coding-agent`, and (3) confirmation that no coding-agent or single-app assumptions leaked into harness crates.
- Do not run `gh pr checkout`, `git switch`, or otherwise move the worktree to a PR branch unless the user explicitly asks. Use `gh pr view`, `gh pr diff`, `gh api`, and `git show <ref>:<path>` to read a PR without changing branches.
- Before non-trivial changes or fixes, read `.agents/review-rubric.md` (and relevant `review-lessons` playbooks when available) to avoid recurring pitfalls; after an adversarial review remediation reaches `VERDICT: CLEAN`, deduplicate and merge newly verified P0/P1/P2 invariants into `.agents/review-rubric.md` (keeping it concise and under 200 lines).
- Prompt templates for issue analysis, PR review, and wrap-up live in `.agents/commands/` (`/issue-analyze`, `/pr-review`, `/wrap-up`).

## Repository layout

```
crates/                Cargo workspace members (crates/*, edition 2024, resolver 3; version 0.1.0)
  loom-core/           Minimal loop and contracts library; no I/O, light deps only
  loom-layout/         WorkspaceLayout pure path data (workspace root, explicit state dir name, optional config dir; no I/O or env)
  loom-artifacts/      Artifact, BlobStore, output budget middleware, FileBlobStore (`<state_dir>/blobs/<sha256>`)
  loom-collab/         Optional collaboration primitives: BoardStore trait + JSONL per-scope board store, mentions, cursors, approval gates, BlobStore-backed milestone artifacts, HandoffDescriptor
  loom-compaction/     CompactionHandler trait, CompactionMiddleware, token estimators, media token constants
  loom-structured/     run_structured<T> schema loop (final_answer tool + text fallback, 3 attempts)
  loom-subagent/       SubagentRuntime (`builder` + `SubagentLifecycleObserver`) bounded delegation, launcher/runner, contract types, host derivation/permission helpers, notifications/child-event forwarding, `[subagent]` settings
  loom-tasks/          Optional generic detached background task registry: five-clock state machine, independent cancellation, bounded head/tail buffers, S2 TaskNotifications, restart recovery
  loom-tools/          Optional base file, search, and shell tools with replaceable `ShellBackend`/`SearchBackend`, per-file mutation locks, and base groups
  loom-testing/        Offline fixtures: ScriptedProvider, MemorySessionStore, MemoryBlobStore, MockUiBroker, conformance tests
  loom-ui-contract/    Pure zero-I/O UI contracts shared across extensions, wire protocol, and frontends (descriptors, documents, ui:// resources, state status, validation)
  loom-ext/            Pure zero-I/O microkernel extension ABI (abi/: origin, manifest, capability, scope, service, contribution, adapter, policy, runtime_types)
  loom-ext-host/       Optional microkernel extension orchestration host: CompositeExtensionHost (3-phase atomic reload, GenerationParticipant rollback/quiesce), ScopedServiceRouter, StaticRustAdapter, and lazy zero-OS-thread host services (admission, bus, cache, jobs, UI, timers)
  loom-packages/       Package sources, PackageManager, PackageWorkflow, materialize_bundled_package, content-addressed lockfile (SourceOrigin pinning, deps/rollback/local links/provenance), static inspect, optional PackageValidator, PackageExtensionSource, consent
  loom-script/         Lua extension adapter on loom-ext: per-extension isolated OS thread + mlua VM (isolated/: LuaRuntimeAdapter), built-in loom.json, hooks/middleware/tools/ecosystem APIs, behind `scripting`
  loom-ext-rpc/        Optional out-of-process JSON-RPC 2.0 extension adapter (adapter/: RpcRuntimeAdapter; language/fault isolation, not a sandbox; process-group teardown, bounded stderr, prioritized $/cancel, service/invoke callbacks)
  loom-acp/            Separate ACP adapter boundary over the app-server client (typed cwd, cursor recovery, error/extension-UI mapping, approval-gated allow_always)
  loom-embed/          Harness-only Rust embedding facade over loom-runtime and app-server (EmbeddedSession::run_turn(TurnRequest), in_memory mode, feature-gated extensions/packages/mcp/collab/app-server/scripting/tools/tasks); explicit state dir required on workspace builds, settled/control draining; no loom-coding-agent dependency; alternate-app example
  loom-protocol/       Wire-only JSON-RPC 2.0 app-server protocol (envelope, LF codec, 34 built-in methods plus custom method registry/capability filtering, command descriptors, generic session relationship, durable seq/log_epoch events, errors, optional SessionInfo plan/metadata; depends on loom-core and loom-ui-contract)
  loom-app-server/     App-server host library (method registry, decomposed SessionBackend + Extension/Command/Ui/Control facets with unsupported_facet_error, host capability gates/permission modes/approval recorder, dispatch, snapshots, durable journal, translations, handlers, tracked tasks/attachment cleanup)
  loom-app-client/     App-server protocol client (typed methods, event stream, durable cursor with gap/epoch snapshot adoption, interactions, attachments)
  loom-tui/            Generic terminal frontend over the app-server protocol: terminal engine, descriptor-driven commands/actions/footer/status/thinking, pluggable tool and transcript item renderers, editor, transcript, app state/modals, runner (depends only on loom-protocol/loom-app-client, never loom-core)
  loom-providers/      Anthropic/OpenAI Chat/OpenAI Responses adapters, auth/OAuth/API-key stores, catalog overlays/selection/header hooks, configurable OpenAI request flavor, tokens, pricing
  loom-session/        JSONL schema v2 store + migration, projection, compaction v2, metadata/content entries, media budget, microcompact
  loom-coding-agent/   Reference CLI/library (`loom`): host configuration over loom_runtime::RuntimeSession (`src/host/**`), built-in extension metadata (`builtins/abi.rs` via StaticRustAdapter + CodingPlanService/CodingPlanInputPredicate), base tools, packages/`loom ext`, MCP config paths, subagent worktrees, TUI (in-process app server), line REPL, headless, app-server
  loom-runtime/        Generic host foundations (feature-gated extensions/packages/mcp/collab/app-server/tasks; no loom-script or loom-coding-agent dependency): explicit paths/services/layered config loader, RuntimeSession with grouped RuntimeHooks/SessionTransition/SharedSlot, ExtensionHostSpec + RuntimeExtensionController + ABI host services, MCP lifecycle, tool_search, AppServerFactoryBuilder/RuntimeSessionBackend
  loom-secondary-host/ Offline fixture crate: harness-only secondary host tests (real RuntimeSession paths, host seams, fake RuntimeAdapter/CompositeExtensionHost, goal load smoke, manifests; no coding-agent/loom-script dependency, no scripting feature)
  loom-policy/         Permission rule engine (annotation-driven command/path globs, escape_glob), dangerous-command heuristic, GuardedTool
  loom-resources/      SKILL.md / prompt / theme discovery with project trust, filters/discovery hooks, SkillTool, package resources
  loom-mcp/            MCP client (stdio + streamable HTTP, host-parameterized config loader, injectable/fail-closed OAuth token stores, timeouts, progress)
  loom-evals/          Offline eval scenario runner (`loom-eval` binary) with scripted responses, TOML expectations
evals/                 Shipped eval scenarios (*.toml)
extensions/            Bundled extension packages (loom-goal), extension test crate (loom-goal-tests), and examples (extensions/examples)
stubs/                 Lua API stubs (stubs/loom.lua)
docs/                  protocol.md, protocol-schema.md, lua-api.md, embedding.md, testing-fixtures.md, architecture.md, agents/
.agents/notes/         Durable design records (see Agent Notes below)
tools/                 new_agent_note.py, verify_agent_notes.py, check_file_size.py, check_boundaries.py, tests/
.github/workflows/     checks.yml (Rust checks, Agent Notes, file-size and boundary gates)
```

`loom-coding-agent` is the only application in this workspace and is complete:
it ships the `loom` CLI with the `loom-tui` terminal frontend, line REPL,
headless mode, extension CLI, and app-server entry. Future applications
(personal assistants, voice assistants, and other hosts) are built on the
harness crates outside this repository rather than as additional in-repo
frontends. Full per-file layout, including `loom-core/src` modules, is in
[docs/architecture.md#repository-layout](docs/architecture.md#repository-layout).

## Toolchain

- Rust workspace: edition 2024, resolver 3, no `rust-toolchain.toml` pin yet.
- Python 3.10+ for `tools/` scripts (CI uses 3.10).
- No system deps; I/O dependencies (HTTP, filesystem, tokio runtime) stay in
  provider/app/support crates, never in `loom-core`.

## Commands

```sh
cargo build
cargo test --workspace --all-features    # all workspace tests including scripting
cargo test -p loom-core
cargo test -p loom-ext
cargo test -p loom-packages
cargo test -p loom-protocol
cargo test -p loom-app-server
cargo test -p loom-app-client
cargo test -p loom-tui
cargo test -p loom-runtime -p loom-embed -p loom-ext-rpc -p loom-acp -p loom-secondary-host --all-features
cargo test -p loom-core --test integration agent_loop::  # loop behavior
cargo test -p loom-core --test integration contract::    # type/serde contracts
cargo test -p loom-coding-agent --features scripting
cargo run -p loom-coding-agent -- [--workspace DIR]... [--connect CMD]...  # TUI on a TTY; --repl for line REPL
cargo run -p loom-coding-agent -- --app-server [--workspace DIR]
cargo run -p loom-coding-agent -- -p "prompt" [--output-format text|json]
cargo run -p loom-coding-agent -- ext list|search|install|remove|update ...
cargo run -p loom-evals -- evals/

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

python tools/check_changes.py          # checks matching changed files vs origin/main
python tools/check_changes.py --all    # every CI gate across the workspace
python tools/check_file_size.py        # 1000-line Rust file ratchet
python tools/check_file_size.py --report   # per-file production/test counts
python tools/check_boundaries.py       # harness dependency/source boundary gate
python tools/tui_mux_smoke.py          # optional tmux inline TUI smoke; skips when tmux is absent
python -m unittest discover -s tools/tests -p 'test_*.py'

python tools/verify_agent_notes.py
python tools/new_agent_note.py proposed architecture my-topic
python tools/verify_agent_notes.py --seal-archive
```

Run only the checks that match the surface you changed: `python
tools/check_changes.py` selects them from files changed against `origin/main`
(rustfmt on changed `.rs`, clippy and tests for affected crates, file size,
boundary checks, agent notes, tool tests) and `--all` runs every CI gate.

For multi-slice / subagent-driven work, use tiered verification instead of
running full `--workspace --all-features` tests on every small slice:

- **Per slice / sub-commit**: run `cargo fmt --all -- --check`, targeted
  `cargo clippy -p <affected_crates> --all-targets -- -D warnings`, targeted
  unit/integration tests (`--lib` or `--test integration <module>::` while
  subagents run in parallel, staggering full integration test runs to the
  coordinator) for changed crates and direct dependents (skip
  `--all-features` unless feature-gated code changed), plus
  `python tools/check_file_size.py` and `python tools/check_boundaries.py`.
  During review, reuse the subagent's passing test results when no code was
  modified; if review edits code, re-run only the affected targeted tests.
- **Per phase boundary**: run `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  and full tests (with `--all-features` and `loom-secondary-host`) for crates
  touched in that phase.

## Integration test layout

Every crate with integration tests uses a single consolidated binary at
`tests/integration/main.rs` (plus an optional `tests/process_env/main.rs` when
tests mutate process-global environment variables or working directory, sharing
one crate-level lock). Never add standalone top-level `tests/*.rs` files or
extra `tests/*/main.rs` binaries; register new integration test modules inside
`tests/integration/main.rs` (with `#[cfg(feature = "...")]` when
feature-gated). `tools/check_boundaries.py` enforces this layout in CI.

## CI gates

`.github/workflows/checks.yml` runs five jobs:

- `rust`: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `cargo test --workspace --all-features`.
- `platform`: `cargo test -p loom-app-client -p loom-tui --all-features` on macOS and Windows.
- `agent-notes`: `python tools/verify_agent_notes.py` — notes structure,
  required sections, relative links, and frozen archive seals.
- `file-size`: `python tools/check_file_size.py` and the tool self-tests
  (`python -m unittest discover -s tools/tests -p 'test_*.py'`) — the
  1000-line Rust file-size ratchet.
- `boundaries`: `python tools/check_boundaries.py` — forbidden dependency
  edges, coding-agent string/default scans in harness crates, and the
  consolidated integration test layout gate.

## File size

Every `.rs` file under `crates/*/{src,tests,benches,examples}` stays at or
below 1000 non-comment, non-blank lines; comments and blank lines do not
count, inline `#[cfg(test)] mod tests` lines report separately but count
toward the limit. A file already over the limit needs an entry in
`tools/file-size-baseline.json` with `lines`, `owner`, and an `expires`
workspace version; the baseline only ratchets down and the entry must be
removed once the file fits. Growing a baselined file or shrinking one without
lowering the baseline both fail the gate. Split a module rather than extending
its baseline.

## Architecture red lines

These are the invariants most likely to be broken by a local change. The full
contract set, configuration surface, and pitfalls are in
[docs/architecture.md](docs/architecture.md); design rationale is in the
`.agents/notes/` design records (see Agent Notes below).

- Harness positioning (features and fixes): follow `## Architectural North Star` above—keep reusable contracts in harness crates, keep app wiring in `loom-coding-agent`, expose public/extension seams for secondary hosts, and fix defects at the owning layer ([docs/architecture.md](docs/architecture.md)).
- `loom-core` stays pure and minimal: no filesystem, network, storage, or UI. It owns the loop and contracts; every capability crate depends on it, never the reverse.
- The loop hard-codes no storage, filesystem, or UI: it runs on an injected streaming `ModelProvider`, toolkit, hooks, middleware, permission policy/broker, and steering.
- Context assembly is a two-stage request pipeline: `Hook::on_system_prompt` then system-prompt middleware (fallible `Result`, fail-closed) build `SystemPrompt`; `Hook::transform_context` mutates the working transcript; `convert_to_llm` and `before_provider_request` (fail-closed) run on a request-only copy. `PromptSnapshot` entries are change-driven; the system prompt is never stored as `Role::System` transcript messages in v2.
- `AgentEvent` is immutable once emitted. `ModelEvent` deltas are block-indexed; the terminal `ModelEvent::Message` is the transcript unit.
- Tool calls run a sequential preflight in assistant source order: argument coercion and `jsonschema` validation, `before_tool_call` (rewrites are re-resolved and re-validated), then the fail-closed permission gate. Calls run in parallel unless any tool declares `ExecutionMode::Sequential`, in which case the whole batch runs sequentially; results stay in source order.
- `Tool` stays object-safe. `ToolSpec.timeout` is `Option` with no global default; `execution_mode` defaults to `parallel` (`tool_search` is sequential); any mutating tool must declare `Sequential` explicitly.
- `ToolAnnotations` (`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`, `file_edit_hint`, `shell_command_arg`, `path_arg`) are advisory hints carried into `PermissionRequest` and approval interactions; command/path extraction, accept-edits, read-only/plan overlays, and always-allow scoping derive from annotations (`path_arg` fallback `path`) instead of hardcoded tool names, enforcement stays in the permission layer, and providers never see annotations.
- `StopReason::MaxTokens` tool calls are never executed: they become synthetic `InvalidRequest` errors. Streaming JSON parsing accepts partial fragments for preview, but malformed or incomplete completed arguments are a structured tool error.
- `Hook::after_tool_call` runs only after a tool body returns a result and may rewrite it; preflight failures, permission denials, timeouts, cancellations, and panics skip it.
- Panics are isolated in `loom-core/src/guard.rs`: a panicking tool becomes an error result and the loop continues; a panicking hook, middleware, or provider emits `AgentEvent::Error` (kind `internal`) and ends the run with reason `error`.
- `RetryMiddleware` is the sole retry owner around `model_call`; providers and MCP make a single attempt and classify failures. Retry only when the first non-metadata event is a retryable error with no content emitted; cancellation during backoff yields `RetryEnd(cancelled)` plus a cancelled error.
- `LoomError` is the structured error type and has no HTTP-status field; providers/MCP attach `details.http_status`; `Retry-After` parsing lives in `loom-providers::retry_after` (not core).
- Media uses one block everywhere: `ContentBlock::Media` with `MediaSource::{Base64, Url, Artifact}`. Legacy `image` JSON deserializes and normalizes to it; never reintroduce an `Image` variant. Providers accept only `Base64`/`Url` and never fetch URLs; unsupported media is a non-retryable `UnsupportedMedia` error, never a silent drop or placeholder.
- Media accounting constants and token estimators live in `loom-compaction`; the context media cap replaces older images only in the request projection, never in session entries.
- Cancellation flows through `CancellationToken` into model streams, tools, compaction/summarizer calls, and approval requests; cancel ends with `agent_end` reason=cancelled.
- Hooks run in registration order; middleware is an onion chain (first added is outermost). Transform hooks and middleware errors fail closed; notification/lifecycle errors are recorded on the extension and swallowed.
- Permission and user input fail closed: an unresolved `Ask`, a broker failure, or a missing broker denies/errors. Permission rules, `permission_mode`, `trust_project`, `[ui]` (`theme`), and `[packages].registry` come only from the user config layer; the coding-agent default `permission_mode` is `default` when omitted.
- The JSONL session log is the source of truth; v2 projection is System-free; compaction uses inclusive `first_kept_entry_id` (legacy `replaces_up_to` is exclusive). Microcompaction is request-only and never persisted.
- Subagents never exceed their parent: children derive their policy from the parent's effective permission snapshot through `loom-policy` narrowing (`ask` stays `ask`, plan mode propagates), inherit the parent's active tools, middleware stack, and hooks, drop interactive/recursive tools by default, and always inject a non-removable `respond_to_coordinator`; definitions come from `[subagents.<name>]` with built-in < extension < config precedence and project-layer `trust_project` gating, with host derivation/settings/notifications owned by `loom-subagent`.
- Subagent notifications are schema v2 `SubagentNotification` entries projected to synthetic user messages; `loom-subagent` owns the shared delivery/child-event path that appends the entry then steers, queues, or wakes the parent; `ParentChildRecord` and status records live in `Custom("subagent")`; child events forward with the child session id without a second runtime, and child history is read-only.
- Shared rollout budget (`[subagent.budget]`) is one session-lifetime `RolloutBudget` across parent and descendants: weighted tokens (provider units take precedence), compaction charged, request-only reminders, non-retryable post-response exhaustion, no sibling cancellation, and no spawn blocking.
- Extension generations are immutable: a callback or registration holding a stale generation fails with `stale extension generation`; missing capability requirements fail closed at load; Lua preview is side-effect-free, manifest `runtime` must be absent or `lua`, and reload runs old `session_shutdown` while current, swaps `current()` before releasing the state lock, and runs `session_start` locked-out with nested callbacks sharing the outer deadline.
- Extension hosts are injectable and disableable through `loom-ext::abi::RuntimeAdapter`, `loom-ext-host::CompositeExtensionHost`, `loom-runtime::ExtensionHostSpec`, and `SessionOptions`; `loom-runtime` owns `RuntimeExtensionController` and session host loading, the disable switch wins over injected and preloaded hosts (no host/adapter constructed or called), raw per-extension config reaches the host intact, and `Disabled`/`without_extensions` and host-wide `[extensions] enabled = false` load no extension tools/hooks/middleware/commands or bundled goal while turns still run. `loom-ext` is pure zero-I/O and never depends on `loom-script`, `loom-app-server`, `loom-packages`, or `loom-coding-agent`; the coding agent materializes bundled `loom-goal` via `loom_packages::materialize_bundled_package` under trusted `<config_dir>/bundled/loom-goal/<version>/` (never shared temp or symlinks) and loads it only with scripting enabled.
- Extension execution and provenance: contexts carry `ExecutionScope` (session/agent/branch identity plus generic `host` key/value metadata for app-specific state); host-specific input-admission refusals use `InputRefusal::Host { code, message }`; capability requirements fail closed at load.
- Workspace paths flow through explicit `WorkspaceLayout::new(workspace_root, state_dir_name)` and `with_config_dir`; harness crates never default the state directory to `.loom` (coding-agent owns that default; `loom-embed` requires an explicit state dir name) or re-derive `<workspace>/.loom`/`<config_dir>` paths.
- Package trust and consent fail closed: project packages under `.loom/packages` require `trust_project`; runtime discovery is lockfile-driven and loads only entries whose installed-tree digest and manifest identity verify (malformed lockfiles fail closed for the scope; unlocked/tampered directories skip with diagnostics); installs/updates that add capabilities need exact consent; remove/unlink validate the dependency graph and rollback restores/revalidates dependencies and provenance; package management never edits permission rules.
- Coding-agent built-in capabilities are exposed as built-in extension metadata (`builtin:*`) and wired through `RuntimeHooks`; later same-name Lua/package registrations replace built-ins deterministically; hooks and middlewares keep built-in order ahead of Lua; built-in replacement policy is declared uniformly in `builtin_policy.rs`.
- Extension lifecycle/context: session mutation hooks are vetoable and fail closed; guarded session operations are capability-gated (`session:control`) and recheck extension/generation before apply; the event bus is ordered/best-effort/non-durable; ephemeral state resets on reload/switch; host jobs carry metadata and durable `loom:jobs` records, enforce per-branch idempotency on a stable branch identity across resume, cancel on reload/fork, and recover abandoned starts on resume.
- Tool ecosystem: exposure/namespace/annotations/loadout hook decisions run per turn with host ceilings that only narrow; `ToolOrigin` is host-stamped; runtime-owned `tool_search` covers groups/namespaces/deferred tools; nested `execute_tool` has bounded depth/records, cancellation, and origin attribution; structured output is separate from model text.
- Extension UI uses bounded protocol descriptors and optional session-scoped `ui://` resource declaration metadata with plain-text fallbacks and client capability negotiation; resources clear on close/reload and have no message channel or rendering; TUI renders descriptors only and advertises no rich UI; no HTML/JS renderer ships in the harness.
- Packaging stays static/declarative: manifests parse without execution; manifest `runtime` is a validated identifier and unknown runtimes are refused before entry parsing, while `LuaPackageValidator` enforces absent/`lua` and checks Lua syntax without execution; lockfiles pin content digests and dependencies; previous generations roll back; local links require developer mode and project trust; provenance is digest-bound metadata only and never grants capabilities.
- Embedding/RPC/ACP: `loom-embed` depends only on harness crates (never `loom-coding-agent`), requires an explicit state directory name, composes `loom-runtime` sessions/app servers through injectable services, drives settled dispatch/control draining, and never owns contracts; `loom-runtime` owns generic session/app-server assembly (`RuntimeSession`, `RuntimeSessionBackend`, `AppServerFactoryBuilder`), extension host loading/bus/cache sinks, MCP lifecycle, `tool_search`, layered config loading, and host seams, and never depends on `loom-script` or `loom-coding-agent`; `loom-ext-rpc` and `loom-acp` are separate optional boundaries, not internal protocols or security sandboxes.
- MCP lives in `loom-mcp`, not core: `loom-mcp` owns the client, host-parameterized config loader, and fail-closed OAuth token stores; `loom-runtime` owns MCP session lifecycle with explicit host paths; project MCP config loads only with `trust_project`; MCP adapters default to sequential execution.
- App-server runtime failures travel as `session/event` notifications, never as JSON-RPC error responses. `loom-protocol` depends only on `loom-core` and `loom-ui-contract` and stays wire-only (no client runtime); command descriptors carry `output_action`, generic `action`, `hidden`, `overrides_local`, `source`, and `argument_hint`; durable `seq` counts persisted events only with `log_epoch`, and clients adopt an authoritative snapshot on gap/epoch changes; `loom-app-server` decomposes `SessionBackend` with optional `ExtensionFacet`, `CommandFacet`, `UiFacet`, and `ControlFacet`, owns the `MethodHandler` registry with `BackendCapabilities` negotiation/filtering (built-in plus sorted custom methods, host method gates, custom permission modes, `approval_recorder`), `SessionListEntry.relationship` from host decorators, `cwd` on create/load, all-optional `SessionInfo` fields (including `plan` and host `metadata`), and does not depend on `loom-ext`, `loom-ext-host`, or the coding agent.
- The TUI is a generic terminal frontend over the app-server protocol: it depends only on `loom-protocol`/`loom-app-client` (never `loom-core` or `loom-coding-agent`), opens sessions from the subscribe snapshot without requiring `command/list`, and drives domain commands/actions, footer/status slots, thinking options, and transcript items from server descriptors, `SessionInfo.metadata`, and host-registered `ToolRenderer`/`TranscriptItemRenderer` registries with generic fallbacks and no embedded coding commands, footer fields, or branding; reconnect treats the snapshot as authoritative regardless of `replayed`; all runtime effects go through the app-server client. The `loom` CLI defaults to the TUI only when stdin and stdout are terminals and `--repl`/`--app-server`/`--print`/help/version are absent; `--repl` or redirected streams use the line REPL. Repeatable `--workspace` and `--connect` (a shell command running `--app-server` over stdio) apply only to the TUI; non-TUI modes accept one workspace and no connect. The TUI restores the terminal (alternate screen, raw mode, panic hook) on exit.
- Context instruction files ignore symlinks and non-regular files; workspace/ancestor `SYSTEM.md` and `APPEND_SYSTEM.md` require `trust_project`; the combined `AGENTS.md` body is capped at 32 KiB.
- Libraries only emit `tracing` debug spans (`agent.run`, `agent.turn`, `model.call`, `tool.call`, `provider.request`); hosts install any subscriber or exporter.

## Conventions

- Provider and agent tests are offline: drive the loop with
  `loom_testing::ScriptedProvider`; provider/MCP crates add fixture/wiremock
  tests, never live API calls in CI.
- Config is layered TOML: project `.loom/config.toml` over
  `~/.config/loom/config.toml`; `LOOM_CONFIG_DIR` changes the resource
  directory only; without `LOOM_CONFIG_DIR`/`HOME` the fallback never promotes
  workspace `.loom` to the user layer; project `[providers.*]` and top-level
  `base_url` apply only with `trust_project`; secrets come from env vars
  (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or `[providers.<name>].api_key_env`);
  env overrides are `LOOM_MODEL`, `LOOM_PROVIDER`, `LOOM_BASE_URL` (explicit
  `--model` masks only `LOOM_MODEL`). Full key list:
  [docs/architecture.md#configuration](docs/architecture.md#configuration).
- MCP servers use `mcp.json` (user `<config_dir>/mcp.json` plus trusted
  project `.loom/mcp.json`); instruction files are `AGENTS.md`, `SYSTEM.md`,
  `APPEND_SYSTEM.md`.

## Testing policy

- Tests are deterministic and offline. `loom_testing::ScriptedProvider` scripts
  `Vec<ModelEvent>` responses and records received `ModelRequest`s; use
  wiremock and tempfile for transport/filesystem tests.
- Every fix ships a regression test that fails without it. When the fix is for
  a GitHub issue, put the issue number in a comment next to the test.
- Prefer the focused test over the full suite while iterating. If you create
  or modify a test file, run it and iterate until it passes. Test files in one
  crate share the process: restore env vars, cwd, global registries,
  subscriptions, and temp files they touch so a file leaves nothing behind for
  later tests. A test that passes alone but fails in the full run points at
  leaked shared state; find and fix the leak rather than changing test order.
- `crates/loom-core/tests/`: `agent_loop`, `context_pipeline`,
  `preflight_and_hooks`, `tool_validate`, `streaming_json`, `contract`,
  `v2_contract`, `middleware`, `toolkit`, `permission`, `error_taxonomy`,
  `event_protocol`, `media_input`, `panic_isolation`, `retry_middleware`,
  `tool_streaming`.
- Capability crates: `loom-artifacts/tests/output_budget.rs`;
  `loom-compaction/tests/{compaction_middleware,compaction_events}.rs`;
  `loom-structured/tests/structured_output.rs`;
  `loom-subagent/tests/{subagent_runtime,definitions,tool_filter,background,parent_child,budget}.rs`;
  `loom-ext/tests/{capabilities,host,manifest,registry}.rs`;
  `loom-packages/tests/{consent,git,local,lockfile,registry}.rs`;
  `loom-script/tests/*` and `loom-providers/tests/*` are one file per surface
  (list the directory to find them).
- Protocol and host: `crates/loom-protocol/tests/{wire,commands_wire,
  usage_summary}.rs`; `crates/loom-app-server/tests/*` drive
  `ScriptedProvider`-backed sessions over in-memory duplex pipes; coding-agent
  `app_server_*.rs` cover the real `--app-server` entry point.
- App client and TUI: `crates/loom-app-client/tests/*` cover typed methods,
  event streams, cursors, interactions, and attachments over in-memory duplex
  pipes; `crates/loom-tui` tests cover rendering snapshots/`TestBackend`-style
  frames, editor/input, markdown/tool/diff renderers, modal keys, and app
  state; coding-agent `tests/tui_frontend.rs` covers in-process connect and
  shutdown, `tests/tui_connections.rs` covers multi-workspace and remote
  `--connect` spawn/reconnect/child cleanup, and `tests/tui_e2e.rs` plus
  `tests/tui_expansion_e2e.rs` drive the real binary through a
  `portable-pty` terminal with `vt100` screen assertions and wiremock SSE
  provider responses (TUI default, `--repl` fallback, alternate-screen restore).
- Coding-agent tests cover headless CLI/output, permission rules and ask_user,
  context files, MCP wiring, subagent delegation, provider kinds/thinking/cost,
  packages and extensions, media and attachments, plan mode, `tool_search`,
  prompt sections, session features, retry, timeouts, backend methods, config,
  TUI/PTY flows, and REPL/e2e flows.
- Evals: `crates/loom-evals` tests cover scenario parsing and runner
  expectations; `evals/*.toml` run with `cargo run -p loom-evals -- evals/`.
- Feature-gated Lua tests run with
  `cargo test -p loom-coding-agent --features scripting` or
  `cargo test --workspace --all-features`.

## User Override

If the user's instructions conflict with any rule in this document, ask for
explicit confirmation before overriding. Only then execute their instructions.

## Editing these instructions

Keep each rule one line and link to the authoritative file. Update this file
when commands, gates, or red lines change; detailed contracts and pitfalls live
in `docs/architecture.md` and design rationale in `.agents/notes/`. Do not
duplicate the architecture notes here.

## Agent Notes

Durable design records (proposals, decisions, rejected alternatives) live under
`.agents/notes/`. Read `.agents/notes/AGENTS.md` and `.agents/notes/README.md`
before creating or moving one.

## Agent skills

### Issue tracker

GitHub Issues in this repo's GitHub repository (via the `gh` CLI). See `docs/agents/issue-tracker.md`.

### Triage labels

Default canonical vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout: one `GLOSSARY.md` at the repo root and ADRs in `docs/adr/`. See `docs/agents/domain.md`.
