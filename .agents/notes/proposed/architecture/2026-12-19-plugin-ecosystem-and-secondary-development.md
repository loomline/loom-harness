# Agent Note: Plugin ecosystem and secondary development

Status: proposed

## Problem

The goal plugin proposal
([Goal-capable extension host](../../implemented/architecture/2026-12-19-goal-capable-extension-host.md)) fixes
the first slice of generic host primitives: settled idle, host-mediated input
admission, durable extension state, provenance context, tool metadata, async
model jobs, config, and protocol state events. A flexible plugin ecosystem
comparable to pi and Codex, while keeping `loom-harness` a harness rather than
an application, exposes a much wider gap.

Local reference implementations (`../third-party/pi`, `../third-party/codex`,
`../third-party/ZCode`) and current public documentation show the concrete
differences:

- pi splits a small `pi-agent-core` loop, an embeddable `pi-coding-agent`
  runtime with a large in-process TypeScript extension API, a separate TUI
  package, provider packages, package installation with resource discovery,
  and SDK/RPC/JSON embedding surfaces. Its extension API covers status/widget/
  footer/header/custom UI, tool exposure tiers and namespaces, nested tool
  execution, event bus, session operations, resource discovery, and model
  registry access. Codex puts goal and other features on
  `codex-rs/ext/extension-api` with contributor traits, per-thread
  `ExtensionData`, an event sink, and host-owned tool-policy ceilings. ZCode
  separates a grant-checked extension process and rich sandboxed UI from its
  CLI runtime.
- loom's current runtime extension API is a narrow registration surface:
  no session mutation hooks or guarded session operations, no inter-extension
  event bus, no general async jobs, no tool exposure tiers/namespaces/loadout
  or nested tool calls, no message/entry/tool renderers or themes, no
  resource-discovery hook, no model catalog/virtual-model controls, no
  package dependency declaration or config schema, and no documented embedding
  builder for alternate applications. The extension API can register tools,
  commands, providers, hooks, middleware, skills, templates, subagents, UI
  documents, and append entries, but nothing else.
- `loom-coding-agent` exports a small library surface and its frontend modules
  are thin app layers, but there is no documented facade for constructing a
  session or server with injected provider, resource loader, stores, UI
  broker, event sink, auth/token store, clock, and directory layout. Library
  crates contain coding-agent-shaped defaults that alternate applications
  must work around.
- Capability tokens are sometimes read as a security boundary. Every
  in-process extension system reviewed (pi, opencode, Claude Code mods,
  Codex Rust contributors) runs trusted code with host privileges; out-of-process
  protocols such as MCP and ACP provide process/ABI boundaries, not security
  sandboxes unless the process itself is constrained. Capability tokens on
  trusted Lua are authorization, consent, and attribution only.

These gaps block both third-party plugin authors and projects that want to
embed loom as a library or build alternate frontends without forking
`loom-coding-agent`.

## Proposal

This proposal extends the host primitives defined by
[Goal-capable extension host](../../implemented/architecture/2026-12-19-goal-capable-extension-host.md) into a
complete plugin ecosystem and secondary-development contract. It does not
change the harness boundary: `loom-core` stays pure contracts and the minimal
loop; `loom-ext` owns generic extension contracts; `loom-protocol` stays
wire-only; `loom-app-server` does not depend on `loom-coding-agent`;
`loom-tui` remains an app-server client; and `loom-coding-agent` remains the
reference application.

### Extension runtime and trust boundary

- Lua remains the only in-process extension runtime. Native Rust contributor
  traits stay compile-time first-party integrations, not a third-party dynamic
  ABI. QuickJS/TypeScript/WASM are not added as in-process plugin runtimes.
- Add an optional out-of-process extension host speaking JSON-RPC over stdio,
  managed by the host, reusing the same manifest, capability, tool-schema,
  cancellation, and event semantics as in-process extensions. It covers
  non-Lua and fault-isolated plugins; a same-user subprocess provides language
  and crash isolation, not a security sandbox. Real isolation uses a
  container/VM outside this contract.
- Capability tokens remain authorization, consent, and attribution boundaries,
  not confinement. Documentation for installers, package authors, and
  embedders states this explicitly.

### Extension lifecycle and context parity

