# Agent Note: Extension host boundary remediation and secondary-host parity

Status: proposed

## Problem

The plugin ecosystem defined by
[Plugin ecosystem and secondary development](../../implemented/architecture/2026-12-19-plugin-ecosystem-and-secondary-development.md),
[Goal-capable extension host](../../implemented/architecture/2026-12-19-goal-capable-extension-host.md),
[Lua extension v2](../../implemented/architecture/2026-12-16-lua-extension-v2.md),
and
[Scripting extension layer](../../implemented/architecture/2026-12-16-scripting-extension-layer.md)
has a functioning surface, but a full audit of the extension system and the
secondary-development path found defects and boundary drift in three areas.

Package trust and extension lifecycle fail open or lose state:

- Package discovery reads `manifest.toml` from installed directories;
  `Lockfile::verify_installed` has no production caller, and coding-agent
  treats a malformed lockfile as absent. A tampered installed tree still loads
  and can request new capabilities within host capabilities without consent.
- `loom-coding-agent` keeps its own weaker static package validation, registry
  parsing, and manager construction beside the stricter `loom-packages` and
  `loom-runtime` helpers, so the two hosts accept different packages.
- `remove` and `unlink_local` skip dependency-graph validation; `rollback`
  drops `dependencies` and `provenance` and trusts lockfile capabilities
  without re-checking the manifest.
- Queued extension session controls carry no extension identity or generation
  and are applied without revalidation, so a control queued before reload or
  disable can still fork, switch, reload, or shut down.
- Durable job idempotency breaks after resume because recovered records move to
  a new leaf branch.
- UI descriptor writes from a building generation delete live descriptors of
  the published generation before publication succeeds.
- Lua `preview` executes top-level scripts and `session_start` with all sinks
  cleared and ignores load errors, so sink-dependent scripts fail preview and
  invalid candidate definitions can pass preview and enter the live host.
- The Lua loader ignores manifest `runtime` and parses every package entry as
  Lua.
- Reload holds the host write lock across lifecycle callbacks and publishes the
  new generation before swapping `current()`, so new `session_start` callbacks
  observe the old set and outgoing bus events are dropped.
- Nested and reentrant Lua callbacks bypass callback deadlines.
- `loom-ext-rpc` leaks abandoned request ids and pending entries, has no
  cancellation for commands, and lets `read_only` disagree with tool
  annotations.

Hosts are intruded on, or the host switch is bypassed:

- `RuntimeHooks::with_extension_host` and `with_extension_provider` keep
  extensions live under `SessionOptions::Disabled`,
  `without_extensions`, and `[extensions] enabled = false`; the disable
  switch only clears the factory.
- `loom-runtime` strips per-extension `enabled` before handing config to the
  host, so per-extension disable works only in `loom-coding-agent`.
- `loom-embed` defaults the workspace state directory to `.loom`, violating the
  rule that harness crates never default the state directory.
- `loom-tui` depends on `loom-core`, hard-codes coding-agent commands, footer
  fields, thinking levels, and branding strings, and unconditionally requires
  `command/list` to open a session.
- `loom-runtime::RuntimeConfig` carries coding-agent git worktree and
  subagent policy types, and the runtime's generic `HostCapabilities` omits
  `feature:scripting`.
- Runtime turn execution omits extension session-turn integration (turn
  guard, steerable state, active cancel, steered-message consumption), so
  extension steering, abort, and job cancellation do not work on
  `RuntimeSession`.
- `RuntimeSessionBackend` silently drops the user-input broker, child-event
  sink, serializer, and approval recorder that the app-server protocol already
  installs, so `ask_user` and remembered approvals fail closed on
  runtime-hosted sessions and ACP `allow_always` can stall a turn.

Secondary hosts do not get the harness capabilities that coding-agent keeps:

- `loom-coding-agent` runs a parallel session stack beside `loom-runtime` and
  duplicates runtime helpers (`extension_ui`, `prompt_capture`, packages,
  extension loading, app-server translation, settled dispatch); fixes land in
  one path only.
- Subagent host integration (derivation, policy narrowing, notification path,
  coordinator tool, child event forwarding), MCP session lifecycle, extension
  bus and cache sink implementations, `tool_search`, and layered TOML config
  loading exist only in `loom-coding-agent`.
- Runtime package discovery cannot inject a `PackageValidator` and discards
  package-provided subagents and diagnostics.
