# Agent Note: Tools, Skills, and MCP

Status: implemented

## Problem

Agent capabilities enter a model through three distinct mechanisms — **Tools** (executable functions with effects), **Skills** (instruction packages), and **MCP** (external tool/resource servers) — and conflating them as "more context" produced recurring failures across `loom-harness`:

1. **Tool-space inflation and cache churn.** Registering all extension, package, and MCP tools directly into `S0` bloated schemas and invalidated prompt caches on connection jitter. Catalog generation binding to `ContextEpoch` and revocation semantics had to be closed cleanly.
2. **Visibility, callability, and authorization conflated.** Model-invisible (`Hidden`) tools, inactive `Deferred` tools, and visible tools obey separate rules; skills' `allowed-tools` fields can be mistaken for capability grants; and MCP servers self-report annotations that cannot be trusted by default.
3. **Catalog drift during refreshes and reloads.** When MCP `tools/list_changed`, extension reloads, or package updates modified active tools, in-flight calls prepared against an older catalog generation could execute against a different server instance or tool schema unless bound to `(catalog_generation, server, tool, client)`.
4. **Incomplete skill validation and body caps.** Strict `SKILL.md` frontmatter validation, symlink rejection, single-load body caps with UTF-8 pagination, and session load deduplication needed uniform enforcement.
5. **Credential and trust isolation gaps.** MCP env/header secrets must stay strictly user-layer-only so project configs cannot redirect user credentials to another endpoint, and resolved secrets must never leak into execution state, JSONL, logs, traces, or model messages. Failed `list_changed` refreshes must preserve existing tools, and idle timeouts must reset on progress notifications while propagating cancellation.

This note is the companion record to [docs/tools-skills-mcp.md](../../../../docs/tools-skills-mcp.md).

## Decision

Capability intake is separated into explicit planes governed by generation binding, strict `ContextEpoch` rules, trust isolation, and secondary-host composability.

### `Toolkit` catalog ownership and `ContextEpoch` discipline (`C9`)

- **`Toolkit` owns host catalog truth** ([toolkit.rs](../../../../crates/loom-core/src/toolkit.rs)): tracks registered descriptors, groups, namespaces, origins, annotations, schemas, `catalog_generation`, and `revocation_generation`. `loom-core` stays free of `mcp__` naming, OAuth, skill catalogs, and hardcoded tool names.
- **`ToolLoadout` narrows per turn**: derived via narrowing (`allow_only`, irreversible `disable`) and activation only. `ToolExposure` (`Direct`, `Deferred`, `ModelOnly`, `Hidden`) controls model visibility independently of callability and authorization.
- **First-time activation tail-appends without an epoch switch**: activating a `Deferred` tool or pending MCP group via `tool_search` or explicit group activation appends its declaration at the tail of the active tool list and stays sticky without opening a new `ContextEpoch`.
- **Active mutation and revocation bump epochs**: removing, replacing, reordering, or changing the schema of an already active tool bumps `catalog_generation` and opens a new `ContextEpoch`; security revocations bump `revocation_generation` and emit `EpochSwitchReason::SecurityRevocation` ([epoch.rs](../../../../crates/loom-runtime/src/context/epoch.rs)). Revoked tools are removed immediately rather than tombstoned as `Hidden`.
- **Inactive refreshes stay silent**: background `tools/list_changed` refreshes of inactive groups update the catalog without changing the current epoch. Temporary unavailability (such as mode restrictions) keeps `S0` byte-stable and returns `ToolGate::Unavailable` (`tool_unavailable_in_state`).

### MCP binding, lifecycle, and credential isolation

