# Agent Note: Tools, Skills, and MCP

Status: proposed

## Problem

Agent capabilities enter a model through three distinct mechanisms — **Tools** (executable functions with effects), **Skills** (instruction packages), and **MCP** (external tool/resource servers) — yet conflating them as "more context" produces recurring architectural failures across `loom-harness`:

1. **Tool-space inflation and cache churn.** Registering all extension, package, and MCP tools directly into `S0` bloats schemas and invalidates prompt caches on connection jitter. `Toolkit`/`ToolLoadout`, `tool_search`, and `LazyGroupLoader` exist on `main`, but catalog generation binding to `ContextEpoch` and revocation semantics need to be closed cleanly.
2. **Visibility, callability, and authorization conflated.** Model-invisible (`Hidden`) tools, inactive `Deferred` tools, and visible tools obey separate rules; skills' `allowed-tools` fields can be mistaken for capability grants; MCP servers self-report `readOnlyHint` annotations that cannot be trusted by default.
3. **Catalog drift during refreshes and reloads.** When MCP `tools/list_changed`, extension reloads, or package updates modify active tools, in-flight calls prepared against an older catalog generation can execute against a different server instance or tool schema unless calls bind to `(catalog_generation, server, tool, client)`.
4. **Incomplete skill validation and body caps.** `SKILL.md` discovery, `ResourceDiscoveryHook`, `SkillTool`, and the 16 KiB metadata index budget exist in `loom-resources`, but strict frontmatter validation, symlink rejection, single-load body caps (e.g., 8 KiB), and `(skill_name, sha256)` deduplication must be enforced uniformly.
5. **Credential and trust isolation gaps.** MCP env/header secrets must remain strictly user-layer-only so project configs cannot redirect user credentials to another endpoint, and resolved secrets must never leak into execution state, JSONL, logs, traces, or model messages. Failed `list_changed` refreshes must preserve existing tools rather than wiping capabilities, and idle timeouts must reset on progress notifications while propagating cancellation.

This proposal is the companion note to [docs/tools-skills-mcp.md](../../../../docs/tools-skills-mcp.md) and aligns with [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md), [Context Engineering](../../implemented/architecture/2026-12-23-context-engineering-system.md), [Execution Context](2026-12-23-execution-context.md), [Approval System](2026-12-23-approval-system.md), [Hooks System](2026-12-23-hooks-system.md), and [Subagent System](../../implemented/architecture/2026-12-23-subagent-system.md).

## Proposal

Separate capability intake into four explicit planes — **Tool Catalog**, **Tool Loadout**, **Skill Index**, and **MCP Registry** — governed by strict generation binding, epoch rules, trust isolation, and secondary-host composability.

### Four Planes and Catalog-to-Loadout Projection

- **`ToolCatalog` (host truth).** Session-scoped immutable snapshot of registered `ToolDescriptor`s, groups, namespaces, origins (`Builtin`, `Extension(id)`, `Package(id)`, `Mcp(server)`, `Custom(label)`), annotations, schemas, and `catalog_generation`. `loom-core` stays free of `mcp__` naming, OAuth, skill catalogs, and hardcoded tool names.
- **`ToolLoadout` (per-turn projection).** Derived each turn via narrowing (`allow_only`, irreversible `disable`) and activation only. `ToolExposure` (`Direct`, `Deferred`, `ModelOnly`, `Hidden`) controls model visibility only; callability and authorization stay independent.
- **Revocation is not hiding.** Extension reloads, package uninstalls, MCP server removals, and `tool.loadout` security revocations remove the tool from the catalog immediately and bump `catalog_generation`; revoked tools are never tombstoned as `Hidden`. Temporary unavailability (e.g., mode restrictions) keeps `S0` byte-stable and returns a structured `tool_unavailable_in_state` preflight error.
- **Deterministic schemas and budgets.** Per-tool descriptions, parameter schemas, and group descriptions are byte-capped and serialized deterministically (ordered maps/sets). `ToolOverlayPolicy` governs same-name replacement and records winning origins and collision diagnostics.

### Strict `ContextEpoch` Rule for Tool Changes (`C9`)

- **First-time activation tail-appends without an epoch switch.** Activating a `Deferred` tool or pending MCP group via `tool_search` or explicit group activation strictly appends its declaration at the tail of the active tool list and stays sticky, logged in `ContextReport` as an expected tool-prefix extension — **without opening a new `ContextEpoch`**.
- **Active tool mutation opens a new `ContextEpoch`.** Any removal, schema change, replacement, reorder, or security revocation of an **already active** tool (including `notifications/tools/list_changed` modifying active tools) bumps `catalog_generation` and **opens a new `ContextEpoch`** (`SecurityRevocation` / `ToolSchemaChanged`).
- **Inactive refreshes stay silent.** Background `tools/list_changed` refreshes of inactive groups update the catalog snapshot without changing the current epoch.