- Protocol and TUI carry app-specific concepts: `CommandKind::Skill`/
  `Template` output is auto-injected as a user prompt, subagent wire fields
  are documented as subagent-only while generic `SessionInfo.metadata` is
  unused, TUI parses subagent notification text, rich `ui://` resources are
  connection-global and never cleaned, and capability negotiation cannot gate
  custom methods or custom permission modes.
- Event cursor semantics are unsound at the boundary: transient tool-update
  sequence markers count toward replay coverage, events carry no log epoch, a
  client applies `Gap` events anyway, and reconnect skips the snapshot when
  `replayed` is true.

The implemented notes also disagree with shipped behavior in places (decision
tables now fail closed, a referenced test file does not exist, coverage claims
are overstated). Where code is stricter than the note, the note is stale; where
code is weaker, the code is wrong.

## Proposal

Harness crates own contracts and generic mechanisms; `loom-coding-agent` is one
host configuration of them. Extensions are optional through exactly one switch,
the disable switch wins over every injection, and secondary hosts reach every
capability that a red line or public documentation promises. AGENTS.md
architecture red lines are hard constraints: a needed exception changes the
red line and is recorded in a note rather than left as silent drift.

### Workstream A: package trust and extension lifecycle correctness

Start immediately; independent of the extraction workstream.

- Package discovery is lockfile-driven: only packages with a valid lockfile
  entry whose installed-tree digest verifies are loaded. Unlocked or tampered
  directories are skipped with a visible diagnostic. A bad package fails
  closed for that package without failing session startup; `ext`
  install/update/remove/rollback exit with an error on inconsistency.
- `loom-packages` owns the single validation pipeline
  (`inspect_package_with_validator` plus config-schema, resource, subagent,
  and manifest identity checks). `loom-coding-agent` deletes its duplicate
  validation, registry parsing, and manager construction and calls the public
  pipeline with `LuaPackageValidator`. `loom-runtime` and `loom-embed` inject
  `LuaPackageValidator` by default when the `scripting` feature is enabled and
  allow `SessionOptions` to override it. Packages with an unknown `runtime`
  are refused, never parsed as Lua.
- `remove` and `unlink_local` validate the dependency graph before saving the
  lockfile. `rollback` restores `dependencies` and `provenance` from generation
  metadata and revalidates dependencies and capability baselines.
- Lockfile validation rejects incomplete installed entries; previous-generation
  selection is deterministic without relying on `read_dir` order.
- Queued session controls carry extension id and generation and are dropped
  unless the extension and generation are still current and enabled at apply
  time.
- Job idempotency keys resolve on a stable branch identity across resume.
- UI descriptor generation writes never delete descriptors of the published
  generation before the new generation publishes; `clear` is scoped to the
  acting extension.
- Lua preview validates without publishing side effects or requires sinks:
  either preview runs the same load as live without dispatching lifecycle
  events and with sink calls refused as preview-time errors, or candidate
  validation is removed from preview and performed on the built generation
  before swap. Live swap is the only publication point. Manifest `runtime` is
  checked before entry execution.
- Reload publishes the new generation under the lock only after
  `session_shutdown` of the old generation completes, and swaps `current()`
  before running the new `session_start` with the lock released; outgoing
  events are drained before generation advance.
- Nested and reentrant callbacks share the outer callback deadline and cannot
  block reload or shutdown indefinitely.
- `loom-ext-rpc` bounds/cleans abandoned ids, guards pending requests with
  drop cleanup, supports command cancellation, keeps `read_only` and
  annotations consistent, kills children on early spawn failure, and
  negotiates capabilities from the host.

### Workstream B: harness extraction and RuntimeSession unification

- `loom-coding-agent` converges onto `loom-runtime::RuntimeSession`. First
  close the runtime seams using the coding-agent test suite as acceptance:
  extension session-turn integration, user-input broker, child-event sink and
  serializer, approval recorder, bus and cache sinks, settled dispatch and
  extension control loop, package validator and package subagents/diagnostics,
  and the `feature:scripting` host capability. Then switch coding-agent to
  `RuntimeSession`, keep its tests green, and in a separate change delete the
  parallel session stack and duplicated helpers.
- Disable semantics: when extensions are disabled host-wide or per extension,
  no injected host or provider is constructed or called. Disabled preloaded
  hosts receive no lifecycle calls.
- Extension wiring is not separately opt-in: with a host present, turn
  integration, steering/abort, bus/cache sinks, and settled dispatch always
  work. There is one enable/disable switch, not a flag per capability.
