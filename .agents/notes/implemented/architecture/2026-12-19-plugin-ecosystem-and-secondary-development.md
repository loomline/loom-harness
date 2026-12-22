# Agent Note: Plugin ecosystem and secondary development

Status: implemented

## Problem

The goal plugin proposal
([Goal-capable extension host](2026-12-19-goal-capable-extension-host.md)) fixes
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
- loom's earlier runtime extension API was a narrow registration surface:
  no session mutation hooks or guarded session operations, no inter-extension
  event bus, no general async jobs, no tool exposure tiers/namespaces/loadout
  or nested tool calls, no message/entry/tool renderers or themes, no
  resource-discovery hook, no model catalog/virtual-model controls, no
  package dependency declaration or config schema, and no documented embedding
  builder for alternate applications. The extension API could register tools,
  commands, providers, hooks, middleware, skills, templates, subagents, UI
  documents, and append entries, but nothing else.
- `loom-coding-agent` exports a small library surface and its frontend modules
  are thin app layers, but there was no documented facade for constructing a
  session or server with injected provider, resource loader, stores, UI
  broker, event sink, auth/token store, clock, and directory layout. Library
  crates contained coding-agent-shaped defaults that alternate applications
  had to work around.
- Capability tokens are sometimes read as a security boundary. Every
  in-process extension system reviewed (pi, opencode, Claude Code mods,
  Codex Rust contributors) runs trusted code with host privileges; out-of-process
  protocols such as MCP and ACP provide process/ABI boundaries, not security
  sandboxes unless the process itself is constrained. Capability tokens on
  trusted Lua are authorization, consent, and attribution only.

These gaps blocked both third-party plugin authors and projects that want to
embed loom as a library or build alternate frontends without forking
`loom-coding-agent`.

## Decision

The host primitives defined by
[Goal-capable extension host](2026-12-19-goal-capable-extension-host.md) now
extend into a complete plugin ecosystem and secondary-development contract. The
harness boundary is unchanged: `loom-core` stays pure contracts and the minimal
loop; `loom-ext` owns generic extension contracts; `loom-protocol` stays
wire-only; `loom-app-server` does not depend on `loom-coding-agent`; `loom-tui`
remains an app-server client depending only on `loom-protocol`/`loom-app-client`;
and `loom-coding-agent` remains the reference application. No temporary feature
flags or parallel compatibility paths are introduced.

### Extension runtime and trust boundary

- Lua is the only in-process extension runtime. Native Rust contributor traits
  stay compile-time first-party integrations, not a third-party dynamic ABI.
  QuickJS/TypeScript/WASM are not in-process plugin runtimes.
- The optional out-of-process extension host lives in `loom-ext-rpc`: newline-
  delimited JSON-RPC 2.0 over a managed child process that consumes the same
  manifest, API-version, and capability requirements but exposes a
  capability-negotiated subset of the in-process surface, not semantic parity.
  It negotiates protocol/API versions and host capabilities, proxies tools and
  commands through `loom_ext::ExtensionApi`, forwards progress updates, sends
  `$/cancel` for tools and commands, enforces timeouts, bounds and cleans
  abandoned request ids, keeps `read_only` consistent with tool annotations,
  kills children on early spawn failure, fails pending calls on child exit, and
  reaps/shuts down the child idempotently. Event handlers are one-way
  notifications only; hook descriptors are reserved and rejected. Same-user
  subprocesses provide language and fault isolation, not a security sandbox.
- Capability tokens are authorization, consent, and attribution boundaries, not
  confinement. In-process Lua extensions are trusted code that runs with user
  privileges; capability tokens are not a sandbox or OS-level confinement.
  `docs/lua-api.md`, `docs/embedding.md`, the root `README.md`, and
  `loom-packages` module documentation state this explicitly.

### Extension lifecycle and context parity

- `loom-ext::lifecycle` defines `SessionMutation` and vetoable
  `SessionMutationHandler`s; Lua registers `session_before_switch`,
  `session_before_fork`, and `session_before_tree` hooks. `loom-runtime`
  serializes these hooks around session switch, fork, and tree navigation,
  failing closed on veto, error, or malformed decisions; hosts supply the
  session identity through `SessionSwitchHook`.
- Guarded session operations (`is_idle`, `wait_for_idle`, `abort`, `compact`,
  `fork`, `switch_session`, `navigate_tree`, `reload`, `shutdown`) are exposed
  through `loom_ext::SessionControlSink` and Lua context methods, capability-
  gated by `session:control`. `loom-runtime` queues controls and applies them
  at safe points after rechecking extension id and generation; `compact`
  accepts custom instructions; session switching resets session-scoped runtime
  state and emits a `switch` session-start lifecycle.
