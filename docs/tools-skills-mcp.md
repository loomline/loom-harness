# Tools, Skills, and MCP Architecture in `loom-harness`

English | [中文](zh/tools-skills-mcp.md)

> Companion design record: [2026-12-23-tools-skills-mcp.md](../.agents/notes/implemented/architecture/2026-12-23-tools-skills-mcp.md)
>
> Related design records: [Context Engineering System](../.agents/notes/implemented/architecture/2026-12-23-context-engineering-system.md), [Execution Context](../.agents/notes/implemented/architecture/2026-12-23-execution-context.md)
>
> Status: **Partially Implemented**. Landed on `main`: `Toolkit`/`ToolLoadout`, `tool_search`, `LazyGroupLoader`, unified skill pipeline (`SkillBuilder`, `SkillOriginScope`, `SkillRootSpec` Flat/Versioned, JSON `ManifestSpec`, 16 KiB fair-degradation S0 index, verified 1 MiB / 24,000 B paged body loading, 4 KiB bundle manifests, code-span-aware `args` expansion, `BoundedSkillLoadCache`, `ResourceSnapshotHandle`, standalone `reload_resources()` / `resource/reload`, lockfile per-file SHA-256 integrity, and `SkillsRuntimeConfig` strategy seams), `loom-mcp` client, and `McpManager` lazy connect. Remaining target hardening: tool catalog generation linked to `ContextEpoch`, MCP call binding to `(catalog_generation, server, tool, client)`, and MCP credential layer isolation.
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

A skill is an **instruction package** for an agent, following the Agent Skills convention: a directory with at least `SKILL.md`, YAML frontmatter, a Markdown body, and optional `references/`, `scripts/`, `assets/`, `examples/`, and `resources/` subdirectories (or a bare `.md` file inside a package manifest with no bundle directory, or an inline/custom provider contribution).

Every skill from every source (disk roots, JSON manifests, installed packages, `StaticRust`, Lua, RPC, and `resource_discovery` hooks) is validated through `loom_resources::SkillBuilder` into the unified `Skill` / `SkillDefinition` model.

`SKILL.md` fields:

| Field | Required | Constraints and semantics |
| :--- | :---: | :--- |
| `name` | conditional | Defaults to directory name for `Flat` roots, `<package>` directory name for `Versioned` roots (explicit `name` must match the logical directory name), and filename stem for bare `.md` package files (`bundle_root = None`); required for inline skills. At most 64 characters (`MAX_SKILL_NAME_LEN`), lowercase ASCII letters, digits, and hyphens; no leading/trailing hyphen or consecutive `--` |
| `description` | yes | Non-empty after trim, at most 1024 characters (`MAX_SKILL_DESCRIPTION_LEN`); allows `\n`, `\r`, and `\t` (collapsed to single spaces when rendering S0), rejects other `char::is_control()` and `U+2028`/`U+2029` |
| `disable-model-invocation` | no | Strict boolean (default `false`). When `true`, omitted from the S0 index and rejected by `SkillTool`; still invocable via `/skill:<name>` |
| `disable-slash-command` | no | Strict boolean (default `false`). When `true`, omitted from slash command menus and rejected by the command resolver; still visible in S0 and callable via `SkillTool`. Setting both `disable-model-invocation` and `disable-slash-command` leaves no entry point and records a warning diagnostic |
| `allowed-tools` | no | **Parsed as metadata only; never an authorization grant.** Accepts a whitespace-delimited string or string list; never widens or auto-grants tool permissions |
| `license` | no | Optional string, preserved and displayed in `/skills show` |
| `compatibility` | no | Optional string, 1–500 characters (`MAX_SKILL_COMPATIBILITY_LEN`) |
| `metadata` | no | Optional key-value map; simple YAML scalars (string, number, boolean) are coerced to strings; `null`, nested mappings, and sequences are rejected. Bounded to 64 entries and 8 KiB (`MAX_SKILL_METADATA_ENTRIES` / `MAX_SKILL_METADATA_BYTES`) |
| unknown fields | no | Retained in bounded `extra` (32 keys / 8 KiB: `MAX_SKILL_EXTRA_KEYS` / `MAX_SKILL_EXTRA_BYTES`) without interpretation |

Additional validation and data-contract rules:

