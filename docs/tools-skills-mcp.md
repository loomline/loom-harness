# Tools, Skills, and MCP Architecture in `loom-harness`

English | [中文](zh/tools-skills-mcp.md)

> Companion design record: [2026-12-23-tools-skills-mcp.md](../.agents/notes/proposed/architecture/2026-12-23-tools-skills-mcp.md)
>
> Related design records: [Context Engineering System](../.agents/notes/proposed/architecture/2026-12-23-context-engineering-system.md), [Execution Context](../.agents/notes/proposed/architecture/2026-12-23-execution-context.md)
>
> Status: **Partially Implemented**. Landed on `main`: `Toolkit`/`ToolLoadout`, `tool_search`, `LazyGroupLoader`, `SkillTool` deduplication, `loom-mcp` client, and `McpManager` lazy connect. Remaining target hardening: catalog generation linked to `ContextEpoch`, call binding to `(catalog_generation, server, tool, client)`, credential layer isolation, and skill body load cap.
>
> Cross-cutting contracts, conflict resolutions, and delivery phases are governed by the [System Optimization Plan](system-optimization-plan.md). For request projection, prefix caching, and `S0`–`S3` segments, see [Context Engineering](context-engineering.md); for execution identity, state, services, and delegation, see [Execution Context](execution-context.md); for atomic commits and recovery, see [Session Persistence](session-persistence.md); for tool confirmation and authorization, see [Approval and Permissions](approval.md).

An agent's capabilities enter the model through three doors only: **Tools** are functions that execute and produce effects; **Skills** are instruction packages describing workflows and bundled resources; **MCP** is the protocol adaptation layer to external tool and resource servers. All three look like "more context", yet they obey different contracts. Tools go through argument validation, permission decisions, and effect commits. Skills carry instructions, never permissions. MCP servers are implemented by third parties; their descriptions, annotations, and outputs are untrusted, and their connection lifecycle spans the whole session.

`loom-harness` is a microkernel plus plugin agent harness. `loom-core` owns only the minimal loop and provider-agnostic contracts; base tools, skill discovery, the MCP client, and lifecycle orchestration live in optional capability crates or host wiring. This document defines the target architecture for those three capability surfaces. The core rule is:

> Registered does not mean model-visible, callable, or authorized. The tool catalog is host truth; the model-facing tool surface is a per-turn projection derived from the catalog and governed by budgets. Skills are instructions, not permissions. MCP is an external capability adapter, not a new tool kind.

---

## 1. Why capability intake needs a unified architecture

Consider the moment an ordinary session starts:

```text
Start session
  -> 6 base tools + 6 extension/builtin tools
  -> 3 installed extension packages, each with tools and skills
  -> 4 configured MCP servers exposing 120 remote tools in total
  -> 40 skills across workspace and user directories
  -> the model issues one tool call
```

Without a unified catalog and projection contract, every arrow becomes a local patch: putting every tool into `S0` at once balloons tool schemas, consumes tokens, and breaks prefix caching; putting only skill descriptions into the prompt loses skill bodies; concatenating MCP server text into the system prompt turns untrusted text into instruction injection; collapsing registry and permission tables into one boolean lets "model-visible", "callable by nested tools", and "allowed by user policy" substitute for one another.

Seven architectural problems follow:

1. **Tool-space inflation and cache churn.** Extensions, packages, and MCP bring far more tools than any task needs. Tool lists that jitter with connection state invalidate the `S0` prefix repeatedly.
2. **Visibility, callability, and authorization conflated.** Model-invisible tools may still be called by nested or host calls; model-visible tools still require the permission gate.
3. **Third-party content is untrusted.** MCP tool descriptions, annotations, server instructions, and returned content may be adversarially crafted; skill bodies are instructions supplied by projects and need a trust boundary too.
4. **On-demand availability versus non-blocking execution.** Lazy connections, deferred tools, and search activation make "not ready yet" a first-class state instead of blocking the whole turn.
5. **Skills mistaken for capability grants.** Fields such as `allowed-tools` become dangerous unless their semantics are explicit and non-authorizing.
6. **MCP details leaking into the core.** `mcp__` naming, OAuth, stdio processes, `mcp.json` paths, and annotation-trust switches do not belong in `loom-core` or the generic loop.
7. **Catalog drift, reloads, and collisions.** Extension reloads, MCP `tools/list_changed`, package updates, duplicate tool names, and duplicate skill names change the catalog; calls must bind to a specific catalog generation and server instance.

### Relationship to existing seams

This architecture extends and hardens existing contracts instead of inventing a parallel capability system:

- `Tool`, `ToolSpec`, `ToolAnnotations`, `ToolOrigin`, `ToolExposure`, `ToolScope`, `ExecutionMode`, and `ResultCompactability` are defined in `crates/loom-core/src/tool.rs`.
- `Toolkit` and `ToolLoadout` in `crates/loom-core/src/toolkit.rs` and `crates/loom-core/src/loadout.rs` provide groups, namespaces, deferred activation, and narrow-only ceilings.
- `tool_search`, pluggable `ToolSearchIndex`, and `LazyGroupLoader` exist in `crates/loom-runtime/src/tools/tool_search.rs`.
- Base file and shell tools live in `crates/loom-tools` and support backend replacement and per-file mutation locking.
- `SKILL.md` discovery, `ResourceSet`, `SkillTool`, and the skill metadata budget live in `crates/loom-resources`; `ResourceDiscoveryHook` is already present.
- `loom-mcp` already provides stdio and streamable HTTP clients, protocol version negotiation, name sanitization, `McpServerConfig`, `McpToolAdapter`, and `OAuthTokenStore`.
- `loom-runtime::mcp` already provides `McpManager`, connect policies, lazy group loading, `tools/list_changed` listeners, reconnect, and `/mcp` commands.
- Extension tools arrive through `loom-ext`'s `ToolContribution` and are merged by the runtime overlay policy `ToolOverlayPolicy`.

What this document adds is how catalog, projection, trust, and lifecycle close the loop across those seams.

---

## 2. Four planes: catalog, tool surface, skill index, MCP registry

Four distinct pieces of data must be separated before capability intake turns into a prompt dump again.