### MCP Binding, Lifecycle, and Credential Isolation

- **Call generation/client binding.** Each model step's tool declarations and `McpToolAdapter` calls bind to `(catalog_generation, server, original_tool_name, client_instance)`. After refresh, reconnect, or server replacement, calls prepared against a stale generation fail closed with a structured error instead of executing against a new instance.
- **Lazy activation (`OnDemand` default).** Servers stay `Idle` until `tool_search`, explicit group activation, or `/mcp connect` requests `mcp:<server>`. Connection waits run outside the manager lock under cancellation, call deadline, and connect timeout; timeouts leave pending state intact and expose zero partial tools. `Background` and `Eager` remain opt-in policies.
- **Resilient refresh and timeouts.** Failed `tools/list_changed` / `resources/list_changed` refreshes retain old tools in service and record `last_error`. Reconnects use bounded exponential backoff (default max 3) with no cross-server fallback. Each MCP request carries an idle timeout reset by progress notifications and sends cancellation on drop/cancel without cancelling the whole invocation.
- **Naming, filtering, and untrusted annotations.** Names sanitize to `mcp__<server>__<tool>` (64-char cap, 8-hex SHA-256 suffix on overflow/collision, `__` rejected in server names). `McpToolFilter` enforces `deny` over `allow` (including on synthetic `read_resource`). Server-reported `readOnlyHint` is ignored unless `trust_annotations = true` (default `false`); untrusted MCP tools default to non-read-only and `ExecutionMode::Sequential`.
- **Credential isolation.** Credential-bearing fields (`env` secrets, `headers`, OAuth authorization) come only from the user layer or explicitly injected host settings; project configs (requiring `trust_project`) cannot redirect user credentials to another endpoint. Only `${VAR}` references (missing vars fail closed naming only the var) and injectable `OAuthTokenStore` (HTTPS or loopback HTTP only) are accepted. Raw tokens, headers, and resolved env values never enter execution state, JSONL, events, logs, traces, or model messages. MCP processes receive zero Loom state, services, or call leases.
- **Prompts, sampling, and elicitation excluded by default.** They are not auto-registered as tools because they touch prompt-injection, model-call authorization, and interaction surfaces; extensions must integrate explicit approval/suspension contracts to expose them.

### Skill Validation, Progressive Disclosure, and Trust

- **Validation and trust.** Validate `SKILL.md` frontmatter (`name` <= 64 chars lowercase/digits/hyphens, non-empty `description` <= 1024 chars, reject malformed frontmatter, missing `description`, duplicates with diagnostics, and symlinks/non-regular files). Project skill roots and project contributions require `trust_project`; skill enable/disable config is user-layer/session-flag only.
- **Three-level disclosure and caps.** Level 1 index in `S0` (excluding `disable-model-invocation`, `DEFAULT_SKILLS_METADATA_MAX_BYTES = 16 KiB` whole-entry truncation, deterministic ordering; reload opens a new `ContextEpoch`). Level 2 loads bodies on demand into `S2` via `SkillTool` (read-only, single-load body cap e.g. 8 KiB on UTF-8 boundaries, `(skill_name, content_sha256)` session deduplication) or explicit `/skill:<name>` command (works even with `disable-model-invocation`). Level 3 reads `references/`, `scripts/`, and `assets/` via ordinary tools under normal permission checks.
- **Instructions, never permissions.** `allowed-tools` is parsed as metadata only and never grants capabilities (hosts supporting it may only narrow the tool surface). Prompt metadata never hardcodes `read` or `bash` as the skill reader.
- **MCP `2026-07-28` Deferred.** The stateless MCP `2026-07-28` protocol revision (`server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`) is explicitly **Deferred / Future Track** per [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md); the default initialize version remains `2025-06-18` (negotiating `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`) behind a transport version seam.

## Alternatives considered

### Why separate `ToolCatalog` from `ToolLoadout` instead of using one mutable tool list?

A single mutable list conflates what exists with what is visible this turn, letting connection jitter or search activation rewrite `S0` unexpectedly and letting temporary mode restrictions turn into deletions. Separating the immutable generation-tagged catalog from the narrow-only per-turn loadout makes prefix stability, revocation, and nested-call ceilings enforceable invariants.

### Why keep MCP tools `Deferred` by default instead of registering all discovered tools directly?

Real deployments connect servers exposing dozens to hundreds of tools. Eagerly injecting all schemas inflates `S0` token cost and breaks prompt caching whenever a server reconnects. Defaulting to `Deferred` behind `tool_search` and lazy group activation costs one search step before first use while keeping `S0` compact and predictable.