- `loom-ext::bus` implements an ordered, best-effort, non-durable namespaced
  event bus with `event:subscribe`/`event:publish` capabilities. `loom-runtime`
  owns the `ExtensionBusSink` worker so Lua publishing cannot deadlock its
  actor and outgoing events drain before generation advance; bus callbacks
  receive the shared `ExecutionScope`.
- Extension data has three lifetimes: durable branch state in the session log
  (`ExtensionInput`, `ExtensionState`, `ExtensionContent`, `SessionMetadata`
  and custom entries), generation-scoped ephemeral state (`loom.ephemeral`,
  cleared on reload and session identity change), and a persistent package
  cache (`loom.cache` under `<state_dir>/cache/extensions/<extension>/<key>.json`;
  coding-agent state dir `.loom`). `loom-runtime` provides the bus and
  layout-backed cache sinks.
- Host-owned jobs implement `JobInfo` (`job_id`, extension id, generation,
  bound session id, branch, purpose, idempotency key, status, result, error),
  `loom.jobs.submit/status/list/cancel`, per-branch idempotency, and a bounded
  terminal history. Jobs write start/terminal records under custom namespace
  `loom:jobs`; canonical cancel appends a terminal record synchronously before
  the completion event; reload, disable, fork, turn changes, reset, and drop
  cancel jobs; resume and branch changes fold active-path records and mark
  inherited `started` jobs cancelled (`reason = "resumed"`). Timers remain a
  separate capability.
- Extension manifests gain `depends_on` and `order`; `loom_ext` provides
  deterministic topological ordering and loom-script fails closed on missing
  dependencies, ambiguous names, or cycles while preserving existing discovery
  precedence when no metadata is present.

### Tool ecosystem

- `loom-core` defines `ToolExposure` (`direct`, `deferred`, `hidden`,
  `model_only`), `ToolAnnotations`, `Tool::namespace`, `Tool::default_active`,
  and `ToolSpec` metadata without leaking host policy into `ToolDefinition`.
  `ToolLoadout` computes host ceilings and active/user-visible tool sets,
  supports `enable`/`disable`/`allow_only`/`deny_namespace`/
  `activate_namespace`, and runs `Hook::tool_loadout` fail-closed per turn;
  host policy ceilings only narrow. `Toolkit` searches groups, namespaces, and
  tools, activates deferred tools (`activate_tool`), and keeps derived
  toolkits' activation state shared.
- `ToolOrigin` is host-stamped across builtins, extensions, packages, and MCP
  servers; toolkit assembly and child/worktree rebuilding preserve overrides.
  `ToolScope` stays host-side on the `Tool` trait.
- Lua tool registration supports `exposure`, `namespace`, `default_active`,
  `annotations`, and the existing execution/timeout/read-only/scope metadata.
  `loom-runtime` owns `tool_search` and injects it whenever groups or deferred
  tools exist; the coding agent re-exports it.
- `ToolCallPayload` and typed `before_tool_call_typed`/`after_tool_call_typed`/
  `after_tool_call_action` hooks carry the effective spec, origin, namespace,
  exposure, and annotations; rewrites re-resolve and re-validate arguments;
  after hooks can continue, replace a result, or block with an error. Lua hook
  events include the metadata and support `block`/`replace`/`structured_output`.
- `ToolResult.structured_output` is serialized separately from model-facing
  text and preserved through output-budget truncation; Lua tool results and MCP
  adapters expose structured content; app-server protocol events carry it.
- Nested invocation uses `loom_core::nested_tool::NestedToolTracker` and
  `ExtensionContext::execute_tool` / Lua `ctx.execute_tool(name, args, options)`
  with a bounded depth (4), bounded call records (64), unique call ids,
  origin attribution, cancellation propagation, and `tool:execute` capability.
  The Lua bridge uses a reentrant actor command channel and helper runtime so
  nested tools, including Lua hooks/tools on the same actor, execute without
  deadlock. `Agent::execute_nested_tool` runs the full validation, hook,
  permission, middleware, timeout, panic-isolation, and after-hook pipeline.
  `extensions/examples/loom-codemode` demonstrates composite workflows through
  the same host tool policy without a second scripting engine.

### UI and rendering