- Add `session_before_switch`, `session_before_fork`, `session_before_tree`
  (or equivalent) lifecycle hooks with cancellation/result contracts so
  extensions can persist or reject session mutations. Session mutation hooks
  are serialized by the host, return veto/result values, and never execute a
  second host-locking mutation inside an active callback. Add turn boundary
  drafts where extensions need custom messages/context entries beyond
  `ExtensionInput`.
- Expose guarded session operations to extension commands/contexts:
  `is_idle()`, `wait_for_idle()`, `abort()`, `compact()`, `fork()`,
  `switch_session()`, `navigate_tree()`, `reload()`, and `shutdown()`, each
  capability-gated and idle/trust checked.
- Add a namespaced inter-extension event bus and deterministic extension
  ordering/dependency metadata so packages can cooperate without global
  mutable state. The bus is ordered, best-effort, and explicitly non-durable;
  durable coordination uses session entries, host jobs, or request/response
  capabilities. Events and callback contexts reuse the `ExecutionScope`
  defined in the goal proposal; host-built scoped adapters keep child agents
  attributable.
- Classify extension data into three lifetimes: durable branch state
  (session-log entries read branch-aware and copied/transformed by fork
  rules), ephemeral session state (generation-bound, invalidated on
  reload/switch/dispose), and package cache (persistent key/value or blob
  space that is never authoritative for conversation behavior).
- Generalize the async host job pattern used by `loom.model.complete` into
  host-owned `loom.jobs` (`submit`/`status`/`cancel` + completion event).
  Every job carries `job_id`, extension id, generation, session id, branch
  identity, and idempotency key. Cancellation is cooperative but mandatory to
  observe on reload, disable, and fork; durable jobs write checkpoint/terminal
  records to the session log so resume can mark abandoned work cancelled or
  retry safely. A fork never silently inherits running jobs. Timers/schedulers
  remain a separate capability, not a default extension privilege.

### Tool ecosystem

- The harness owns declarative tool exposure and active-tool loadout
  controls: `exposure = "direct" | "deferred" | "hidden" | "model_only"`,
  tool `namespace` grouping, `default_active`, loadout hooks, and a
  host-owned `tool_search`/activation mechanism that does not depend on
  provider-specific deferred-tool support. Host policy remains a ceiling that
  can only narrow.
- Support nested tool invocation (`ctx.execute_tool(name, args, { parent })`)
  with bounded depth/cancellation, unique call ids, origin attribution, and
  bounded nested-call records, so extensions can build composite workflows
  without duplicating built-in tools. Codemode itself (for example QuickJS or
  a sidecar sandbox) is an optional extension package, not a core runtime;
  core does not embed a second scripting engine.
- Extend `before_tool_call`/`after_tool_call` with typed per-tool payloads and
  result rewrite/block semantics that preserve argument re-validation; keep
  execution modes, timeouts, read-only flags, annotations, and progress
  updates declarative.
- Add a tool origin/precedence model (`builtin:*`, package, extension, MCP)
  so replaceable built-ins and rebinding in child worktrees never silently
  drop an extension override. `ToolOrigin` is host-stamped in the
  toolkit/registration layer; `ToolScope` stays on the core `Tool` trait and
  is not model-visible. Expose structured output separately from model-facing
  text.

### UI and rendering

- Extend the bounded `UiDocument`/broker model into a generic protocol-level
  presentation layer: status/widget/header/footer/toast descriptors and
  structured message/entry/tool render descriptors keyed by extension and
  custom type. Every descriptor has a plain-text fallback, bounds validation,
  and client capability negotiation for supported slots; frontends decide how
  to render them. Extensions do not register in-process UI components or TUI
  renderers.
- For rich panels beyond descriptors, provide an optional capability-gated
  MCP-Apps-style sandboxed document surface: `ui://` resources, declared
  CSP/permissions, `postMessage` JSON-RPC, host/extension capability
  negotiation, and text/structuredContent fallback. The protocol carries
  constrained resource references and declarations; the harness does not
  embed an HTML renderer, and unsupported clients fall back to declarative UI
  and text results. Arbitrary unsandboxed client-side JS stays out of the
  contract.
- Add package-contributed themes and resource discovery hooks with the same
  trust and precedence rules as skills and prompts.

### Model and provider extensibility

- Complete the provider hook surface: model/thinking selection events,
  provider request/header hooks, model catalog overrides and virtual models,
  and model registry introspection with capability/pricing metadata.
- Inject auth/token-store implementations into `loom-providers`/MCP instead of
  hardcoding credential flows, so downstream applications can supply their own
  OAuth/API-key backends.