| Plane | Contents | Lifecycle | Model visibility |
| :--- | :--- | :--- | :--- |
| **Tool Catalog** | Registered `ToolDescriptor`s, groups, namespaces, origins, annotations, schemas, and generation | Updated during a session by extension reloads, MCP refreshes, and lazy group loads; updates produce a new catalog generation | Only through the per-turn `ToolLoadout` projection |
| **Tool Loadout** | Active tools, ceiling, denials, active groups, and tail-appended deferred tools for the current turn | Derived per turn; can only narrow within the ceiling or activate, never add a new tool | Active tools enter `S0` tool schemas and prompt summaries |
| **Skill Index** | Skill metadata (name, description, directory, source, model-invocable flag) and body sources | Fixed after resource loading and discovery hooks; reload produces a new index and diagnostics | Index enters `S0`; bodies are loaded on demand |
| **MCP Registry** | Server configs, connection state, discovered tools and resources, trust and filter settings | Driven by lazy connects, reconnect backoff, `list_changed` refreshes, and config diffs | Server tools become visible only after activation through the catalog and loadout |

The four planes answer four different questions:

- **Catalog:** "Which capabilities exist in this deployment, and where do they come from?"
- **Tool surface:** "Which tools can the model see and call this turn?"
- **Skill index:** "Which process knowledge is discoverable, and where do bodies come from?"
- **MCP registry:** "Which external servers exist, which are connected, and what do they expose?"

```mermaid
flowchart TD
    SRC["Base tools / extension & package contributions / host dynamic tools"] --> CAT["ToolCatalog: descriptors, groups, namespaces, origins, generation"]
    MCPR["McpRegistry: config, connections, discovery, filters"] -->|registered after connect and activation| CAT
    CAT --> LOAD["ToolLoadout: ceiling, groups, search activation, denials"]
    LOAD --> S0["S0: model-visible tool declarations and prompt summaries"]
    SK["SkillCatalog: metadata index and body sources"] --> S0
    SK -->|SkillTool or /skill: command| BODY["Skill body enters S2"]
    S0 --> CALL["Model tool call -> preflight -> permission -> ToolContext"]
    CALL --> RES["ToolResult -> output budget / ContextHandle -> S2"]

```

The catalog is the source of truth; the model tool surface is only a projection. Skills are not registered as tools; they contribute an index and on-demand bodies. MCP tools become ordinary `Tool` implementations once in the catalog, differing only in `ToolOrigin::Mcp(server)`.

---

## 3. Tool architecture

### 3.1 Contract: keep the kernel thin

`loom-core` keeps only the minimal contracts needed by the model loop and execution:

- The `Tool` trait exposes `name`, `description`, `parameters`, execution mode, exposure tier, namespace, grouping attributes, annotations, read-only and concurrency-safe flags, and `execute(args, ctx)`.
- `ToolSpec` carries the provider-agnostic descriptor; `ToolDefinition` contains only the model-visible `name`, `description`, and `parameters`.
- `ToolAnnotations` are advisory hints: `read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`, `file_edit_hint`, `shell_command_arg`, `workdir_arg`, and `path_arg`. Providers never see them; enforcement stays in the permission layer.
- `ToolOrigin` is host-stamped as `Builtin`, `Extension(id)`, `Package(id)`, `Mcp(server)`, or `Custom(label)` and drives precedence, child filtering, provenance display, and permission attribution.
- `ResultCompactability` is a domain-agnostic hint used by context engineering to decide whether older results may be microcompacted.

The following concepts **do not** enter `loom-core`: `mcp__` naming, MCP config or OAuth, `codemode`, the skill catalog, model catalogs (such as whether a model supports tool search), and concrete tool names (`bash`, `apply_patch`, `read`). They belong to capability crates or hosts. `ToolExposure` expresses model visibility only; callability and authorization are independent:

| Concept | Owner | Meaning |
| :--- | :--- | :--- |
| **Model visibility** | `ToolExposure` and `ToolLoadout` | Whether a tool enters this turn's model declarations and whether it is searchable |
| **Call surface** | Host policy, `nested_tool` limits, and `ToolOverlayPolicy` | Whether host or nested calls may reach the tool; `Hidden` tools are host-callable only by default |
| **Authorization** | Permission gate and policy engine | Even a visible, callable tool must pass policy evaluation |

Optional presentation metadata (tool prompt snippets, guidelines, UI renderers) lives in the runtime or host descriptor and does not expand `loom-core`'s `ToolSpec`.

### 3.2 Registration, origin, replacement, and revocation

Tool sources and attribution rules:

1. **Base tools** are built by `loom-tools` and injected by `loom-coding-agent` or a secondary host; backends (shell, search, filesystem) are replaceable.
2. **Extension and package tools** register through `ToolContribution` with an explicit `ExtensionOrigin`. The runtime overlay `overlay_tools` merges deterministically in load order: a same-named external registration replaces a base slot only if `ToolOverlayPolicy::allow_replace_base` allows it; new names append at the tail; disabled base tools are removed by `is_disabled` while non-builtin replacements survive.
3. **MCP tools** are registered by `loom-runtime::mcp` after connect and discovery with `ToolOrigin::Mcp(server)` and the `mcp__` namespace, so they do not participate in ordinary same-name replacement.
4. **Context recovery tools** (`context_read`, `context_search`) are explicitly enabled by `loom-runtime::tools`; `context_search` registers as `Deferred`.
5. **Host dynamic tools** register through public traits or adapters with origin `Custom(label)`.

The overlay always records the winning origin for each name. When external registrations collide, `ToolOverlayPolicy` rejects or replaces them and records a diagnostic; nothing is silently dropped, and late registrations never overwrite builtin policy without a trace.

**Revocation is not hiding.** Extension reloads, package uninstall, MCP server removal, or a security revocation by `Hook::tool_loadout` produce a new catalog generation. Revoked tools disappear from the catalog, and callbacks or calls holding the old generation fail structurally with `stale generation` / `tool_unavailable`. Unlike some implementations, a revoked tool is never re-registered as `Hidden` to leave a tombstone; `Hidden` means "registered but not model-visible", not deletion.

### 3.3 Tool catalog and per-turn `ToolLoadout`

The **catalog** (`ToolCatalog`) is a session-scoped immutable snapshot containing every `ToolDescriptor` (name, description, namespace, exposure tier, origin, groups, default-active flag, read-only flag, annotations), groups, namespaces, and a catalog generation. Lazy groups and MCP servers register through `register_dynamic_group` once loaded, adding new entries; search and group activations are recorded in shared activation state.

The **tool surface** (`ToolLoadout`) is derived each turn with only two operations, narrowing and activation:

- Every non-`Hidden` tool starts in the ceiling; `allow_only` can only intersect the ceiling; `disable` writes to the denial set and cannot be undone.
- Group activation defaults come from `ToolGroup.default_active`; while a group is inactive, its members are absent from model tool declarations.
- `Deferred` tools start inactive and can be activated by `tool_search`, namespace activation, group activation, or a host loadout; `Hidden` tools never enter model declarations.