- `loom-protocol::ui_descriptors` and `loom-ext::ui_descriptors` define bounded
  status/widget/header/footer/toast descriptors and message/entry/tool render
  descriptors keyed by extension and custom type, each with required plain-text
  fallback plus validation limits for sizes, counts, identifiers, levels, and
  progress. Client capability negotiation accepts legacy
  `extension_ui: true` or `{ slots, rich_ui, ui_resources }`; the server
  advertises supported descriptor slots and filters descriptors/resources to
  what the client negotiated. Snapshots hydrate descriptor state and
  `SessionEvent::UiDescriptors` carries replayable replacement updates.
- `ExtensionContext` and `LoomExtensionHost` expose a capability-gated
  `UiDescriptorSink`; Lua `loom.ui.descriptor`, `remove_descriptor`,
  `render_descriptor`, `remove_render_descriptor`, and `clear_descriptors`
  write descriptors. `loom-runtime`'s extension session runtime stores sorted
  generation-aware descriptor state, clears it on reload/session change and
  stale generations, drops ephemeral descriptors at the next turn start, limits
  counts, and feeds backend snapshot/event updates; the coding agent adds host
  footer descriptors for coding fields.
- The TUI hydrates descriptors, renders supported slots with level styling,
  sanitization, progress, and plain-text fallbacks, and applies render
  descriptors to extension transcript content without executing structured
  payloads. Footer/status host fields and generic metadata come from
  `UiDescriptors` and `SessionInfo.metadata`; the TUI advertises
  descriptor/render slots only and leaves rich UI/resources off.
- Rich panels are modeled as optional `ui://` resource declarations with
  constrained CSP allowlists, declared permissions, and text/structured
  fallback. The declarations are session-scoped metadata: the host broker and
  app-server capability-gate declarations, bind them to a session, and clear
  them on session close and reload so they never leak across sessions. The
  harness ships no message channel, HTML/JS renderer, or resource rendering
  host, and unsupported clients fall back to declarative UI and text.
- Package themes are discovered with the same trust/precedence rules as skills
  and prompts and surface through `ResourceSet::themes`.

### Model and provider extensibility

- `loom-providers` exposes model catalog introspection (`models`, `list`,
  `list_for_provider`, `search`, `providers`, `upsert`), capability/pricing
  validation, declarative `ModelCatalogOverlay`/`VirtualModelDefinition`/
  `ModelOverride` application, `ModelSelectionHook`/`ModelSelectionDecision`
  chains with catalog validation, and `RequestHeaderHook` support on Anthropic,
  OpenAI Chat, and OpenAI Responses adapters.
- Coding-agent `[models.*]` supports virtual models and capability/provider/
  pricing overrides layered over injected base catalogs and exposes catalog
  introspection. `loom-runtime::RuntimeSession` runs Lua
  `model_select`/`thinking_select` hooks during resolution and `switch_model`,
  and bridges Lua `provider_headers` hooks into provider request headers
  through a reloadable registry. Validation fails closed on invalid
  replacements/headers.
- Auth/token stores are injectable: `loom-providers::ApiKeyStore`
  (`EnvApiKeyStore`, `MemoryApiKeyStore`, `ChainedApiKeyStore`) and
  `CredentialStore`; `loom-mcp::{MemoryOAuthTokenStore, JsonFileOAuthTokenStore}`
  reuse the existing `OAuthTokenStore` injection points, and the file store
  fails closed on corrupt or unreadable token files while treating only a
  missing file as no token. Coding-agent sessions use injected API-key and MCP
  OAuth stores instead of environment/file lookups.
- `loom-mcp` owns the host-parameterized MCP config loader
  (`load_mcp_config`/`load_mcp_file` over explicit user/project paths and a
  trust flag) and OAuth stores; `loom-runtime::mcp` owns session lifecycle,
  connection management, and `/mcp` commands, and the coding agent passes its
  conventional `<config_dir>/mcp.json` and `.loom/mcp.json` paths.
- Auxiliary model jobs remain the host-owned path for verifiers, summaries,
  titles, and background completions, preserving model selection, accounting,
  cancellation, and size limits.

### Session, resources, and context

- `loom-session` adds branch-aware `EntryKind::SessionMetadata` with typed
  active-path APIs for names, labels, bookmarks, and generic namespaced
  metadata (null tombstones unset; reserved `"session"` namespace). It adds
  `EntryKind::ExtensionContent` with explicit provenance, visibility
  (`model_only`, `user_only`, `both`), model/client projection rules,
  compaction boundary handling, and extension read support.
- Coding-agent exposes session metadata methods and Lua context/metadata
  helpers, plus `loom.append_content` for custom extension content with
  explicit provenance/visibility; TUI render descriptors can supply text
  fallbacks for extension content.