- Reuse the host-owned auxiliary model job for verifiers, summaries, titles,
  and other controlled background completions; extensions must not bypass
  session model selection, accounting, cancellation, or size limits.

### Session, resources, and context

- Add branch-aware session metadata operations (labels, names, bookmarks) and
  a generic extension message/context entry kind where a plugin needs
  model-visible or user-visible custom content beyond `ExtensionInput` and
  `ExtensionState`, with explicit provenance, visibility, and render hooks.
- Add a resource-discovery hook and package resource filters (`!`, `+`/`-`
  scopes) so extensions/packages can contribute skills, prompts, themes, and
  subagent definitions dynamically while preserving trust gates.
- Make session-store, blob-store, and compaction-summarizer implementations
  injectable at the host boundary for alternate backends and tests.

### Packaging, distribution, and trust

- Extend the manifest with config schema, themes, agent/subagent definitions,
  resource filters, package metadata/changelog, host/API compatibility
  constraints, and declarative package-to-package dependencies. The host
  resolves those dependencies into the deterministic, content-addressed
  lockfile; host APIs are injected by loom and are never package
  dependencies. There is no npm-style runtime/transitive resolution and no
  install-time script execution: discovery and validation parse manifest,
  schema, and Lua stubs without executing code.
- Use a static, mirrorable registry index and content-addressed atomic
  installs. Lock packages and package dependencies by content digest; never
  resolve floating tags during activation. Exact capability-diff consent is
  required when an install or update adds capabilities. Keep previous
  generations for rollback.
- Signatures and attestations establish publisher/provenance only, not
  safety; do not present them as security review. Support detached signatures
  or Sigstore-style attestations without weakening capability consent.
- Add explicit local linked development packages under a visible
  developer-mode trust state with generation-based reload, plus a `loom ext`
  authoring workflow (create/test/inspect/install/update/remove). Built-in
  packages such as `loom-goal` use the same manifest contract even when
  trusted by default.
- Decide the built-in replacement policy explicitly (which `builtin:*`
  resources are replaceable/disableable) and expose it uniformly across tools,
  commands, providers, hooks, middleware, skills, templates, and subagents.
- Document that in-process extensions are trusted code; the optional
  out-of-process JSON-RPC extension host provides language and fault isolation
  for other languages rather than claiming a capability-token sandbox.

### Secondary-development SDK and embedding

Secondary development has two independent stable contracts:

- **Rust embedding facade**: a documented builder/facade over the harness
  crates that constructs sessions and app servers with injectable provider and
  model registry, resource loader, session store, blob store, UI broker, event
  sink, auth/token store, clock, workspace, and config directories. Library
  crates must not hardcode `~/.loom` or coding-agent paths; the facade only
  re-exports composition helpers and never becomes the sole owner of the
  contracts or hides crate boundaries and the pure-core dependency direction.
- **App-server wire protocol**: `loom-protocol` plus an independent
  `loom-app-server` and typed `loom-app-client` remain the language-independent
  embedding contract for non-Rust clients and alternate frontends. Publish
  schemas, capability negotiation, snapshot/replay semantics, and conformance
  tests. ACP is a separate adapter boundary, not the internal protocol.

Supporting surfaces:

- Expose structured programmatic modes: headless/RPC/app-server entry points
  and typed event streams; keep `loom-coding-agent` as the reference
  application whose runtime crates can be embedded without its frontend
  modules.
- Ship extension authoring scaffolding, Lua API stubs/docs, example packages
  (beyond goal), mock UI broker/session store/scripted provider fixtures in
  `loom-testing`, and a conformance suite for host/extension contracts.

### Ecosystem decision summary

The settled ecosystem contract is therefore:

1. Lua is the only in-process extension runtime; Rust contributors are
   first-party compile-time integrations; optional out-of-process JSON-RPC
   extensions handle other languages and fault isolation; capability tokens
   are not sandboxes.
2. UI uses bounded protocol-level descriptors with text fallbacks and client
   capability negotiation, plus an optional MCP-Apps-style sandboxed rich
   document surface; no in-process UI component plugins.
3. The harness owns tool exposure, namespaces, loadout, `tool_search`, and
   nested `execute_tool`; codemode is an optional package using the same tool
   policy.