| `ToolExposure` | Model-visible | Searchable | Default active | Typical use |
| :--- | :---: | :---: | :---: | :--- |
| `Direct` | yes | yes | yes (unless group-gated) | Common base tools |
| `Deferred` | after activation | yes | no | MCP tools, lazy capabilities, optional recovery tools |
| `ModelOnly` | yes | yes | yes | Model-visible but omitted from user tool listings |
| `Hidden` | no | no | no | Host-only or explicit nested calls |

`tool_search` ranks `Deferred` tools and pending groups deterministically (BM25 by default, replaceable via `ToolSearchIndex`). Matches activate tools or groups and **append at the tail** of the active tool sequence within the current `ContextEpoch`; existing schemas are never reordered. Newly activated deferred tools are reported as an expected tool-prefix extension for the activation turn, not an unexpected fork; activation is sticky within the epoch to avoid per-turn churn.

**Pending groups** are explicit state: `LazyGroupLoader::pending_groups` reports groups not yet loaded (for example an unconnected `mcp:<server>`); `load_groups` loads them and registers tools and groups into the `Toolkit`. Loading is bounded by the cancellation token and call deadline and does not hold a long-lived manager lock. Failed loads return structured errors and expose no tools; already loaded tools are unaffected. If loading cannot finish within the turn budget, search returns a pending status and the refreshed catalog is used on a later turn rather than blocking indefinitely.

**Security revocation versus temporary unavailability** follow the same distinction as context engineering's three-level tool-space governance:

1. Security or permission revocation, extension uninstall, or MCP server removal: remove from the catalog immediately and open a new `ContextEpoch` (`SecurityRevocation` / `ToolSchemaChanged`).
2. Temporary unavailability (mode restrictions, unmet conditions): keep the `S0` schema byte-stable and return a structured `tool_unavailable_in_state` preflight error.
3. Deferred activation: tail-append and remain sticky.

**Schema budgets.** Per-tool descriptions, parameter schemas, and group metadata have byte caps. Name sanitization and length limits live only in adapters (such as MCP). Model declaration serialization must be deterministic (ordered maps/sets, never hash iteration order). `ToolSearchTool` descriptions and group lists also obey byte caps.

### 3.4 Preflight, parallelism, and execution

All tools — base, extension, package, MCP, nested tool calls, and the skill reader — run the same pipeline:

```text
Model returns tool calls (source order)
  -> sequential preflight: argument coercion and JSON Schema validation
  -> before_tool_call (may rewrite; rewritten calls are re-resolved and re-validated)
  -> fail-closed permission gate (see Approval and Permissions)
  -> if any tool in the batch declares Sequential, the whole batch runs sequentially; otherwise parallel
  -> execute with ToolContext carrying invocation/operation identity, cancellation, remaining deadline, services, and state views
  -> collect results in source order and commit effects (see Execution Context)
```

Key execution contracts:

- `ToolContext` is derived from Execution Context and carries `ExecutionRef`, `ExecutionFrame`, cancellation, deadline, service views, and state overlays. Tool implementations never infer identity from environment variables or ambient state.
- Tools declare only their own requirements and behavior: `execution_mode` (every mutating tool must declare `Sequential`), `is_read_only`, `is_concurrency_safe`, `annotations`, `scope`, and `result_compactability`. Permission modes and approvals are injected by the host orchestrator; tools never approve themselves. External OS/container isolation is outside `loom-harness` and applied by the host around its execution backends.
- Concurrent writes to the same resource serialize through a normalized-path mutation lock (`with_file_mutation_lock`) or a generic resource lock; different resources still run in parallel.
- Failures, invalid arguments, unknown tools, and out-of-ceiling calls return structured error results; tool panics are isolated by core into error results and the loop continues.

**Results are separated from model content.** `ToolResult` distinguishes model-visible content, the error flag, and optional structured output. Large outputs pass through the output budget before entering `S2`: head and tail are kept, a `blob:<sha256>` receipt and `ContextHandle` are created, and the model sees only a bounded summary and handle; error results preserve the tail root cause (see Context Engineering). `structured_output` serves nested or programmatic callers within a total size cap; it is not a path around the budget into the model context. UI details belong to the host and are never sent to providers.

**Nested tool calls** (such as `execute_tool` or code mode) reuse the same validation, permission, and event pipeline with structured parent `operation_id` lineage, bounded by maximum depth, record count, and preview length (`crates/loom-core/src/nested_tool.rs`). Nested calls reach only tools within the current `ToolLoadout` ceiling; denied or out-of-ceiling tools are unreachable; `Hidden` tools are callable by a host only when explicitly authorized. Nested-call summaries and state count toward the parent operation's effects; results are never disguised as model-issued assistant tool calls.

### 3.5 Trust, permissions, and prompt injection

- **Annotations are hints.** `ToolAnnotations` never reach provider requests and never trigger automatic allowance. The permission layer receives host-resolved annotations in `PermissionRequest` as inputs; MCP server self-reported `readOnlyHint` is **not** trusted by default (`trust_annotations` defaults to `false`) and maps to read-only hints and `is_read_only` only when a user enables trust explicitly.
- **Tool descriptions and schemas are data.** Extension, package, and MCP descriptions, server instructions, and parameter documentation are length-capped, control-character sanitized, and labeled with provenance in prompts; they cannot override system instructions or grant permissions.
- **Skills never grant capabilities.** Instructions in skill bodies execute only through ordinary tools under the same permission gate; `allowed-tools` is parsed as metadata only and does not enforce allowlists by default.
- **Visibility is not authorization.** The model cannot call inactive deferred tools, and even activated tools must pass preflight and permission checks; `ToolLoadout` governs attention and schema budget, not security.
- **Approvals bind the deterministic action.** Approval targets the final rewritten and re-validated arguments and digest; execution identity, origin, and extension generation enter the approval request (see Approval and Permissions).

---

## 4. Skill architecture

### 4.1 Positioning and format

A skill is an **instruction package** for an agent, following the Agent Skills convention: a directory with at least `SKILL.md`, YAML frontmatter, a Markdown body, and optional `scripts/`, `references/`, and `assets/` subdirectories.

Target `SKILL.md` fields:

| Field | Required | Constraints and semantics |
| :--- | :---: | :--- |
| `name` | yes | At most 64 characters, lowercase letters, digits, and hyphens; no leading/trailing hyphen or consecutive `--`; globally unique for lookup and commands |
| `description` | yes | Non-empty, at most 1024 characters; the primary routing signal describing what and when |
| `disable-model-invocation` | no | When `true`, hidden from the model skill index and `SkillTool` refuses model-by-name invocation; still callable explicitly via `/skill:<name>` |
| `allowed-tools` | no | **Parsed as metadata only; never an authorization grant by default.** Hosts that support it may only narrow the tool surface for that invocation, never widen permissions |
| `license` / `compatibility` / `metadata` | no | Preserved or displayed as-is; unknown fields are tolerated and retained for forward compatibility |

Additional rules:

- Name/description validation failures produce diagnostics; a missing `description`, malformed frontmatter, or a directory without `SKILL.md` is not loaded. Duplicate names produce deterministic diagnostics and are never silently merged.
- Symlinks and non-regular files in skill directories follow host resource policy and are rejected (consistent with context instruction files) to prevent escaping trusted roots.
- Skill bodies are model-visible instructions without permissions; scripts and resource mutations inside skills run through normal tools and permission decisions.

### 4.2 Discovery, sources, and trust

`loom-resources` accepts only explicit roots and options and defaults no application paths (`WorkspaceLayout` and the host supply directories). The reference host `loom-coding-agent` uses this default loading order:

1. User layout skills directory (explicitly passed by the host);
2. User `~/.agents/skills` (when enabled and configured);
3. User extra skill directories;
4. Project layout skills directory (requires `trust_project`);
5. Project `.agents/skills` (requires `trust_project`);
6. Project extra skill directories (requires `trust_project`);
7. Extension-sourced extra skill directories.

Later same-named skills override earlier ones and record an override diagnostic. Extensions and packages contribute `SkillContribution` through `ResourceDiscoveryHook` (virtual path `<extension>`, source extension) or through package manifest `skills` declarations; contributions carry structured fields only, never filesystem handles. The loader deduplicates canonical roots, enforces trust gates, and sorts diagnostics deterministically.

Trust boundaries:

- Project skill roots and project extension/package contributions require project trust; untrusted roots are skipped with `untrusted_skipped` diagnostics.
- Skill enable/disable configuration is accepted only from the user config layer or session flags; an untrusted project layer cannot silently disable user skills or enable project skills.
- Extension discovery failures affect only that extension's contributions and emit diagnostics without breaking base resources.

### 4.3 Three levels of progressive disclosure

```mermaid
flowchart LR
    L1["Level 1: S0 skill index (name, description, directory)"] --> L2["Level 2: load SKILL.md body on demand"]
    L2 --> L3["Level 3: access references/, scripts/, assets/ on demand"]
```

**Level 1: index in `S0`.** Only non-`disable-model-invocation` skills are listed, one line per skill with name, description, and absolute skill directory, plus guidance to resolve relative paths. Rendering obeys a byte budget (default `DEFAULT_SKILLS_METADATA_MAX_BYTES = 16 KiB`), truncating on whole-entry boundaries with an omission footer and a `/skill:<name>` hint. Ordering is deterministic for prefix-cache stability. Full bodies never enter `S0`.

**Level 2: load bodies on demand.** Two paths:

1. **Model tool `SkillTool` (name `skill`).** Parameters are `name` and optional `args`; `loom-resources::SkillTool` is read-only and returns the expanded body with directory-resolution guidance. A `disable-model-invocation` skill returns an error pointing to `/skill:<name>`; unknown skills return errors. Successful loads are deduplicated per session by `(skill_name, content_sha256)`: reloading the same body returns a short reference instead of repeating it; reloads or session cleanup reset the cache.
2. **Explicit command `/skill:<name> [args]`.** The host command injects the body (frontmatter removed) wrapped with the skill name and directory as user input; it works for `disable-model-invocation` skills too. The command appears in command lists (`skill:<name>`) and is registered by the runtime command table or reference host, not through the model tool surface.

If a host disables or replaces `SkillTool`, skill bodies remain readable through any read-capable tool using the directory in the index. Host prompt metadata chooses the reader from tool capabilities such as `read_only_hint` and path annotations; it **never hardcodes** `read` or `bash`.

**Level 3: resources on demand.** Files in `references/`, `scripts/`, and `assets/` are read or executed through ordinary tools; the skill directory is passed as an argument and the model uses absolute paths per guidance. Skills provide no implicit execution or auto-loading; all access obeys permission policy.

**Budgets and truncation.** The index defaults to 16 KiB; body loads should enforce a single-load cap (for example 8 KiB, truncated safely on UTF-8 boundaries) with a tail warning pointing to resource paths for paged reading. Bodies enter `S2` and participate in normal microcompaction and compression; after compaction they can be recovered via `context_search`.

### 4.4 Caching, reloads, and deltas

The skill index belongs to `S0`. Rediscovery, package installs, or skill config changes during a session alter `S0` and must open a new `ContextEpoch`; a projected skill index is never silently rewritten within the same epoch. Skill bodies enter as `S2` tool results from `SkillTool` or user messages from explicit commands and do not change the tool prefix. Incremental skill delta notices (added/removed) may only appear in a new epoch or as a provenance-labeled `S3` tail note.

### 4.5 Extensions and secondary hosts

- Skill capability lives entirely in `loom-resources` and runtime assembly; `loom-core` does not know skills.
- Hosts may inject custom `ResourceLoader`s, `ResourceSet`s, extra `SkillDirSpec`s, discovery hooks, and metadata budgets, and may disable or replace `SkillTool` and the `/skill:` command.
- Optional multi-source skill providers (remote, executor, non-mountable package skills) implement listing and by-name reads through separate adapters without changing the model-visible index format; local file skills remain served by `loom-resources`.
- Secondary hosts can enable, replace, or disable skill discovery and loading without depending on `loom-coding-agent`.

---

## 5. MCP architecture

### 5.1 Layers and boundaries

MCP has three layers, each depending only on the layer below:

| Layer | Owner | Responsibilities |
| :--- | :--- | :--- |
| **Protocol client library** | `loom-mcp` | stdio and streamable HTTP transports, initialize handshake and version negotiation, requests/progress/cancellation, tool and resource discovery, `tools/list_changed` and related notifications, config schema validation, name sanitization, MCP-to-`ContentBlock`/`McpCallResult` mapping, `OAuthTokenStore` trait, `${VAR}` env reference resolution |
| **Lifecycle orchestration** | `loom-runtime::mcp` | Explicit config path loading and trust merging, `McpManager` connections, lazy group loading, reconnect, refresh listeners, cross-server name disambiguation, group assembly, `/mcp` commands and status formatting |
| **Host wiring** | `loom-coding-agent` or secondary host | Choosing config file paths and project trust, injecting OAuth storage, providing interactive login UI, wiring server tools into the session tool surface |