- `loom-resources` adds theme discovery, `ResourceFilterSet` (`!pattern`,
  `+scope:pattern`, `-scope:pattern` across user/project/package/bundled/
  extension scopes), and `ResourceDiscoveryHook` with ordered overrides and
  fail-closed error recording. Lua registers `resource_discovery` hooks;
  coding-agent applies config and package filters, loads package themes and
  subagent definitions, and preserves trust gating and precedence.
- `loom-runtime`'s `SessionOptions`/`SessionServices` (wrapped by the coding
  agent's facade) make session store, blob store, compaction/branch summarizer,
  API-key store, MCP OAuth store, explicit MCP config, config directory, clock,
  model catalog base, resource loader, per-event sink, package validator,
  extension features/host choice, and user-input slot injectable. Library crates
  contain no `~/.loom`/HOME path defaults.

### Packaging, distribution, and trust

- `ExtensionManifest` adds `themes`, `subagents`, `resource_filters`,
  `PackageMetadata` (homepage/repository/license/changelog), and
  `HostCompatibility` constraints; validation is static. `loom-packages::inspect_package`
  parses package trees, config schemas (JSON schema compilation), declared
  resources, subagent definitions, and Lua entry syntax without executing
  code; `loom-script::validate_lua_syntax`/`validate_lua_file` compile chunks
  without running them.
- Lockfiles carry deterministic `sha256:` package tree digests, declarative
  dependencies resolved with cycle detection, linked local paths, provenance
  records, and a bounded previous `PackageGeneration`. Runtime package
  discovery is lockfile-driven: only entries whose installed-tree digest and
  manifest identity verify load; malformed lockfiles fail closed for the scope
  and unlocked or tampered directories are skipped with diagnostics.
  `remove`/`unlink_local` validate the dependency graph before saving, and
  `rollback` restores dependencies and provenance from generation metadata and
  revalidates dependencies and capability baselines.
- `PackageManager::link_local` requires explicit developer mode and project
  trust, validates the package, stores canonical `local:<path>` links without
  copying, applies capability-diff consent, and `unlink_local` removes only the
  lock entry after dependency validation. Installs/updates over a linked
  package fail closed until unlinked.
- Provenance support models detached signatures and Sigstore-style attestations
  bound to the package digest under bounded sizes; validation is structural and
  provenance never grants capabilities or bypasses consent. It is documented as
  provenance metadata, not security review or cryptographic verification.
- The `loom ext` CLI and `/ext` commands add `create` scaffolding, `test`
  static validation, `inspect` metadata/capability/resource/digest/provenance
  reports, `link`/`unlink` developer-mode local packages, and `rollback`
  alongside list/search/install/update/remove. A typed built-in replacement
  policy in `loom-coding-agent::builtin_policy` declares uniform
  replaceable/disableable behavior across tools, commands, providers, hooks,
  middleware, skills, templates, and subagents. `loom-goal` uses the same
  manifest contract.

### Secondary-development SDK and embedding

- The Rust embedding facade is `loom-embed`. `Embedding::builder(workspace)`
  requires an explicit state directory name (`with_state_dir_name`; there is
  no `.loom` default) and injects config/config dir, provider, model catalog,
  resource loader, session store, blob store, summarizer, API-key/OAuth
  stores, clock, event sink, extension host choice, extension UI brokers,
  journal dir, workspace metadata, and extension UI timeout. It builds
  `EmbeddedSession`, resumes sessions, constructs an
  app-server backend factory and `ServerConfig`, and serves the app-server over
  arbitrary streams. It re-exports composition helpers without owning the
  contracts or hiding crate boundaries. `docs/embedding.md` and
  `crates/loom-embed/examples/alternate_app.rs` document and demonstrate an
  alternate application that does not use `loom-coding-agent` frontend modules.
- `loom-protocol::schema` publishes `protocol_schema()`/`protocol_schema_json()`
  and `docs/protocol/schema.json`; `docs/protocol-schema.md` documents schema
  layout, capability negotiation, and snapshot/replay semantics. Protocol
  conformance tests cover schema/method coverage and sample roundtrips.
- `loom-testing` ships `MemorySessionStore`, `MemoryBlobStore`, `MockUiBroker`,
  and the existing `ScriptedProvider`; `loom-testing/tests/conformance.rs` and
  `loom-script/tests/conformance.rs` cover reload/stale generations, child
  attribution, capability negotiation, and fixture-based extension flows.
- `stubs/loom.lua` and `docs/lua-api.md` document the Lua surface;
  `extensions/examples/loom-hello` and `extensions/examples/loom-codemode`
  provide example packages beyond `loom-goal`.