- **Call generation and client binding** ([tool.rs](../../../../crates/loom-mcp/src/tool.rs), [lifecycle.rs](../../../../crates/loom-runtime/src/mcp/manager/lifecycle.rs)): `McpToolAdapter` and `McpResourceTool` bind to `(catalog_generation, server, original_tool_name, client_instance)`. Calls prepared against a stale generation fail closed after refresh, reconnect, or server replacement.
- **Lazy activation (`OnDemand` default)** ([connect.rs](../../../../crates/loom-runtime/src/mcp/connect.rs)): servers stay idle until `tool_search`, explicit group activation, or `/mcp connect` requests them. Connection waits run outside the manager lock under cancellation, call deadline, and connect timeout; timeouts leave pending state intact and expose zero partial tools. `Background` and `Eager` remain opt-in.
- **Resilient refresh, backoff, and timeouts**: failed `tools/list_changed` / `resources/list_changed` refreshes retain existing tools and record `last_error`. Reconnects use bounded exponential backoff with no cross-server fallback. Requests carry idle timeouts reset by progress notifications and send cancellation on drop/cancel.
- **Naming, filtering, and untrusted annotations** ([config.rs](../../../../crates/loom-mcp/src/config.rs)): names sanitize to `mcp__<server>__<tool>` (64-char cap, hash suffix on overflow/collision, `__` rejected in server names). `McpToolFilter` enforces `deny` over `allow`. With `trust_annotations = false` (the default), **all four** server-reported hints (`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`) are ignored/gated so untrusted MCP tools default to non-read-only and `ExecutionMode::Sequential`.
- **Credential isolation**: credential-bearing fields (`env` secrets, `headers`, OAuth authorization) come only from user-layer or explicitly injected host settings; project configs (requiring `trust_project`) cannot redirect user credentials to another endpoint. Raw tokens, headers, and resolved env values never enter execution state, JSONL, events, logs, traces, or model messages. MCP processes receive zero Loom state, services, or call leases.
- **Prompts, sampling, and elicitation stay unexposed by default**: they are not auto-registered as tools because they cross prompt-injection, model-call authorization, and interaction boundaries.

### Skill validation, progressive disclosure, and reload

- **Validation and trust**: `SKILL.md` frontmatter is validated strictly (name/description bounds, malformed frontmatter rejection, duplicate diagnostics, symlink/non-regular file rejection). Project skill roots require `trust_project`.
- **Three-level disclosure and caps** ([lib.rs](../../../../crates/loom-resources/src/lib.rs), [tool.rs](../../../../crates/loom-resources/src/tool.rs), [cache.rs](../../../../crates/loom-resources/src/cache.rs)): Level 1 index sits in `S0` under `DEFAULT_SKILLS_METADATA_MAX_BYTES` (16 KiB) with whole-entry truncation and deterministic ordering. Level 2 loads bodies on demand via `SkillTool` with a configurable `DEFAULT_SKILL_BODY_MAX_BYTES` (24,000-byte) cap, UTF-8-boundary pagination (`with_max_body_bytes`), and `BoundedSkillLoadCache` deduplication. Level 3 reads references/scripts/assets through ordinary tools under normal permission checks.
- **Atomic `reload_resources`** ([resources.rs](../../../../crates/loom-runtime/src/session/resources.rs)): reloads skills and custom resources atomically and opens a new `ContextEpoch` when the active index changes.
- **Instructions, never permissions**: `allowed-tools` is metadata only and never grants capabilities.

## Alternatives considered

### Why keep MCP tools `Deferred` by default instead of registering all discovered tools directly?

Servers often expose dozens to hundreds of tools. Eagerly injecting all schemas inflates `S0` token cost and breaks prompt caching whenever a server reconnects. Defaulting to `OnDemand` / `Deferred` behind `tool_search` keeps `S0` compact and predictable.

### Why gate all four MCP annotation hints behind `trust_annotations = false`?

Third-party MCP servers can mislabel or maliciously misreport `read_only_hint`, `destructive_hint`, `idempotent_hint`, or `open_world_hint`. Gating all four hints by default ensures permission checks and `ExecutionMode::Sequential` do not depend on server self-reporting; users can opt in per server.

### Why treat skill `allowed-tools` as non-authorizing metadata?

Allowing a skill's `SKILL.md` to grant tool permissions turns installing an instruction package into a silent privilege escalation. Keeping skills strictly as instructions ensures every action passes ordinary preflight and permission checks.

