# loom-harness architecture reference

Factual reference for the shipped harness: file map, subsystem contracts,
configuration surface, and known pitfalls. The red lines an agent must not
break are summarized in [AGENTS.md](../AGENTS.md); design rationale and
rejected alternatives live in the [Agent Notes](../.agents/notes/README.md).
Keep this file current with what actually shipped.

## Architecture roadmap and subsystem specifications

Cross-cutting target architecture, conflict resolutions (C1–C14), and the phased roadmap live in [system-optimization-plan.md](system-optimization-plan.md). Status reflects calibration against `main`:

- [System Optimization Plan](system-optimization-plan.md) — authoritative reconciliation layer and cross-cutting architecture roadmap (core tracks implemented; deferred ecosystem items noted).
- [Execution Context](execution-context.md) — Implemented (`ExecutionRef`, `ExecutionFrame`, `ExecutionControl`, `OperationCommitPort`, `EffectCommitPort`, `SuspensionRequest`).
- [Session Persistence & Recovery](session-persistence.md) — Implemented (atomic `Commit` envelope, `CommitSeq`, `writer_epoch` fencing, `Model`/`Client`/`Audit` projections, `Read`/`Attach`/`Resume`/`Continue`).
- [Context Engineering](context-engineering.md) — Implemented (`S0`–`S3` projection, caching, compression, C9 `catalog_generation`).
- [Hooks](hooks.md) — Implemented (five dispatch semantics, closed catalog, explicit `FailOpen` exceptions, quarantine, `HookAuditRecord`).
- [Middleware](middleware.md) — Implemented (unified slots, `MiddlewareContext`, bounded `Next`, `model_call` rewrite validation, `MiddlewareReport`).
- [Extension System](extension-system.md) — Implemented (`CallLease`, shared decision schema, atomic reload rollback, catalog-epoch integration; advanced package ecosystem deferred).
- [Approval & Permission](approval.md) — Implemented (confirmation suspensions, canonical `argument_digest` binding, scoped monotonic grants, `ApprovalAuditEvent`; `AutoReviewer` deferred).
- [Model & Provider Layer](model-provider.md) — Implemented (three-axis `WireApi`/`ProviderId`/`(api, provider, model_id)` catalog, composable compat, `MediaMiddleware` separation; routing fallback deferred).
- [Tools, Skills & MCP](tools-skills-mcp.md) — Implemented (`ToolCatalog` `catalog_generation` linked to `ContextEpoch` under C9, unified skill pipeline with `SkillBuilder`/`ResourceSnapshotHandle`/`BoundedSkillLoadCache`/standalone `reload_resources()`, unified `CommandRegistry`, credential isolation, refresh retention; MCP 2026-07-28 deferred).
- [Subagent Architecture](subagent.md) — Implemented (`SubagentDefinition` MD/YAML, permit-yielding runtime, `loom-collab`, `WorkflowExecutor`/`LuaWorkflowRunner`, capability-gated board/artifact RPCs, bundled orchestrators in `loom-coding-agent`).
- [Background Tasks](background-tasks.md) — Implemented (optional `loom-tasks` crate with five-clock state machine, bounded output buffers, `S2` notifications, restart recovery).

## Repository layout