- Layer ownership: bus and cache sink implementations, settled dispatch,
  extension control loop, MCP lifecycle, and layered config loading live in
  `loom-runtime`; subagent host integration and the `[subagent]` config schema
  live in `loom-subagent` (git worktree implementation stays in
  `loom-coding-agent` and is removed from `RuntimeConfig`); `tool_search`
  moves to `loom-runtime` as an optional built-in tool; a parameterized MCP
  file loader accepting config dir, project file path, and trust flag lives in
  `loom-mcp` and is called by coding-agent, while runtime consumes parsed
  server definitions. Layered config loading is a concrete `loom-runtime`
  function parameterized by host-provided file names and trust policy, and the
  raw `extensions` map with per-extension `enabled` reaches the host intact.
- Preloaded hosts are first-class: they get package discovery, resource merge
  and reload, session switch notification and ephemeral reset. Factory host and
  hook provider cannot split one session across two hosts.
- `loom-embed` has no default state directory name; the host must supply it.
  Direct embedded sessions drive settled dispatch and extension control
  requests, and `docs/embedding.md` documents compaction opt-in, package
  validation, config ownership, and settled behavior accurately.
- Subagent runtime bounds in-memory background children with a configurable
  cap and prune path; the delegation tool name is host-supplied (the constant
  is only a default). MCP OAuth store returns an error for corrupt or
  unreadable credential files and treats only a missing file as no token.
- `loom-runtime`'s direct dependencies on providers, MCP, and packages stay as
  they are; they are not feature-gated.

### Workstream C: protocol, TUI, and core crate genericity

- `loom-tui` renders server-provided descriptors only. Sessions open without
  `command/list`; built-in coding commands, thinking levels, footer fields, and
  branding leave the crate. Command descriptors carry `source`,
  `argument_hint`, visibility/override, and an explicit output effect
  (`display` or `submit_to_model`) replacing `CommandKind::Skill`/`Template`
  special cases.
- Parent/child session fields are generalized as session relationship and
  child-session-event wire, TUI stops parsing subagent notification text and
  renders through host-registered renderer/metadata paths, and
  `SessionInfo.metadata` is consumed by the render path.
- Durable cursors cover persisted journal events only; transient tool updates
  do not advance or cover the durable cursor. Events carry a log epoch;
  clients fetch a snapshot on `Gap` or epoch change; reconnect treats the
  snapshot as authoritative regardless of `replayed`.
- Capability negotiation accepts host-registered gates for custom methods and
  custom permission mode names; optional methods are advertised only when
  configured. `loom-acp` passes `cwd`, subscribes with cursors, maps error and
  extension UI events, and does not advertise `allow_always` without an
  approval recorder.
- `ui://` resources are session-scoped declaration metadata cleared on close
  and reload, with no cross-session leakage, no message channel, and no
  rendering; the red line's plain-descriptor behavior is documented as the
  supported surface.
- Core crate fixes: `GuardedTool` forwards scope, exposure, namespace, and
  default-active metadata; model catalog ingestion validates capabilities on
  every entry point; `FileSessionStore` locks are keyed by explicit layout
  paths and bounded; permission path matching selects the path argument via
  tool metadata rather than a hard-coded `"path"` key; `loom-evals` accepts
  host-supplied tools and provider setup; `MockUiBroker::close` marks handles
  closed; `GuardedTool` and provider/overlay consistency defects from the
  audit are fixed with regression tests.

### Enforcement and notes

- `tools/check_boundaries.py` (or equivalent Cargo tests) asserts forbidden
  dependency edges, scans harness crates for `.loom` defaults and
  coding-agent-specific strings, and runs disable-semantics regressions; it is
  wired into `tools/check_changes.py` and the CI gates.
- Where an implemented note and code conflict, the stricter or safer behavior
  wins and the note is updated to match shipped facts. Every implemented note's
  verification claim must name tests that exist and precede the change that
  alters them.
- Workstreams A, B, and C are independent; A starts first, B follows once its
  seam decisions are fixed, and C proceeds on the decisions above. Every fix
  ships a regression test that fails without it.

## Alternatives considered

- **Keep the coding-agent parallel session stack and bring `loom-runtime` to
  parity separately.** Rejected: every fix and feature would land twice, the
  runtime path stays less exercised, and secondary hosts keep getting a
  different behavior contract.
- **Treat explicit host/provider injection as an override of the disable
  switch.** Rejected: contradicts the documented promise that disabled hosts
  load no extension surface, and makes the switch unreliable for security-
  relevant capability gating. If an override is ever needed, it belongs in a
  future explicit red-line change.