### Why keep MCP `readOnlyHint` untrusted by default?

Third-party MCP servers can mislabel or maliciously claim a mutating tool is read-only. Treating `trust_annotations = false` as the default ensures permission checks and `ExecutionMode::Sequential` do not depend on server self-reporting; users can opt in explicitly per server.

### Why treat skill `allowed-tools` as non-authorizing metadata?

Allowing a skill's `SKILL.md` to grant tool permissions turns installing an instruction package (or trusting a repository) into a silent privilege escalation. Keeping skills strictly as instructions ensures every action still passes ordinary preflight and permission evaluation.

### Why defer MCP `2026-07-28` stateless protocol support?

The existing `2025-06-18` / `2025-11-25` transport already covers tools, resources, progress, cancellation, and `list_changed`. Adding `2026-07-28` (`server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`) before catalog generation binding, `ContextEpoch` discipline, and credential isolation are closed would widen surface area prematurely. A transport version adaptation seam keeps the door open without blocking Phase 4B.

### Why not wire MCP prompts, sampling, and elicitation in automatically?

Prompts inject untrusted instructions, sampling requests unauthorized model calls, and elicitation opens interactive user dialogs. Exposing them automatically bypasses provenance, budget, and suspension contracts. Leaving them to extensions that explicitly adopt approval and suspension contracts prevents ungoverned channels.

### Why not tombstone revoked tools as `Hidden`?

Marking a revoked or uninstalled tool `Hidden` blurs "registered for host-only use" with "deleted/revoked", risking stale references succeeding via host or nested calls. Removing revoked tools and bumping `catalog_generation` makes stale calls fail closed immediately.

## Acceptance criteria

- `ToolCatalog` / `ToolLoadout` only narrow or activate; `Hidden` tools never enter model declarations or `tool_search`; revoked tools disappear and bump `catalog_generation` instead of becoming `Hidden`.
- Under `C9`, first-time deferred/MCP tool activation strictly tail-appends and stays sticky with zero `ContextEpoch` switch; active tool removal, schema change, replacement, reorder, or security revocation bumps `catalog_generation` and opens a new `ContextEpoch`; background refresh of inactive groups does not change epochs.
- MCP calls bind to `(catalog_generation, server, original_tool_name, client_instance)`; calls prepared against a stale generation fail closed after refresh or replacement.
- Fake MCP server tests cover `OnDemand` lazy connect, timeout leaving zero partial tools, pagination, failed `list_changed` retaining old tools, progress-reset idle timeout, request cancellation notification, name collision hashing (`__` rejected), `tool_filter` deny precedence, and untrusted `readOnlyHint` treated as mutating/`Sequential`.
- Security tests confirm missing `${VAR}` errors leak no values, project configs cannot redirect user credentials, and raw tokens/headers/resolved env values never appear in state, JSONL, events, logs, traces, or captured `ModelRequest`s.
- `SKILL.md` tests verify frontmatter validation, symlink rejection, `trust_project` gating, 16 KiB whole-entry index budget, body load cap with UTF-8 truncation, `(skill_name, sha256)` dedupe, `disable-model-invocation` explicit-only behavior, `allowed-tools` non-authorizing semantics, and skill reload opening a new `ContextEpoch`.
- `loom-secondary-host` and `loom-embed` prove enabling, replacing, and disabling MCP, skills, `ToolSearchIndex`, and `ToolOverlayPolicy` without `loom-coding-agent`; no hardcoded tool names or `.loom` paths exist in harness crates.

## Risks

- **One-time cache break on first deferred/MCP activation.** On Anthropic, appending a newly activated tool at the tail of `tools` still invalidates downstream `system` and `messages` cache entries on that single activation turn even without a `ContextEpoch` switch. Mitigation: sticky activation keeps it to one break per newly activated group, and `ContextReport` flags it as an expected tool-prefix extension.
- **Strict frontmatter/symlink validation may skip existing malformed skills.** Mitigation: skip only the offending skill with a deterministic diagnostic rather than failing session startup.
- **File-size ratchet pressure.** `crates/loom-runtime/src/mcp/manager.rs` sits at 993 lines. Mitigation: split it in Phase 0 before Phase 4B lands generation-binding and refresh hardening.
- **Untrusted MCP annotations cause more prompts.** Treating third-party MCP tools as mutating/`Sequential` increases confirmation friction and reduces parallelism. Mitigation: allow explicit per-server `trust_annotations = true` opt-in while keeping safe defaults.
- **External server flakiness during lazy activation.** Slow or hanging MCP servers can stall `tool_search` up to the connect timeout. Mitigation: connect outside the manager lock with strict cancellation/deadline bounds and return pending status rather than blocking indefinitely.
