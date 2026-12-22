# Agent Note: Extension host boundary remediation and secondary-host parity

Status: implemented

## Problem

The plugin ecosystem defined by
[Plugin ecosystem and secondary development](2026-12-19-plugin-ecosystem-and-secondary-development.md),
[Goal-capable extension host](2026-12-19-goal-capable-extension-host.md),
[Lua extension v2](2026-12-16-lua-extension-v2.md),
and
[Scripting extension layer](2026-12-16-scripting-extension-layer.md)
had a functioning surface, but a full audit of the extension system and the
secondary-development path found defects and boundary drift in three areas.

Package trust and extension lifecycle failed open or lost state:

- Package discovery read `manifest.toml` from installed directories;
  `Lockfile::verify_installed` had no production caller, and coding-agent
  treated a malformed lockfile as absent. A tampered installed tree could load
  and request new capabilities within host capabilities without consent.
- `loom-coding-agent` kept its own weaker static package validation, registry
  parsing, and manager construction beside the stricter `loom-packages` and
  `loom-runtime` helpers, so the two hosts accepted different packages.
- `remove` and `unlink_local` skipped dependency-graph validation; `rollback`
  dropped `dependencies` and `provenance` and trusted lockfile capabilities
  without re-checking the manifest.
- Queued extension session controls carried no extension identity or generation
  and were applied without revalidation, so a control queued before reload or
  disable could still fork, switch, reload, or shut down.
- Durable job idempotency broke after resume because recovered records moved to
  a new leaf branch.
- UI descriptor writes from a building generation deleted live descriptors of
  the published generation before publication succeeded.
- Lua `preview` executed top-level scripts and `session_start` with all sinks
  cleared and ignored load errors, so sink-dependent scripts failed preview and
  invalid candidate definitions could pass preview and enter the live host.
- The Lua loader ignored manifest `runtime` and parsed every package entry as
  Lua.
- Reload held the host write lock across lifecycle callbacks and published the
  new generation before swapping `current()`, so new `session_start` callbacks
  observed the old set and outgoing bus events were dropped.
- Nested and reentrant Lua callbacks bypassed callback deadlines.
- `loom-ext-rpc` leaked abandoned request ids and pending entries, had no
  cancellation for commands, and let `read_only` disagree with tool
  annotations.

Hosts were intruded on, or the host switch was bypassed:

- `RuntimeHooks::with_extension_host` and `with_extension_provider` kept
  extensions live under `SessionOptions::Disabled`,
  `without_extensions`, and `[extensions] enabled = false`; the disable
  switch only cleared the factory.
- `loom-runtime` stripped per-extension `enabled` before handing config to the
  host, so per-extension disable worked only in `loom-coding-agent`.
- `loom-embed` defaulted the workspace state directory to `.loom`, violating the
  rule that harness crates never default the state directory.
- `loom-tui` depended on `loom-core`, hard-coded coding-agent commands, footer
  fields, thinking levels, and branding strings, and unconditionally required
  `command/list` to open a session.
- `loom-runtime::RuntimeConfig` carried coding-agent git worktree and
  subagent policy types, and the runtime's generic `HostCapabilities` omitted
  `feature:scripting`.
- Runtime turn execution omitted extension session-turn integration (turn
  guard, steerable state, active cancel, steered-message consumption), so
  extension steering, abort, and job cancellation did not work on
  `RuntimeSession`.
- `RuntimeSessionBackend` silently dropped the user-input broker, child-event
  sink, serializer, and approval recorder that the app-server protocol already
  installed, so `ask_user` and remembered approvals failed closed on
  runtime-hosted sessions and ACP `allow_always` could stall a turn.

Secondary hosts did not get the harness capabilities that coding-agent kept:

- `loom-coding-agent` ran a parallel session stack beside `loom-runtime` and
  duplicated runtime helpers (`extension_ui`, `prompt_capture`, packages,
  extension loading, app-server translation, settled dispatch); fixes landed in
  one path only.