```
crates/                Cargo workspace members (31 crates; edition 2024, resolver 3; version 0.1.0)
  loom-core/           Minimal loop and contracts library; no I/O, light deps only
    src/
      agent/           pi-style loop (mod.rs, loop_runner.rs), steering queue, AgentConfig/AgentBuilder, tool/permission gating, canonical info spans
      execution/       ExecutionRef, ExecutionFrame, ExecutionControl, ReadonlyContext/Context/ModelAttemptContext, StateDelta/ExecutionEffects, OperationCommitPort/EffectCommitPort, SuspensionRequest, canonical_arguments_digest
      observability.rs Canonical span name constants (SPAN_*), ObservabilityRecord, ObservabilitySink, secret/lease redaction helpers
      tool.rs          Object-safe Tool trait, ToolSpec, ToolContext (+ updates/ToolUpdateSender), ToolDefinition, ToolExposure/ToolAnnotations/ToolOrigin, schema_for
      tool_delegate.rs `delegate_tool_methods!` declarative delegation macro for Tool wrappers
      loadout.rs       ToolDescriptor, ToolLoadout ceiling/narrowing/search/activation
      nested_tool.rs   NestedToolTracker, bounded records/depth, unique call ids, origin attribution
      tool_validate.rs Tool argument coercion and jsonschema validation (returns structured InvalidRequest errors)
      tool_batch.rs    Private sequential preflight + parallel/sequential execution ordering + OperationCommitPort batch intents
      tool_exec.rs     Private single tool execution: timeout/cancel, TOCTOU digest re-check, update stream, panic isolation, canonical info span
      streaming_json.rs Streaming tool-argument JSON parser (StreamingJsonParser, parse_partial_json)
      hooks/           Hook trait, closed HookPoint catalog, 5 dispatch semantics, FailOpen exceptions, quarantine, HookAuditRecord/HookDispatchSummary, HookRegistry
      middleware/      Middleware trait + MiddlewareRegistry (model_call/tool_call/compaction/system_prompt), MiddlewareContext, bounded Next, rewrite validator, MiddlewareReport
      retry.rs         RetryConfig, RetryMiddleware, backoff delay (sole retry owner)
      guard.rs         Private panic isolation helpers (catch_unwind wrappers, panic -> Internal LoomError)
      event.rs         AgentEvent, AgentEndReason, ModelEvent + indexed MessageDelta, RetryStart/End, CompactionStart/End
      message.rs       Role, ContentBlock (Text/Thinking/ToolCall/ToolResult/Media/Hint/Custom), MediaKind, MediaSource, AgentInput, Message, Usage, StopReason, ToolResult (with error + structured_output)
      prompt.rs        PromptSection, SystemPrompt, PromptDiff
      provider.rs      ModelProvider trait, ModelRequest, ModelParams (top_p/stop/tool_choice/extra), ToolChoice, ThinkingConfig
      permission.rs    PermissionMode, PermissionRequest/Decision/Policy/Broker, ApprovalReason, GrantScope, DecisionSource, ConfirmationOutcome, ApprovalAuditEvent
      interaction.rs   PendingInteraction, InteractionKind, InteractionResolution, UserInputBroker
      artifact.rs      ArtifactRef (opaque artifact/blob reference)
      toolkit.rs       ToolGroup, Toolkit (with monotonic catalog_generation under C9)
      cancellation.rs  CancellationToken (parent/child tree, wakers)
      error.rs         Structured LoomError + ErrorKind + ErrorPhase, is_context_overflow
    tests/             agent_loop, context_pipeline, contract, v2_contract, middleware, toolkit, permission,
                       error_taxonomy, event_protocol, media_input, panic_isolation, retry_middleware,
                       streaming_json, tool_streaming, tool_validate, preflight_and_hooks
  loom-layout/         WorkspaceLayout pure path data (workspace root, explicit state directory name,
                       optional user config dir, derived resource/package/blob paths; no I/O or env access)
  loom-artifacts/      Artifact, BlobStore, OutputBudgetConfig/apply_output_budget, OutputBudgetMiddleware;
                       file::FileBlobStore (`<state_dir>/blobs/<sha256>` via `for_layout`/`for_dir`)
  loom-collab/         Optional collaboration primitives: BoardStore trait + JSONL per-scope board store
                       (`<state_dir>/boards/<board_id>.jsonl`), `@name`/`@group`/`@all` mentions, read cursors,
                       approval-gate helper, versioned milestone/progress artifact index over BlobStore, and
                       HandoffDescriptor / SessionHandoffHandler (omitted entirely by single-agent hosts)
  loom-compaction/     CompactionHandler trait, CompactionMiddleware, token estimators, media token constants
  loom-structured/     run_structured<T> schema loop (final_answer tool + text fallback, 3 attempts)
  loom-subagent/       SubagentDefinition (Markdown + YAML frontmatter), host-parameterized discovery with
                       `agents.json` manifests and dependency confinement, SubagentRuntime::builder (`SubagentLifecycleObserver`)
                       bounded permit-yielding delegation (`max_depth = 10`, `max_concurrent = 4`), ChildSessionLauncher/ChildAgentRunner,
                       ChildExecutionSpec, ScopedHandleReader (`blob:` + `entry:`), ChildReturnEnvelope (6K budget),
                       unified `send_message`, `stop_subagent`, `list_subagents`, `define_subagent`, `before_spawn`/
                       `before_resume` hooks, `subagent.*` lifecycle hooks, restart reconciliation, host derivation
                       (host.rs incl. `ChildDerivationOptions::tool_rewriter`; zero `loom-resources` dependency),
                       notifications, settings, and language-agnostic WorkflowExecutor trait
  loom-tasks/          Optional generic detached background task registry: five-clock state machine, independent
                       cancellation, bounded head/tail buffers + artifact spill, S2 TaskNotifications, restart recovery,
                       zero shell/coding assumptions
  loom-testing/        ScriptedProvider, MemorySessionStore, MemoryBlobStore, MockUiBroker fixtures, wire cache simulator,
                       and shared SessionStore + extension conformance suites
  loom-ui-contract/    Pure zero-I/O UI contracts shared across extensions, wire protocol, and frontends
                       (descriptors incl. `UiRenderSlots`, advisory `KeybindingHint`, documents, resources, state status, validation)
  loom-ext/            Pure zero-I/O microkernel extension ABI (abi/: origin, manifest, capability, scope, service,
                       contribution, adapter, policy, runtime_types, wire, custom_points); re-exported from crate root
  loom-ext-host/       Optional microkernel extension host: CompositeExtensionHost (single-load atomic
                       PreparedReload via prepare_reload/commit_reload/abort_reload with GenerationParticipant
                       rollback/quiesce and staged ScopedUiService isolation, `dispatch_custom_point`, atomic
                       `invoke_extension_rpc`), ScopedServiceRouter (production `CallLease` enforcement),
                       StaticRustAdapter (immutable per-call lease wrappers), and lazy zero-OS-thread host
                       services (admission, bus, cache, jobs, UI, timers)
  loom-packages/       Package sources, PackageManager, content-addressed lockfile (digests/dependencies/rollback/local links/provenance),
                       single-pass `package_tree_manifest` per-file SHA-256 digests, pure resource package recognition,
                       lockfile-driven PackageExtensionSource (loom_ext_host::ExtensionSource), static inspect,
                       optional PackageValidator delegation, consent
  loom-script/         Lua extension adapter on loom-ext: per-extension isolated OS thread + mlua VM
                       (isolated/: LuaRuntimeAdapter), built-in loom.json, hooks/middleware/tools/ecosystem
                       APIs (incl. extended skill metadata & `virtual_resources`), plus ephemeral
                       LuaWorkflowRunner (`parallel()`/`pipeline()` backed by WorkflowExecutor) and lazy
                       workflow discovery, behind `scripting`
  loom-ext-rpc/        Optional out-of-process JSON-RPC 2.0 extension host and bidirectional RpcRuntimeAdapter
                       (adapter/; language/fault isolation, not a sandbox; static `AbiInitializeResult.resources`
                       with bounded `virtual_resources`, `resource_discovery` hook, bounded abandoned ids/command
                       cancellation, capability/version negotiation)
  loom-acp/            Separate ACP adapter boundary over the app-server client (typed cwd, cursor recovery,
                       error/extension-UI mapping, approval-gated allow_always)
  loom-embed/          Harness-only Rust embedding facade over loom-runtime/app-server (EmbeddingBuilder
                       incl. with_provider_factory, with_skills_config/without_skills/skill strategy seams,
                       with_subagent_runtime, with_collab, in_memory mode, EmbeddedSession with reload_resources,
                       app-server composition; feature-gated extensions, packages, mcp, collab, app-server,
                       scripting; explicit state dir required on workspace builders; no loom-coding-agent dependency)
  loom-protocol/       Wire-only JSON-RPC 2.0 app-server protocol (envelope, LF codec, 43 built-in methods incl.
                       `session/read`, `session/continue`, `command/complete`, `resource/reload`, `board/*`,
                       `artifact/list`, plus custom method registry/capability filtering; `session/plan` and
                       `SessionInfo.plan` removed; `CommandInfo.aliases`, `has_completions`, `keybinding_hint`
                       (`KeybindingHint`), `CommandCompleteParams`/`CommandCompleteResult`, `CommandRunResult`
                       (`output`, `command`, `output_action`), `ThemeDescriptor`, `Snapshot.themes`,
                       `Snapshot.pending_ui_prompt_count`, `UiRenderSlots`, transient `SessionEvent::CommandsChanged`,
                       `ThemesChanged`, `UiPromptStateChanged`, `CONFLICT = -32009`, `execution`/`frame` on
                       `session/event`, `Snapshot` canonical commit fields + `active_work`,
                       `client_request_id`/`expected_revision`, authoritative `interaction/resolve`,
                       `model/list` `api`/`capabilities`/`pricing`, schema module, `PROTOCOL_VERSION = 1`)
  loom-app-server/     App-server host library (SessionOwnershipRegistry for single-writer multi-client fan-out,
                       MethodHandler registry and capability negotiation/filtering, dispatch, runtime snapshots,
                       durable journal, event translation, broker bridge, extension UI broker, attachments,
                       commands/extensions, bounded workspace file search, tracked request/background task shutdown)
  loom-app-client/     App-server protocol client: typed methods, event stream, extension UI events/resolve, durable session cursor,
                       pending interactions, attachment upload (client.rs, events.rs, cursor.rs, interactions.rs, error.rs)
  loom-tui/            Generic terminal frontend over the app-server protocol: terminal engine/drawing, input and keymap,
                       descriptor-driven server commands and generic UI actions, metadata/descriptor footer/status slots,
                       pluggable tool and transcript item renderers (`ToolRendererRegistry`, `TranscriptItemRendererRegistry`),
                       theme, width/wrapping, editor/composer, markdown (`MarkdownTransform` /
                       `MarkdownTransformPipeline` display-only transforms) and syntax highlighting, diff and tool
                       renderers (`UiRenderSlots`, advisory `KeybindingHint`),
                       transcript cells and search, fullscreen selection/select-mode/OSC 52 copy, mouse settings, lazy history
                       backfill, view/footer/modals, app state/effects/modal keys, async runner (depends only on
                       loom-protocol/loom-app-client, never loom-core)
                       (lib.rs, term.rs, input.rs, theme.rs, frame.rs, width.rs, editor.rs, markdown.rs, highlight.rs,
                       diff.rs, tool.rs, slash.rs, search.rs, selection.rs, mouse.rs, app/, view/, transcript/, run/)
  loom-providers/      Provider factory & wire adapters (`spec.rs`, `factory.rs`, `routing.rs` incl.
                       `RoutingModelProvider` and `VirtualModelRouter`, `hooks.rs` incl. `ProviderResponseObserver`,
                       `transport.rs`, `provider_core.rs`,
                       `catalog/{mod,overlay}.rs`, `anthropic/{adapter,count_tokens,mod,models,provider,request,stream}.rs`,
                       `openai/{mod,models}.rs`, `openai/chat/{adapter,compat,mod,provider,request,stream}.rs`,
                       `openai/responses/{adapter,mod,provider,request,stream/{mod,events}}.rs`):
                       `ProviderFactory`/`WireAdapter`, `ProviderConfig`/`ProviderSpec`/`ProviderAuthSpec`,
                       `AnthropicMessagesProvider`, `OpenAiChatProvider` + `OpenAiChatCompat`,
                       `OpenAiResponsesProvider` (single-attempt classified errors, shared SSE transport, debug spans),
                       auth/OAuth/API-key stores, catalog overlays/virtual models, selection/header hooks,
                       token counters, media matrix/capability gating, Retry-After parsing, pricing
  loom-session/        JSONL schema v2 store (create/load/list/append/fork/delete) + migration, projection, compaction v2,
                       metadata (names/labels/bookmarks) and ExtensionContent entries, context media budget, prompt snapshots,
                       interactions, usage/totals, microcompact, branch summaries
  loom-coding-agent/   Reference CLI/library (`loom`): host configuration over loom_runtime::RuntimeSession through
                       src/host/** (config/resources layer-trust, hooks/commands, `/skills` command, optional
                       dirty-flag watcher, extension policy/plan/rebuild/state), built-in base tools
                       (read/write/edit/bash/glob/grep), built-in extension metadata, packages/`loom ext`, bundled
                       orchestrator packages (`loom-goal`, `loom-boost`, `loom-swarm`, `loom-teamwork`; default
                       `scripting` feature, individually disableable), `loom agents` CLI, MCP config paths,
                       subagent worktrees with conflict-safe merge-back + isolated child skill caches/worktree
                       rediscovery/`dependencies.skills`, media/approval, TUI frontend (in-process app server),
                       line REPL, headless --print, --app-server
  loom-runtime/        Generic host foundations (feature-gated `extensions`, `packages`, `mcp`, `collab`,
                       `app-server`, `tasks`): explicit session paths, injectable services, layered TOML config
                       loader, three-axis model catalog/provider assembly (`ProviderFactory`, `ProviderBuildRequest`,
                       `validate_providers_with_factory`, `SessionOptions::with_provider_factory`),
                       MediaMiddleware (`Artifact -> Base64`), context engineering (`S0`-`S3`, `ContextReportObserver`,
                       C9 `catalog_generation`), `SkillsRuntimeConfig`, `ResourceReloadPolicy`, standalone
                       `reload_resources()`, unified `CommandRegistry`, `CacheClearingCompactionHandler`, pure
                       resource package decoupling, atomic commit execution ports, observability sinks &
                       `DiagnosticSnapshot` (`observability.rs`), permission grants & audit observer,
                       provider-backed summarizer, extension orchestration, collaboration ABI services (board,
                       milestones, subagent control, handoff), MCP lifecycle, `tool_search`, grouped `RuntimeHooks` /
                       `SessionTransition` / `SharedSlot`, RuntimeSession, and `AppServerFactoryBuilder` / RuntimeSessionBackend
  loom-secondary-host/ Offline secondary-host fixture crate: runtime sessions, host seams, fake extension host,
                       goal extension load smoke, manifest boundary assertions (no loom-coding-agent or
                       loom-script dependency; harness-only without scripting feature)
  loom-policy/         Permission rule engine (command/path globs, escape_glob), dangerous-command heuristic, GuardedTool
  loom-resources/      Unified `Skill` / `SkillBuilder` / `SkillOriginScope`, explicit `SkillRootSpec` (`Flat` /
                       `Versioned`) and JSON `ManifestSpec`, 16 KiB fair-degradation `SkillIndexRenderer`,
                       `VerifiedSkillBodyReader` (1 MiB cap, 24,000 B UTF-8 paging, code-span-aware `args` expansion,
                       4 KiB bundle manifests), `BoundedSkillLoadCache`, `ResourceSnapshot` /
                       `ResourceSnapshotHandle` / `ResourceLoadRequest`, prompt / theme discovery with project trust,
                       `ResourceKind::Custom` / `ResourceSet.custom`, `(scope, kind)` filters (`ResourceFilterSet`) /
                       discovery hooks, `SkillTool`, package resources with `FileIntegrity`
  loom-mcp/            MCP client (stdio + streamable HTTP, host-parameterized config loader, injectable/fail-closed
                       OAuth token stores incl memory/file, request timeouts, progress, tool adapters)
  loom-evals/          Offline eval scenario runner (`loom-eval` binary) with scripted responses, echo/fail test tools, TOML expectations
evals/                 Shipped eval scenarios (*.toml)
extensions/            Bundled extension packages (loom-goal, loom-boost, loom-swarm, loom-teamwork), test
                       package loom-goal-tests, and non-workspace examples (extensions/examples/loom-hello,
                       loom-codemode)
stubs/                 Lua API stubs (stubs/loom.lua)
docs/protocol.md       User-facing app-server protocol reference
        protocol-schema.md / protocol/schema.json  Published protocol schema and snapshot/replay notes
        lua-api.md     Lua extension API reference
        embedding.md   Rust embedding facade and example alternate application
        testing-fixtures.md  loom-testing fixtures and conformance suite
.agents/notes/         Durable design records (see Agent Notes in AGENTS.md)
docs/agents/           Skill-facing workflow docs (issue tracker, triage, domain)
tools/                 new_agent_note.py, verify_agent_notes.py,
                       check_file_size.py, check_boundaries.py, tests/ (gate self-tests)
.github/workflows/     checks.yml (Rust checks, Agent Notes, file-size and boundary gates)
```

`loom-coding-agent` is the only application in this workspace and is complete:
it ships the `loom` CLI with the terminal UI frontend (`loom-tui`), line REPL,
headless mode, extension CLI, and app-server entry. Future applications
(personal assistants, voice assistants, and other hosts) are built on the
harness crates outside this repository rather than as additional in-repo
frontends.

## Architecture invariants

- `loom-core` stays pure and minimal: no filesystem, network, storage, or UI.
  It owns the loop, execution context contracts, canonical observability
  constants/redaction (`observability.rs`), provider/tool/message/event
  contracts, hooks, middleware, permissions, interactions, retry, toolkit,
  streaming JSON parsing, and error taxonomy. Every capability crate depends on
  it, never the reverse.
- **Unified observability (`loom-core` + `loom-runtime`)**: `loom-core` emits
  canonical `tracing::info_span!` hierarchy spans (`agent.invocation`,
  `agent.step`, `model.call`, `tool.call`) tagged with `ExecutionRef` fields
  (`session_id`, `agent_id`, `invocation_id`, `operation_id`) and defines
  metadata-only `ObservabilityRecord`, `ObservabilitySink`, and deterministic
  secret/lease redaction helpers. `loom-runtime::observability` adds
  `InMemoryObservabilitySink`, append-only `JsonlObservabilitySink`,
  `DiagnosticSnapshot`, and `SessionOptions::with_observability_sink` (zero
  overhead when disabled). Raw secrets, credentials, call leases, and full
  sensitive payloads are never exported.
- **Atomic session commits & server ownership**: `loom-session` wraps v2
  entries in atomic `Commit` envelopes carrying monotonic `CommitSeq`,
  `writer_epoch` fencing, and `DurabilityLevel`. `loom-app-server` coordinates
  live writers through `SessionOwnershipRegistry` so multi-client connections
  subscribe and fan out through a single writer owner.
- **Three-axis provider catalog & C9 tool epochs**: `loom-providers` separates
  `WireApi`, `ProviderId`, and composite `(api, provider, model_id)` catalog
  entries with media capability validation at the request boundary.
  `Toolkit::catalog_generation` drives C9 epoch transitions: first-time
  deferred/MCP activation tail-appends without switching epochs, while active
  tool removal, schema change, or revocation bumps `catalog_generation` and
  opens a new `ContextEpoch`.
- **Subagent, collaboration, and workflow isolation**: `loom-subagent` owns
  Markdown + YAML `SubagentDefinition` discovery/overrides, permit-yielding
  `SubagentRuntime` (`max_depth = 10`, `max_concurrent = 4`), `ChildExecutionSpec`,
  `ScopedHandleReader` (`blob:` + `entry:`), unified `send_message` with
  capability dominance, `before_spawn`/`before_resume` hooks, and the
  language-agnostic `WorkflowExecutor` trait. Optional `loom-collab` owns
  per-scope `BoardStore` logs (`<state_dir>/boards/<board_id>.jsonl`), mention
  parsing, read cursors, approval gates, versioned milestone artifact indexing
  over `BlobStore`, and `HandoffDescriptor`. `loom-script` runs declarative
  `parallel()`/`pipeline()` workflows in an ephemeral `LuaWorkflowRunner` backed
  by `WorkflowExecutor`. `loom-ext-host` supplies a lazy zero-OS-thread
  `TimerService`. Coding-agent orchestrators (`loom-boost`, `loom-swarm`,
  `loom-teamwork`) live strictly in `extensions/` as default-enabled,
  individually disableable bundled packages. Optional `loom-tasks` manages
  detached background tasks with five clocks, bounded head/tail buffers, `S2`
  `TaskNotification` delivery, and zero shell/coding assumptions.
- Workspace path derivation lives in `loom-layout::WorkspaceLayout`, which is
  pure data with no filesystem or environment access: `new(workspace_root,
  state_dir_name)` takes the explicit project state directory name,
  `with_config_dir` adds the user resource root, and methods derive project
  state blob, package, extension, skill, prompt, and theme paths plus user
  package, extension, skill, prompt, and theme paths when a config dir is set.
  Harness crates accept a layout instead of re-deriving paths:
  `ResourceLoader::load(&WorkspaceLayout, project_trusted)` and
  `load_resources`, `FileBlobStore::for_layout`,
  `loom_script::ExtensionOptions::with_script_dirs` and
  `ExtensionHost::load_with_layout`/`extension_dirs`, `loom_packages` roots,
  and coding-agent `config::workspace_layout`/
  `workspace_layout_with_config_dir` plus `SessionServices::layout()`.
- The loop hard-codes no storage, filesystem, or UI: it runs on an injected
  streaming `ModelProvider`, the tool list/toolkit, hooks, middleware,
  permission policy/broker, and steering.
  `loom-runtime` exposes generic host building blocks and `RuntimeSession`
  without depending on `loom-coding-agent` or `loom-script`: hosts inject
  tools/groups/policy, prompt parts or an assembler, hooks/middleware,
  permission overlay/broker, plan state, compaction handler, command handlers,
  and extensions through `ExtensionHostSpec` (or a prebuilt
  `CompositeExtensionHost` / `RuntimeExtensionController`). The runtime loads
  the configured adapters and discovery sources (host-wide/per-session disable
  wins over injected and preloaded hosts; raw per-extension config including
  `enabled` reaches the host intact), wires `loom-ext-host` standard services
  through `extensions::abi_services` (`RuntimeSessionLogService`,
  `RuntimeSessionControlService`, `RuntimeInputAdmitter`, `RuntimeJobExecutor`,
  `RuntimeNestedToolService`, `RuntimeUiBrokerBridge`, `LazyBusService`, and
  `FsCacheService`/`MemoryCacheService`), merges package/extension resources,
  enforces mutation checks on fork/tree/switch, and drains queued extension
  control requests after extension/generation revalidation. It also owns
  turn/steer/abort/wake/control/settled dispatch, MCP session lifecycle (with
  host-parameterized explicit config paths), `tool_search`, layered TOML loading
  (`load_config_file`/`load_config_layers`/`load_layered_toml`), and host seams
  for background input, model/config validation, extension load policy/preview,
  rebuild, session switch, shutdown, model/thinking selection,
  `base_tools_provider`, `provider_policy`, `summarizer_budget`, user-input slot,
  child-event sink/serializer, and approval recorder. `RuntimeConfig` carries no
  subagent or git-worktree schema.
  `loom_runtime::RuntimeSessionBackend` implements
  `loom_app_server::SessionBackend` over `RuntimeSession`;
  `AppServerFactoryBuilder` builds sync or async factories from explicit paths,
  config, options, hooks, and optional provider/approval-recorder overrides. The runtime owns
  JSONL persistence, event forwarding, steering persistence, model switching,
  manual/optional compaction, branching, and metadata; app-specific tools,
  built-ins, UI descriptors, bundled packages, and application prompt text
  stay in the host. `loom-coding-agent` is a host configuration over
  `RuntimeSession`: `src/host/**` supplies coding `RuntimeHooks` (tools, prompt,
  permissions/plan, compaction/budget/media, commands, extension load policy,
  rebuild/session-switch/shutdown hooks, user-input slot), MCP conventional
  paths, and subagent notifications, and wraps `RuntimeSessionBackend` for
  coding commands/pricing/host descriptors. Coding-specific policy, prompt
  text, built-in tools, plan/UI metadata, and subagent worktrees stay in
  `loom-coding-agent`; subagent host derivation, notifications, settings, and
  bounded background children live in `loom-subagent`.
- Path layout is explicit: `loom-layout::WorkspaceLayout::new(workspace_root,
  state_dir_name)` carries the application's state directory name and optional
  user config directory; harness crates derive state paths from it and never
  default to `.loom`. The coding-agent owns the `.loom` default
  (`DEFAULT_STATE_DIR_NAME`) and builds layouts from it.
- Context assembly is a two-stage request pipeline. Each turn runs
  `Hook::on_system_prompt` then system-prompt middleware (fallible `Result`,
  fail-closed) to build `SystemPrompt`, and `Hook::transform_context` mutates
  the working transcript (`ContextTransform { messages, system_prompt, tools,
  params }`). A request-only copy then passes through `Hook::convert_to_llm`,
  `Hook::before_provider_request(&mut ModelRequest) -> HookDecision` (`Ask` fails
  closed), and `Hook::after_provider_response(&mut Message)`. `PromptSnapshot`
  session entries record prompt/sections/tools only on change; the system
  prompt is rendered into `ModelRequest.system` and never stored as `Role::System`
  transcript messages in v2.
- `AgentEvent` is immutable once emitted. `ModelEvent` deltas are block-indexed
  for streaming (including `SignatureDelta`); the terminal
  `ModelEvent::Message(Message)` is the transcript unit. Retry and compaction
  lifecycle events (`RetryStart`/`RetryEnd`, `CompactionStart`/`CompactionEnd`)
  flow through `ModelEvent`/`AgentEvent`, and `AgentEvent::ToolExecutionUpdate`
  is emitted for sequential and parallel tool calls while terminal results stay
  in assistant source order. Compaction replacements emit the internal
  `ModelEvent::ContextReplaced { messages }` after `CompactionEnd`; the agent
  swaps its working transcript for those messages, and `RetryMiddleware`
  treats the event as compaction metadata.
- Tool execution has a sequential preflight in assistant source order:
  resolve the tool, coerce and validate arguments (`tool_validate.rs` coerces
  schema-typed non-string values from JSON strings and validates with
  `jsonschema`, including local `$ref`/`allOf`; compile/validation failures and
  panics become `InvalidRequest` errors), run `before_tool_call` (it may rewrite
  the name/arguments, which are re-resolved and re-validated), then the
  fail-closed permission gate (`PermissionPolicy` → `PermissionBroker`, where an
  unresolved `Ask` is denied). Calls then run in parallel unless any tool in the
  batch declares `ExecutionMode::Sequential`, in which case the whole batch runs
  sequentially; results stay in source order.
- `Tool` stays object-safe. `ToolSpec.timeout` is `Option` with no global
  default; `execution_mode` defaults to `parallel`. `is_read_only` defaults
  false and `is_concurrency_safe` defaults true. `tool_search` is sequential.
  `ToolAnnotations` (`read_only_hint`, `destructive_hint`, `idempotent_hint`,
  `open_world_hint`, `file_edit_hint`, `shell_command_arg`, `path_arg`) are advisory hints
  for hosts, policy, and UI; providers never see them and enforcement remains
  in the permission layer. `ToolSpec`/`Tool` carry annotations, and preflight
  copies the resolved tool's annotations into `PermissionRequest`.
- `Hook::after_tool_call(&ToolCallContext, &mut ToolResult)` runs only when the
  tool body returned a result and can rewrite it; preflight failures, permission
  denials, timeouts, cancellations, and panics skip it. Tool calls in a model
  reply with `StopReason::MaxTokens` are replaced with synthetic
  `InvalidRequest` errors and never executed because their arguments may be
  truncated. Streaming tool arguments go through `streaming_json.rs`; malformed
  or incomplete JSON remains a structured tool error.
- `LoomError` is a structured struct `{ kind, message, retryable,
  retry_after_ms, provider_code, phase, details }` in
  `crates/loom-core/src/error.rs` with `ErrorKind` (16 snake_case variants,
  default-retryable RateLimit/Upstream/Network/Timeout) and `ErrorPhase`.
  There is no HTTP-status field; providers and MCP attach HTTP status under
  `details.http_status` (`loom_providers::HTTP_STATUS_DETAIL_KEY`). Providers
  parse `Retry-After` (`loom_providers::retry_after::{parse_retry_after,
  parse_http_date}`) into `retry_after_ms`; `is_context_overflow()` checks the
  explicit kind plus a message heuristic. `ToolResult.error: Option<LoomError>`
  carries structured tool failures.
- Bad tool arguments and timeouts become `is_error` tool results and the loop
  continues; a non-recoverable model error emits `AgentEvent::Error` and ends
  the turn.
- Panics are isolated in `loom-core/src/guard.rs` (`catch_unwind` +
  `AssertUnwindSafe`): a panicking tool becomes an `is_error` result with kind
  `internal` phase `tool` and the loop continues; a panicking hook, middleware
  or provider emits `AgentEvent::Error` with kind `internal` and ends the run
  with reason `error`.
- `RetryMiddleware` (`crates/loom-core/src/retry.rs`) is the sole retry owner
  around `model_call`, outer to `CompactionMiddleware` and inner to media
  resolution; providers/MCP make a single attempt and classify failures. Retry
  happens only when the first non-metadata event is a retryable error with no
  content emitted; backoff is exponential with ±25% jitter, `retry_after_ms`
  is honored without jitter, and cancellation during backoff yields
  `RetryEnd(cancelled)` + cancelled error.
- `ModelParams` carries `max_tokens`, `temperature`, `thinking`,
  `response_schema`, `top_p`, `stop`, `tool_choice`
  (`Auto`/`None`/`Required`/`Tool{name}`), and `extra` (merged last and wins
  collisions). `Message` optionally carries `provider`/`model` source metadata;
  adapters drop `Thinking` blocks from an assistant message whose provider or
  model differs from the request's source (handoff safety), while messages
  without metadata keep the legacy behavior.
- Media uses one block across core, session, providers and wire:
  `ContentBlock::Media { kind: MediaKind, media_type, source: MediaSource, name }`
  with `MediaSource::{Base64, Url, Artifact(ArtifactRef)}`; legacy `image` JSON
  deserializes and normalizes to it. `AgentInput` carries content blocks into
  `Agent::run`, steering, `Hook::transform_input`, and `CodingSession::run_turn`.
  `ArtifactRef` lives in core; `BlobStore`, `Artifact`, output-budget
  application, `OutputBudgetMiddleware`, and `FileBlobStore` live in
  `loom-artifacts` (`<state_dir>/blobs/<sha256>` from the supplied layout). Providers accept only
  `Base64`/`Url` (URLs are never fetched); coding-agent `MediaMiddleware`
  resolves `Artifact` via `BlobStore` and capability-gates with
  `validate_request_capabilities` before retry and compaction. Unsupported
  media is a non-retryable `UnsupportedMedia` error, never a silent drop or
  placeholder.
- Media accounting constants (Image 1200, Audio 2000, Video 4000, File 1000)
  and token estimators live in `loom-compaction`; the coding agent caps
  model-visible context at `[media] max_context_images` (default 5) via
  `loom_session::limit_context_media`, replacing older images with a
  `[image omitted: ...]` text placeholder in the request projection only —
  raw session entries keep every media block.
- Cancellation flows through `CancellationToken` into model streams, tools,
  compaction/summarizer calls, and approval requests; cancel ends with
  `agent_end` reason=cancelled.
- Core has two extension layers: `Hook` (intercept/transform plus
  notification-only `HookEvent`, including `on_system_prompt`) and `Middleware`
  (onion chain at `model_call`, `tool_call`, `compaction`, `system_prompt`;
  first added is outermost, error or panic fails closed). Hooks run in
  registration order; use middleware for wrapping.
- Tool execution goes through one fail-closed permission point:
  `before_tool_call` → `PermissionPolicy` → `PermissionBroker`. `Ask` without a
  broker (or a broker returning `Ask`/failing) is denied. The coding agent's
  `permission_mode` config defaults to `default` when omitted; configured values
  must be builtin modes.
- Permission evaluation is annotation-driven: `PermissionRequest` carries the
  tool's `ToolAnnotations`. Command rules, dangerous-command checks, and the
  coding-agent always-allow rule read the command key from
  `annotations.shell_command_arg` (falling back to `"command"`); path rules
  read the path key from `annotations.path_arg` (falling back to `"path"`);
  accept-edits auto-allows only tools with `file_edit_hint`; read-only fallback
  and the plan-mode overlay honor `read_only_hint`; plan mode allows edits under
  `.loom/plans` through `file_edit_hint` plus the annotated path argument and
  keeps an explicit `Ask` for `exit_plan_mode` while planning. Always-allow
  scopes a path glob only for `file_edit_hint` tools with an annotated path
  argument and otherwise falls back to a tool-name rule, so custom annotated
  tools do not need hardcoded names. Pending `InteractionKind::ToolApproval`
  interactions carry the same annotations (omitted on the wire when default)
  through brokers so remembered approvals can apply the same scoping.
- The JSONL session log is the source of truth. Schema v2 entries migrate v1
  `System` messages to `PromptSnapshot` at load; projection is System-free;
  compaction only changes the model-visible chain, using inclusive
  `first_kept_entry_id` in v2 (legacy `replaces_up_to` is exclusive).
- Compaction is split: algorithms live in `loom-session`, `CompactionHandler`,
  `CompactionMiddleware`, and token estimators live in `loom-compaction`, while
  `CompactionTrigger`/`CompactionOutcome` and compaction events stay in core.
  Overflow errors are classified via `LoomError::is_context_overflow`;
  triggers are `Threshold`, `Overflow`, and `Manual`; the middleware emits
  `CompactionStart`/`CompactionEnd` with outcomes
  `Compacted`/`Skipped`/`Failed`. The coding host supplies
  `CodingCompactionHandler` through `RuntimeHooks` and re-exports
  `loom-runtime`'s `ProviderSummarizer`; runtime middleware slots position
  compaction after media/retry and before output-budget and external extension
  middlewares.
- Session compaction planning uses whole turns with `keep_turns` (default 2)
  when the transcript fits within `keep_recent_tokens` (default 20000), and
  otherwise walks backward by token estimate to choose the cut point. Valid
  cuts are user or assistant messages backed by entries, never tool results. A
  cut on an assistant message splits that user turn: `CompactionPlan` exposes
  `is_split_turn` and `turn_prefix_messages`, summaries for prior history and
  the turn prefix are generated separately and merged under
  `**Turn Context (split turn):**`, and the kept suffix starts at the cut
  entry. This lets a single oversized turn compact instead of overflowing
  unrecoverably. Partial target planning keeps its whole-turn behavior.
- Branch summaries are bounded newest-first by `branch_messages_within_budget`
  (kept in chronological order; a synthetic summary is retained past the
  cutoff while accumulated tokens are below 90% of the budget).
  `summarize_branch_with_budget` and `fork_with_summary_with_budget` accept an
  optional budget; the coding agent passes the compaction input budget
  (`context_window * (1 - reserve_ratio)`) when forking.
- `ProviderSummarizer` uses structured checkpoint system prompts (Goal,
  Constraints & Preferences, Progress, Key Decisions, Next Steps, Critical
  Context; a separate Original Request/Progress So Far/Context Needed prompt
  for split-turn prefixes), renders thinking-free transcripts with tool results
  truncated to 2000 characters plus a remaining-character count, and rejects
  error/cancelled/max-token/tool-call summaries. Compaction planning stays
  system-free in v2; summarization is a plain text completion.
- `RuntimeSession::run_turn` applies request-time microcompaction
  (`loom_session::MicroCompactionConfig` defaults keep 2 turns and truncate
  tool-result text over 2000 chars with `\n[truncated]`), the media budget,
  and prompt snapshot recording before the model call; the coding agent's
  `CodingSession::run_turn` delegates to it. Microcompaction is
  request-only and never persisted.
- Structured output lives in `loom-structured` (`run_structured<T>`,
  `MAX_ATTEMPTS = 3`); `ModelParams.response_schema` is sent natively where
  supported (OpenAI Chat `response_format`, OpenAI Responses `text.format`) and
  ignored by Anthropic, while a derived agent replaces any existing tool named
  `final_answer` (plain list or toolkit via `Agent::with_replaced_tool` /
  `Toolkit::with_replaced_tool`) with the schema-carrying `final_answer` tool;
  validation retries accept a `final_answer` call or parseable assistant text
  (raw JSON, fenced `json`, or first `{` to last `}`).
- Subagent delegation lives in `loom-subagent`: `SubagentRuntime` bounds
  concurrency (`SubagentLimits` default 4 concurrent, 20 max turns,
  `max_depth` default 1, cancel-aware semaphore) around
  `ChildSessionLauncher` + `ChildAgentRunner`; foreground and background
  children share the semaphore permit until terminal state. Contract types
  (`ChildSessionMode::Fresh`, `ChildSessionSpec`, `ChildDefinition`-driven
  `SubagentDefinition`/`SubagentRegistry`, `ChildControl`-style
  `send_input`/`stop_child`/`child_status`, `ChildNotification`,
  `SubAgentEvent`, `ParentChildRecord`) live in `loom-subagent`, together with
  host integration modules: child-context and permission derivation helpers
  (`host.rs`: `SubagentPermissionSnapshot`, `ParentContext`,
  `derive_child_context`, `RespondToCoordinatorTool`), notification delivery
  and child-event forwarding (`notifications.rs`: `SubagentNotifications`,
  `ChildEventForwarder`), `[subagent]`/`[subagents.<name>]` settings
  (`settings.rs`: `SubagentSettings`, `WorktreeCleanup`,
  `ChildSessionCleanup`, `DEFAULT_MAX_BACKGROUND_CHILDREN`), and
  `[subagent]` extension-value definition adapter. Launcher and
  runner invocations are panic-guarded, and cancellation is checked before
  spawning a child. `ChildSessionMode::Fork`, `AgentMailbox`, and
  `AgentMessage` were removed; fork context copying is not implemented.
  Definitions (`SubagentDefinition`: description, appended prompt, model with
  explicit `provider/model` resolution, `tools`/`disallowed_tools`, narrowing
  `permission_mode`, `max_turns`, per-run `timeout_ms`) resolve host-driven:
  structural validation and explicit-provider model resolution fail closed at
  config load, bare model provider ownership and dynamic tool names resolve at
  session/spawn time, registry precedence is built-in < extension < config
  (extension definitions register through the `subagent:register` capability /
  Lua `loom.register_subagent`, backed by `loom_subagent::extension` on the
  generic `loom-ext` extension-value channel: `SUBAGENT_DEFINITION_KIND =
  "subagent"`, `encode_subagent_definition`/`decode_subagent_definition`,
  `register_subagent`, and `subagent_definitions`, preserving capability
  checks, stale-generation errors, validation, and last-wins by name), and
  definitions are pinned into child
  `Custom("subagent")` metadata (`"record":"child_metadata"`, legacy untagged
  entries readable) for cold resume. `SubagentRuntime` also carries the
  optional shared `RolloutBudget` (`limit_tokens`, `enforce_limit`, reminder
  thresholds, sampling/prefill weights): optional provider-supplied
  `Usage.budget_units` (parsed by the Anthropic, OpenAI Chat, and OpenAI
  Responses adapters) override weighted cost per call (`output *
  sampling_weight + input * prefill_weight` with loom's cache-exclusive
  `input_tokens`), usage accumulates monotonically across the session tree and
  compaction, exhaustion returns a non-retryable error after the response is
  recorded, and siblings/spawn are not cancelled or blocked. Delegation tool
  name is host-supplied with `DELEGATE_TOOL_NAME` only as the default; the
  coding-agent `delegate` tool selects a definition (default `default`), can
  run foreground or background, and derives each child's context from the
  immediate parent's active tools, narrowed permission snapshot,
  workspace/worktree, and resolved model through the `loom-subagent` host
  helpers, removing `ask_user`/plan tools and
  `delegate`/`send_message`/`stop_subagent` at `max_depth`, then always
  injecting `respond_to_coordinator`; session-bound middleware (media,
  compaction, output-budget) and `ContextPromptHook` are rebuilt per child
  while extension hooks/middlewares and retry are shared. Child policy is the
  parent's effective coding permission snapshot narrowed by `loom-policy` (`ask`
  stays `ask`, plan mode propagates, `BYPASS` never widens an ask). Optional
  `worktree: true` creates a detached git worktree at
  `.loom/worktrees/<child_session_id>` before child metadata, computes the
  diff through a temporary index (the real index is untouched), and applies
  `[subagent] worktree_cleanup` (`keep` default, `clean_on_success`, `clean`)
  on every exit path including timeout/abandoned runs through the runtime
  `ChildAgentRunner::finalize_child` callback, which also computes failure and
  timeout diff summaries and deletes failed or timed-out child sessions when
  `[subagent] child_session_cleanup` is `delete_on_failure` (default `keep`);
  aborted launches roll back the spawned child session and worktree. Background children run in a
  process-lifetime registry with a configurable in-memory cap and prune path
  (`max_background_children`), emit `SubagentNotification` entries (schema v2,
  projected as synthetic user messages) through `loom-subagent`'s shared
  delivery path that queue entry-backed session wake inputs steered or promoted
  as wake turns by the app-server, support `send_message` (steer running between
  turns, resume finished, cold-resume persisted children via pinned metadata)
  and silent `stop_subagent` (both enforcing parent-child ownership), and are
  cancelled when the parent session unloads. Shared `RolloutBudget` reminders
  are request-only user messages recomputed per request; advisory mode reserves
  slots at delivery and caps consecutive notification wake turns at 8.
  Nested-child notifications append to the immediate parent session log without
  waking the root runtime, and foreground child reports reach a busy parent
  only at its next turn boundary.
- Runtime extensions are defined by `loom-ext`: `manifest.toml` with `name`,
  `version`, optional `api_version` range, `entry` (default `main.lua`),
  optional `runtime` (validated identifier, for example `lua`), `requires`,
  `sha256`, `description`, `skills`, `prompts`, and optional
  `config_schema` (JSON Schema draft 2020-12);
  `EXTENSION_API_VERSION = 1`. Capability tokens are `session:write`,
  `session:read`, `state:write`, `turn:request`, `model:call`,
  `event:subscribe`, `event:publish`, `session:control`, `cache:read`,
  `cache:write`, `tool:register`, `tool:execute`, `command:register`,
  `provider:register`, `hook:register`, `middleware:register`,
  `resource:register`, `skill:register`, `template:register`, `theme:register`,
  `subagent:register`, `ui:request`, and `ui:resource`; host compatibility
  kinds are added as `mode:*`, `skill:*`, `feature:*`, `tool:*` requirements.
  Capability tokens are authorization, consent, and attribution records, not a
  confinement boundary; in-process extensions run as trusted code with host
  privileges. Missing requirements fail closed at load; unauthorized API calls
  return `Permission` errors. `ExtensionApi::register_extension_value` stores
  opaque host-defined values (`ExtensionValue { kind, name, value }`) with
  capability and generation checks and last-wins replacement per
  `(kind, name)`; `ExtensionSnapshot::extension_values` and
  `extension_values_of_kind` expose the active snapshot (the subagent adapter
  uses kind `subagent`). The host
  publishes immutable generations (`ExtensionHost::current/generation`), and
  callbacks carrying a stale generation fail with `stale extension generation`.
  Extension config comes from layered `[extensions.<name>]` (project layer only
  with `trust_project`), reserves host-owned `enabled` (default true), and is
  validated fail-closed against the manifest's `config_schema` before injecting
  `ctx.config`; invalid config records a load error and disables the extension.
  Host-wide `[extensions]` scalars set `max_consecutive_turns`,
  `max_pending_inputs`, and `model_job_timeout_ms`; `[extensions] enabled = false`
  disables all extension loading for the session, including the bundled
  `loom-goal` package and injected custom hosts. The switch defaults to enabled,
  requires `trust_project` for a project layer, and stays disabled once the user
  layer disables it (a trusted project layer can disable but not re-enable).
- Goal-capable extension runtime: extensions register actionable `agent_settled`
  handlers (dispatched only at true session idle via app-server `notify_settled`
  or directly) and submit host-admitted inputs with `ctx.request_input`
  (`start_if_idle`/`steer`/`queue`, `user`/`model_only` visibility, idempotency
  keys scoped per branch, stable refusal codes). Admitted inputs persist as
  `ExtensionInput` log entries (model_only entries are filtered from client
  history/snapshots) before delivery; `ExtensionState` entries fold per
  `(extension, key)` with monotonic active-path revision, replay through
  `SessionEvent::ExtensionState`/`Snapshot.extension_states`, and render as TUI
  footer status entries alongside host footer/status descriptors. Extension
  contexts expose scope/config/read APIs
  (`ctx.read_entries`, `ctx.session.messages`), untrusted request-only
  `request_context` provenance, typed tool metadata (`execution_mode`,
  `timeout_ms`, `read_only`, `scope`), and tool-less auxiliary `loom.model.complete`
  jobs with cancellation, generation/session/branch binding, session usage and
  rollout-budget accounting, and `model_complete` events. `ExecutionScope`
  carries generic `host` key/value metadata (`host_value`/`host_str`/
  `host_bool`/`insert_host`/`with_host`); the coding agent's Plan Mode pure
  extension (`crates/loom-coding-agent/src/builtins/plan_ext/`) contributes
  input admission predicates refusing extension inputs with
  `InputRefusal::Host { code: "plan_mode_active", message }` while active.
  Main/child agents get
  scoped extension adapters (main-scope tools hidden from children; child usage
  attributable). `extensions/loom-goal/` is the bundled default-enabled goal
  plugin (state machine, verifier, continuation, budget, blocker audit, `/goal`
  commands/modal UI). The coding agent embeds its files and materializes them
  under `<config_dir>/bundled/loom-goal/<version>/` (never the shared temp
  directory): every target path component must be a real directory or regular
  file (symlinks and other file types are rejected), existing files are
  verified before use, differing or corrupt regular files are replaced through
  a unique same-directory temp file and atomic rename, and directories/files
  use user-only permissions on Unix (0700/0600). Materialization failures are
  reported as resource/extension load errors and the bundled goal is not
  loaded; a missing config directory fails closed the same way.
- Microkernel extension ABI and host orchestration: pure zero-I/O UI
  contracts live in `loom-ui-contract`, and the language-agnostic extension ABI
  lives in `loom-ext::abi` (`ExtensionId`/`ExtensionOrigin`, `AbiManifest`,
  `AbiExecutionScope`/`ScopePolicy`, `HostServiceRouter` and standard service
  traits, typed `ExtensionContribution` sets with open custom slots,
  `RuntimeAdapter`/`AdapterGeneration`, and host-owned `BuiltinPolicy`).
  `loom-ext-host` composes one or more `RuntimeAdapter`s under
  `CompositeExtensionHost` (single generation clock, 3-phase atomic load/reload),
  enforces capability/scope/provenance/ownership checks centrally in
  `ScopedServiceRouter`, exposes `StaticRustAdapter` for native Rust extensions,
  and supplies lazy zero-OS-thread services (admission, bus, cache, jobs, UI).
  Runtime adapters plug in identically: `loom-script::LuaRuntimeAdapter` runs
  each Lua extension in an isolated dedicated OS thread and `mlua::Lua` VM with
  zero shared globals (`loom.register_slot`, `ctx.invoke`, `session_forked`/
  `session_tree_navigated`, `read_only`/`annotations.read_only_hint`
  consistency), and `loom-ext-rpc::RpcRuntimeAdapter` adapts bidirectional
  out-of-process JSON-RPC extensions. `loom-packages` stays language-agnostic and
  provides `PackageExtensionSource` implementing `loom_ext_host::ExtensionSource`
  over lockfile-verified packages. `loom-runtime` and `loom-embed` gate
  `extensions`, `packages`, `mcp`, and `app-server` as Cargo features (plus
  `scripting` on `loom-embed`) so embedders can compile minimal
  `--no-default-features` builds.
- Extension hosts are composed through `loom-ext::abi::RuntimeAdapter`,
  `loom-ext-host::CompositeExtensionHost`, and `loom-runtime::ExtensionHostSpec`:
  `CompositeExtensionHost` coordinates one or more async runtime adapters
  (`StaticRustAdapter`, `loom_script::LuaRuntimeAdapter`,
  `loom_ext_rpc::RpcRuntimeAdapter`, or custom host adapters) under one
  generation clock with externalized atomic `PreparedReload`
  (`prepare_reload` holding `reload_lock`, staging `candidate_host_caps` and
  `ScopedUiService`, and loading candidate generations once -> caller validates
  resource merge/provider/agent rebuild -> `commit_reload` quiesces outgoing
  generation, atomically swaps grants/UI/contributions, and runs
  `session_start`, or `abort_reload` tears down candidates and drops staged UI
  so the old generation remains intact and errors propagate via `Result`). All
  service calls route
  through `loom_ext_host::ScopedServiceRouter`, enforcing generation staleness,
  capability grants, `ScopePolicy`, provenance stamping, and `ui://` ownership
  once. `loom-ext` is pure zero-I/O and never depends on `loom-script`,
  `loom-app-server`, `loom-packages`, or `loom-coding-agent`. `loom-runtime`
  owns `RuntimeExtensionController` and session host loading:
  `without_extensions`, `SessionOptions::extensions_disabled`, or
  `RuntimeConfig.extensions_enabled = Some(false)` disables extensions outright
  (winning over injected and preloaded hosts so no host/adapter is constructed
  or called), and raw per-extension config including `enabled` reaches the host
  intact. Coding-agent `default_extension_host_spec()` registers
  `coding_builtin_adapter()` (`StaticRustAdapter` with explicit
  `ExtensionOrigin::Builtin` metadata), `LuaRuntimeAdapter`, and
  `CodingLuaExtensionSource` with `job_log_namespace = "loom:jobs"` when
  `scripting` is enabled; `Disabled`/`without_extensions` loads no extensions,
  tools, hooks, middleware, or bundled goal while turns still run. `loom-embed`
  exposes `ExtensionHostOption::{Default, Disabled, Custom(Box<ExtensionHostSpec>)}`
  plus `with_composite_host` and `with_extension_host_spec` (`Default` uses
  `LuaRuntimeAdapter` only under `scripting`; it never depends on
  `loom-coding-agent` and installs no bundled goal).
- `loom-runtime::extensions` orchestrates the generic host side of that
  boundary without embedding a script host or application defaults.
  `discover_package_layer` scans installed user and trusted project package
  roots (plus explicit package dirs) using each scope's lockfile as the
  authority: malformed lockfiles fail closed for the scope, only entries whose
  installed-tree digest verifies and manifest identity matches load, and
  unlocked or tampered directories are skipped with diagnostics. It validates
  manifests statically with an optional injected `PackageValidator`, accepts
  packages against host capabilities including skills contributed by earlier
  accepted packages, and returns ordered package dirs, merged bundled
  resources, package subagent definitions, and diagnostics.
  `RuntimeExtensionController` bundles the `CompositeExtensionHost` with
  wired ABI services (`DefaultInputAdmissionService` / `RuntimeInputAdmitter`,
  `ScopedJobService` / `RuntimeJobExecutor`, `ScopedUiService`,
  `RuntimeSessionLogService`, `RuntimeSessionControlService`,
  `RuntimeNestedToolService`, `LazyBusService`, and `FsCacheService` /
  `MemoryCacheService`); when extensions are disabled or omitted, no controller
  or background service is constructed while resource merging still applies
  base, package, registered, discovery-hook, filter, and optional host policy
  stages.
- Lua scripts run in `loom-script` (`mlua`) behind the `scripting` cargo
  feature: `LuaRuntimeAdapter` runs each extension in its own isolated OS thread
  and `!Send` `mlua::Lua` VM with zero shared mutable globals across extensions;
  scripts remain trusted code with host privileges (capability tokens are not a
  sandbox). WASM runtimes are deferred. Extension directories are derived by
  `extension_dirs(layout, workspace_trusted)`: `<config_dir>/extensions`, then
  `<workspace>/<state_dir>/extensions` (coding-agent: `.loom`) only when
  `trust_project` (sorted; symlinks rejected), plus installed package
  directories. `discover_lua_specs` takes an explicit `WorkspaceLayout` and
  never synthesizes a default state directory name. Loose top-level `*.lua`
  files are user-trusted synthesized extensions. Reload is orchestrated by
  `CompositeExtensionHost`: it drains outgoing bus events, runs
  `session_shutdown(reload)` while the old generation is current, cancels
  outgoing jobs, swaps the published generation and `ScopedServiceRouter`
  state, and then dispatches `session_start(reload)` against the committed
  generation. Preview uses
  the same load path with `PreviewRouter`, never publishes, and dispatches no
  lifecycle events; manifest `runtime` must be absent or `"lua"` before any
  entry executes, and nested/reentrant callbacks share the outer callback
  deadline. Lua-to-JSON conversion keeps integral floats below
  2^63 as integers without saturating 2^63 to `i64::MAX`, and rejects table keys
  that collide after stringification instead of overwriting entries. Transform
  hooks and middleware fail closed on runtime errors; notification/lifecycle
  callback errors are recorded on the extension and swallowed. Canonical hook
  events include `transform_input`,
  `transform_context`, `convert_to_llm`, `before_provider_request`,
  `after_provider_response`, `before_tool_call`, `after_tool_call`,
  `on_system_prompt`, `model_select`, `thinking_select`, `provider_headers`,
  `resource_discovery`, `request_context`, `session_before_switch`,
  `session_before_fork`, `session_before_tree`, `agent_settled`,
  `session_start`, `session_shutdown`, and agent/turn/model/tool lifecycle
  notifications. Model/thinking selection hooks can replace or reject
  selection, `provider_headers` contributes request headers, `resource_discovery`
  contributes skills/prompts/themes, `request_context` injects request-only
  untrusted context, and session-mutation hooks veto fail-closed. The Lua
  surface also exposes `loom.append_content`/`ctx.append_content`,
  `loom.models.list/get/providers`, session name/label/bookmark/generic
  metadata helpers, and flattened scope fields plus host metadata;
  `stubs/loom.lua` and `docs/lua-api.md` are kept in sync with registration
  tables by `crates/loom-script/tests/integration/lua_surface_drift.rs`.
- Packages live in `loom-packages`: sources are local directories, git
  repositories, sha256-verified `.tar.gz` archives (direct or via a static JSON
  registry index), and `[packages].registry` points at an HTTP(S) URL or a
  `file://`/`local:`/plain path index. `PackageConfig::from_layout` derives
  user and project package roots and lockfiles from the supplied
  `WorkspaceLayout` and fails closed when the layout has no user config
  directory. Installed layouts are
  `<config_dir>/packages/<name>/<version>` (user) and
  `<workspace>/<state_dir>/packages/<name>/<version>` (project; coding-agent
  uses `.loom`, and project packages are only usable and discovered when
  `trust_project` is enabled). A deterministic sorted
  `packages.lock` is written atomically per scope. Fresh installs
  auto-grant declared capabilities after host-capability validation;
  install-over-existing and updates that add capabilities fail closed unless
  consent approves exactly the added tokens (REPL `/ext` prompts; CLI
  `--approve-added-capabilities` requires the exact list). The consent baseline
  comes from re-validating the previously installed package manifest on disk,
  not from the editable lockfile capability list; missing or unreadable
  installs fail closed to an empty grant. Package commits and removals are
  serialized per scope by an in-process lock, and consent is revalidated
  against current disk state inside the commit lock. `remove` and
  `unlink_local` validate the dependency graph before saving the lockfile, and
  `rollback` restores `dependencies` and `provenance` from generation metadata
  and revalidates dependencies and capability baselines; lockfile validation
  rejects incomplete installed entries and previous-generation selection is
  deterministic without relying on `read_dir` order. Package management never
  modifies permission rules. Runtime discovery is lockfile-driven: only
  lockfile entries whose installed-tree digest verifies and whose manifest
  identity matches load, and unlocked or tampered directories are skipped with
  diagnostics. `loom-packages` stays
  language-agnostic: manifest `runtime` is a validated identifier and unknown
  runtimes are refused before entry parsing; an
  optional injected `PackageValidator` receives the validated manifest and
  package directory for runtime-specific entry checks
  (`loom_script::LuaPackageValidator` checks Lua syntax without execution,
  refuses packages declaring another runtime, and treats an absent runtime as
  `lua`). Capability validation, consent, static inspection, lockfile digests,
  and provenance metadata are trust decisions and attribution records, not a
  sandbox or OS-level confinement; installed extension code runs with host
  privileges. Archive extraction bounds expanded
  entries (10,000 raw entries including GNU/PAX extension headers, 64 MiB
  payload bytes, and a decompressed stream cap covering headers/padding); local
  sources whose canonical path contains the staging destination (for example
  the workspace root of a project-scope install) are rejected; HTTP fetches use
  120 s request / 10 s connect timeouts, a 128 MiB download cap, and follow at
  most five same-origin (same scheme, host, and port) redirects.
- Coding-agent base tools: read caps explicit limits at 2000 lines and adds a
  `continue with offset=...` hint when truncating, and detects images by magic
  bytes only (never by extension); grep applies ripgrep-style glob filters
  (no slash matches the basename at any depth, slash-anchored patterns are
  relative to the search base, `*` does not cross `/`, `**/` matches zero or
  more directories, leading `./` is stripped, leading `!` negates) and bounds
  output to 50 KiB (lines truncated at 500 chars) while glob bounds output to
  50 KiB; bash rejects zero or above-maximum timeouts before spawning; `@path`
  attachments preserve surrounding prompt whitespace and cap each file at
  20 MiB; edit and
  write are serialized in-process per canonical path (`with_file_mutation_lock`
  keyed by canonical path or nearest existing ancestor); cross-process OS file
  locking is not implemented.
- Coding-agent built-in capabilities (plan mode, delegation, `tool_search`
  metadata, MCP metadata/command registration, compaction middleware, and other
  default surface) are exposed through a built-in extension metadata layer
  backed by `loom-ext` (`builtin:*` names, source `"builtin"`); the base tools
  are read/write/edit/bash/glob/grep. The runtime owns the `tool_search` tool
  implementation, MCP session lifecycle and `/mcp` handler, extension host
  loading, and the generic session loop; coding-specific tools, hooks,
  middleware, and command handlers are wired through `RuntimeHooks`. Merged with
  Lua/package/MCP registrations, later same-name tools/commands/providers
  replace replaceable built-ins deterministically; external tools whose names
  map to a non-replaceable built-in policy entry (for example
  `tool:respond_to_coordinator`) are rejected or hidden through
  `builtin_policy::allows_external_registration`, and built-in UI entries are
  non-replaceable/non-disableable in the same policy table. Built-in tools
  declare `ToolAnnotations` (read-only tools, file-edit tools, and `bash`'s
  `shell_command_arg = "command"`) consumed by the annotation-driven
  permission policy for built-in and custom tools alike. Built-in hooks run
  before Lua hooks, built-in
  middlewares keep the established order ahead of Lua middlewares, and resource
  precedence is disk < package-bundled < extension-registered. The library
  exposes coding host assembly (`src/host/**` over `loom_runtime::RuntimeSession`);
  frontend modules under `frontend/` (`tui`,
  `connections`, `cli_args`, `repl`, `headless`, `cli`, `ext_cli`,
  `ext_commands`, `render`, `app_server`) and `main.rs` are thin frontends over
  the session API. The TUI frontend starts one in-process app server per local
  workspace over a duplex stream with the same `app_server_components` as
  `--app-server`, connects `loom-app-client`, registers coding tool and
  transcript item renderers (`coding_tool_renderers`,
  `coding_transcript_item_renderers` including `SubagentNotificationRenderer`),
  and also spawns remote
  `--connect` commands (`sh -c` on Unix, `cmd /C` on Windows) whose stdin and
  stdout carry the app-server protocol with stderr discarded. It awaits or
  aborts in-process server tasks on exit and kills/waits every spawned child so
  no task or process outlives the frontend.
- Skills are unified across disk roots, JSON discovery manifests, installed
  packages, `StaticRust`, Lua, and RPC through `loom_resources::SkillBuilder`
  into `Skill` / `SkillDefinition`:
  - **Discovery and precedence**: `loom-resources` accepts explicit
    `SkillRootSpec` (`Flat` or `Versioned { channel }` with `"stable"` channel
    preference, SemVer highest-version selection, and fail-closed broken
    selection) and incremental JSON `ManifestSpec` (`entries`/`inherits`/
    `exclude`, max 128 entries, inherit/scan depth 4, cycle/diamond safe;
    startup `FailManifest` vs reload `FailReload`). Precedence is scoped and
    layered: `Builtin < User (~/.agents < config_dir < extra < versioned <
    manifest) < UserPackage < Project ancestors < Project (.agent < .agents <
    .loom < extra < versioned < manifest) < ProjectPackage < Extension <
    Custom`. Roots are trust-gated before canonical deduplication (keeping the
    highest-precedence spec), candidates filter per `(ResourceScope,
    ResourceKind)` before override resolution so filtered higher-precedence
    entries fall back cleanly, and pure resource packages (no `entry`/`runtime`)
    load and reload independently of the extension host with single-pass
    `package_tree_manifest` per-file SHA-256 `FileIntegrity`.
  - **Validation and invocation gates**: preserves `license`, `compatibility`
    (<= 500 chars), `metadata` (scalar coercion, <= 64 entries / 8 KiB),
    `allowed-tools` (metadata only), bounded `extra` (<= 32 keys / 8 KiB),
    `disable-model-invocation`, and `disable-slash-command`; normalizes
    descriptions to a single line in S0 while rejecting control characters.
  - **Progressive disclosure & cache**: S0 rendering uses a 16 KiB budget
    (`DEFAULT_SKILLS_METADATA_MAX_BYTES`) with deterministic two-phase fair
    degradation (`full -> - <name> -> omitted`) and omits `# Skills` whenever
    `skills_enabled = false` or the `skill` tool is filtered out. `SkillTool`
    reads via `VerifiedSkillBodyReader` (symlink/confinement/1 MiB file cap/
    `frontmatter_digest` staleness/package SHA-256 checks), performs
    code-span-aware single-pass `args` expansion (`$ARGUMENTS`, `$1..$9`,
    `${N}`, `${N:-default}`, `$$`), paginates at 24,000 B on UTF-8 boundaries,
    attaches a <= 4 KiB bundle manifest on `offset == 0` (directory skills or
    inline `virtual_resources`), places the paging footer on the final line to
    cooperate with `OutputBudgetMiddleware`, and deduplicates through a
    session-owned `BoundedSkillLoadCache` (256 entries, `refresh` bypass)
    cleared on effective reloads, durable compaction (`ContextReportObserver` +
    `CompactionEnd` + `CacheClearingCompactionHandler`), microcompaction,
    branch/session switches, and fresh per child subagent and `resume_child`.
  - **Snapshots, reload, and commands**: `ResourceSnapshot` /
    `ResourceSnapshotHandle` decouples catalog updates from `ContextEpoch`
    (only `model_index_changed || skill_tool_visibility_changed` triggers
    `rebuild_agent()`). `RuntimeSession::reload_resources()` and the
    `resource/reload` RPC work with or without an extension host, enforce
    session idle (`active_cancel` checked), support `ResourceReloadPolicy::{
    Manual, BeforeTurn }`, and return `added`/`updated`/`removed`/`invalid`/
    `generation`/`diagnostics`/`model_index_changed`/`commands_changed`.
    `CommandRegistry` unifies all command listings and execution (`CommandSpec`,
    `RuntimeCommandHandler`, `&mut CommandContext`, reserved `skill:` prefix,
    collision-free aliases, preserved `CommandOutcome.output_mode`);
    `loom-coding-agent` registers `/skills list | show <name> | reload` and an
    optional user-layer dirty-flag watcher (`watcher_enabled`). Prompt
    templates support whitespace-split positional `$1`/`${N}`/`${N:-default}`
    args and run as `/<name> [args]`; `/init` asks the model to create or
    update workspace `AGENTS.md`.
- Context instruction files are loaded by `loom-runtime` using the
  coding-agent policy in `context_files.rs` and assembled into request-time
  prompt sections: `AGENTS.md` from the user resource dir
  then workspace ancestors outermost to innermost (combined 32 KiB cap,
  `[context truncated]` marker), nearest `SYSTEM.md` overrides the default
  role/guidelines sections, nearest `APPEND_SYSTEM.md` appends
  `system_append`; `ContextPromptHook` re-reads them every model call and
  symlinks/non-regular files are ignored. Workspace/ancestor `SYSTEM.md` and
  `APPEND_SYSTEM.md` load only when `trust_project`; user config-dir files and
  `AGENTS.md` follow the hierarchy regardless.
- Tool groups are configured by `[tools] active_groups` (builtin `files`,
  `search`, `shell`, `planning`; omitted means default-active groups; unknown
  names are a config error). `tool_search` activates matching groups for the
  current session only, shared across derived toolkits (`with_tool`).
- MCP lives in `loom-mcp`, not core; adapters default to sequential execution
  and leave `Tool::timeout()` unset so the client's configurable idle request
  timeout (default 120 s, reset by `notifications/progress`) owns the deadline,
  classify JSON-RPC/transport/HTTP errors, forward `notifications/progress` as
  tool updates, stream SSE responses incrementally (returning on the matching
  response without waiting for EOF), run a background stdio reader so idle
  notifications arrive, and use the server-negotiated `protocolVersion` on
  HTTP. `loom-mcp` owns the host-parameterized config loader
  (`load_mcp_file`/`load_mcp_config` over explicit user/project paths and a
  trust flag; it never derives host paths) and injectable OAuth stores:
  `MemoryOAuthTokenStore` and `JsonFileOAuthTokenStore` with endpoint bindings,
  where only a missing credential file means no token and corrupt/unreadable
  files fail closed as config errors. Closing
  or dropping an HTTP connection sends a best-effort 1 s `DELETE` carrying the
  session and protocol headers. HTTP reinitialization runs with isolated
  handshake headers and commits the new session/protocol version only after
  success, so concurrent requests keep using the previous session while the
  handshake is in flight. Null-id JSON-RPC
  error replies are delivered (stdio fails all pending requests; SSE matches
  the request stream). Text-like MCP resource blobs are base64-decoded to text.
  HTTP 401 errors preserve the raw `WWW-Authenticate` header under
  `details.www_authenticate`. Tool names exposed by `McpToolAdapter` are
  sanitized to `[A-Za-z0-9_]`, capped at 64 characters with an 8-hex sha256
  suffix when shortened, and deterministically disambiguated on sanitized
  collisions; MCP server names are validated against namespace collisions.
- `loom-runtime::mcp` owns MCP session lifecycle and `/mcp` commands with
  host-parameterized explicit config paths (`McpConfig::paths` or injected
  `McpSettings`); the runtime never derives config paths from a workspace
  layout. The coding-agent MCP facade supplies its conventional paths: user
  `<config_dir>/mcp.json` is always loaded and project
  `<workspace>/.loom/mcp.json` only when `trust_project` (project entries
  override user by name); entries set exactly one of `command` (stdio)
  or `url` (streamable HTTP) plus optional `disabled`; non-loopback URLs must
  use HTTPS and OAuth tokens are bound to the endpoint URL. Sanitized/colliding
  tool names still use the `mcp__<server>__<tool>` shape where possible; each
  server gets a deferred `mcp:<server>` group activated by `tool_search`, and
  resource-exposing servers add a synthetic sequential resource tool (renamed
  to avoid sanitized collisions). The manager connects with a 10 s timeout in
  the background or lazily via `ensure_ready()`; `/mcp
  [list|add|remove|disable|enable|reload]` edits the user `mcp.json`
  atomically, and HTTP OAuth tokens persist in `<config_dir>/mcp-auth.json`
  (mode 0600 on Unix) through a checked `FileOAuthTokenStore` wrapper;
  `save` preserves an existing endpoint binding, corrupt token files fail
  closed, and legacy unbound entries are never returned for endpoint lookups.
- Permission rules live in the user config layer only as ordered
  `[[permissions.rules]]` entries (`action`, `tool`, optional `command`/`path`
  globs, `argument_contains`, `reason`); the first matching rule wins, then the
  mode fallback and dangerous-command escalation. REPL `a`/`always` answers
  create an allow rule whose `command`/`path` is literalized with `escape_glob`,
  auto-allow matching calls in the same turn, and persist to the user config
  after the turn. The app-server `approved_always` resolution uses the
  backend's `ApprovalRecorder` to persist the same rule immediately, fails
  closed when no recorder is available or persistence fails, and retains the
  resulting `RememberedApproval` matcher so matching permission requests in the
  same runtime auto-allow before creating a pending interaction. `trust_project`,
  `permission_mode`, all `[ui]` settings, and `[packages].registry` are
  user-layer only.
- User input is a fail-closed broker seam: core defines `UserInputBroker`,
  `PendingInteraction::user_input`, and `request_user_input_with_options`;
  `InteractionKind::UserInput` carries optional structured `options` (omitted
  when empty) and the `ask_user` tool forwards its choices; text-only brokers
  compose options as `- choice` prompt lines. The `ask_user` tool errors without
  a broker; `ChannelUserInputBroker` persists the pending/resolved interaction
  like approvals, and app-server's `ProtocolPermissionBroker` serves both
  permission and user-input requests over `interaction_pending` /
  `interaction/resolve`.
- Providers (`loom-providers`) are constructed through `ProviderFactory` and
  protocol-keyed `WireAdapter` implementations registered under canonical
  `WireApi` keys (`anthropic-messages`, `openai-chat`, `openai-responses`, plus
  host-registered custom APIs). `ProviderConfig` carries `provider`, `api`,
  optional `base_url`, and an open `options` map for wire-specific settings
  (`prompt_cache`, `compat`); `ProviderSpec` adds `Option<ProviderAuthSpec>`,
  headers, client, capabilities/catalog, idle timeout, and header hooks. All
  built-in adapters are stateless, embed shared `ProviderCore` (unifying
  `provider_name` identity across all 5 sites: `name()`, emitted
  `Message.provider`, `outbound_blocks` foreign-thinking filtering,
  `ProviderRequestContext.provider` header hooks, and `effective_capabilities`
  catalog lookup, while keeping fixed wire `error_label` prefixes for
  HTTP/stream errors), and share `transport.rs` for SSE streaming, auth,
  headers, and idle timeouts.
  `ModelCatalog::builtin()` delegates to `ProviderFactory::builtin().builtin_catalog()`.
  Providers make one attempt per request and classify failures, attach HTTP
  status under `details.http_status`, support `AnthropicMessagesProvider`,
  `OpenAiChatProvider`, and `OpenAiResponsesProvider` streaming SSE, media
  capability gating, model catalog/pricing, `ProviderAuth` (`ApiKey` or `OAuth`
  with `CredentialStore` and OAuth token refresh), conditional catalog refresh
  (`refresh_from_url` with ETag/Last-Modified and 304 handling), and token
  counters (`TokenCounter`/`HeuristicTokenCounter`, plus
  `AnthropicMessagesProvider::count_tokens`). `Retry-After` parsing lives in
  `loom-providers::retry_after`. Anthropic clamps thinking below `max_tokens`,
  omits `temperature` with thinking, and round-trips `redacted_thinking`;
  OpenAI adapters derive reasoning effort from the thinking budget and
  subtract `cache_write_tokens` from inclusive input usage. OpenAI Responses
  requests are stateless (`store: false`, `include:
  ["reasoning.encrypted_content"]`, reasoning summary `auto`) and replay stored
  reasoning items from `Thinking.signature`; `OpenAiChatProvider` records the
  reasoning field name in the thinking signature and replays it, and uses
  composable `OpenAiChatCompat` switches (with `request_flavor` presets `auto`,
  `openai`, `openai-compatible`, `deepseek` kept as shorthand; explicit
  `compat` wins over `request_flavor`, which wins over lazy `base_url`
  inference, and unknown preset names fail config validation). The official
  OpenAI flavor uses the `developer` role with thinking enabled and
  `max_completion_tokens`, compatible custom base URLs keep
  `system`/`max_tokens`, and `deepseek` requests replay `reasoning_content`.
  Streaming block indices match final content order, incomplete Responses never
  execute tool calls, and cancellation interrupts header/OAuth refresh and
  error-body reads.
- Model configuration is layered: `[providers.<name>]` defines custom backends
  with `kind` `anthropic`, `openai`, `openai-compatible`, or
  `openai-responses` (or explicit `api` mapped through `WireApi`), optional
  `base_url`, `api_key_env`, `prompt_cache`, `compat`/`request_flavor`, and
  model capability/pricing entries that join the catalog; `[models.<id>]`
  overrides built-ins. `loom-runtime` validates providers through
  `validate_providers_with_factory`, builds them through `ProviderBuildRequest`
  and `build_provider`, and accepts custom factories via
  `SessionOptions::with_provider_factory` (surfaced by
  `loom_embed::EmbeddingBuilder::with_provider_factory`). `thinking` levels map
  `off`/`low` (1024)/`medium` (4096)/`high` (8192) and clamp the budget below
  `max_tokens`; `max_tokens` defaulting checks effective `WireApi::AnthropicMessages`
  rather than `kind == "anthropic"`. Prompt caching for Anthropic follows
  explicit `prompt_cache` (provider then top-level config) and otherwise the
  model's catalog `prompt_caching` capability; OpenAI kinds do not consume the
  flag. `/cost` and app-server snapshot `usage` price
  `loom_session::usage_totals` via catalog pricing.
- App-server protocol invariants: strict JSON-RPC 2.0 with snake_case fields
  over LF-only line framing (4 MiB default frame limit, no batches); domain
  error codes `-32001..-32008` with `error.data = LoomError`; runtime failures
  travel as `session/event` notifications (`{session_id, log_epoch, seq,
  event_id, timestamp, event}` where `seq` counts persisted durable events only
  and transient `tool_update` events carry the current durable `seq` without
  advancing it, plus in-memory journal and snapshot fallback) — never as
  JSON-RPC error responses.
  `loom-protocol` depends only on `loom-core` contracts (+ serde/thiserror and
  optional tokio `io`); `loom-app-server` depends on core/protocol/session, not
  on the coding agent.
- App-server serves the 43 protocol request methods through a connection
  `MethodHandler` registry (`handlers/registry.rs`), including control (`model/list`,
  `session/list`, `session/set_model`, `session/set_permission_mode`,
  `session/set_thinking`, `session/fork`, `session/tree`,
  `session/history`, `session/switch_leaf`, `session/set_name`,
  `session/delete`, `session/unsubscribe`, `session/read`, `session/continue`),
  commands (`command/list`, `command/run`, `command/complete`), standalone
  resources (`resource/reload`, not gated on `BackendCapabilities::extensions`),
  extensions (`extension/list`, `extension/reload`), capability-gated boards
  and artifact listing (`board/*`, `artifact/list`), workspace file search
  (`files/search`, `files/search/cancel`), trigger completion (`trigger/list`),
  and extension UI resolution (`extension/ui/resolve`). Built-in handlers are
  registered first and merged with host handlers from
  `ServerConfig::with_method`; a custom handler with a built-in name replaces
  the built-in, and handlers return `MethodOutcome::Result(Value)` or
  `MethodOutcome::Responded` after streaming their own response and
  notifications. Control, resource, and command/extension mutations go through
  `SessionBackend` hooks (or `CommandFacet`/`ExtensionFacet`) and require an
  idle session; `command/list`/`extension/list` are read-only and load on
  demand. `command/list` returns `{commands, diagnostics}` where descriptors
  carry `name`, `description`, origin hint `kind` (`extension`, `skill`,
  `template`, `builtin`), optional `source` and `argument_hint`,
  `output_action` (`display` or `submit_to_model`), optional generic `action`
  (`pick_model`, `pick_session`, `pick_thinking` with options, `pick_fork`,
  `pick_tree`, `attach`, `show_usage`, `new_session`, `rename_session`,
  `compact`, `inspect_subsessions`, `jump_pending_approval`, `inspect_board`,
  `inspect_artifacts`), `hidden`, `overrides_local`, optional `aliases`,
  `has_completions`, and optional `keybinding_hint` (`KeybindingHint`, advisory
  only);
  clients branch on `output_action`/`action` rather than `kind`, and `loom-tui`
  suppresses non-overriding server aliases that collide with client-local
  commands. `command/run` returns `CommandRunResult { output, command?,
  output_action }`, refreshes cached commands and diagnostics, and emits a
  transient `SessionEvent::CommandsChanged` when the command catalog changed;
  `command/complete` returns `CommandCompleteResult { items, truncated }`
  (reusing `TriggerItem`, lock-free of active turns);
  `resource/reload` returns `ResourceReloadResult { added, updated, removed,
  invalid, generation, diagnostics, model_index_changed, commands_changed }`
  and emits transient `commands_changed` when applicable; `extension/list`
  returns the generation and extension metadata/errors; `extension/reload`
  returns `{reloaded, diagnostics}` and surfaces reload errors instead of
  swallowing them.
  `ServerConfig::with_capabilities(BackendCapabilities)` (defaults enable every
  capability and all four media kinds; `BackendRequest.capabilities` passes the
  connection capabilities to backend factories) selects advertised capabilities
  and dispatchable methods: `supports_method` gates plan, commands, extensions,
  files search, and attachments/artifact methods plus host `MethodGate` /
  named-capability gates on custom methods, dispatch rejects disabled or
  unknown methods with `-32601`, and `initialize` advertises
  `protocol_version` (1), `api_version`
  (`loom_protocol::EXTENSION_API_VERSION`, 1), `capabilities` (attachments,
  streaming flags, media, steering, compaction/retry event flags, `methods` as
  `advertised_methods()`: registered built-ins in `methods::ALL` order plus
  sorted custom names filtered by capabilities and gates, `durable_journal` only
  when enabled and a journal directory is configured, `ui_descriptors` slots
  when enabled, `ui_rich_documents`/`ui_resources` gated by `ui_descriptors`,
  host `permission_modes` names, and `approval_recorder`),
  and optional `workspace` (`WorkspaceInfo { root, name? }`, set via
  `ServerConfig::with_workspace`; coding-agent `app_server_components` reports
  the workspace path and directory basename, and unset servers omit the field).
  `session/create` and `session/load` accept optional `cwd` (passed to the
  backend factory as `BackendRequest.cwd`).
  Snapshots carry `info: SessionInfo` (`#[non_exhaustive]`, every field
  optional: name, model, permission mode, thinking level, optional context
  usage, and `metadata: BTreeMap<String, Value>` host-defined values; absent or
  empty fields are omitted; `session/plan` and `SessionInfo.plan` /
  `SessionPlanState` have been removed). Snapshots also carry `themes`
  (`Vec<ThemeDescriptor>`, updated via transient `SessionEvent::ThemesChanged`)
  and `pending_ui_prompt_count` (updated via transient
  `SessionEvent::UiPromptStateChanged`), and `pending_interactions` surfaces
  durable `EntryKind::SuspensionRecord` entries for resumption via
  `interaction/resolve`. `messages: Vec<SnapshotMessage { entry_id?, message
  }>` is capped to the
  newest `SNAPSHOT_MESSAGE_LIMIT` (200) persisted projected messages plus
  pending synthesized messages without `entry_id`, `history_cursor` naming the
  oldest included persisted message when older ones exist, plus
  `usage: Option<SessionUsageSummary>` refreshed from the backend; older pages
  come from `session/history` (`before_entry_id`, `limit` default 100, max 500,
  chronological projected persisted transcript excluding pending messages, no
  events, read-only during active turns). Visible metadata changes emit
  `state_changed`.
  `ContextUsage` rides `info.context`, assistant `message_end`, `turn_end`, and
  successful manual `compaction_end`; `session/list` entries include
  `updated_at` (Unix ms), latest branch `model`, and optional generic
  `relationship: SessionRelationship { parent_session_id?, kind? }` populated by
  the host `SessionListDecorator` (coding-agent sets `kind = "subagent"`),
  sorted newest first.
- Extension custom UI is server-initiated bounded data: `extension/ui/show`,
  `update`, and `close` notifications carry validated `UiDocument` trees
  (bounded bytes/nodes/depth/text/ids, http(s)-only links, scalar response
  values), and clients answer with idempotent `extension/ui/resolve { session_id,
  request_id, action, values? }` -> `{ request_id, resolved }`. A connection
  enables it with `initialize.capabilities.extension_ui: true`; without the
  capability broker `show` fails immediately with `-32602`
  (`extension_ui_unsupported`) and no pending state or notification.
  `ExtensionUiBroker` (`show`/`update`/`close`/`wait`/`close_session`) is
  installed per runtime through `SessionBackend::set_extension_ui_broker` and
  keeps its own lock-free-of-backend registry so a backend can wait from command
  or turn execution while `extension/ui/resolve` completes without taking
  backend/runtime locks. Waits time out after `ServerConfig.extension_ui_timeout`
  (default 300s), emit `close` with reason `timeout`, and fail with a structured
  timeout error; session cancel/delete, extension reload, and connection shutdown
  close pending requests with `close` notifications and cancelled waiters.
  `ui://` resource declarations are session-scoped declaration metadata held
  per session, validated and capability-filtered, and cleared on session close,
  delete, unsubscribe, extension reload, and connection shutdown; there is no
  cross-session leakage, message channel, or resource rendering path.
- Extension-facing custom UI contracts live in `loom-ui-contract` and
  `loom-ext::abi`: `UI_REQUEST = "ui:request"` is part of
  `STANDARD_CAPABILITIES` (loose scripts receive it automatically, package
  manifests must declare it, and package consent treats it like other tokens);
  `loom-ui-contract` owns the single shared `UiDocument`/`UiNode`/
  `UiListItem`/`ExtensionUiAction`/`ExtensionUiResponse` schema used across
  `loom-ext`, `loom-protocol`, `loom-app-server`, `loom-app-client`, and
  `loom-tui`; and `loom_ext::abi::UiBrokerBackend` (`show`/`update`/`close`/
  `wait`/`declare_resource`/`withdraw_resource`) with `ExtensionUiRequest` and
  `ExtensionUiHandle` is the host seam wired into `ScopedUiService` behind
  `ScopedServiceRouter`. `ScopedServiceRouter` and `ScopedUiService` validate
  `ui:request`, current generation, broker presence, URI extension ownership,
  and handle ownership before broker calls (missing capability -> `Permission`,
  missing broker -> `Config`, stale generation -> `InvalidRequest` with
  `stale extension generation`, foreign handle -> `InvalidRequest`). `loom-script`
  exposes `ctx.show_ui(document)`, `ctx.update_ui(handle, document)`,
  `ctx.close_ui(handle, reason?)`, `ctx.wait_ui(handle)`, and blocking
  `ctx.request_ui(document)` on tool, command, hook, event, and middleware
  context tables; hooks/events receive the context table as a second Lua
  argument. Documents are `UiDocument` JSON-shaped Lua tables (empty Lua tables
  normalize to empty arrays in list fields), and handles/responses round-trip as
  tables. `loom-runtime` stores the UI
  broker in a session slot installed through
  `UiFacet::set_extension_ui_broker` (exposed on `SessionBackend`);
  `RuntimeUiBrokerBridge` implements `loom_ext::abi::UiBrokerBackend`, reads the
  slot at call time, converts types via `loom-ui-contract`, binds
  session/extension/generation/request ids, and fails immediately with a
  structured `Config` error when no broker is installed. The app-server can therefore install its
  `ProtocolExtensionUiBroker` after session creation, headless/direct sessions
  fail closed without hanging, and reloads keep the adapter attached while
  stale generations fail before any broker call. No protocol methods are added.
  The line REPL installs `ReplUiBroker` in `run_repl_with_lines_mode` before
  processing commands and clears it on exit; headless and direct sessions still
  have no broker and fail closed immediately. The broker implements
  `loom_app_server::ExtensionUiBroker` by queueing commands to `ReplUiPump`,
  which runs on the REPL task and shares the REPL's own input line stream and
  output writer, so no lock is held across line I/O and extension UI works both
  while a command future is awaited and during a turn. Documents are validated
  with the protocol validator; title/text/list/progress render sanitized and
  bounded without terminal escapes, and interactive confirm/select/input fields
  (including those nested in rows and forms) are prompted sequentially in
  traversal order, accepting `y`/`yes`/`n`/`no`, 1-based numbers or exact
  options, and blank defaults, re-prompting on invalid answers; values use
  protocol scalar types keyed by control id. Input hints render as
  `hint: ...`, `secret` input is not masked, and `multiline` input is read as a
  single line. A trimmed `:cancel` line cancels the active request with
  `action = cancelled` and empty values; end of input cancels all pending and
  queued requests and cancels later ones immediately, so no wait can hang.
  Documents without interactive nodes stay pending until `wait`, which resolves
  them as `submitted` with empty values; `update` re-renders the pending
  document (notice plus first prompt), resets collected values, and wakes a
  waiter if the updated document is static; `close` and `close_session` fail
  waiters with a `Cancelled` error and clear the display. REPL exit fails any
  pending requests and rejects new ones.
- TUI extension custom UI: the coding-agent TUI connects with
  `ClientConfig::with_extension_ui(true)` while headless and REPL connections
  keep their existing capabilities; external `loom-tui` callers opt in through
  the same `ClientConfig` builder. `AppState` accepts `ExtensionUiShow`,
  `ExtensionUiUpdate`, and `ExtensionUiClose` only for the current session and
  ignores malformed documents, unbound request ids, and late events after
  resolution or session switch. `show` pushes an `ExtensionUi` entry onto the
  shared modal stack and records the pending request; `update` replaces the
  document while preserving values and focus for controls with matching ids and
  type (dropping focus to the first control when the focused one disappears);
  `close` removes the modal without resolving. Enter submits scalar values
  keyed by control id (select option string, confirm bool, input text; forms
  and rows contribute their nested fields), Esc cancels with empty values, and
  either action closes the modal and emits `Effect::ExtensionUiResolve` carrying
  the request's explicit session id so session switch/reload can cancel pending
  requests for the outgoing session after the active session has changed.
  Resolve RPC errors are reported; an idempotent `resolved: false` response is
  ignored. Controls are traversed in document order; Tab/Shift+Tab move focus,
  arrows adjust select/confirm values or edit the focused input through the
  shared composer (Alt+Enter inserts a newline only in multiline inputs, paste
  goes to the focused input with newlines flattened for single-line fields),
  and PageUp/PageDown/Home/End scroll long documents. The renderer in
  `view/extension_ui.rs` produces a `ModalView` for both fullscreen and inline
  modal composition: sanitized wrapped text with links shown as URL text, list
  rows, bounded progress bars, select/confirm markers, composer-backed inputs
  with secret fields masked by cell width, side-by-side or stacked rows, and
  bounded truncation/scroll without terminal escapes; focused controls use the
  selection style. A `show` queues one `ExtensionUiWait` notification per
  request id using the document title, first text node, or first control label,
  and focus loss flushes pending extension UI waits alongside pending
  interactions; updates, closes, and resolved requests never notify.
- Workspace file search (`loom-app-server::search` and `handlers/files.rs`)
  runs on demand with no persistent index and no session, using
  `ServerConfig.workspace.root` as the boundary (`-32003` when unconfigured or
  not a directory). Traversal runs on a blocking worker thread with bounds of
  50,000 entries, depth 32, and 2 seconds, skips symlinks, `.git`,
  `node_modules`, `target`, any `ServerConfig.ignored_search_names` (the
  coding-agent passes its layout state directory name, `.loom`), and hidden
  entries unless the query starts with `.`, and applies workspace and nested
  `.gitignore` rules (negation, anchors,
  directory-only patterns, `*`/`?`/`**` globs) without reading file contents.
  Matching is a case-insensitive subsequence with basename/prefix scoring and
  character `indices` into workspace-relative `/` paths; results are sorted by
  score then path and bounded by `limit` (default 50, max 200, query max 512
  bytes). Per-connection `ConnectionState.searches` tracks active ids as
  cancellation tokens; `files/search/cancel` removes and cancels a token,
  duplicate active ids are rejected with `-32003`
  (`details.reason: "search_already_active"`), completed or failed searches
  clean up via a drop guard, and connection shutdown cancels all active
  searches.
- App-server durable journal is opt-in via `ServerConfig::with_journal_dir`
  (`<dir>/<session_id>.jsonl` + `<session_id>.epoch`;
  bounded by `max_journal_events` with atomic rewrite, malformed tail truncated
  and rewritten). Durable `seq` counts persisted journal events only; transient
  `tool_update` events stream with the current durable `seq` without advancing
  it and are never journaled or counted in replay coverage. `session/subscribe`
  and `session/resume` replay only when `log_epoch` matches and contiguous
  durable seq coverage is retained, otherwise return a fresh snapshot with
  `replayed: false`; clients treat the subscribe snapshot as authoritative on a
  gap or epoch change even when `replayed: true`. Loading or subscribing pauses
  an active turn (ack/release pause protocol) before building snapshots and
  replaying so queued `message_end` events cannot duplicate events already in
  the snapshot. `session/delete` sets a deleting tombstone that blocks
  concurrent reloads and prompts, cancels/awaits the turn task, removes staged
  session uploads, and removes storage and journal files only on success;
  request tasks are tracked in a `JoinSet` and background wake/child tasks are
  drained with bounded awaits before abort on shutdown, and shutdown clears
  queued work, cancels active turns, and awaits/aborts turn tasks with a
  bounded wait before serving returns. `session/unsubscribe` removes the
  connection-scoped runtime
  registration, rejects `-32003` while a turn or compaction is active, marks
  the runtime unsubscribed so later emits are dropped, closes pending
  extension UI with reason `"unsubscribed"`, leaves persisted pending
  interactions unresolved, closes the runtime's journal handle without
  deleting files, and returns `unsubscribed: false` for ids not registered on
  that connection; a later load/subscribe creates a fresh runtime. The
  translator synthesizes `agent_end` when a backend run returns `Ok` without
  one and resets per-turn usage/stop_reason at
  `turn_start`, translates `AgentEvent::Custom` to `SessionEvent::Custom`, and
  preserves `ToolResult.structured_output`. The reference CLI `--app-server`
  enables the journal under
  `.loom/sessions/journal` together with the file session store and model
  catalog.
- Frontends: the `loom` binary opens the `loom-tui` terminal UI by default only
  when stdin and stdout are both terminals and none of `--repl`, `--app-server`,
  `--print`, `--help`, or `--version` is set; `--repl` or redirected streams
  fall back to the line REPL, and `--resume`, `--model`,
  `--permission-mode`, and `--ui-mode` apply to both interactive paths. In the
  TUI, repeatable `--workspace <dir>` options open local connections in listed
  order and repeatable `--connect <command>` options open remote app-server
  connections in listed order; with neither, one local connection serves the
  current directory, and `--connect` without `--workspace` adds no implicit
  current-directory connection. Each local workspace loads its own layered
  config with CLI overrides, and presentation settings resolve once from the
  first local config (or user config for remote-only launches). `--resume`
  applies only to the first connection; `--model` sets the local config model
  and connection model override on every connection. `--print`, `--app-server`,
  `--repl`, and `loom ext` accept at most one `--workspace` and reject
  `--connect`. The
  display mode follows `CapabilityProfile::preferred_mode`: known-good local
  terminals default to fullscreen, while SSH, multiplexers, unknown, and
  limited terminals default to inline; user-layer `[ui] mode` and `--ui-mode`
  (`fullscreen`/`inline`/`auto`) override detection. Inline mode leaves the
  normal screen intact, commits finalized transcript rows once to native
  scrollback, and redraws only a bounded live region for streaming content,
  composer, footer, palette, and modals; `/display` switches between inline
  and fullscreen when no dialog is open and no turn is active. `loom-tui` talks to the
  coding-agent runtime only through `loom-app-client` over the app-server
  protocol (in-process duplex in `loom`) and never depends on
  `loom-coding-agent`; it depends only on `loom-protocol`/`loom-app-client`,
  never on `loom-core`. `loom-protocol` stays wire-only with no client runtime,
  and `loom-app-client` depends only on `loom-core`/`loom-protocol`. Extension
  custom UI notifications are delivered as typed `ClientEvent::ExtensionUiShow`,
  `ExtensionUiUpdate`, and `ExtensionUiClose` variants with unknown methods
  falling back to `ClientEvent::Notification`, and clients opt in with
  `ClientConfig::with_extension_ui(true)` (the coding-agent TUI enables it;
  headless does not) and answer through `AppClient::extension_ui_resolve`. The TUI enables raw mode and bracketed
  paste in both display modes, enters the alternate screen only in fullscreen
  mode, restores the terminal (and leaves the alternate screen only when
  active) on normal exit, error, or panic hook, and resolves `[ui] theme` and
  `[ui] mode` before entering the terminal.
  Terminal notifications follow resolved settings from `RunOptions`: the
  capability profile gates focus reporting, OSC 777/OSC 9/BEL selection, and
  tmux/screen DCS passthrough; `mode = "off"` disables notifications, focus
  reporting, and passthrough; an explicit `method` forces that capability even
  on conservative profiles; explicit `passthrough = "on"` wraps tmux/screen
  only (never zellij). Pending interactions (approvals, `ask_user`, and the
  reusable extension-UI wait hook) and agent completion/error/max-turns queue
  notifications from `AppState`; cancellations, reconnects, and ordinary
  events never notify. The default `unfocused` condition requires known lost
  focus (unknown/focused suppresses unless `condition = "always"`), and one
  notification is delivered per interaction id and per agent run. The runner
  drains queued notifications between frames through the sanitized,
  bounded `TerminalOutput` arbiter; OSC 99 is never emitted. Focus reporting
  is enabled only when the resolved profile supports it and disabled on
  restore, suspend, and panic restore.
  Mouse input is converted from crossterm down/up/drag/moved/wheel events with
  modifiers carried on `TermInput`; selection handles left-button events.
  Mouse reporting is enabled only in fullscreen mode when the resolved profile supports
  `mouse_reporting` and `[ui] mouse` is not `off` (`auto` follows the profile,
  `on` forces the capability), and is disabled on restore, suspend, reenter,
  panic restore, and fullscreen-to-inline transitions. Inline mode never
  captures mouse input, so terminal-native selection works and selection/copy
  actions reject with a status hint. In fullscreen mode the app owns a
  character/word/line transcript selection anchored by cell id, rendered line
  index, and character offset over cached rendered lines, so it stays stable
  across redraws, scrolling, and viewport changes. Left click/drag selects,
  double-click selects a word (grapheme-aware), triple-click selects a line, a
  drag outside the transcript viewport auto-scrolls one row per drag event,
  and the mouse wheel scrolls the transcript viewport by three rows only while
  over the transcript in fullscreen. Selection is cleared on session
  switch/reload/snapshot replacement, mode switch, and search open. Selected
  text is extracted from rendered cell lines joined with newlines, sanitized,
  and bounded to the clipboard payload limit; visible rows highlight it with
  `theme.selection` after search highlighting so search match modifiers remain,
  and snapshots without a selection are unchanged. `[ui] copy_on_select =
  true` emits a copy effect on mouse release when the selection is non-empty.
  Keyboard select mode (`Action::EnterSelectMode`, `F2` default in the
  transcript context) enters a fullscreen cursor over transcript rows without
  mouse capture; arrows move (Left/Right by grapheme), PgUp/PgDn/Home/End and
  `g`/`G` jump, `v` toggles a selection anchor, `y`/Enter copy, and Esc exits,
  with a footer hint and cursor highlight. Select mode captures keys so the
  composer is untouched while modal, palette, file-search, and search handlers
  keep precedence; empty transcripts are a no-op and inline mode rejects with
  a hint. `Action::CopySelection` (`copy_selection`, `F4` default in the
  transcript context) copies the current selection; the runner queues
  `Effect::CopySelection(text)` and drains requests between frames through the
  serialized output arbiter's OSC 52 write-only, bounded
  `TerminalSession::copy_to_clipboard` path, setting a status hint for the
  `ControlOutcome` (copied, unsupported, too large, empty, or rejected)
  without writing a transcript notice.
- TUI shell tabs and connections: `Connection` is the workspace boundary
  (independent `AppClient` and event stream); `run_tui_shell` opens one tab per
  connection and routes events and RPC outcomes by connection and session id,
  while `run_tui` wraps a single `default` connection. A connection with an
  empty workspace takes the initialized `WorkspaceInfo.root` (falling back to
  its label or id), and one with an empty label takes `WorkspaceInfo.name` or
  the root; local connections use `local-N` ids and remote ones `remote-N`
  with a truncated command label. Each tab owns an
  independent `AppState` (transcript, composer, search, modals, pending
  interactions, extension UI, notifications); switching tabs only changes
  focus, keeps background tabs subscribed, marks them unread, treats them as
  unfocused for notifications, and emits queued notifications from every tab
  between frames. Opening a session already open on the same connection
  focuses that tab instead of duplicating it. Tab actions are global and
  rebindable (`new_tab` Ctrl+N, `close_tab` Alt+W, `next_tab` Alt+Right,
  `previous_tab` Alt+Left); the runner intercepts them unless select mode is
  active or a higher-precedence context binds the key. The tab bar renders in
  fullscreen and inline views only when at least two tabs exist, showing the
  session label, connection label, active selection, unread `*`, and
  `(disconnected)` marker. Closing an idle tab unsubscribes and keeps the
  session; closing a busy (running or compacting) tab opens a confirmation
  modal choosing cancel-run-then-close or leave-running, and a detach watcher
  retries the idle-only `session/unsubscribe` when the turn or compaction
  ends (reopening the session drops the watcher). A connection owned by the
  process disconnecting is fatal (`TuiError::Client(Disconnected)`) so the
  terminal is restored and the error reported. Remote `--connect` connections
  attach a reconnector that kills and waits for the previous child before
  spawning a fresh shell command with the same line.
- Remote connection reconnect: `Connection::with_reconnector` attaches a
  `Reconnector` factory and `ReconnectBackoff` (default initial 500 ms, max
  10 s) for duplex-stream connections. A lost reconnectable connection keeps
  its tabs, shows `(disconnected)` and a reconnect hint, drops detach
  watchers, and retries `reconnect` plus `initialize` with exponential backoff
  in abortable tasks; quitting cancels retries. On success the fresh client
  replaces the old one for the shell and effect worker and each tab on the
  connection resubscribes with its stored cursor via `session/subscribe`:
  the returned snapshot is authoritative for the cursor and transcript
  regardless of `replayed` (rebuilding pending interactions/modals and
  preserving the composer), and buffered live events apply after it; a cursor
  gap or epoch change reloads from that snapshot. Events are buffered per tab
  while that tab is resubscribing; a
  finished tab resumes live events immediately even if sibling tabs are still
  resubscribing. Effects for a disconnected or resubscribing tab fail
  immediately with a protocol error instead of queueing, prompts in flight
  are never auto-resent, and `session_not_found`/`invalid_params` during
  resubscribe report an error and leave the tab marked disconnected; transport
  failures restart the reconnect loop. Reconnect itself emits no notification.
- TUI layering and `loom-app-client` contract: `loom-tui` separates terminal
  engine/drawing (`term`, `frame`, `width`, `input`, `theme`), renderers
  (`markdown`, `highlight`, `diff`, `tool`, `slash`, `view`, `transcript`),
  and app logic (`app` state/effects/modal keys, `run` async runner); the
  runner only receives `AppClient` + `EventStream` and drives effects through
  typed client methods. Domain commands and presentation fields are
  descriptor-driven: server `CommandInfo` descriptors carry `output_action`,
  optional generic `action` kinds, `hidden`, `overrides_local`, `source`, and
  `argument_hint`, and the frontend implements only those generic actions plus
  local terminal controls (`display`, `keymap`, `vim`, `help`, `quit`);
  footer/status slots, thinking options, and side-panel targets come from
  `UiDescriptors` and `SessionInfo.metadata` (`footer`, `thinking_levels`,
  `side_panel`), and host-registered `TranscriptItemRenderer`s classify custom
  transcript items so the frontend knows no domain notification text.
  `loom-app-client::connect_stream` splits a duplex
  stream, spawns reader/writer tasks, surfaces protocol errors as
  `ClientError`, exposes `initialize`, session
  create/subscribe/unsubscribe/load/resume, control/command/extension/history
  methods, workspace file search
  (`files_search`/`files_search_cancel`), interaction resolution, extension UI
  typed events and `extension_ui_resolve`, and attachment upload; callers must
  subscribe with the snapshot cursor before consuming
  live events. The `pick_tree` server action opens the session entry-tree
  picker over `session/tree` and `session/switch_leaf`: Enter switches the leaf
  without a summary, `s` switches with a branch summary, and `f` forks at the
  selected entry; load and switch errors keep the picker open with the error
  reported, stale session results are ignored, and a successful switch or fork
  closes the picker and reloads the transcript. The `pick_fork` action keeps
  its fork-point picker.
  Fullscreen transcript search maps `Ctrl+F` (`Action::FindInTranscript`)
  globally; inline mode rejects it with a status hint directing the user to
  terminal search, and modal/palette/file-palette keys keep precedence.
  While active, `Context::Search` captures all ordinary typing, Backspace,
  Enter/next (`FindNext`), Shift+Enter or BackTab/previous (`FindPrevious`),
  and Esc/close without leaking input to the composer; both actions are
  configurable and reported by `/keymap`. Search is literal (no regex),
  smart-case (case-sensitive only when the query contains uppercase),
  covers every cell's persisted content including thinking and collapsed tool
  output, and stores width-independent character ranges over cell text. The
  search bar replaces the footer with the query, current/total match position,
  history loading, or exhausted no-match state; visible matches are subtly
  underlined and the current match is emphasized, while hidden matches in
  collapsed tool cells or thinking mark the visible cell. Navigating selects
  an ordered match and scrolls its rendered row into view (leaving follow
  mode), wrapping only among loaded matches. When no loaded match exists and
  `Snapshot.history_cursor` is set, the app emits `Effect::LoadHistory
  { before_entry_id }`, which calls `AppClient::session_history` and returns
  `RpcOutcome::History`; pages are prepended chronologically without
  renumbering live streaming cells, cross-boundary tool results merge into the
  existing tool cell, the tool index rebuilds, history matches recompute, and
  the viewport anchor stays stable. Loading is deduplicated, non-advancing
  cursors mark history complete, stale results from session switches/reloads
  or wrong cursors are ignored, and search state clears on switch/reload.
  `@` workspace file search opens a popup over the transcript in both
  fullscreen and inline live regions for a token at the composer cursor (`@` at
  the start or after whitespace, non-whitespace query up to the cursor). Query
  changes debounce on animation ticks, cancel any in-flight search, and ignore
  stale search ids/queries; `files/search` and `files/search/cancel` effects run
  on concurrently spawned tasks instead of the ordered mutation worker so a
  cancel never queues behind an in-flight search, and the runner aborts and
  joins them on exit. The popup highlights matched path character indices,
  selects with Up/Down, renders loading/empty/error/truncated states, and keeps
  search errors out of the transcript. Tab/Enter replace the `@query` range
  with `@path ` in one undo step; accepted paths may contain spaces (the typed
  query cannot); Esc dismisses the popup without cancelling a running turn.
  Tests use `loom_tui` snapshot/`TestBackend`-style frame checks
  for rendering and a `portable-pty` + `vt100` + wiremock end-to-end test in
  `loom-coding-agent` (redirected streams also exercise the line REPL
  fallback) with temp HOME/config/workspace and per-command env so the parent
  process environment is untouched.
- Headless `--print`/`-p` runs one turn with fail-closed approvals, defaults to
  `--output-format text`, emits one `SessionEventParams` JSON line per event in
  `json` mode, resumes an existing session via `--session`, and exits 0 only on
  `completed` (1 for runtime/config/other end reasons, 2 for CLI usage
  errors); it cannot be combined with `--app-server` or `--resume`. A prompt
  starting with `/` resolves through `CommandRegistry`: `Display` commands
  print output without calling the model (text output plus newline, or JSON
  `{"type":"command_result","name","output"}`), while `SubmitToModel` commands
  (skills, prompt templates, `/init`, `submit_to_model` extension commands)
  expand and submit to the model (empty `SubmitToModel` output completes
  without calling the model).
- Packages are managed from the REPL with
  `/ext list|search|install|remove|update ... [--project]` and from the CLI
  with `loom ext list|search|install|remove|update ... [--project]
  [--workspace DIR] [--approve-added-capabilities <tok,...>]`. Interactive
  consent approves exact added capabilities; non-interactive calls fail closed
  unless the exact added tokens are approved.
- Libraries only emit `tracing` debug spans (`agent.run`, `agent.turn`,
  `model.call`, `tool.call`, `provider.request`); hosts install any
  subscriber or exporter. `loom-evals` scenarios under `evals/` run offline
  through `loom_testing::ScriptedProvider` and built-in `echo`/`fail` tools with
  TOML expectations (`final_text_equals`, `final_text_contains`, `tool_calls`,
  `tool_error_count`, `request_count`, `end_reason`).
- App-server approvals are persisted pending interactions, not reverse-RPC:
  the broker persists `PendingInteraction` before emitting
  `interaction_pending` (persistence failure denies); `interaction/resolve` is
  idempotent (`resolved`/`already_resolved`/`unknown`); cancel/turn-end denies
  pending interactions with reason `"cancelled"`; load/resume resolves stale
  pending interactions from a prior process with reason `"session resumed after
  interruption"` before returning the snapshot.
- Attachments upload in bounded base64 chunks (20 MiB max, 512 KiB decoded per
  chunk, ≤64 chunks, sha256 verified, idempotent begin/chunk) and commit into
  the blob store; every wire `ref` field carries the full `ArtifactRef` object.
- Backpressure never drops events: the connection has one bounded outbound
  queue (default 1024) shared by responses and notifications; the session event
  producer holds its state lock across the awaited enqueue, and the turn task
  stops polling the agent future while awaiting enqueue space.
- Plan mode is a pure coding-agent `NativeExtension`
  (`crates/loom-coding-agent/src/builtins/plan_ext/`) built exclusively on
  public `loom-ext` ABI seams: tools (`enter_plan_mode`, `exit_plan_mode`,
  `write_plan`), hooks (`tool_loadout`, `before_tool_call`, `on_system_prompt`,
  `request_context`), input admission predicate (`plan_mode_active`),
  persistence via `SERVICE_SESSION_LOG` (`ExtensionState`), `SERVICE_UI` footer
  descriptor (`UiDescriptor`) + `UiDocument` modal, `/plan` slash command, and
  `ext/plan/{status,toggle,view}` RPC methods. There is zero plan coupling in
  harness crates (`session/plan`, `SessionInfo.plan`, and `RuntimeHooks::plan_state`
  were removed). PA contracts and `loom-pa` are not part of this
  workspace; personal assistants are a separate project that consumes the
  harness crates.

- Extension ecosystem contracts (`loom-ext`, `loom-script`, `loom-runtime`,
  `loom-coding-agent`):
  session mutation hooks (`session_before_switch/fork/tree`) veto fail-closed
  and are serialized by `loom-runtime`; guarded session operations
  (`session:control`) queue and apply at safe points after extension/generation
  recheck; the inter-extension bus (`event:subscribe`/`event:publish`)
  is ordered, best-effort, and non-durable through the runtime `ExtensionBusSink`
  worker; ephemeral state is generation-bound
  and resets on reload/session change; the runtime cache sink stores entries
  under `<state_dir>/cache/extensions` (coding agent: `.loom`); host jobs carry
  `JobInfo` metadata, enforce per-branch idempotency on a stable branch identity
  across resume, write durable `loom:jobs` records, cancel on
  reload/disable/fork, and recover abandoned starts on resume.
- Tool ecosystem (`loom-core`, `loom-runtime`, `loom-script`, `loom-coding-agent`):
  `ToolExposure`/`ToolAnnotations`/namespace/default_active metadata stays out
  of `ToolDefinition`; `ToolAnnotations` fields (`read_only_hint`,
  `destructive_hint`, `idempotent_hint`, `open_world_hint`, `file_edit_hint`,
  `shell_command_arg`, `path_arg`) travel from `ToolSpec`/`Tool` into `PermissionRequest`,
  approval interactions, permission rules, accept-edits/read-only fallbacks,
  dangerous-command extraction, and coding-agent plan/always-allow decisions as
  advisory hints enforced by the permission layer (providers never see them);
  `path_arg` selects path-rule targets with a `path` fallback and is preserved
  through Lua metadata/hook serialization.
  `ToolLoadout` + `Hook::tool_loadout` compute per-turn
  active/user-visible tools while host ceilings only narrow; `ToolOrigin` is
  host-stamped (`builtin`, `extension:*`, `package:*`, `mcp:*`);
  `builtin_policy::allows_external_registration` blocks external tools from
  replacing or hiding non-replaceable built-ins while replaceable built-ins
  keep deterministic override behavior; runtime-owned `tool_search`
  activates groups/namespaces/deferred tools; typed tool hooks revalidate
  rewrites and support block/replace; `ToolResult.structured_output` is exposed
  separately; nested `ctx.execute_tool` uses bounded depth/records, unique call
  ids, cancellation, origin attribution, and a reentrant Lua actor bridge.
- Extension UI (`loom-protocol`, `loom-app-server`, `loom-ext`, `loom-tui`):
  bounded status/widget/header/footer/toast descriptors and message/entry/tool
  render descriptors require plain-text fallbacks and negotiate client slots
  (`extension_ui` bool or `{slots, rich_ui, ui_resources}`); snapshots hydrate
  and `SessionEvent::UiDescriptors` replaces state; optional `ui://` resources
  are session-scoped declaration metadata validated for CSP/permissions and
  cleared on session close/reload, with no cross-session leakage, message
  channel, or rendering path; the harness ships no HTML/JS renderer and TUI
  advertises no rich UI.
- Model/provider and session/resource extensions: catalog overlays/virtual
  models/introspection live in `loom-providers`; selection and per-request
  header hooks run fail-closed through `RuntimeSession`; API-key/OAuth stores
  are injectable; provider header hooks reach adapters; `SessionMetadata`
  (names/labels/bookmarks/generic) and `ExtensionContent` (provenance +
  visibility) are branch-aware session entries; themes, resource filters (`!`,
  `+scope:pattern`, `-scope:pattern`), and discovery hooks follow
  trust/precedence; `SessionOptions` injects stores, summarizer, auth stores,
  explicit MCP config paths/settings, config dir, clock, model catalog, resource
  loader, event sink, package validator, extension features/host choice, and
  user-input slot; `RuntimeHooks` supplies host tools/prompts/hooks/permission/
  plan/extension/policy/selection/rebuild/session-switch/shutdown seams.
- Packaging and embedding: package manifests validate statically (including
  optional `runtime` identifier, config schema, resources, themes, and subagent
  files) and `loom-packages` stays language-agnostic by delegating entry
  validation to an optional injected `PackageValidator`
  (`loom-script::LuaPackageValidator` checks Lua entry syntax without execution
  when `runtime` is absent or `lua` and refuses packages declaring another
  runtime); runtime discovery loads only lockfile entries whose tree digest and
  manifest identity verify, skips unlocked/tampered directories with
  diagnostics, and refuses unknown runtimes. Lockfiles pin deterministic tree
  digests and declarative dependencies, retain previous generations for
  rollback (validating dependencies/provenance and capability baselines),
  support developer-mode local links (with dependency checks on remove/unlink),
  and treat provenance/attestations as digest-bound metadata only (never
  granting capabilities or bypassing consent); capability tokens, static
  validation, consent, and provenance are trust decisions and attribution
  records, not a sandbox or OS-level confinement, and loaded extension code runs
  with host privileges. `loom-embed` depends only on harness crates (never
  `loom-coding-agent`), requires an explicit state directory name (no `.loom`
  default), drives settled dispatch/control draining, and builds sessions and
  app-server hosts from injected services (including the extension host
  choice/factory) without owning contracts; `loom-ext-rpc`
  is a capability-negotiated subset over a same-user subprocess (protocol/API
  and host capability negotiation, proxied tools, commands, 10 hooks in
  `SUPPORTED_RPC_HOOKS` including `resource_discovery`, `model_call`/`tool_call`
  middleware, static `AbiInitializeResult.resources` with aligned skill
  metadata and bounded `virtual_resources`, custom RPC methods, prioritized
  `$/cancel` cancellation, bounded abandoned ids, and lifecycle/bus events)
  with language/fault isolation, not a security sandbox;
  `loom-acp` is a separate adapter boundary with typed `cwd`, cursor recovery,
  error/extension-UI mapping, and approval-gated `allow_always`. Neither is an
  internal protocol or security sandbox.

## Configuration

Config is layered TOML: project `.loom/config.toml` over
`~/.config/loom/config.toml` (`LOOM_CONFIG_DIR` changes the resource
directory only, not the config path; without `LOOM_CONFIG_DIR`/`HOME` the
fallback never promotes workspace `.loom` to the user layer); project
`[providers.*]` and top-level `base_url` apply only when `trust_project`;
secrets come from env vars (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or
`[providers.<name>].api_key_env`); env overrides `LOOM_MODEL`,
`LOOM_PROVIDER`, `LOOM_BASE_URL` (explicit `--model` masks only
`LOOM_MODEL`). Coding-agent config includes `model`/`provider`/`base_url`,
`[params]` (`max_tokens`, `temperature`, `thinking`, `response_schema`,
`top_p`, `stop`, `tool_choice`, `extra`), `thinking`, `prompt_cache`,
`[models.<id>]`, `[providers.<name>]`, `[permissions]` (user layer only),
`[retry]`, `[tools]` (`default_timeout_ms`, per-tool `timeouts`,
`active_groups`), `[media]`, `[subagent]` (`max_concurrent`, `max_turns`, `max_depth`, `timeout_ms`, `default_background`, `max_background_children`, `worktree_cleanup`, `child_session_cleanup`; project layer `trust_project`-gated; schema lives in `loom-subagent::settings`, not `RuntimeConfig`), `[subagent.budget]` (`enabled`, `enforce_limit`, `limit_tokens`, `reminder_at_remaining_tokens`, `sampling_token_weight`, `prefill_token_weight`), `[subagents.<name>]` (definition fields, project layer `trust_project`-gated), `[compaction]`, `[resources]` (`filters`, monotonic-`false` toggles
`skills_enabled`, `include_agents_skills`, `include_legacy_agent_skills`,
`ancestor_discovery`; user-layer-only `repo_boundary`, `versioned_channel`,
`reload_policy` (`"manual"`/`"before_turn"`), `watcher_enabled`;
narrowing-only `skills_metadata_max_bytes`, `skill_body_page_bytes`,
`skill_bundle_max_bytes`; plus `extra_skill_dirs`, `versioned_skill_dirs`, and
`discovery_manifest`, where project-layer entries require `trust_project` and
strict repository confinement with no `~` or escaping paths), `[packages]`
(`registry`, user layer only), `[ui]` (`theme`: `auto`, `dark`, `light`;
`mode`: `fullscreen`, `inline`, `auto`; `[ui.notifications]` `mode`: `auto`,
`off`; `condition`: `unfocused`, `always`; `method`: `auto`, `osc777`, `osc9`,
`bel`; `passthrough`: `auto`, `on`, `off`; `vim`: boolean, default `false`,
enabling composer-local Vim editing; `vim_escape`: optional two-character
Insert-mode Escape sequence such as `"jj"`, validated after trimming as exactly
two non-control, non-whitespace characters; `mouse`: `auto`, `on`, `off`,
default `auto` (`enabled`/`disabled`/`true`/`false` aliases normalized
case-insensitively); `copy_on_select`: boolean, default `false`;
`[ui.keymap.<context>.<action>]`
with contexts `global`, `composer`, `transcript`, `search`, `modal`, `palette`,
`vim` and stable `Action` ids (`submit`, `help`, `toggle_tools`,
`find_in_transcript`, `find_next`, `find_previous`, `enter_select_mode`,
`copy_selection`, `modal_cancel`,
etc., as printed by `/keymap`); each value is one key string, an array of key
strings, or `[]` to disable that action in the context and leave unbind
tombstones on its default keys; modifiers `ctrl`/`shift`/`alt`/`super` and
named keys are case-insensitive, one value is one chord, an override replaces
the action's defaults in that context, and reserved `Esc`, `Ctrl+C`, `Ctrl+D`,
`Ctrl+Z` cannot be rebound or unbound; unknown contexts/actions/fields,
malformed keys, and same-context key conflicts are config errors naming the
`ui.keymap` path; user layer only, project `[ui]` is ignored),
`permission_mode` (user layer only),
`trust_project` (user layer only), `max_turns`, `output_budget_chars`. MCP
servers use `mcp.json` (user `<config_dir>/mcp.json` plus trusted project
`.loom/mcp.json`); instruction files are `AGENTS.md`, `SYSTEM.md`,
`APPEND_SYSTEM.md`.

## Known pitfalls

- Default-parallel tool execution: any mutating tool must declare
  `ExecutionMode::Sequential` explicitly; `tool_search` mutates shared group
  state and is sequential. Preflight (argument validation, `before_tool_call`,
  permission) always runs sequentially in source order before execution starts.
- No default tool timeout: a hung tool stays hung unless its `ToolSpec` sets
  `timeout`.
- `StopReason::MaxTokens` tool calls are never executed: arguments may be
  truncated, so the loop substitutes synthetic `InvalidRequest` error results
  and skips hooks/execution. Streaming JSON parsing accepts partial fragments
  for preview, but a completed call with malformed or incomplete arguments is a
  tool error.
- `after_tool_call` runs only after a tool body returns a result and can
  rewrite it, receiving the context the body executed with; middleware
  short-circuits that skip the body do not trigger it, and it is skipped for
  preflight failures, permission denials, timeouts, cancellations, and panics.
- Prompt snapshots are change-driven; never store the system prompt in the
  transcript or project `System` messages (v2 projection skips them; a root v1
  `System` entry migrates to a `PromptSnapshot`, mid-transcript reminders become
  `[legacy system]` user messages, and newer schema versions are rejected).
  `ContextTransform` mutates the working transcript; `convert_to_llm` runs on a
  request-only copy so mutations never leak into session history.
  `Middleware::system_prompt` returns a `Result` and failure fails closed.
- Compaction boundaries: `first_kept_entry_id` is inclusive while legacy
  `replaces_up_to` is exclusive; prefer the inclusive field when present.
  Token-budget cuts never land on tool results; split turns record the cut
  entry as `first_kept_entry_id` and merge history and turn-prefix summaries.
- Dangerous-command heuristic unwraps `nohup`, `exec`, `setsid`, `time`,
  `timeout`, and `eval` (including wrapped process substitution) and resolves
  `.`/`..` segments lexically before comparing rm/chmod targets to root, home,
  and system directories. Command extraction reads the key declared by
  `ToolAnnotations.shell_command_arg` when present, else `"command"`, so
  custom shell tools participate through annotations. The permission glob
  matcher uses an iterative NFA so long inputs cannot overflow the stack.
- Permission fail-closed: an `Ask` with no broker, a broker failure/disconnect,
  or a broker returning `Ask` denies the call; coding-agent default
  `permission_mode` is `bypass` when omitted. Policy evaluation is
  annotation-driven: command rules and dangerous-command checks use
  `shell_command_arg` (fallback `"command"`), path rules use `path_arg`
  (fallback `"path"`), accept-edits auto-allows only `file_edit_hint`,
  read-only fallback/plan overlay honor `read_only_hint`, and always-allow
  scopes command/path globs from annotations (path only for `file_edit_hint`
  with the annotated path argument, otherwise tool-name-only) instead of
  hardcoded tool names. The dangerous-command heuristic
  is advisory only, not a security boundary, and escalates allow/read-only
  rules to Ask/Deny (explicit deny wins; bypass skips it). `trust_project`,
  `permission_mode`, `[ui]` (`theme`, `mode`, `notifications`, `keymap`, `vim`,
  `vim_escape`, `mouse`, `copy_on_select`), and `[packages].registry` come only
  from the user config layer, never project config.
- Context-window usage is `Usage::prompt_tokens()` (input plus cache
  read/creation; the OpenAI adapter normalizes its inclusive `prompt_tokens`
  to exclusive input); `latest_usage` resets at compaction and `migrate_entry`
  returns a `Result`.
- Plan mode is a restriction overlay on the base policy: explicit user rules
  (including deny/ask) still apply, base mode fallback decisions do not
  override plan-mode restrictions, and `exit_plan_mode` asks while active and
  rejects when plan mode is inactive. The overlay uses `read_only_hint` and
  `file_edit_hint` so custom annotated tools follow the same rules without
  hardcoded names: plan mode writes are restricted by lexical path checks to
  `.loom/plans`; resuming starts outside plan mode though an existing plan
  still appears in the system prompt.
- Extension capability requirements fail closed at load (`missing requirement:
  <token>`), and call-time API authorization returns `Permission` for a
  missing capability; manifests must declare the matching tokens for the APIs
  they use. Capability tokens are authorization, consent, and attribution
  records, not a sandbox or OS-level confinement: in-process extensions are
  trusted code that runs with host privileges. Resource and extension
  discovery reject symbolic links and fingerprint walks never follow them.
  Loose top-level Lua scripts are user-trusted with all host capabilities.
- Extension generations: load-time registrations and `append_entry` succeed
  against the active generation before `session_start` executes; any callback
  or registration holding a stale generation fails with
  `stale extension generation`. Preview runs the same load path with inert
  sinks, never publishes, and dispatches no lifecycle events; manifest
  `runtime` must be absent or `"lua"`. Reload drains outgoing bus events, runs
  old `session_shutdown(reload)` while the old generation is current, builds
  and validates the new generation under the lock, swaps `current()` before
  releasing the lock, then runs `session_start(reload)` without holding it;
  nested and reentrant callbacks share the outer callback deadline. Transform
  hooks and middleware errors fail closed; notification/lifecycle errors are
  recorded on the extension and swallowed.
- Package trust and consent: project packages under `.loom/packages` are only
  discovered/usable with `trust_project`; runtime discovery is lockfile-driven
  (only entries whose installed-tree digest and manifest identity verify load;
  malformed lockfiles fail closed for the scope; unlocked/tampered directories
  are skipped with diagnostics). Fresh installs auto-grant declared
  capabilities after host validation, while install-over-existing/updates that
  add capabilities fail closed unless consent approves exactly the added
  tokens. `remove`/`unlink_local` validate the dependency graph before saving,
  and `rollback` restores dependencies/provenance and revalidates them. CLI
  `--approve-added-capabilities` accepts only an exact comma list;
  package management never edits permission rules. Installed package manifests
  are validated (`name`, `version`, relative paths with no escapes, sha256 hex,
  optional `runtime` identifier); unknown runtimes are refused before entry
  parsing, runtime-specific entry validation is delegated to an optional
  injected `PackageValidator` and `LuaPackageValidator` performs syntax-only
  checks for Lua. Consent, static validation, and
  provenance metadata are trust decisions and attribution records, not a
  sandbox or OS-level confinement; loaded package code runs with host
  privileges.
- `CompactionMiddleware` retries overflow only when the first downstream event
  is an error; it never retries after any content was emitted.
  `RetryMiddleware` sees leading `CompactionStart`/`CompactionEnd` metadata
  from an inner compaction pass, buffers it while inspecting the first real
  event, retries a retryable leading error, and discards the failed attempt's
  metadata (only the final attempt's compaction events are forwarded).
- Legacy image compatibility: `{"type":"image","media_type","data"}` JSON is
  accepted by the custom `ContentBlock` deserializer everywhere (including
  nested `ToolResult` content) and normalized to `ContentBlock::Media`; never
  re-introduce an `Image` variant or write the legacy shape.
- Provider tool-result media quirks: Anthropic preserves nested tool-result
  media but splits media out of an error tool result into a following user
  message; OpenAI hoists tool-result media into a trailing user message (using
  the literal `(see attached image)` placeholder when there is no text). Audio
  and video are unsupported in both adapters and return `UnsupportedMedia`.
  Adapters drop foreign `Thinking` blocks when an assistant message's
  provider/model metadata differs from the request source.
- `LoomError` does not serialize an HTTP-status field: providers/MCP attach
  status under `details.http_status` (`attach_http_status` /
  `HTTP_STATUS_DETAIL_KEY`), and `Retry-After` parsing lives in
  `loom-providers::retry_after` (not core). Provider requests are single
  attempts (`Auth` 401/403, `Timeout` 408, retryable `RateLimit` 429,
  `NotFound` 404, `InvalidRequest` other 4xx, `Upstream` 5xx, overflow
  reclassified when detected).
- `ToolContext.updates` is optional and `emit_update` is best-effort; tool
  updates (`stdout_delta`/`stderr_delta`/`progress`) are transient on the wire:
  they carry the current durable `seq` without advancing it, are never persisted
  or replayed, and never count in replay coverage. Bash coalesces output over
  ~30 ms windows.
- App-server `tool_end` previews oversized tool text blocks to a 32 KiB
  head+tail (`TOOL_PREVIEW_BYTES`) so a frame stays under the 4 MiB limit; the
  session transcript and artifact store keep the full text, and `truncated` is
  parsed from the output-budget artifact note text.
- `--app-server` reserves stdout for protocol frames only; all diagnostics go
  to stderr, and `--resume` cannot be combined with `--app-server`.
- Blob store has no GC: `<state_dir>/blobs/<sha256>` files (coding-agent
  `.loom/blobs/<sha256>`) persist after session deletion;
  `loom_artifacts::file::FileBlobStore` writes through a temp file +
  rename and only accepts 64-hex blob ids. Attachment `begin`/`chunk` are
  idempotent/resumable; commit verifies the declared sha256 before storing.
- The 1000-line ratchet counts non-comment lines across `src/` and `tests/`;
  growing a baselined file or shrinking one without lowering the baseline both
  fail the gate.
- Permission rules come only from the user config layer; project
  `.loom/config.toml` cannot define `permissions`, `permission_mode`,
  `[ui]` (`theme`, `mode`, `notifications`, `keymap`, `vim`, `vim_escape`,
  `mouse`, `copy_on_select`), `trust_project`, or `[packages].registry` (merge
  preserves the user layer).
  Always-allow rules from the REPL escape glob metacharacters in `command`
  (bash) and `path` arguments and are written to the user config after the
  turn; they auto-allow matching calls in the same turn. The app-server
  `approved_always` resolution requires a backend `ApprovalRecorder`, persists
  the escaped rule before resolving (failing closed otherwise), and keeps the
  `RememberedApproval` matcher so matching requests in the same runtime
  auto-allow. First matching rule wins, so an earlier deny rule beats a later
  allow.
- User input is fail-closed: `ask_user` without a broker returns a tool error;
  persistence failure, disconnect, dropped waiter, or a non-answer resolution
  becomes an error, and a stale pending interaction from a prior process is
  denied on load/subscribe/resume with reason
  `"session resumed after interruption"`. `interaction/resolve` searches loaded
  runtimes only.
- Child agents inherit the parent's effective permission snapshot via
  `loom-policy` narrowing (`ask` stays `ask`, plan mode blocks mutations),
  active tools, middleware stack, and hooks; `delegate` is removed at
  `max_depth` (default 10), `ToolScope::Main` and host-excluded tools are
  removed, `ChildDerivationOptions::tool_rewriter` lets the host rebind
  built-in `"skill"` tools onto a child-scoped read-only
  `ResourceSnapshotHandle` and fresh `BoundedSkillLoadCache` (also reset on
  every `resume_child`, keeping `loom-subagent` zero-dependency on
  `loom-resources`), and unified `send_message` is always injected last.
  Whenever `"skill"` is filtered out (or `skills_enabled = false`), `# Skills`
  is omitted from S0. Worktree children (`worktree: true`,
  `.loom/worktrees/<child_session_id>`) rediscover `repo_root` independently
  from `child_workspace` without escaping into the parent workspace (including
  `self` subagents, which refresh `# Workspace` and `# Skills`).
  `dependencies.skills` resolves fail-closed, preloads into the initial user
  message on `!resume` only (24,000 B per skill / 48,000 B total), and narrows
  both S0 and `SkillTool` to its allowlist when non-empty. The diff summary
  uses a temporary index (staging failures surface a warning) and reports
  `git diff --stat HEAD` byte-capped at 4 KiB on a char boundary.
  `[subagent] worktree_cleanup` defaults to `keep`, and
  `[subagent] child_session_cleanup` defaults to `keep` (`delete_on_failure`
  removes failed or timed-out child sessions only, not completed, stopped, or
  cancelled ones). Child cancel, max-turns,
  timeout, budget exhaustion, and errors surface as tool errors or background
  notifications; failure and timeout notifications include any worktree diff
  summary.
- Durable journal is opt-in on `ServerConfig` (`with_journal_dir`; the reference
  CLI enables it under `.loom/sessions/journal`): `<session>.jsonl`
  plus `<session>.epoch`; malformed journal lines are treated as a truncated
  tail and rewritten atomically; once persisted events reach
  `max_journal_events` each record rewrites the bounded tail atomically; journal
  write errors are ignored. Durable `seq` counts persisted events only;
  transient `tool_update` events carry the current durable `seq` without
  advancing it and are never journaled. Replay requires matching `log_epoch`
  and a contiguous durable journal, otherwise the server returns
  `replayed: false` with a fresh snapshot; clients adopt the snapshot on a gap
  or epoch change even when `replayed: true`.
- `session/prompt`, `session/cancel`, and `session/compact` require the session
  to be registered on the connection first (create/load/subscribe/resume);
  `session/unsubscribe` detaches that registration idempotently and rejects
  active turns/compaction with `-32003`; set_model/set_permission_mode/fork
  load on demand; mutations (including `command/run`, `resource/reload`, and
  `extension/reload`) require an idle session, while
  `command/list`/`extension/list` load on demand. Snapshot `usage` is lifetime
  branch totals, not the context-window usage used for compaction.
- Headless `--print` approvals fail closed (no interactive broker);
  `--output-format` and `--session` require `--print`; `--print` cannot be
  combined with `--app-server` or `--resume`; `--model` and
  `--permission-mode` cannot be combined with `--app-server`, and `--session`
  and `--output-format` require `--print`. Exit 0 only on `completed`, 1 on
  runtime/config or other end reasons, 2 on usage errors. A slash-command
  prompt runs without a model provider; JSON output is a single
  `command_result` line.
- Structured output retries schema validation at most 3 attempts total and
  only retries validation failures; Anthropic ignores `response_schema` and
  relies on the `final_answer` tool (or parseable assistant text fallback).
  The tool fallback and text fallback accept raw JSON, fenced ```json blocks,
  or the span from the first `{` to the last `}`.
- Microcompaction is request-only and never persisted: it protects the last
  `keep_turns` user-initiated turns and truncates oversized nested tool-result
  text to `max_tool_result_chars` plus `\n[truncated]`, preserving media
  blocks. Session entries keep the original content.
- MCP project config loads only with `trust_project`; entries must set exactly
  one of `command` or `url` (unknown/disabled servers report status in `/mcp`).
  `/mcp remove` edits only the user file (a project entry may still apply);
  `/mcp disable|enable` writes the user file and copies the effective fallback
  entry when absent. Tools are named `mcp__<server>__<tool>` and server groups
  `mcp:<server>` are deferred until `tool_search` activates them.
- Context instruction files ignore symlinks and non-regular files; the combined
  `AGENTS.md` body is capped at 32 KiB on a char boundary with a
  `[context truncated]` marker, and a present `SYSTEM.md` removes the default
  `role` and `guidelines` sections. Workspace/ancestor `SYSTEM.md` and
  `APPEND_SYSTEM.md` require `trust_project`. Files are re-read on every model
  call.
- `[compaction]` settings accept `reserve_ratio`, `keep_turns`, and
  `keep_recent_tokens` (default 20000); branch summaries use the same reserved
  input budget when forking.
- `[providers.<name>].kind` must be `anthropic`, `openai`,
  `openai-compatible` (requires `base_url`), or `openai-responses`; unknown
  kinds fail config loading. `openai-compatible` uses the OpenAI Chat adapter.
  OpenAI Chat maps `response_schema` to `response_format`; OpenAI Responses maps
  it to `text.format`; neither OpenAI kind consumes `prompt_cache`.
  `ModelParams.extra` is merged last and wins over mapped fields.
- Built-in extension overrides: Lua/package/MCP registrations with the same
  name replace replaceable built-in tools/commands/providers deterministically,
  while external tools whose name maps to a non-replaceable built-in policy
  entry (`tool:respond_to_coordinator`) are rejected or hidden through
  `builtin_policy::allows_external_registration`; non-replaceable/non-disableable
  entries in the same policy table include built-in UI. Built-in hooks
  and middlewares run in the established order before Lua hooks/middlewares;
  rebuilding an agent or reloading creates fresh built-in state so PlanMode
  state/resources/session transitions do not go stale across new_session,
  reload, or model switches.
- Workspace paths: harness crates derive state/user paths through
  `WorkspaceLayout`; do not re-derive `<workspace>/.loom` or `<config_dir>`
  paths in individual crates. `WorkspaceLayout::new(workspace_root,
  state_dir_name)` takes an explicit state directory name with no `.loom`
  default in harness crates (the coding agent owns that default); use
  `with_config_dir` to attach the user resource root.
- SessionInfo and app-server capabilities: `SessionInfo` is `#[non_exhaustive]`
  with every field optional (`name`, `model`, `permission_mode`,
  `thinking_level`, `context`, host `metadata`); absent/empty fields
  are omitted and clients must tolerate unknown fields. `session/plan` and
  `SessionInfo.plan` are removed (Plan Mode uses `ext/plan/*`, `ExtensionState`,
  `UiDocument`, and `UiDescriptor`). `initialize`
  `capabilities.methods` reflects registered handlers filtered by
  `BackendCapabilities` (built-ins in `methods::ALL` order plus sorted custom
  methods filtered by host method gates/capabilities); `permission_modes`
  advertises builtin plus host custom modes (unknown values fail closed) and
  `approval_recorder` advertises whether `approved_always` can persist;
  dispatch returns `-32601` for disabled or unknown methods.
  `SessionListEntry.relationship` carries generic parent/child relationships
  from the host `SessionListDecorator`; session create/load accept optional
  `cwd`.
- `CLAUDE.md` is a symlink to `AGENTS.md` and `.claude` points at `.agents`;
  edit through the real paths.
- TUI frontend boundaries: `loom-tui` is a generic terminal frontend over the
  app-server protocol; it depends on `loom-protocol` and `loom-app-client`,
  never on `loom-core` or `loom-coding-agent`, and all runtime effects go
  through app-server methods and the event stream. Sessions open from the
  subscribe snapshot without requiring `command/list`; optional `command/list`
  and `model/list` run only when advertised. Domain commands come from server
  descriptors (`output_action`, generic `action` kinds, `hidden`,
  `overrides_local`, `source`, `argument_hint`) merged with the local terminal
  controls (`display`, `keymap`, `vim`, `help`, `quit`); footer/status slots
  and thinking options come from `UiDescriptors` and `SessionInfo.metadata`
  (`footer`, `thinking_levels`, `side_panel`); the crate embeds no coding
  commands, thinking levels, footer fields, or branding. Hosts register
  pluggable `ToolRenderer`s by exact tool name or namespace in
  `ToolRendererRegistry` with `GenericToolRenderer` fallback and
  `TranscriptItemRenderer`s in `TranscriptItemRendererRegistry` (coding host:
  `SubagentNotificationRenderer`) so the frontend knows no concrete tool names
  or subagent notification text. The coding-agent TUI entry
  uses `app_server_components` and an in-process duplex so `--app-server` and
  the TUI share one host setup, including the `initialize` workspace metadata;
  the TUI client handshake advertises the `extension_ui` capability. Reconnect
  treats the resubscribe snapshot as authoritative regardless of `replayed`,
  applying buffered live events after it. Remote
  `--connect` children are tracked in a child registry, killed before terminal
  entry failures return, and killed/waited on TUI exit; reconnect kills and
  waits for the prior child before spawning a fresh one. Shutdown drops the
  client/event streams, awaits each server task for a bounded 1 s timeout, then
  aborts it, and kills remote children; a TUI error is preferred over a server
  error. `loom` enters the TUI only when stdin and
  stdout are both TTYs and `--repl`/`--app-server`/`--print`/help/version are
  absent, so redirected or piped streams keep the line REPL.
- TUI theme, display-mode, notification, keymap, Vim, and mouse resolution happens
  before terminal startup from user config `[ui]` (`theme = "auto"` probes the
  terminal if needed; `mode` is `fullscreen`, `inline`, or `auto`;
  `[ui.notifications]` `mode` is `auto`/`off`, `condition` is
  `unfocused`/`always`, `method` is `auto`/`osc777`/`osc9`/`bel`, and
  `passthrough` is `auto`/`on`/`off`; `[ui.keymap.<context>.<action>]`
  overrides default keys, `[]` disables an action with unbind tombstones, and
  reserved `Esc`/`Ctrl+C`/`Ctrl+D`/`Ctrl+Z` stay on their default actions;
  `mouse` is `auto`/`on`/`off` with `copy_on_select` a boolean; unknown
  values, actions, contexts, malformed keys, and key conflicts are
  config errors; invalid `vim_escape` values are config errors naming
  `vim_escape`); project `[ui]` is ignored. The resolved keymap, Vim, and
  mouse settings travel through `RunOptions` and are applied to `AppState`
  before the event loop; `/keymap` shows every effective binding and tombstone
  by context.
  Vim is disabled by default so existing composer behavior is unchanged; when
  enabled the composer starts in Normal mode and `/vim [on|off]` or the
  `toggle_vim` action (`Alt+V` default) toggles it at runtime. Vim mode is
  composer-local: Normal/Visual keys route through a state machine (counts,
  motions, text objects, operators, registers, undo/redo, dot repeat) before
  generic editing; Insert mode preserves composer editing except for configured
  Escape and Enter inserts a newline, while Normal Enter submits. `Alt+Enter`
  and custom `submit` bindings still submit from Insert, `Context::Vim` bindings
  run before Vim keys, and modal, palette, file-search,
  `Ctrl+C`/`Ctrl+D`/`Ctrl+Z` precedence stays intact. `toggle_vim` and
  `open_external_editor` are
  configurable keymap actions included in `/keymap` output. The footer shows
  `NORMAL`, `INSERT`, or `VISUAL` in fullscreen and inline views only while Vim
  is enabled; host domain footer segments come from footer descriptors and
  `SessionInfo.metadata["footer"]`. `open_external_editor` (`Ctrl+G` default) is a runner lifecycle
  effect that restores the terminal, edits a temporary copy of the composer
  text with `$VISUAL`, then `$EDITOR`, else `vi` (simple quoted command
  arguments), and always re-enters the terminal; non-zero exit or I/O failure
  keeps the previous composer text and shows a status hint. Tests pin
  `theme = "dark"` so no OSC 11 probe is emitted, clear terminal identity env,
  and pass `--ui-mode` where fullscreen coverage is required because xterm
  defaults to inline. The terminal session enters/leaves the alternate screen
  (`\x1b[?1049h`/`\x1b[?1049l`) only in fullscreen mode, enables bracketed
  paste in both modes, enables focus reporting (`\x1b[?1004h`) only when the
  resolved profile supports it, enables mouse reporting only in fullscreen when
  the resolved profile and `[ui] mouse` allow it, and disables focus and mouse
  reporting on restore, suspend, reenter, mode transitions, and panic restore,
  and restores raw mode, cursor, and paste state on drop/panic; inline reloads
  start a new scrollback segment without erasing committed history. Ctrl+D
  quits the composer, Enter submits.
  `session/list` ordering, events, and pending interactions come from the
  protocol; the TUI must not reconstruct session state from local guesses.