- Frontmatter reads are capped at 64 KiB (`MAX_SKILL_FRONTMATTER_BYTES`); discovery streams frontmatter and body byte/line counts without retaining bodies in memory. Bodies exceeding 24,000 bytes (`WARN_SKILL_BODY_BYTES`) or 500 lines (`WARN_SKILL_BODY_LINES`) emit warning diagnostics without being rejected.
- Ordinary scan subdirectories without `SKILL.md` are silently skipped; explicitly declared paths (package manifests or discovery manifests) missing `SKILL.md` record `MissingSkillFile` diagnostics. All validation failures and collisions flow through unified `ResourceDiagnostic` entries.
- `SkillOrigin` stamps host-owned `SkillOriginScope` (`Builtin`, `User`, `Project`, `UserPackage`, `ProjectPackage`, `Extension`, `Custom`), optional `provider_id`, `SkillTrust`, and diagnostic `SkillSourceLocation`.
- `SkillBodySource` is one of:
  - `File { skill_md, bundle_root, frontmatter_digest, integrity }`: read on demand with `frontmatter_digest` staleness checks and optional per-file `FileIntegrity` SHA-256 verification for lockfile-verified packages.
  - `Inline { body, virtual_resources }`: immutable per extension generation, with bounded static read-only `virtual_resources` (up to 64 entries / 64 KiB: `MAX_VIRTUAL_RESOURCE_ENTRIES` / `MAX_VIRTUAL_RESOURCE_BYTES`).
  - `Custom(Arc<dyn SkillBodyProvider>)`: secondary-host pluggable provider for remote or non-mounted bodies.
- Symlinks and non-regular files in skill roots and bundle subtrees are rejected to prevent escaping trusted roots.
- Skill bodies are model-visible instructions without permissions; scripts and resource mutations run through normal tools and the permission gate.

### 4.2 Discovery, sources, and trust

`loom-resources` does not hardcode `.loom` or `.agents/skills` paths; hosts supply explicit `SkillRootSpec` entries (`Flat` or `Versioned { channel }`) and optional incremental JSON `ManifestSpec` files (`entries`, `inherits`, `exclude`; no wildcards; bounded to 128 entries, inherit depth 4, scan depth 4, 256 KiB per file, 64 files, cycle and diamond safe).

Scoped layered precedence (lowest to highest):

1. `Builtin`
2. `User` local: `~/.agents/skills < <config_dir>/skills < user extra dirs < user versioned dirs < user manifest`
3. `UserPackage` (installed user packages)
4. `Project` ancestors: outermost repository root walking down toward workspace (`collect_ancestor_skill_roots`); within each ancestor `.agent/skills < .agents/skills < <state_dir>/skills`
5. `Project` local: `.agent/skills < .agents/skills < <state_dir>/skills < project extra dirs < project versioned dirs < project manifest`
6. `ProjectPackage` (installed project packages, requires `trust_project`)
7. `Extension` (`StaticRust`, Lua, RPC static resources and `resource_discovery` hooks)
8. `Custom`

Deterministic merge and filter order:

1. Reject symlink roots.
2. **Trust-gate before canonical deduplication** (skip roots with `requires_project_trust && !project_trusted` so an untrusted project root pointing at a user directory cannot shadow the user root).
3. Canonicalize qualified roots and deduplicate by canonical path, **keeping the highest-precedence spec**.
4. Filter every candidate in its own `(ResourceScope, ResourceKind)` (`ResourceFilterSet::allows`), so `+user:skills/alpha` never drops user prompts/themes and `-package:*` / `-bundled:*` match package and builtin scopes accurately.
5. Resolve precedence overrides across surviving candidates: when a higher-precedence skill is filtered out, a lower-precedence candidate with the same name falls back cleanly.
6. Record collision diagnostics carrying winner/loser paths and real `provider_id`s; expose canonical absolute directory paths only for file-backed skills.

Layout and manifest rules:

- **Flat roots** scan one directory level (no unbounded recursion).
- **Versioned roots** (`<root>/<package>/<version>/SKILL.md`) prefer a non-empty configured channel directory (default `stable/`, rejecting symlinks); otherwise pick the highest valid SemVer subdirectory (stable preferred over prerelease). If the chosen version's `SKILL.md` is broken, that package fails closed rather than silently falling back to an older version.
- **Discovery manifests** add roots incrementally without replacing standard roots. `~` expansion is allowed only in user manifests; project manifests require `trust_project`, enforce repository confinement on `entries` and `inherits`, and restrict `exclude` to project-scoped candidates. On startup (`ManifestFailurePolicy::FailManifest`), a bad manifest fails closed for that manifest alone; on reload (`ManifestFailurePolicy::FailReload`), a bad manifest fails the candidate reload and preserves the previous snapshot.
- **Installed packages**: lockfile-verified packages (`linked: false`) are hashed in a single pass (`loom_packages::package_tree_manifest`) during discovery, binding per-file SHA-256 digests into `FileIntegrity`; `linked: true` development packages and `extra_package_dirs` re-read from disk on demand. Pure resource packages (no `entry` and no `runtime`) are discovered and reloaded even when the extension host is disabled.

Trust boundaries and reference-host `[resources]` rules (`loom-coding-agent`):

- `skills_enabled`, `include_agents_skills`, `include_legacy_agent_skills` (default `false`), and `ancestor_discovery` (default `true`) are **monotonic `false`** across user and project layers: once disabled by the user layer (or left at a `false` default), a project overlay cannot enable them.
- `repo_boundary`, `versioned_channel` (default `"stable"`), `reload_policy` (`"manual"` or `"before_turn"`), and `watcher_enabled` (default `false`) are **user-layer only**; project values are ignored.
- `skills_metadata_max_bytes` (default `16384`), `skill_body_page_bytes` (default `24000`), and `skill_bundle_max_bytes` (default `4096`) are **narrowing-only** (`min`): a project overlay cannot widen caps or pass `0` to disable limits.
- Project `extra_skill_dirs`, `versioned_skill_dirs`, and `discovery_manifest` require `trust_project = true`, forbid `~` and absolute paths, and enforce strict repository confinement.
- Untrusted project extensions cannot contribute resources or run `resource_discovery` hooks. Static and hook-emitted extension resources are gated by granted capabilities (`skill:register`, `template:register`, `theme:register`, or umbrella `resource:register`; hook registration requires `hook:register`).

### 4.3 Three levels of progressive disclosure

```mermaid
flowchart LR
    L1["Level 1: S0 skill index (16 KiB fair-degradation budget)"] --> L2["Level 2: verified paged SKILL.md body (24,000 B pages + args expansion)"]
    L2 --> L3["Level 3: bundle manifest (4 KiB on offset=0) & on-demand resources"]
```

**Level 1: index in `S0`.** Only non-`disable-model-invocation` skills are listed when `skills_enabled` is true and the `skill` tool is available in the session's active/deferred tool surface. Rendering obeys a byte budget (default `DEFAULT_SKILLS_METADATA_MAX_BYTES = 16 KiB`), distinguishing `Some(0)` (hard empty index + diagnostic) from `None` (unbounded). If all visible skills are inline/content-only (no local directory), `SKILL_PATH_GUIDANCE` is omitted.

To keep rendering bounded (including guidance, entries, newlines, and footer) and deterministic without tail-name bias, `DefaultSkillIndexRenderer` applies **two-phase fair degradation**:

1. Every model-visible skill starts `full` (`- <name>: <normalized_description> (directory: <abs_path>)`, with no directory suffix for inline skills).
2. While total rendered bytes exceed the budget, downgrade the `full` entry that saves the most bytes to `name-only` (`- <name>`) with ascending-name tie-breaking, recomputing the exact total string length (including footer) after each step.
3. If still over budget, omit the `name-only` entry that saves the most bytes (ascending-name tie-break) until within budget or empty.
4. Render surviving entries sorted by name and emit structured truncation/degradation diagnostics.

**Level 2: verified on-demand body loading.** Two paths:

1. **Model tool `SkillTool` (name `skill`).** Parameters: `name` (required), `args` (optional), `offset` (optional UTF-8 byte offset into the expanded body), and `refresh` (optional bool to bypass session deduplication). `SkillTool` is read-only and holds a live `ResourceSnapshotHandle` plus a session-owned `SkillLoadCache`. On each file load `VerifiedSkillBodyReader` re-verifies no symlinks, regular file, root confinement, the 1 MiB file size cap (`DEFAULT_MAX_SKILL_FILE_BYTES`), `frontmatter_digest` consistency against the snapshot (returning a structured stale-skill error prompting reload if frontmatter changed), and per-file SHA-256 integrity for lockfile-verified packages.
   - **Code-span-aware single-pass `args` expansion:** when non-empty `args` are provided, `$ARGUMENTS`, `$1..$9`, `${N}`, `${N:-default}`, and literal `$$` are expanded in a single pass while skipping fenced code blocks (`` ``` `` / `~~~`) and inline backtick code spans; when no placeholder matches outside code spans, `Arguments: <args>` is appended. When `args` is omitted or empty, the body is returned verbatim.
   - **UTF-8 paging and `OutputBudgetMiddleware` cooperation:** output order is fixed as (1) metadata header (canonical directory for file-backed skills only), (2) current body page (default 24,000 bytes, `DEFAULT_SKILL_BODY_MAX_BYTES`, snapped to UTF-8 boundaries), (3) Level 3 bundle manifest (only when `offset == 0`), and (4) paging footer (`next_offset`, `total_bytes`, short `body_digest`) always on the final line so even an aggressive output-budget head+tail truncation preserves recovery offsets alongside `blob:<sha256>`.
   - **Deduplication and recovery:** `BoundedSkillLoadCache` (default 256 entries, `DEFAULT_SKILL_CACHE_MAX_ENTRIES`) keys entries by `(skill_name, expanded_body_digest, snapped_offset, page_bytes)` and writes only after a successful read. Different `args` or next-page `offset` values miss cleanly; `refresh: true` forces a fresh read.
   - A `disable-model-invocation` skill returns an error pointing to `/skill:<name>` (or noting it is unavailable if slash invocation is also disabled).
2. **Unified slash commands via `CommandRegistry`.**
   - `/skill:<name> [args]` is the canonical slash command (`skill:` prefix is case-insensitively reserved for skills; extension commands attempting to register `skill:*` are rejected with diagnostics).
   - When `<name>` does not collide with any builtin, extension, template, or other alias on the server, `/<name>` is attached as a `CommandInfo.aliases` entry with `overrides_local: false` (client frontends such as `loom-tui` suppress non-overriding server aliases that collide with client-local commands while keeping `/skill:<name>` available).
   - Skills with `disable-slash-command: true` are omitted from command menus and explicitly rejected by the resolver.
   - The reference host (`loom-coding-agent`) registers `/skills list | show <name> | reload` as a display-only inspection command that reports inventory, origin scope/`provider_id`, S0 degradation status, metadata, diagnostics, and reload diffs without leaking raw skill bodies into model context.

If a host disables or replaces `SkillTool`, file-backed skill bodies remain readable through any read-capable tool using the canonical directory in the index. Host prompt metadata never hardcodes `read` or `bash`.

**Level 3: bundle manifest and on-demand resources.** When `offset == 0` and a skill has either a `bundle_root` (directory skill) or non-empty `virtual_resources` (inline extension skill), `SkillTool` attaches a bounded manifest (`BundleManifestOptions`: allowed subdirectories `references/`, `scripts/`, `assets/`, `examples/`, `resources/`, default max depth 4, max 256 entries, max 4 KiB text). Symlinks inside bundle subtrees are skipped with warning diagnostics; lockfile-verified packages verify bundle file hashes against `FileIntegrity` before listing. Files are never auto-read or auto-executed; the model reads or runs them through ordinary tools under permission policy. Content-only skills and bare package `.md` skills omit directory and bundle guidance.

### 4.4 Snapshots, reloads, `ContextEpoch`, and cache invalidation

`ResourceSnapshot` pins `generation`, `resources` (`ResourceSet`), `rendered_model_index`, `model_index_digest`, `has_model_invocable_skills`, `command_generation`, and sorted `diagnostics`, shared via `ResourceSnapshotHandle` across S0 rendering, `SkillTool`, `CommandRegistry`, and `SubagentContext`.

- **Standalone `reload_resources()` and `resource/reload`:** `RuntimeSession::reload_resources() -> Result<ResourceReloadReport, LoomError>` and the `resource/reload` RPC work with or without an extension host. Reload requires an idle session (checking `active_cancel` as well as turn state), builds and validates the full candidate snapshot before atomically swapping `ResourceSnapshotHandle`, and returns `added`, `updated`, `removed`, `invalid`, `generation`, `diagnostics`, `model_index_changed`, and `commands_changed`. Fatal reload errors (such as a broken manifest under `ManifestFailurePolicy::FailReload` or a failing `ResourceLoader`) return `Err(LoomError)` and retain the previous snapshot intact.
- **`ContextEpoch` discipline:** `rebuild_agent()` runs only when `model_index_changed || skill_tool_visibility_changed`, so only changes to the rendered S0 model index or model-invocable skill availability open a new `SystemPromptChanged` epoch. Body-only edits, slash-only changes, or edits to budget-omitted skills swap the snapshot handle without rebuilding the agent or resetting `DynamicCatalog::catalog_generation`.
- **Automatic reload policies and watcher:** `ResourceReloadPolicy::Manual` (default) reloads only on explicit calls; `ResourceReloadPolicy::BeforeTurn` checks dirty state / reloads before each turn, retaining the old snapshot with a warning diagnostic and continuing the turn if reload fails. An optional filesystem watcher in `loom-coding-agent` (`watcher_enabled`, user-layer only) only sets an atomic dirty flag on `RuntimeSession` and never mutates session state from background threads.
- **`SkillLoadCache` invalidation matrix:** the cache lives on `RuntimeSession` (injected into `SkillTool` rather than recreated on every `rebuild_agent`). It is **preserved** across model switches, plan/permission updates, routine agent rebuilds, and no-op or failed reloads. It is **cleared** on:
  1. effective `reload_resources()` changes;
  2. durable compaction, microcompaction, branch switch, or security erasure observed by `ContextReportObserver` on `RuntimeRequestProjector`, plus `AgentEvent::CompactionEnd { outcome: Compacted, .. }` and `CacheClearingCompactionHandler`;
  3. explicit session state changes (`compact_with_options_and_cancel`, `switch_leaf`, `fork`, `switch_session`, `reset_to_new_session`, `shutdown`);
  4. child subagent derivation and every `resume_child` (each gets a fresh `BoundedSkillLoadCache`).

### 4.5 Extensions and secondary hosts

- Skill capability lives entirely in `loom-resources` and `loom-runtime`; `loom-core` and `loom-subagent` have zero `loom-resources` dependency (enforced by `tools/check_boundaries.py`).
- Hosts configure skills via `SkillsRuntimeConfig` (`enabled`, `auto_register_tool`, `auto_inject_prompt`, `body_page_bytes`, `bundle_options`, `max_file_bytes`, `deduplicate`, `reload_policy`) and may replace `ResourceLoader`, `SkillIndexRenderer`, `SkillBodyReader`, `SkillBodyProvider`, and `SkillLoadCache` on `RuntimeSession` or `EmbeddingBuilder`.
- Disabling skills (`SkillsRuntimeConfig::disabled()` / `EmbeddingBuilder::without_skills()` / `[resources] skills_enabled = false`) short-circuits all five paths for zero skill disk, package, or discovery I/O: skips disk skill roots (`ResourceLoadRequest { load_skills: false, .. }`), skips package skill validation/reads, drops extension `ResourceKind::Skill` contributions, omits `skill:*` / `tool:skill` capability advertising, and omits `SkillTool`, S0 `# Skills`, and `/skill:*` commands.
- Secondary hosts in `loom-embed` and `loom-secondary-host` prove enable, replace, standalone `reload_resources()` / `resource/reload`, and zero-I/O disable against non-empty disk, package, and extension skill sets without depending on `loom-coding-agent`.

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
| Skill metadata index | `S0` | Opens a new `ContextEpoch` (`SystemPromptChanged`) only when `model_index_digest` or model-invocable skill availability changes; slash-only, body-only, or omitted-entry updates swap `ResourceSnapshotHandle` without epoch churn |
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
- Child agents narrow the tool surface from the parent's effective ceiling: they inherit active tools and deferred discipline but gain no out-of-ceiling tools, credentials, or MCP server authorization. Through `ChildDerivationOptions::tool_rewriter`, the host binds each child's `SkillTool` to a read-only `ResourceSnapshotHandle` and a fresh `BoundedSkillLoadCache` (also reset on every `resume_child`), rediscovers worktree-local skills independently without escaping into the parent workspace, omits `# Skills` whenever the `skill` tool is filtered out, and narrows both S0 and `SkillTool` to the `dependencies.skills` allowlist when configured. Foreground/background cancellation and derivation follow `ChildExecutionSpec` in Execution Context.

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
  -> the model decides it needs the skill and calls skill(name="pdf-tools", args="invoice.pdf")
  -> SkillTool verifies the file (no symlinks, <= 1 MiB, matching frontmatter_digest, package SHA-256 if verified)
  -> expands non-code-span placeholders in a single pass, paginates at 24,000 B (UTF-8 safe), attaches the <= 4 KiB bundle manifest on offset=0, and places the paging footer last
  -> records (pdf-tools, expanded_body_digest, offset, page_bytes) in BoundedSkillLoadCache; the page enters S2
  -> the model reads references/ or runs scripts/ via ordinary tools under permission checks (or passes offset=next_offset for further pages)
  -> a repeat call with identical args and offset returns a short "already loaded" reference unless refresh=true or cache was cleared by compaction/branch/reload
```

When the user types `/skill:pdf-tools extract forms` (or the collision-free alias `/pdf-tools extract forms`), `CommandRegistry` expands the body and injects it as a `SubmitToModel` prompt; even if the skill sets `disable-model-invocation: true`, this explicit path works while the model's `skill` tool call is rejected. Conversely, `disable-slash-command: true` omits the slash command and rejects explicit `/skill:` invocation while keeping `SkillTool` available. Users inspect active skills, degradation status, provenance, and reload diffs via `/skills list`, `/skills show <name>`, and `/skills reload` without adding diagnostics to model context.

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
| `loom-resources` | `Skill` / `SkillBuilder`, `SkillOriginScope`, `SkillRootSpec` (`Flat` / `Versioned`), JSON `ManifestSpec`, 16 KiB fair-degradation `SkillIndexRenderer`, `VerifiedSkillBodyReader` (1 MiB cap, 24,000 B UTF-8 paging, safe `args` expansion, 4 KiB bundle manifests), `BoundedSkillLoadCache`, `ResourceSnapshotHandle`, `SkillTool`, discovery hooks, and diagnostics | Replace `ResourceLoader`, `SkillIndexRenderer`, `SkillBodyReader`, `SkillBodyProvider`, and `SkillLoadCache`; configure roots/manifests/budgets; disable `SkillTool` |
| `loom-mcp` | Standalone MCP client: transports, protocol, type mapping, config schema and validation, name sanitization, env references, `OAuthTokenStore` trait | Use directly as a library with custom config and token stores; or disable |
| `loom-runtime` | Tool overlay policy, tool search and lazy group loading, context recovery tools, MCP manager and refresh listeners, `SkillsRuntimeConfig`, standalone `reload_resources()`, unified `CommandRegistry`, pure resource package loading, and cache invalidation observers | Custom `ToolOverlayPolicy`/`ToolSearchIndex`/`LazyGroupLoader`, custom skill strategies or `SkillsRuntimeConfig::disabled()`, injected MCP config or replaced manager, MCP off |
| `loom-ext` / `loom-ext-host` | Extension `ToolContribution`, capability and generation gating (`skill:register`/`template:register`/`theme:register`/`resource:register`), atomic `PreparedReload`, resource discovery hook contributions | Custom extension adapters or disable the extension host |
| `loom-policy` | Permission rule evaluation over host-resolved annotations | Replace policy or rule sources |
| `loom-session` / `loom-artifacts` / `loom-compaction` | Result persistence, output budgets and `ContextHandle`, recoverable compaction | Replace storage/budget implementations; no tool-name special cases |
| `loom-protocol` / `loom-app-server` | Unified command descriptors (`CommandInfo.aliases`, `CommandRunResult`, transient `commands_changed`), standalone `resource/reload`, status and event snapshots; no model tool semantics | Custom backends and capability filtering |
| `loom-coding-agent` | Reference host defaults: skill directories, `.loom/mcp.json`, `[resources]` layer-trust rules, `/skills` and `/mcp` commands, optional watcher, base tool set, builtin policy, subagent worktree & `dependencies.skills` wiring | Never a harness dependency |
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
- **Skill tests.** Untrusted project roots, manifests, and extensions are skipped with diagnostics; malformed frontmatter, control characters, and symlinks are rejected; 16 KiB two-phase fair degradation (`full -> - <name> -> omitted`) stays strictly within budget including footer; `disable-model-invocation` × `disable-slash-command` gating holds; 1 MiB file cap, 24,000 B UTF-8 paging, 4 KiB bundle manifests, code-span-aware single-pass `args` expansion, and `BoundedSkillLoadCache` invalidation on compaction/branch/reload work deterministically; standalone `reload_resources()` / `resource/reload` open a new epoch only when rendered model index availability changes; lockfile package tampering fails closed on read.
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