`loom-core` does not know MCP; `loom-mcp` does not depend on `loom-runtime`, the `loom-core` loop, or any application. Sessions without MCP configuration create no manager and pay no connection or loading cost.

Protocol and scope:

- Transports: stdio subprocess (arguments, environment, `cwd`, env allowlist, process-group shutdown) and streamable HTTP (custom headers, response-side SSE, OAuth bearer). HTTP accepts HTTPS only, with HTTP allowed on loopback.
- The current default initialize version is `2025-06-18`, negotiating `2025-11-25`, `2025-06-18`, `2025-03-26`, and `2024-11-05`. The MCP `2026-07-28` stateless protocol revision (`server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`) is **Deferred / Future Track** (see [System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)); the transport layer keeps a version adaptation seam so it can be added later without changing upper layers.
- Tools, resources, progress, cancellation, and `list_changed` notifications are supported by default. **MCP prompts, sampling, and elicitation are not wired in by default**: they touch prompt-injection, model-call authorization, and user interaction surfaces and may only be provided by an extension that explicitly integrates approval and suspension contracts; they are never automatic tools. `_meta` fields carry no semantics.

### 5.2 Configuration and trust

Configuration uses the `mcpServers.<name>` shape with explicit user and project config paths supplied by the host:

```json
{
  "mcpServers": {
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_TOKEN": "${GITHUB_TOKEN}" }
    },
    "docs": {
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${DOCS_TOKEN}" },
      "tool_filter": { "deny": ["delete_*"] }
    }
  }
}
```

Existing `McpServerConfig` fields and validation rules:

- Exactly one of stdio or HTTP: stdio uses `command`, `args`, `env`, `cwd`, and `env_allowlist`; HTTP uses `url` and `headers`; mixing fields is rejected. Plaintext bearer tokens are never stored in config; only `${VAR}` references or the OAuth store are accepted.
- `disabled`, `trust_annotations` (default `false`), `connect_timeout_ms`, `request_timeout_ms` (must be positive), and `tool_filter` (`allow`/`deny` globs with `deny` precedence, also applied to `read_resource`).
- Sanitized server names must not contain the namespace separator `__`, and sanitized namespaces must not collide; violations fail closed.
- `${VAR}` references resolve through explicit environment or `ApiKeyStore`; missing variables fail closed with errors naming the variable only, never resolved values. Resolved values stay in memory and are never written back to config.
- URLs must be HTTPS or loopback HTTP; URL entries cannot set `cwd`. Malformed config files or invalid entries fail closed for that scope.

Layering and trust:

- Project configs are read only when `trust_project` is true; same-named project entries replace user entries.
- Credential-bearing fields (secrets in `env` and `headers`, OAuth authorization) should come only from the user layer or explicitly injected settings; project layers cannot redirect user credentials to another endpoint. Host UI must show the actual endpoint and origin in use.
- Harness crates attach no default config paths; the coding agent uses `mcp.json` under its state directory, and secondary hosts may inject `McpConfig::Settings` to bypass files entirely.

### 5.3 Lifecycle, lazy connections, and catalog refresh

Connect policies are controlled by `McpConnectPolicy`:

| Policy | Behavior |
| :--- | :--- |
| `OnDemand` (default) | Servers stay `Idle` until `tool_search` activates their group, a group is explicitly activated, or `/mcp connect` runs. Ordinary turns never block on unrequested servers. |
| `Background` | Connections start in the background at session creation; turns harvest completed results without waiting. |
| `Eager` | Turns wait for all configured servers to connect before model calls (legacy behavior, opted into explicitly). |

Server states are `Idle`, `Pending`, `Connected { tools, resources }`, or `Failed { error }`, with `last_error` recorded. States are observable through `/mcp`, protocol events, and host UI. `McpManager` owns connections and discovery results; state changes do not require rebuilding the session.

Lazy activation:

1. `tool_search` or an explicit group activation requests the `mcp:<server>` group; `LazyGroupLoader::pending_groups` reports the pending group.
2. The loader connects without holding the manager lock, bounded by the cancellation token, call deadline, and connect timeout (default 10 seconds, overridable per server).
3. After connect and successful `initialize`, it pages through `tools/list` and optional `resources/list`; a server without resource support is not a connection failure.
4. Discovered tools pass filtering, naming, and annotation trust processing before registering into the catalog; the group and tools append at the tail on the next turn. If the turn budget expires, the pending state remains and no tools are partially exposed.
5. On config changes or session reload, `McpManager` bumps its generation and closes stale clients (including stdio process groups); calls on old generations fail and ask for re-activation.

Refresh and reconnect:

- Listen for `notifications/tools/list_changed` and `notifications/resources/list_changed`. Refresh diffs the new discovery against the old catalog and updates tool signatures and groups on success; on failure, old tools stay in service and `last_error` is recorded so capabilities do not vanish.
- Connection failures and disconnects reconnect with bounded exponential backoff (default maximum 3 attempts); exhausted retries enter `Failed`, calls return structured errors, and there is no cross-server fallback.
- Each model step's tool declarations and MCP adapter calls bind to the catalog generation, server name, original tool name, and client instance active at preparation time. After a refresh or server replacement, calls prepared against an old generation are rejected with structured errors rather than executing against a new instance, preventing drift between what the model saw and what runs.
- Each MCP request has an idle timeout reset by progress notifications; dropping a request sends a cancellation notification through the transport and cancels only that request. Transports close at session end or manager drop.

### 5.4 Naming, filtering, and exposure