4. Packages use declarative dependencies in a content-addressed deterministic
   lockfile, host-injected APIs, no install scripts or npm-style runtime
   resolution, exact capability-diff consent, provenance-only signatures,
   rollback generations, and developer-mode local links.
5. Secondary development is split into a Rust embedding facade and the
   app-server wire protocol; ACP is a separate adapter.
6. Extension data has durable branch, ephemeral session, and package-cache
   lifetimes; host jobs are generation/session/branch-bound and cancellable;
   the event bus is best-effort and non-durable; session mutation hooks are
   host-serialized and vetoable.

### Implementation order

The goal proposal's shared contracts and end-to-end goal path land first.
This proposal then proceeds in dependency order, keeping the workspace
compiling and tested at each step:

1. Extension lifecycle hooks, guarded session operations, `ExecutionScope`
   adapters, lifetime classes, host jobs, event bus.
2. Tool exposure/namespaces/loadout, host-owned `tool_search`, nested
   `execute_tool`, `ToolScope`/`ToolOrigin` integration.
3. Protocol-level UI descriptors, capability negotiation, text fallback,
   optional MCP-Apps-style resource surface, themes.
4. Model/provider hooks, catalog/virtual-model controls, auth/token-store
   injection; session metadata, custom extension entries, resource discovery
   and injectable backends.
5. Manifest extensions, declarative package dependencies, content-addressed
   lockfile, local linked developer mode, `loom ext` authoring workflow,
   built-in replacement policy.
6. Rust embedding facade, app-server protocol schemas/conformance, authoring
   scaffolding, Lua stubs, fixtures, conformance suite.
7. Optional out-of-process JSON-RPC extension host and the separate ACP
   adapter.

No temporary feature flags or parallel compatibility paths are introduced.

## Alternatives considered

**Add a TypeScript/JavaScript in-process extension runtime, or a WASM plugin
runtime.** Rejected. pi extensions and Claude Code mods are trusted
in-process code with full host privileges, so a second in-process runtime
would add toolchain, async-bridging, and binary-size costs without a real
isolation boundary. Cross-language and fault-isolation needs are served by
the optional out-of-process JSON-RPC host; WASM remains a separate future
experiment, not a prerequisite for the ecosystem.

**Make the out-of-process JSON-RPC host the primary plugin runtime.** Rejected.
It would make every local plugin pay process/ABI/serialization overhead and
lose the direct, fast Lua authoring path already shipped. The in-process Lua
contract stays primary; the sidecar is optional and shares capability,
manifest, tool, and cancellation semantics.

**Let extensions register arbitrary in-process TUI components or renderers.**
Rejected for the harness contract. pi's custom components degrade to no-ops
in RPC mode, and in-process renderers couple plugins to one frontend, making
remote/web/headless clients second class. Protocol-level bounded descriptors
with text fallbacks and client-side renderers keep the TUI an app-server
client.

**Make MCP-Apps-style rich documents mandatory, or allow arbitrary unsandboxed
client-side JavaScript.** Rejected. Mandatory HTML breaks text/headless
clients; arbitrary unsandboxed JS would widen the trust boundary. The
MCP-Apps-style surface is optional, capability-negotiated, sandboxed where
supported, and carries a text/structured fallback.

**Add pi-style npm/git dependency resolution and arbitrary package install
scripts.** Rejected as the baseline package model. Content-addressed
lockfiles, declarative package dependencies, host-injected APIs, static
mirrorable registry indexes, and exact capability-diff consent avoid floating
versions, host-library duplication, and install-time code execution. Signatures
prove provenance, not safety.

**Adopt ACP as the internal app-server protocol.** Rejected. ACP is a useful
editor-to-agent interoperability boundary, but making it the internal protocol
would constrain tool/session/extension semantics to its vocabulary and couple
harness evolution to an external standard. Keep `loom-protocol` as the
internal wire contract and provide ACP as a separate adapter.

**Treat capability tokens as a sandbox or claim in-process isolation.**
Rejected. Every compared in-process extension system runs trusted code with
host privileges. Capability tokens provide consent, authorization, and
attribution; true isolation requires an out-of-process boundary with OS/container
constraints, not token checks inside the same process.

**Make the embedding facade own the contracts.** Rejected. A facade crate is a
re-export/composition convenience; ownership stays with the focused crates
(`loom-core`, `loom-ext`, `loom-protocol`, `loom-session`, etc.) so the
dependency graph stays acyclic and alternate applications can depend on only
the layers they need.