### Why not wire MCP prompts, sampling, and elicitation in automatically?

Prompts inject untrusted instructions, sampling requests unauthorized model calls, and elicitation opens interactive user dialogs. Leaving them to extensions that explicitly adopt approval and suspension contracts prevents ungoverned channels.

### Why not tombstone revoked tools as `Hidden`?

Marking a revoked or uninstalled tool `Hidden` blurs "registered for host-only use" with "deleted/revoked", risking stale references succeeding via host or nested calls. Removing revoked tools and bumping `catalog_generation` / `revocation_generation` makes stale calls fail closed immediately.

## Consequences

- **Benefits:**
  - `S0` stays compact under `OnDemand` MCP loading and 16 KiB skill metadata caps; first-time activation tail-appends without forcing a `ContextEpoch` switch.
  - Stale MCP calls fail closed on `(catalog_generation, server, original_tool_name, client_instance)` mismatch, and security revocations emit `EpochSwitchReason::SecurityRevocation`.
  - Credential isolation, strict `SKILL.md` validation, symlink rejection, and 24,000-byte UTF-8-paginated `SkillTool` loading with `BoundedSkillLoadCache` close trust and context-blowup gaps.
  - Secondary hosts can enable, replace, or disable MCP, skills, `ToolSearchIndex`, and `ToolOverlayPolicy` without `loom-coding-agent`.
- **Costs and trade-offs:**
  - First-time deferred/MCP activation still incurs a one-time downstream cache break on providers where appending to `tools` invalidates cached `system`/`messages` prefixes.
  - Gating all four MCP annotation hints by default increases approval prompts and reduces parallelism until a user explicitly opts into `trust_annotations = true` per server.
  - Strict frontmatter and symlink validation skips malformed skills with a diagnostic rather than loading them leniently.

## Deferred

- **Standalone `ToolCatalog` struct:** `Toolkit` currently owns catalog state, `catalog_generation`, and `revocation_generation` directly rather than splitting into a separate `ToolCatalog` type.
- **Hard per-tool schema/description byte truncation caps:** schemas and tool descriptions are serialized deterministically, without hard per-tool byte truncation limits yet.
- **MCP `2026-07-28` stateless protocol revision:** `server/discover`, MRTR, `subscriptions/listen`, and `ttlMs`/`cacheScope` remain deferred behind the transport version seam; the default initialize version remains `2025-06-18`.

## Verification

- `crates/loom-core/tests/toolkit.rs` and `crates/loom-runtime/tests/mcp_catalog_generation.rs`: `catalog_generation`, `revocation_generation`, `EpochSwitchReason::SecurityRevocation`, and stale-call rejection.
- `crates/loom-mcp/tests/client_hardening.rs`, `crates/loom-mcp/tests/tool_adapter.rs`, and `crates/loom-runtime/tests/mcp_lifecycle.rs`: `OnDemand` lazy connect, timeout hygiene, failed `list_changed` preservation, progress-reset idle timeout, cancellation, and `trust_annotations = false` gating all four hints.
- `crates/loom-resources/tests/skill_body_paging_and_cache.rs`, `crates/loom-runtime/tests/resource_reload.rs`, and `crates/loom-runtime/tests/skill_cache_delivery_and_shutdown.rs`: strict validation, symlink rejection, 24,000-byte UTF-8 pagination, `BoundedSkillLoadCache`, and atomic `reload_resources`.
- `crates/loom-secondary-host/tests/tools_skills_mcp.rs` and `crates/loom-secondary-host/tests/resource_reload.rs`: secondary-host enable/replace/disable proofs without `loom-coding-agent`.

## Related

- [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md)
- [Context Engineering System](./2026-12-23-context-engineering-system.md)
- [Execution Context](../../proposed/architecture/2026-12-23-execution-context.md)
- [Approval System](../../proposed/architecture/2026-12-23-approval-system.md)
- [Hooks System](../../proposed/architecture/2026-12-23-hooks-system.md)
- [Subagent System](./2026-12-23-subagent-system.md)