- **Naming.** Model-visible names are `mcp__<server>__<tool>`, with every non-`[A-Za-z0-9_]` character replaced by `_` and a 64-character cap; overlong or colliding names get the first 8 hex characters of the SHA-256 of `server\0tool` as a suffix. Cross-server collisions use deterministic suffixes `_2`, `_3`, and so on. Server namespaces are `mcp__<server>`. Adapters keep original server and tool names for protocol calls; the model-visible name is only a sanitized alias.
- **Filtering.** `McpToolFilter` gives `deny` precedence over `allow`; an empty allow list permits every non-denied tool. Filtering applies to tools and the synthetic `read_resource`.
- **Exposure.** Each server forms a group `mcp:<server>`, inactive by default; its tools enter the catalog with `Deferred` semantics (hosts may opt into direct exposure or default-active groups). Server tools enter model tool declarations only after search, group activation, or explicit loadout activation. Server instructions and group descriptions appear as bounded group metadata and tool descriptions labeled as MCP, never concatenated into system instructions.
- **Resource tool.** Each server declaring resources may expose one synthetic read-only tool `mcp__<server>__read_resource` taking `uri`, described with a bounded resource preview (at most 20 entries, 4000 characters total, truncated beyond that). It carries a read-only annotation and passes ordinary permission evaluation; resource listing and reading get no exemption from the tool surface.
- **Server annotations.** `tools/list` annotations map to `ToolAnnotations`, but `read_only_hint` and `is_read_only` map only when `trust_annotations` is explicitly enabled for the server; `destructive_hint`, `idempotent_hint`, and `open_world_hint` are kept as hints and never auto-approve. Untrusted server tools are treated as non-read-only and potentially mutating, and `McpToolAdapter` defaults to `ExecutionMode::Sequential`.

### 5.5 Authentication and credentials

- `McpClient`'s HTTP transport reads bearer tokens from `OAuthTokenStore` keyed by server name and endpoint; stores may be injected in-memory or host-provided file stores. Missing, malformed, unrefreshable tokens and 401 responses fail closed and surface as auth-required/failed server states rather than anonymous retries.
- Credential storage and interactive login flows belong to the host or optional adapters: authorization code, PKCE, dynamic client registration, and local callback flows never enter `loom-core` or the tool loop; hosts complete login through `/mcp login`, protocol RPCs, or UI and then write to the store.
- Raw tokens, refresh tokens, and credentialed headers never enter execution state, session JSONL, propagation metadata, logs, traces, or model messages (consistent with Execution Context credential rules); resolved `${VAR}` values exist only in in-memory connection config.
- Credential scope binds server name and endpoint; project configs cannot rewrite user-layer authorization endpoints or reuse another server's credentials unless the host explicitly trusts and records the origin.

### 5.6 Results, errors, cancellation, and truncation

- MCP `tools/call` results map to loom content blocks: text, images, and audio map natively (media uses the single `ContentBlock::Media` representation); embedded resources and resource links unwrap to text or media; unknown types are preserved as compact JSON text. When content is empty, `structuredContent` is serialized as JSON text so structured-only results remain visible to the model. `isError` maps to an error tool result.
- `structuredContent` is also stored in the tool result's structured output for nested or programmatic callers, within total size caps and without client-private metadata such as `_meta`.
- Truncation happens uniformly at the result boundary: model-visible text obeys the output budget and `ContextHandle` governance (full content stored as `blob:<sha256>`), progress notifications map to `ToolExecutionUpdate`, and errors keep the tail root cause. Resource reads follow the same budget.
- Errors use `LoomError` categories and phases: config, protocol, transport, timeout, and permission errors remain distinguishable; JSON-RPC errors from servers never masquerade as successful results. Cancellation propagates from `ToolContext` to MCP requests and sends cancellation notifications; tool calls with side effects are never retried automatically.
- Text and resources from MCP are **untrusted data**, enter context with provenance labels, and are protected by instruction/data separation (`ProvenanceFormatter`); being a tool result does not bypass provenance isolation.

### 5.7 Composability, disabling, and replacement

- MCP support in `loom-runtime` is optional: no config source means no `McpManager`; hosts may explicitly disable MCP so no client is constructed, no listener runs, and `/mcp` is not exposed.
- Hosts may inject their own `McpConfig`, OAuth stores, connect policies, timeouts, and reconnect settings, wrap or replace the manager, or build their own adapter layer directly on `loom-mcp`.
- The coding agent's `/mcp` command, default config paths, and status display are reference host wiring; the runtime provides data structures and formatting helpers without application paths.
- Secondary hosts can enable, replace, or disable MCP without depending on `loom-coding-agent`, injecting tool surfaces and permission policies through public traits.

---

## 6. Intersections with context engineering and execution context

### 6.1 Request projection

| Source | Segment | Cache semantics on change |
| :--- | :--- | :--- |
| Model-visible tool declarations and prompt summaries | `S0` | Tool removal, replacement, or reordering opens a new `ContextEpoch`; deferred activation tail-appends and is reported as an expected extension |
| Skill metadata index | `S0` | Skill reloads or rediscovery open a new `ContextEpoch` |
| Skill bodies (`SkillTool` or `/skill:`) | `S2` tool result or user message | Pure append, never changes the tool prefix |
| MCP group descriptions and tool descriptions | `S0` (when tools activate) | First-time activation of deferred tools or MCP server groups strictly **tail-appends** and stays sticky **without opening a new `ContextEpoch`** (logged as an expected tool-prefix extension). Any removal, schema change, replacement, reorder, or security revocation of an active tool (including `tools/list_changed` altering active tools) bumps `catalog_generation` and **opens a new `ContextEpoch`**. Background refreshes of inactive groups do not switch epochs. |
| MCP tool results and resource reads | `S2`, large outputs become `ContextHandle` | Pure append governed by output budgets and compression |
| `/mcp` status and skill diagnostics | Command output / UI events | Not in model context unless the host explicitly submits them |

Server instructions and skill descriptions are byte-budgeted and provenance-labeled. Any third-party ability to contribute free text to `S0` must go through deterministic truncation and ordering so repeated runs stay byte-identical.

### 6.2 Execution context

- Every tool call, MCP call, skill read, and nested call carries `ExecutionRef` and `ExecutionFrame`; results, progress, and error events share the same identity.
- Tool-written state and artifact receipts commit through `ExecutionEffects` (see Execution Context); skill bodies and MCP results are result content and never write session state directly.
- MCP server processes and remote endpoints **do not** receive Loom execution state, services, or call leases in an `ExecutionEnvelope`; only bounded trace metadata explicitly configured by the host is allowed. MCP progress and cancellation remain control paths.
- Credentials resolve through host brokers or stores and never enter state, logs, traces, or model messages; skill scripts run through ordinary tools under the same credential and approval boundaries.
- Child agents narrow the tool surface from the parent's effective ceiling: they inherit active tools and deferred discipline but gain no out-of-ceiling tools, credentials, or MCP server authorization; a fresh child session has a read-only `SkillCatalog` without inheriting parent-session load caches. Foreground/background cancellation and derivation follow `ChildExecutionSpec` in Execution Context.

---

## 7. End-to-end examples

### 7.1 On-demand MCP discovery