## Acceptance criteria

The plugin ecosystem and secondary-development contract is complete when:

- The Rust embedding facade constructs a session/app server with injected
  provider/model registry, resource loader, session store, blob store, UI
  broker, event sink, auth/token store, clock, workspace, and config dirs;
  library crates have no hardcoded `~/.loom` or coding-agent paths; an example
  alternate application is built using harness crates without
  `loom-coding-agent` frontend modules.
- The out-of-process JSON-RPC extension host runs a sample non-Lua extension
  with the same manifest, capability, tool-schema, cancellation, and event
  semantics; process lifecycle and crash cleanup are tested; documentation is
  explicit that same-user subprocesses are not security sandboxes.
- UI descriptors for status/widget/header/footer/toast and message/entry/tool
  renderers validate bounds, negotiate client capabilities, and degrade to
  plain text; the optional MCP-Apps-style resource surface enforces declared
  CSP/permissions and falls back correctly on clients without rich UI.
- Tool exposure tiers, namespaces, default active tools, loadout computation,
  host-owned `tool_search`, and nested `execute_tool` pass tests including
  depth/cancellation limits, policy ceiling narrowing, and `ToolScope`/
  `ToolOrigin` precedence and worktree rebinding; codemode example package
  uses the same tool policy and does not embed a script engine in core.
- Package manifests parse and validate declaratively without executing code;
  content-addressed installs, declarative dependency resolution in the
  lockfile, no install scripts, exact capability-diff consent, rollback
  generations, local linked developer-mode packages, and provenance-only
  signature handling pass tests.
- Extension jobs carry generation/session/branch identity, observe cancellation
  on reload/disable/fork, and mark abandoned durable records cancelled on
  resume; forks do not inherit running jobs; the event bus is non-durable;
  session mutation hooks are serialized and vetoable.
- The extension conformance suite covers reload/stale generations, child
  attribution, protocol capability negotiation, and mock UI broker/session
  store/scripted provider fixtures in `loom-testing`.
- Every behavior fix ships a regression test that fails without it; changes
  pass `python tools/check_changes.py` (or the matching CI gates), rustfmt,
  clippy with `-D warnings`, workspace tests, the 1000-line Rust file-size
  ratchet, and `python tools/verify_agent_notes.py`.

## Risks

- **Scope and surface stability.** Matching pi's breadth at once risks
  destabilizing the harness and producing a large contract that is expensive
  to maintain. The ecosystem contract should be settled by category and test
  boundary before implementation; additions remain capability-gated and
  generic.
- **Process-boundary misconceptions.** An out-of-process extension host
  improves language independence and crash containment but does not sandbox
  same-user processes. Users or package authors who read it as security would
  make unsafe assumptions. Documentation and install consent must be explicit.
- **UI protocol complexity and fallback drift.** Declarative descriptors and
  an optional MCP-Apps-style rich surface add protocol versions, client
  capability negotiation, and fallback paths. Frontends may render descriptors
  differently; text fallback and conformance fixtures must remain the
  reference behavior.
- **Package supply chain and dependency resolution.** Content-addressed
  lockfiles and host-injected APIs remove install-time code execution and
  host-library duplication, but still require safe resolution, mirror/registry
  availability, key/provenance management, and clear rollback behavior.
  Signatures must not be oversold as safety review.
- **Embedding compatibility drift.** A Rust facade and an app-server protocol
  are independent compatibility promises; either can drift from the focused
  crates if not covered by examples and conformance tests. Keep the facade
  thin and versioned, and keep protocol changes replay/snapshot compatible.
- **Job, event-bus, and lifetime misuse.** Extensions may treat the
  best-effort event bus as durable state, leak work across reload/disable/fork,
  or hold host locks during long callbacks. Host-owned job records,
  generation checks, and explicit cancellation tests are required.
- **Runtime breadth concerns.** Keeping Lua as the only in-process runtime may
  limit adoption by authors who expect TypeScript; the out-of-process JSON-RPC
  host is the escape hatch. Adding another runtime later would still require a
  separate design decision because it changes the trust and ABI contract.
- **Ecosystem breadth vs harness minimalism.** Tool exposure/loadout/
  `tool_search`, nested calls, rich UI, and provider extensions can bloat
  context and core responsibilities if not bounded. Keep host policy ceilings,
  bounded descriptors, and optional packages rather than expanding
  `loom-core`.