- **Relax red lines where they are inconvenient (`.loom` default in embed,
  `loom-tui` depending on `loom-core`, subagent fields on the wire).**
  Rejected: the red lines are what make harness crates reusable; exceptions
  are recorded explicitly instead of leaving code and documentation to
  disagree.
- **Feature-gate `loom-providers`/`loom-mcp`/`loom-packages` in
  `loom-runtime`.** Rejected for now: MCP lifecycle and package validation
  move into the runtime anyway, so the dependencies are needed; correctness
  first, feature-combination explosion later only if a concrete host requires
  it.
- **Load unlocked package directories with a warning.** Rejected: the lockfile
  is the source of truth and consent baseline; unlocked directories are
  tampering or manual placement that bypasses consent.
- **Treat the design notes as authority over stricter shipped code.**
  Rejected: fail-closed behavior is the safer contract; notes are updated to
  shipped facts, and code is fixed where it is weaker.
- **Implement the rich `ui://` message channel now.** Rejected: the red line
  says the TUI renders descriptors only and advertises no rich UI; adding a
  message protocol without a rendering host adds surface without a consumer.

## Acceptance criteria

- Tampering with an installed package tree or a lockfile entry prevents that
  package from loading and produces a diagnostic; unlocked directories are not
  loaded; `ext` commands fail on inconsistent state.
- `loom-coding-agent` and secondary hosts produce the same validation outcome
  for the same package, and a package with an unknown `runtime` is refused.
- Disabling extensions through every documented switch prevents construction
  and invocation of injected hosts and providers.
- `loom-coding-agent` has no session-assembly code or duplicated runtime
  helpers; `loom-secondary-host` tests exercise real `RuntimeSession` paths
  with a turn, steering/abort, settled dispatch, and goal tool execution.
- Secondary hosts can use extension bus and cache, `ask_user` through the
  app-server protocol, MCP servers, subagents with their `[subagent]` config,
  `tool_search`, and layered TOML config without depending on
  `loom-coding-agent`.
- `loom-embed` has no default state directory; `loom-tui` depends only on
  `loom-protocol`/`loom-app-client` and opens sessions with commands
  disabled; no harness crate contains coding-agent-specific strings.
- Queued controls from a stale generation never execute; job idempotency
  survives resume; a failed reload leaves the previously published UI
  descriptors intact; Lua preview has no publish side effects; manifest
  `runtime` is enforced.
- Protocol/TUI carry no subagent text parsing or `Skill`/`Template` special
  cases; cursor gaps and epoch changes always resolve through a snapshot; `ui://`
  resources do not leak across sessions.
- `tools/check_boundaries.py` runs in `check_changes.py` and the CI gates and
  fails on any reintroduction of the audited boundary violations.
- All wording above that contradicts existing notes is reflected in updated
  notes, and every verification claim points at an existing test.

## Risks

- **Migration drift during convergence.** Closing runtime seams while
  coding-agent still runs its own stack creates a window where fixes land in
  one path. Mitigation: use the existing coding-agent suite as acceptance for
  the runtime path and delete the parallel stack promptly after the switch.
- **Wire and client breakage from C.** Renaming/generalizing session
  relationship fields, changing command descriptors, and adding log epochs
  change protocol behavior. The protocol is unreleased (`PROTOCOL_VERSION` stays
  1); all in-repo clients and tests update in the same changes, and external
  ACP clients see a corrected error/UI mapping.
- **Strict lockfile loading rejects existing dev workflows.** Manual package
  placement stops working; local development must use `ext` local links with
  developer mode and project trust.
- **Preview redesign may remove a debugging aid.** Moving validation to the
  built generation changes what preview reports; tests must cover candidate
  rejection before swap.
- **Broader compile surface.** Moving MCP, subagent, packages, and config
  into `loom-runtime` increases its link footprint; accepted until a concrete
  host needs slimmer builds.

## Related

- [Plugin ecosystem and secondary development](../../implemented/architecture/2026-12-19-plugin-ecosystem-and-secondary-development.md)
  (partial supersession: runtime convergence, strict lockfile discovery,
  disable semantics, generalized wire)
- [Goal-capable extension host](../../implemented/architecture/2026-12-19-goal-capable-extension-host.md)
  (session-start identity, settled dispatch ownership)
- [Lua extension v2](../../implemented/architecture/2026-12-16-lua-extension-v2.md)
  (decision-table fail-closed drift, preview and reload semantics)
- [Scripting extension layer](../../implemented/architecture/2026-12-16-scripting-extension-layer.md)
  (verification references)
- [Embedding](../../../../docs/embedding.md),
  [architecture](../../../../docs/architecture.md)