```text
Session starts with github and docs MCP servers configured (neither connected)
  -> tool_search("create github issue") searches pending group mcp:github
  -> LazyGroupLoader connects to github within the deadline, initializes, tools/list returns 40 tools
  -> filters apply, names sanitize to mcp__github__create_issue and peers, group registers and activates at the tail
  -> next model request tail-appends these tool declarations in S0 (reported as expected tool-prefix extension)
  -> model calls mcp__github__create_issue
  -> preflight validates arguments -> before_tool_call -> permission gate (untrusted server annotations, treated as mutating)
  -> McpToolAdapter uses the bound server instance and original tool name with operation cancellation, deadline, and progress
  -> progress maps to ToolExecutionUpdate; text over budget stores blob:<sha256> and returns a summary plus handle
  -> results commit in source order; the next model call sees bounded results in S2
```

If the user cancels the operation first, only the MCP request is cancelled and notified; the invocation is not marked cancelled. If github refreshes its tool list, the new catalog takes effect next turn, and calls prepared against the old generation fail structurally instead of hitting a new client.

### 7.2 Implicit and explicit skill invocation

```text
S0 skill index lists pdf-tools: extract PDF text and forms (directory: /home/u/.loom/skills/pdf-tools)
  -> the model decides it needs the skill and calls skill(name="pdf-tools")
  -> SkillTool reads the SKILL.md body with guidance to resolve relative paths against the skill directory
  -> records (pdf-tools, sha256); the body enters context as an S2 tool result
  -> the model reads accesses references/ and scripts/ by absolute path via read/bash under permission checks
  -> the model calls skill(name="pdf-tools") again with unchanged content: only a short "already loaded in this session" reference returns
```

When the user types `/skill:pdf-tools extract forms`, the host injects the full body wrapped with `<skill>` as user input directly; even if the skill sets `disable-model-invocation`, this explicit path works while the model's `skill` tool call is rejected with a pointer to `/skill:pdf-tools`.

### 7.3 Name collisions and replacement

Two servers both declare `search`: the first becomes `mcp__alpha__search`, the second `mcp__beta__search`. Within one server, tools that collide after sanitization or exceed the length cap receive hash suffixes; cross-server collisions use deterministic `_2`, `_3` suffixes. When an extension registers a tool with a base tool's name, `ToolOverlayPolicy` decides replacement: allowed replacements take the base slot and record the new origin; disallowed ones keep the base tool and record a rejection diagnostic. MCP server removal or extension reload bumps the catalog generation, and old-generation calls fail with structured errors.

---

## 8. Security invariants and failure semantics

1. **The catalog is truth; the surface is derived.** The model tool surface can only narrow or activate from the catalog, never introduce unregistered tools; `Hidden` tools never appear in model declarations or search.
2. **Visibility is neither callability nor authorization.** Every call passes argument validation, re-validation after rewrites, and the permission gate; nested calls follow the same rule.
3. **Third-party metadata is untrusted.** MCP descriptions, server instructions, annotations, and skill bodies are provenance-labeled and length-capped; `readOnlyHint` takes effect only for explicitly trusted servers.
4. **Skills grant no capabilities.** `allowed-tools` is metadata only; skill bodies cannot bypass tool permissions or approvals.
5. **Revocation is not hiding.** Security or config revocations remove tools, bump generations, and open a new epoch; stale references fail closed.
6. **On-demand without blocking.** Unrequested MCP servers never block turns; connection waits are bounded by cancellation, deadline, and timeout; timeouts return pending status or structured errors and never expose partial tools.
7. **Config fails closed.** Malformed configs, invalid entries, namespace collisions, missing environment variables, invalid URLs, and untrusted project configs reject that scope without echoing secrets.
8. **Credentials never project.** OAuth tokens, headers, and resolved env values never enter state, JSONL, events, logs, traces, or model messages.
9. **Results are bounded and recoverable.** Model-visible content is budgeted and handled; full content stays in `blob:` or session entries; structured output obeys total size caps.
10. **Provenance isolation.** MCP outputs and skill bodies enter projection labeled as untrusted data or trusted instructions, never disguised as system instructions.
11. **Children only narrow.** Children gain no out-of-ceiling tools, skill trust boundaries, or MCP authorization from their parent.
12. **Secondary hosts compose.** Every capability can be enabled, replaced, or disabled without depending on `loom-coding-agent`.

Failure mappings keep existing `LoomError` categories and phase conventions:

- Unknown, out-of-ceiling, denied, or revoked tool calls: tool error results stating the unavailability reason, with no side effects.
- Invalid arguments: `InvalidRequest` tool errors before execution.
- Permission denial or failed approval: permission results or suspension (see Approval and Permissions), never execution.
- MCP config errors, name collisions, missing credentials, untrusted project config: config/permission errors fail closed without connecting.
- MCP connection or protocol failures: transport/protocol errors; old catalogs and states stay; no cross-server fallback.
- Timeouts and cancellation: distinguish tool-local timeouts, operation cancellation, and invocation cancellation; never report a tool timeout as the whole run being cancelled.
- Skill parse failures: skip the skill with diagnostics; duplicate names keep a deterministic winner plus diagnostics.

---

## 9. Crate responsibilities and secondary-host composability

| Crate | Owned responsibilities | Secondary-host controls |
| :--- | :--- | :--- |
| `loom-core` | `Tool`/`ToolSpec`/`ToolAnnotations`/`ToolOrigin`/`ToolExposure`/`ToolScope`, `Toolkit`/`ToolLoadout`, validation, nested-call contracts, and the tool call pipeline | Inject tools and loadout policy; zero I/O and zero application assumptions |
| `loom-tools` | Base file, search, and shell tools with replaceable `ShellBackend`/`SearchBackend`, per-file mutation locks, and base groups | Replace backends, choose a subset, or omit entirely |
| `loom-resources` | `SKILL.md` discovery, frontmatter, `ResourceSet`, `SkillTool`, discovery hooks, options, and diagnostics | Replace loaders/resource sets, add/remove roots, set budgets, disable `SkillTool` |
| `loom-mcp` | Standalone MCP client: transports, protocol, type mapping, config schema and validation, name sanitization, env references, `OAuthTokenStore` trait | Use directly as a library with custom config and token stores; or disable |
| `loom-runtime` | Tool overlay policy, tool search and lazy group loading, context recovery tools, MCP manager and refresh listeners, session resource assembly | Custom `ToolOverlayPolicy`/`ToolSearchIndex`/`LazyGroupLoader`, injected MCP config or replaced manager, MCP off |
| `loom-ext` / `loom-ext-host` | Extension `ToolContribution`, capability and generation gating, resource discovery hook contributions | Custom extension adapters or disable the extension host |
| `loom-policy` | Permission rule evaluation over host-resolved annotations | Replace policy or rule sources |
| `loom-session` / `loom-artifacts` / `loom-compaction` | Result persistence, output budgets and `ContextHandle`, recoverable compaction | Replace storage/budget implementations; no tool-name special cases |
| `loom-protocol` / `loom-app-server` | Command descriptors (`/mcp`, `skill:*`), status and event snapshots; no model tool semantics | Custom backends and capability filtering |
| `loom-coding-agent` | Reference host defaults: skill directories, `.loom/mcp.json`, base tool set, builtin policy, and `/mcp` wiring | Never a harness dependency |
| `loom-embed` / `loom-secondary-host` | Prove enable/replace/disable without `loom-coding-agent` | Serve as the secondary-host test matrix |