- Subagent host integration (derivation, policy narrowing, notification path,
  coordinator tool, child event forwarding), MCP session lifecycle, extension
  bus and cache sink implementations, `tool_search`, and layered TOML config
  loading existed only in `loom-coding-agent`.
- Runtime package discovery could not inject a `PackageValidator` and discarded
  package-provided subagents and diagnostics.
- Protocol and TUI carried app-specific concepts: `CommandKind::Skill`/
  `Template` output was auto-injected as a user prompt, subagent wire fields
  were documented as subagent-only while generic `SessionInfo.metadata` was
  unused, TUI parsed subagent notification text, rich `ui://` resources were
  connection-global and never cleaned, and capability negotiation could not gate
  custom methods or custom permission modes.
- Event cursor semantics were unsound at the boundary: transient tool-update
  sequence markers counted toward replay coverage, events carried no log epoch, a
  client applied `Gap` events anyway, and reconnect skipped the snapshot when
  `replayed` was true.

## Decision

Harness crates own contracts and generic mechanisms; `loom-coding-agent` is one
host configuration of them. Extensions are optional through one switch, the
disable switch wins over injected and preloaded hosts, and secondary hosts reach
every capability a red line or public documentation promises.

### Package trust and extension lifecycle

- Runtime package discovery is lockfile-driven: installed package trees load
  only from a lockfile entry whose installed-tree digest verifies and whose
  manifest identity matches. Malformed lockfiles fail closed for the scope;
  unlocked or tampered directories are skipped with diagnostics. `loom-packages`
  owns the single validation pipeline (`inspect_package_with_validator` plus
  config-schema, resource, subagent, and manifest identity checks); the coding
  agent, runtime, and embed use it with `LuaPackageValidator` when `scripting`
  is enabled and allow a host override. Packages declaring an unknown `runtime`
  are refused before entry parsing.
- `remove` and `unlink_local` validate the dependency graph before saving the
  lockfile. `rollback` restores `dependencies` and `provenance` from generation
  metadata and revalidates dependencies and capability baselines. Lockfile
  validation rejects incomplete installed entries, and previous-generation
  selection is deterministic without relying on `read_dir` order.
- Queued extension session controls carry extension id and generation and are
  dropped unless that extension and generation are current and enabled at apply
  time. Job idempotency keys resolve on a stable branch identity across resume.
  UI descriptor generation writes never delete published-generation descriptors
  before swap, and `clear` is scoped to the acting extension.
- Lua preview runs the load path with inert sinks, never publishes, and never
  dispatches lifecycle events. Manifest `runtime` is checked before entry
  execution. Reload drains outgoing bus events, runs old-generation
  `session_shutdown(reload)` while the old generation is still current, builds
  and validates the new generation under the lock, swaps `current()` before
  releasing the lock, and then dispatches `session_start(reload)` without
  holding it. Nested and reentrant callbacks share the outer callback deadline.
- `loom-ext-rpc` bounds and cleans abandoned request ids, cancels commands via
  `$/cancel`, keeps `read_only` consistent with tool annotations, kills children
  on early spawn failure, and negotiates protocol/API versions and host
  capabilities.

### Runtime convergence and host seams

- `loom-coding-agent` wraps `loom_runtime::RuntimeSession` through `src/host/**`
  instead of running a parallel session stack. Its runtime pieces are
  coding-specific `RuntimeHooks` providers, commands, policies, built-ins, and
  frontends; duplicated session, extension, package, prompt-capture, UI-bridge,
  and MCP lifecycle code is gone.
- `loom-runtime` owns extension host loading (disable wins over injected and
  preloaded hosts; raw per-extension config and `enabled` reach the host intact;
  preloaded hosts get package discovery, resource merge/reload, session switch
  notification, and ephemeral reset), turn/steer/abort/wake/control/settled
  dispatch, extension bus and cache sinks, MCP lifecycle with host-parameterized
  explicit config paths, `tool_search`, and host-parameterized layered TOML
  loading (`load_config_file`/`load_config_layers`/`load_layered_toml`). Host
  seams cover background input, model/config validation, extension load
  policy/preview, rebuild, session switch, shutdown, model/thinking selection,
  base tools provider, provider policy, summarizer budget, user-input slot,
  child-event sink/serializer, and approval recorder. `RuntimeConfig` carries no
  subagent or git-worktree schema.
