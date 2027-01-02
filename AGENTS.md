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

## Repository layout & toolchain

- Rust edition 2024, resolver 3 (no system deps); Python 3.10+ for `tools/`.
- `crates/` holds the 32 workspace crates (including `loom-workspace-hack`); top-level directories also include
  `extensions/` (bundled packages + `loom-goal-tests`), `evals/`, `stubs/`,
  `docs/`, `tools/`, `.agents/notes/`, and `.github/workflows/`.
- `loom-coding-agent` is the only application in this workspace (the `loom`
  reference CLI with TUI, line REPL, headless mode, `ext`, and `--app-server`);
  future applications live outside this repository.
- Full crate and module map:
  [docs/architecture.md#repository-layout](docs/architecture.md#repository-layout).

## Commands & CI gates

```sh
cargo nextest run --workspace --all-features                             # preferred when cargo-nextest is installed (see .config/nextest.toml)
cargo test -p loom-embed --doc --all-features                            # doctests (nextest does not run doctests)
cargo test --workspace --all-features                                    # fallback when cargo-nextest is absent
cargo test -p <crate> [--all-features] [--test integration <module>::]
cargo run -p loom-coding-agent -- [--workspace DIR]... [--connect CMD]...  # TUI on TTY; --repl / --app-server / -p / ext ...
cargo run -p loom-evals -- evals/

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo hakari generate && cargo hakari manage-deps                        # refresh loom-workspace-hack after dep changes (see .config/hakari.toml)

python tools/check_changes.py            # checks matching changed files vs origin/main
python tools/check_changes.py --all      # every CI gate (mirrors .github/workflows/checks.yml)
python tools/check_file_size.py          # 1000-line non-comment Rust file ratchet (--report for counts)
python tools/check_boundaries.py         # dependency edges, harness source scans, test layout gate
python tools/verify_agent_notes.py       # Agent Notes structure & archive seals (new_agent_note.py to create)
python -m unittest discover -s tools/tests -p 'test_*.py'
```

- **Tiered verification (multi-slice / subagents)**: per slice, run `cargo fmt`,
  targeted `cargo clippy -p <affected_crates> --all-targets -- -D warnings`,
  targeted tests (`--lib` or `--test integration <module>::` while subagents run
  in parallel; stagger full integration runs to the coordinator), plus
  `check_file_size.py` and `check_boundaries.py`. At phase boundaries, run full
  workspace clippy (`--all-features`) and full tests (including
  `loom-secondary-host`) for touched crates.
- **CI gates** (`.github/workflows/checks.yml`): `rust` (fmt, clippy, protocol
  schema, nextest `--profile ci --cargo-profile ci-test`, `loom-embed` doctests,
  `sccache` + `--timings`), `feature-matrix` (parallel `loom-runtime` +
  `loom-embed` across `--no-default-features` / single features / `--all-features`),
  `platform` (macOS/Windows `loom-app-client` + `loom-tui` via nextest), `agent-notes`,
  `file-size` (<= 1000 non-comment lines per `.rs` file under
  `crates/*/{src,tests,benches,examples}`; split modules instead of extending
  `tools/file-size-baseline.json`), and `boundaries`.

## Writing and organizing tests

- **Offline & deterministic**: drive agent loops with
  `loom_testing::ScriptedProvider`; use `wiremock` and `tempfile` for
  transport/filesystem tests; never make live API calls in CI. When fixing a
  GitHub issue, note the issue number in a comment next to the regression test.
- **Placement**: put white-box/private unit tests in `src/` (split into a
  sibling `*_tests.rs` module when a file approaches the 1000-line ratchet).
  Put black-box public-API integration tests under `tests/integration/<topic>.rs`
  and register `mod <topic>;` in `tests/integration/main.rs`.
- **Single consolidated binary**: every crate with integration tests uses
  `tests/integration/main.rs` (plus an optional `tests/process_env/main.rs` for
  tests that mutate process-global environment variables or working directory).
  Never add standalone top-level `tests/*.rs` files, extra `tests/*/main.rs`
  binaries, or `[[test]]` entries in `Cargo.toml`; `tools/check_boundaries.py`
  enforces this in CI.
- **Process-global state**: any test calling `std::env::set_var`,
  `remove_var`, or `set_current_dir` belongs in `tests/process_env/` and must
  serialize through one crate-level lock (for example `crate::env_guard::EnvGuard`
  in `loom-coding-agent`). Never define per-file `static ENV_LOCK` mutexes, and
  keep every test in `process_env` holding that lock so async tests never race
  on `HOME`, `TMPDIR`, `LOOM_CONFIG_DIR`, or `cwd`.
- **Shared helpers & feature gates**: declare `support` / `common` helper
  modules once in `main.rs` and import them via `crate::support::...` in test
  submodules (never redeclare `mod support;`, which triggers
  `clippy::duplicate_mod`). Gate feature-dependent modules with
  `#[cfg(feature = "...")]` on their `mod` declaration in `main.rs` rather than
  `Cargo.toml` `required-features`.
- **Doctests & snapshots**: library crates other than `loom-embed` set
  `[lib] doctest = false`; write real unit or integration tests instead of
  relying on doctests. For `insta` snapshots (e.g. `loom-tui`), keep snapshots
  under `tests/integration/snapshots/`.
- **Naming, isolation & scope**: name tests by behavior or invariant (no
  phase/slice/version labels). Prefer focused runs while iterating; a test that
  passes alone but fails in the full run indicates leaked shared state—fix the
  leak rather than changing order. Harness changes must include secondary-host
  coverage without `loom-coding-agent`.

## Architecture red lines

Top-level invariants most likely to break on a local change. Full contracts,
configuration surface, and subsystem details live in
[docs/architecture.md](docs/architecture.md); recurring review pitfalls live in
`.agents/review-rubric.md`.

- `loom-core` stays pure and minimal (no filesystem, network, storage, UI, or
  hardcoded I/O): every capability crate depends on it, never the reverse;
  panics are isolated in `guard.rs` and cancellation flows via
  `CancellationToken`.
- `AgentEvent` is immutable once emitted; `ModelEvent` deltas are block-indexed
  and terminal `ModelEvent::Message` is the transcript unit. Context assembly
  runs `on_system_prompt` -> system-prompt middleware -> `transform_context` ->
  request-only `convert_to_llm` / `before_provider_request` (transform hooks and
  middleware fail closed).
- Tool preflight runs sequentially in source order (coercion + schema ->
  `before_tool_call` re-validation -> fail-closed permission gate); batches run
  in parallel unless any tool is `ExecutionMode::Sequential` (required for
  mutating tools and MCP adapters). `Tool` stays object-safe and policy derives
  from `ToolAnnotations`, never hardcoded tool names.
- `RetryMiddleware` is the sole retry owner; providers and MCP make one attempt
  and attach `details.http_status` to `LoomError`. Media uses only
  `ContentBlock::Media` (`Base64`/`Url`/`Artifact`, never `Image`); accounting
  constants live in `loom-compaction`.
- Permissions, user input, project trust (`trust_project`), package/MCP project
  layers, and missing extension capabilities all fail closed. Security-sensitive
  config (`permission_mode`, rules, `trust_project`, `[ui]`, `[packages].registry`,
  untrusted `[providers.*]`/`base_url`) comes only from the user layer (see
  [docs/architecture.md#configuration](docs/architecture.md#configuration)).
- JSONL session logs (schema v2, System-free projection, inclusive
  `first_kept_entry_id`) are the source of truth; microcompaction is
  request-only.
- Subagents never exceed their parent's effective permissions, share one
  session-lifetime `RolloutBudget`, and keep host derivation/notifications in
  `loom-subagent`.
- Extension hosts are injectable and fully disableable (disable wins over
  injected hosts), generations are immutable, packages are lockfile/digest-bound
  and parsed statically without execution, and `loom-ext` stays zero-I/O.
- Workspace paths flow through explicit `WorkspaceLayout`; harness crates never
  default the state dir to `.loom`. Libraries emit `tracing` spans only and
  never install a subscriber.
- `loom-protocol` stays wire-only (`loom-core` + `loom-ui-contract`), runtime
  failures travel as `session/event` notifications, `loom-app-server` uses
  decomposed facets without extension/coding-agent deps, and `loom-tui` depends
  only on `loom-protocol`/`loom-app-client` (never `loom-core` or
  `loom-coding-agent`).
- Config is layered TOML (`.loom/config.toml` over `~/.config/loom/config.toml`,
  `LOOM_CONFIG_DIR` overrides resources only, secrets via env vars); MCP uses
  `mcp.json`; instruction files (`AGENTS.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`)
  ignore symlinks/non-regular files and cap combined `AGENTS.md` at 32 KiB.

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

- **Issue tracker**: GitHub Issues via `gh` CLI ([docs/agents/issue-tracker.md](docs/agents/issue-tracker.md)).
- **Triage labels**: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix` ([docs/agents/triage-labels.md](docs/agents/triage-labels.md)).
- **Domain docs**: root `GLOSSARY.md` and `docs/adr/` ([docs/agents/domain.md](docs/agents/domain.md)).