Every capability remains enable/replace/disable: no MCP config creates no MCP manager; disabling skills skips discovery hooks and `SkillTool`; replacing the tool search index leaves the core loop untouched; custom skill roots and tool overlay policies require no harness crate changes.

---

## 10. Implementation order and verification strategy

Proceed in this order, each behavior change preceded by a failing regression test:

1. **Unify catalog and projection.** Harden `ToolCatalog` and `ToolLoadout` generations, origins, groups, namespaces, and narrow-only semantics; cover deferred tail-append, security revocation opening a new epoch, and pending group state.
2. **Normalize tool trust and permissions.** Route all tool sources through the same preflight and permission gate; leave MCP annotations untrusted by default; bind approvals to final validated arguments.
3. **Close the skill loop.** Harden discovery order and trust gating, metadata budgets, `SkillTool` dedupe and error semantics, the `/skill:` explicit command, reload-versus-epoch behavior, and deterministic diagnostics.
4. **Harden MCP.** Config validation and secret handling, lazy connect and cancellation, refresh diffs and generation binding, reconnect backoff, name collisions, filtering and annotation trust, result budgets, and progress/cancellation propagation.
5. **Cross-cutting and delegation.** Tool-prefix cache semantics, child tool-surface narrowing, read-only skill indexes, and MCP authorization boundaries.
6. **Secondary-host proof.** Tool overlay swapping, skill enable/disable, and MCP config injection/replacement without `loom-coding-agent`.

Tests stay deterministic and offline using `ScriptedProvider`, memory stores, fake transports, and wiremock:

- **Core contract tests.** Catalog-to-loadout only narrows; `Hidden` tools are never declared or searchable; nested calls obey depth and ceilings; parallel batches commit in source order; rewritten arguments are re-validated.
- **Skill tests.** Untrusted project roots are skipped with diagnostics; malicious frontmatter and symlinks are rejected; the 16 KiB budget truncates on whole entries with an omission hint; `disable-model-invocation` is explicit-only; identical digests return references; reloads open a new epoch.
- **MCP tests.** Fake servers cover pagination, `list_changed` refreshes, failed refreshes retaining old tools, cancellation propagation, and progress resetting timeouts; name collisions hash and `__` is rejected; `tool_filter` deny precedence; untrusted `readOnlyHint` never auto-allows; missing `${VAR}` errors leak no other values; invalid configs and URLs fail closed; lazy connects do not block ordinary turns and timeouts expose no partial tools.
- **Runtime and cache tests.** Deferred activation tail-appends and stays sticky; security revocation opens a new epoch; MCP refreshes avoid redeclaring unchanged tools; output budgets produce `blob:` handles recoverable through `context_read`.
- **Secondary-host tests.** Disabling MCP, replacing the tool search index, injecting skill roots, and custom tool overlay policies all work without `loom-coding-agent`; disabling skills or MCP loads no corresponding tools or hooks.
- **Security tests.** Credentials, resolved env values, and tokens never appear in tool results, events, logs, or captured `ModelRequest`s; untrusted MCP descriptions and skill bodies carry provenance labels; children cannot reach out-of-ceiling tools or credentials.

---

## 11. Deliberate design trade-offs

1. **Catalog versus model tool surface.** One extra snapshot and projection layer buys an auditable, cacheable, narrow-only tool surface that connection state cannot silently rewrite.
2. **MCP tools deferred by default.** One extra search or group activation before first use buys a controlled `S0` size and attention budget consistent with prefix-cache economics.
3. **Annotations untrusted by default.** Third-party read-only claims never auto-allow; permission decisions do not depend on server self-reporting, while hosts may opt into per-server trust.
4. **Skills are instruction packages, not permissions.** Skill bodies guide workflows without carrying capabilities or allowlist grants, so installing a skill never widens the permission surface.
5. **All tools share preflight and the permission gate.** MCP, nested calls, and extension tools have no approval bypass, keeping audit and recovery semantics uniform.
6. **Bounded lazy connect over blocking.** Ordinary turns never wait on unrequested servers, and waits obey cancellation and deadlines; availability may lag activation but never hangs the session.
7. **Calls bind to catalog generations.** Calls on stale generations fail instead of hitting a new server instance, keeping model-visible definitions and executed actions aligned.
8. **No hardcoded tool names or paths.** Skill readers, base tools, and MCP defaults are chosen by hosts or capability descriptors, keeping harness crates decoupled from the coding agent.
9. **MCP prompts, sampling, and elicitation are not wired by default.** They need independent approval and interaction contracts; host extensions integrate them first so the core tool surface exposes no ungoverned prompt-injection or model-call channels.
10. **Bounded metadata and recoverable outputs.** Descriptions, schemas, indexes, and outputs are budgeted; truncation preserves recovery handles instead of silently dropping or growing without bound.

## References

- [Model Context Protocol Specification 2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25/index.md)
- [Model Context Protocol 2026-07-28 changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog) *(Deferred / Future Track — `server/discover`, MRTR, `subscriptions/listen`)*
- [MCP Authorization](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization)
- [Agent Skills Specification](https://agentskills.io/specification)
- [OpenAI Codex: Agent Skills](https://developers.openai.com/codex/skills)
- [OpenAI Codex: Model Context Protocol](https://developers.openai.com/codex/mcp)
- [OpenAI Codex: Configuration Reference](https://developers.openai.com/codex/config-reference)
- [OpenAI Codex: Agent approvals & security](https://developers.openai.com/codex/security)
- [System Optimization Plan](system-optimization-plan.md)
- [Session Persistence](session-persistence.md)
- [Context Engineering](context-engineering.md)
- [Execution Context](execution-context.md)
- [Approval and Permissions](approval.md)
- [Hooks](hooks.md)
- [Middleware](middleware.md)