- `loom-subagent` owns host integration: child-context and permission
  narrowing derivation, notification delivery and child-event forwarding,
  `[subagent]`/`[subagents.<name>]` settings, bounded background children with
  pruning, and host-supplied delegation tool names. Git worktrees remain in
  `loom-coding-agent`.
- `loom-mcp` owns the parameterized config loader (explicit user/project paths
  and trust flag) and fail-closed OAuth token stores; only a missing credential
  file means no token, while unreadable or corrupt files return an error.
  `loom-embed` requires an explicit state directory name, drives settled
  dispatch and control draining for direct sessions, and installs
  `LuaPackageValidator` by default under `scripting`.
- `loom-secondary-host` exercises real `RuntimeSession` paths (turn,
  steering, abort, settled continuation, fake extension host, goal tool
  execution) without `loom-coding-agent` or `loom-script`. The
  `tools/check_boundaries.py` gate enforces forbidden dependency edges and
  coding-agent state-dir/string scans in CI and `tools/check_changes.py`.

### Protocol, TUI, and genericity

- Command descriptors carry `source`, `argument_hint`, `output_action`
  (`display` or `submit_to_model`), an optional generic `action` with generic UI
  action kinds, `hidden`, and `overrides_local`; clients branch on
  `output_action` instead of `CommandKind`.
- Durable `seq` counts persisted journal events only; transient `tool_update`
  events stream with the current durable seq without advancing it. Every event
  carries `log_epoch`; `SessionCursor` advances over durable events and requires
  an authoritative snapshot on a gap or epoch change, including when a
  subscribe response reports `replayed: true`.
- `BackendCapabilities` carries host capability flags, custom permission mode
  names, approval-recorder advertisement, and method gates for custom methods;
  `session/create` and `session/load` accept optional `cwd`.
  `SessionListEntry.relationship` carries generic parent/child relationships
  populated by host decorators, and `SessionInfo.metadata` flows through
  snapshots and `state_changed`. Extension `ui://` resources are session-scoped
  declaration metadata cleared on session close and reload, with no cross-session
  leakage, message channel, or rendering.
- `loom-tui` depends only on `loom-protocol` and `loom-app-client`, opens
  sessions from the subscribe snapshot without requiring `command/list`, and
  drives domain commands, footer/status slots, thinking options, and transcript
  items from server descriptors, `SessionInfo.metadata`,
  `ToolRendererRegistry`, and `TranscriptItemRendererRegistry`. Built-in coding
  commands, thinking levels, footer fields, branding, and subagent notification
  parsing live in the coding host (`SubagentNotificationRenderer`).
- `loom-acp` passes typed `cwd`, subscribes with cursors and recovers through
  snapshots, maps errors and extension UI to ACP updates, and advertises
  `allow_always` only with an approval recorder. OpenAI Chat exposes
  configurable `request_flavor` (`auto`, `openai`, `openai-compatible`,
  `deepseek`). `ToolAnnotations.path_arg` drives permission path rules with a
  `path` fallback, including Lua metadata and hook serialization.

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

## Consequences

- `loom-coding-agent` is a host configuration over `RuntimeSession`; generic
  fixes land once and reach secondary hosts through public runtime, extension,
  subagent, MCP, and config seams. The runtime's compile surface is broader
  because MCP, packages, and config live there; this is accepted until a
  concrete host needs slimmer builds.
- Strict lockfile discovery rejects manual package placement; local development
  uses `ext` local links with developer mode and project trust. Preview
  validation reports candidate definition failures before live swap instead of
  executing `session_start` against cleared sinks.
- Generalizing the wire (command descriptors, session relationship,
  capability gates, log epochs, durable-only `seq`) changed protocol behavior
  in place while `PROTOCOL_VERSION` stays `1`; in-repo clients and ACP update
  together, and clients feature-detect methods and capabilities from
  `initialize`.