- The ACP adapter is the separate `loom-acp` crate: newline-delimited JSON-RPC
  ACP types/codec with typed `cwd`, session/new/load/prompt/cancel/update
  mapping, cursor-based subscription with snapshot recovery, error and
  extension-UI mapping, approval-gated `allow_always`, an `AppClientBackend`
  over `loom-app-client`, a `serve_acp` server, and a
  `loom-acp --app-server-cmd` wrapper. ACP is not the internal protocol.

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

## Verification

- `loom-embed` tests construct a session and app server with injected provider,
  catalog, resource loader, memory stores, UI broker, event sink, auth/token
  stores, clock, and isolated config dirs; builder-level tests in
  `tests/embedding.rs` assert explicit state-directory names, explicit config
  roots, no writes under `HOME` or `LOOM_CONFIG_DIR`, and no workspace `.loom`
  creation, while `tests/extension_host.rs` asserts injectable and disabled
  extension-host choices. No test invokes the `alternate_app` example binary.
- `loom-ext-rpc` tests cover handshake, tool/command calls, progress,
  parallel calls, cancellation, timeouts, crash cleanup/reap, malformed
  protocol, capability/config denial, events, stale generations, and Drop
  cleanup against a fixture binary.
- `loom-acp` tests cover wire codec, fake-backend dispatch, permission
  bridging, cancellation, malformed frames, disconnect cleanup, and end-to-end
  transcripts over a scripted app server.
- Core/session/resource/packages/coding-agent test suites cover exposure and
  loadout narrowing, typed hooks and nested execution, UI descriptors/capability
  filtering/TUI rendering, jobs/idempotency/recovery/fork cancellation, session
  metadata and extension content visibility, filters/themes/discovery hooks,
  manifest/static validation, digests/dependencies/rollback/local links/
  provenance, and model/provider hooks and injection.
- The gates pass: `cargo fmt --all -- --check`, `cargo clippy --workspace
  --all-targets --all-features -- -D warnings`, `cargo test --workspace
  --all-features`, `python tools/check_changes.py --all`,
  `python tools/check_file_size.py`, and `python tools/verify_agent_notes.py`.

## Consequences

- Extension authors gain the full lifecycle, context, tool, UI, model, session,
  resource, packaging, and embedding surfaces without expanding `loom-core`
  beyond pure contracts: host ceilings, capability checks, generation checks,
  and bounded descriptors contain the added surface.
- Extension data lifetimes are explicit: jobs are bound to generation/session/
  branch and write durable records, forks cancel and never inherit running
  jobs, the event bus is intentionally best-effort/non-durable, and ephemeral
  state resets on reload and session identity changes.
- Rich UI remains declarative and optional. Descriptors and session-scoped
  `ui://` resource declarations are modeled, validated, capability-negotiated,
  and fall back to text; `ui://` resources carry no message channel or
  rendering, the harness ships no HTML/JS renderer, and the TUI advertises no
  rich UI capability. Frontends that negotiate rich resources own sandboxing
  and rendering.
- Package supply-chain controls trade install convenience for determinism:
  content-addressed lockfiles, declarative dependencies, static validation,
  exact capability-diff consent, rollback generations, and developer-mode local
  links are synchronous and explicit; provenance records are structural
  metadata and must not be presented as cryptographic verification or security
  review.
- Out-of-process JSON-RPC extensions and ACP add language/interoperability
  boundaries but not security sandboxes: same-user subprocesses and ACP clients
  remain governed by OS-level trust, and capability tokens stay authorization,
  consent, and attribution metadata.
- A Rust embedding facade and the app-server wire protocol are independent
  compatibility promises; keeping the facade thin, re-exporting focused
  contracts, and exercising both through conformance tests limits drift.
- Scope remains broad, so additions stay capability-gated and generic: new
  tool exposure, UI, provider, resource, package, or embedding features should
  extend these bounded contracts rather than add app-specific hooks to harness
  crates.

## Related

- [Microkernel extension architecture redesign](2026-12-21-microkernel-extension-architecture-redesign.md)
  supersedes the extension-host ABI, `ExtensionRuntimeHost`/`ExtensionHostFactory`
  orchestration, single-VM Lua runtime, and legacy 3-capability RPC host
  described here; the package trust/consent/provenance model, `loom-acp`,
  `loom-protocol` descriptor/schema design, `loom-resources` filters/themes,
  `loom-providers` catalog/header hooks, and trusted-code stance remain active.
- [Extension host boundary remediation and secondary-host parity](2026-12-21-extension-host-boundary-remediation.md)
  records audited defects and partial supersession of this note.