- One enable/disable switch remains authoritative: disabled sessions construct
  and call no injected or preloaded host or provider. `tools/check_boundaries.py`
  keeps the dependency edges and coding-agent string/state-dir assumptions from
  returning silently.
- Event-source consistency moved into the runtime and app-server; clients that
  track cursors must adopt the snapshot on gaps or epoch changes even when
  `replayed` is true. `ui://` resources remain declaration metadata only, so
  rich UI has no message channel until a rendering host exists.

## Verification

- `crates/loom-secondary-host/tests/{runtime_session,extension_host,goal_extension,boundaries}.rs`
  cover real `RuntimeSession` turns, steering, abort, settled continuation,
  fake extension hosts, goal tool execution, and manifest boundaries without
  coding-agent or Lua.
- `crates/loom-embed/tests/{embedding,settled,extension_host,app_server,boundaries}.rs`
  cover explicit state dirs, settled/control draining, extension host choices,
  and dependency boundaries.
- `crates/loom-runtime/tests/` covers host seams, extension host/session
  integration, MCP config/manager/session/OAuth, package layers, `tool_search`,
  and runtime app-server paths; `crates/loom-subagent/tests/{host_integration,notifications,settings,background_bounds}.rs`
  cover host derivation, notifications, settings, and bounded children.
- `crates/loom-packages/tests/{lockfile,digest_integrity,validation,dependencies,rollback,linked_dev}.rs`
  and `crates/loom-script/tests/{preview_and_reload,nested_deadline,runtime_host}.rs`
  cover lockfile-driven discovery, package mutation validation, side-effect-free
  preview, reload ordering, manifest runtime enforcement, and nested deadlines.
- `crates/loom-protocol/tests/`, `crates/loom-app-server/tests/`, and
  `crates/loom-app-client/tests/` cover command descriptors, capability gates,
  relationship, metadata, durable/transient cursors, epoch/gap snapshot
  adoption, session capabilities, and session-scoped UI resources;
  `crates/loom-tui/tests/` covers descriptor-driven commands, footer/status
  slots, thinking options, transcript item renderers, and reconnect snapshot
  adoption.
- `crates/loom-acp/tests/` and `crates/loom-ext-rpc` tests cover typed `cwd`,
  cursor recovery, error/UI mapping, approval-gated `allow_always`, bounded
  abandoned ids, command cancellation, and capability/version negotiation;
  `python tools/check_boundaries.py` runs in `tools/check_changes.py` and CI.

## Related

- [Microkernel extension architecture redesign](2026-12-21-microkernel-extension-architecture-redesign.md)
  (supersedes the `ExtensionRuntimeHost`/`ExtensionHostFactory` ABI, legacy
  `loom-ext` runtime orchestration, and non-feature-gated `loom-runtime` trade-off;
  `loom-coding-agent` convergence onto `RuntimeSession`, `loom-subagent` and
  `loom-mcp` ownership, `loom-tui` descriptor-driven UI, durable `seq`/`log_epoch`/
  `SessionCursor`, `CommandDescriptor.output_action`, `SessionListEntry.relationship`,
  `SessionInfo.metadata`, `loom-acp`, `request_flavor`, and `path_arg` remain active)
- [Plugin ecosystem and secondary development](2026-12-19-plugin-ecosystem-and-secondary-development.md)
  (partial supersession: runtime convergence, strict lockfile discovery,
  disable semantics, generalized wire)
- [Goal-capable extension host](2026-12-19-goal-capable-extension-host.md)
  (session-start identity, settled dispatch ownership)
- [Lua extension v2](2026-12-16-lua-extension-v2.md)
  (decision-table fail-closed drift, preview and reload semantics)
- [Scripting extension layer](2026-12-16-scripting-extension-layer.md)
  (verification references)
- [Embedding](../../../../docs/embedding.md),
  [architecture](../../../../docs/architecture.md)
