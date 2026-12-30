# Session Persistence and Recovery Architecture in `loom-harness`

English | [中文](zh/session-persistence.md)

> Companion design record: [2026-12-23-session-persistence.md](../.agents/notes/implemented/architecture/2026-12-23-session-persistence.md) | Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md)
>
> Status: proposed architecture. This document specifies target contracts, not APIs that already exist. Execution identity, state scopes, suspension, and child derivation follow [Execution Context](execution-context.md); approval lifetime and grants follow [Approval](approval.md); detached work follows [Background Tasks](background-tasks.md); child sessions follow [Subagent](subagent.md); model projection and handles follow [Context Engineering](context-engineering.md).

An agent conversation must survive closing a terminal, reconnecting a client, updating a binary, and crashing in the middle of a tool call. Those events expose two different durability problems that are easy to conflate. **Conversation durability** asks which messages, branches, decisions, and session-scoped data are durable facts. **Execution durability** asks how far an external side effect progressed before the process died. A harness can persist every message and still lose track of a file write; it can record every tool result and still lose the branch a user was editing.

`loom-harness` treats these as separate contracts over one canonical log:

- The **canonical session log** is the source of truth for durable session facts. It is an append-only, branch-aware log of immutable records committed in atomic units.
- **Derived state** is any model projection, client transcript, list index, search table, cache, or event replay buffer. It is always rebuildable from the canonical log and is safe to discard.
- **Live execution state** is in-memory streams, callbacks, cancellation handles, process handles, and connections. It is never restored by pretending the old process is still running.

The central rule is:

> Recovery reconstructs conversation state deterministically from committed log records and decides execution explicitly. It never replays history through the agent loop and never re-runs a side effect merely because the process restarted.

---

## 1. Why Persistence and Recovery Need Explicit Contracts

Consider a concrete crash trace:

```text
User submits a prompt
  -> app-server emits a user message event and stores it in a pending buffer
  -> RuntimeSession starts the turn but the session log has not accepted the input yet
  -> the model returns two parallel tool calls
  -> the first tool writes a file and succeeds
  -> the second tool is still running
  -> the process dies
  -> the client reconnects to a snapshot built from the session log
```

The snapshot has no user message, even though the client was told the turn started. The assistant tool-call message is on disk, but the successful tool result was buffered in memory and never committed. On resume, request normalization sees two calls with no results and labels both interrupted. The model is now invited to repeat a write that already happened. A second client opening the same session can also reject a live approval waiting on the first connection, because "session loaded by a new connection" was treated as "nobody is waiting."

The failure modes are architectural rather than cosmetic:

1. **Two sources of truth with different commit points.** The app-server event journal, the in-memory pending input buffer, and the session JSONL advance independently, so a snapshot can claim a message that the canonical log never accepted.
2. **Write timing hides execution progress.** Tool results buffered until the end of a batch disappear when one call fails, the task is aborted, or the process dies.
3. **Ambiguous in-flight operations.** A persisted tool call with no result cannot distinguish "not started", "started and completed", and "started and outcome unknown". Treating all three as interrupted invites duplicate side effects.
4. **Ownership is attached to connections and processes.** Per-connection runtime maps allow two writers on one session, each with its own sequence, callbacks, and stale-pending policy.
5. **Derived state is mistaken for authority.** Event sequences, UI transcripts, revision counters, and list caches are treated as durable truth even when they can lag, reset, or disagree with the log.
6. **History is unbounded or rewritten in place.** Whole-file rewrites and retroactive edits create crash windows and destroy auditability; without compaction boundaries and retention rules, logs grow without bound.

### Relationship to current seams

The proposal extends existing contracts rather than replacing them:

- `Entry`, `EntryKind`, and schema v2 live in `crates/loom-session/src/entry.rs`; branch projection, compaction application, and client/model projections live in `crates/loom-session/src/session.rs`.
- `SessionStore` and `FileSessionStore` live in `crates/loom-session/src/store.rs`; the store already supports transactional methods, but several trait defaults are non-atomic and the file backend has no cross-process writer lock.
- `RuntimeSession::resume` in `crates/loom-runtime/src/session/mod.rs` restores the branch, compaction view, and model selection; turn write timing lives in `crates/loom-runtime/src/session/turn.rs`.
- The app-server owns the derived event journal in `crates/loom-app-server/src/journal.rs`, per-runtime state in `runtime.rs`, pending user input in `turn.rs`, and pending interaction resolution in `broker.rs`.
- `BlobStore` and `ArtifactRef` in `crates/loom-artifacts` provide content-addressed storage for large tool output and media.
- `ParentChildRecord` and `SubagentNotification` in `crates/loom-subagent` are the first durable delegation and notification records.
- Extension jobs in `crates/loom-runtime/src/extensions/abi_services/jobs.rs` already persist started and terminal records with branch-scoped idempotency; the contract needs stronger write-failure and branch-identity rules.

The new contract supplies the missing commit protocol, ownership rules, recovery policy, and projection boundaries.

---

## 2. Terms and Data Planes

| Plane | Examples | Lifetime and owner | Recovery rule |
| :--- | :--- | :--- | :--- |
| **Canonical log** | Messages, branches, compaction, state deltas, operation intents/outcomes, suspension records, usage, notifications | Durable, append-only, session-owned | Source of truth; validate and replay deterministically |
| **Derived state** | Model request projection, client transcript, list/search index, event buffer, usage rollups | Rebuildable, disposable | Discard and rebuild from the canonical log |
| **Live run state** | Model streams, callbacks, waiters, cancellation tokens, process handles, connections | In-memory, process-local | Never restored; reconstructed handles or marked interrupted |

| Term | Meaning |
| :--- | :--- |
| **Session** | The container for one durable conversation and its branches. |
| **Entry** | An immutable canonical record with `id` and `parentId`, or a typed control record attached to a branch. |
| **Commit** | One atomic canonical write that makes a set of records and a branch head visible together. |
| **Branch** | A stable, explicitly identified line of history with a current head entry. Moving a head or forking creates or switches branches without deleting entries. |
| **Commit sequence** | A session-wide monotonic counter assigned at commit; it never decreases across branches or restarts. |
| **Writer epoch** | A fencing token incremented whenever writer ownership is acquired. Writes carrying an older epoch are rejected. |
| **Projection** | A pure function from committed records and a branch to a view, such as model input, client transcript, or audit history. |
| **Snapshot** | A projection delivered to a client together with the commit identity it reflects. |
| **Logical operation** | A tool call, search, command, or nested action with a stable `operation_id` across suspension and retry. |
| **Attempt** | One physical execution of a logical operation in a process. A retry or resumed operation creates a new attempt. |
| **Continuation** | A new invocation explicitly started by host policy to continue interrupted work after recovery. |

A session is not a process, a file handle, or a client connection. Multiple clients may view one session, but only one server owns execution at a time.

---

## 3. Layering and Ownership

| Layer | Owned responsibility | Secondary-host control |
| :--- | :--- | :--- |
| `loom-core` | Minimal pure contracts for `OperationCommitPort`, operation outcome classification, event identity, normalization of tool-call pairing, and structured errors. No storage, paths, locking, or I/O. | Continue to receive injected providers, stores, and policies through existing seams. |
| `loom-session` | Canonical record schema (`CURRENT_SCHEMA_VERSION = 2` amended cleanly in place), commit envelope, branch identity, pure projections, compaction application, offline pre-envelope bare-JSONL reader/converter, and the `SessionStore` trait with its conformance suite. | Replace the store implementation, select an in-memory store, or omit durable state service. |
| `loom-runtime` | Session assembly, commit coordination, `OperationCommitPort` implementation invoked at the loop/batch boundary (batch source-order intents after preflight/approval binding, per-call outcomes as each call settles; middleware never writes canonical session JSONL), suspend/resume orchestration, writer ownership, recovery policy execution, extension state commit. | Inject a custom store, lease provider, recovery policy, or clock; disable recovery and durable extension state. |
| `loom-artifacts` | Content-addressed blobs, bounded reads, scoped adapters, and reference verification. | Replace or disable the blob backend; host owns garbage collection. |
| `loom-compaction` | Context-aware summarization and compression decisions; commits remain runtime/session responsibilities. | Replace handlers or disable compaction without losing invocation identity. |
| `loom-tasks` (optional) | Task records, backends, output buffers, terminal notifications, recovery capabilities. | Enable, replace, or disable background tasks; no shell or process assumptions in the harness. |
| `loom-subagent` | Child session lineage, `ParentChildRecord`, notifications, shared budget accounting. | Replace derivation policy; disable child sessions and notifications. |
| `loom-ext` / `loom-ext-host` | Durable extension state and job services over ABI scopes; generation checks; lease-aware service calls. | Disable extensions with zero storage scans and zero job recovery; inject custom services. |
| `loom-protocol` | Wire-only snapshot, event envelope, cursor, idempotency, conflict, and interaction fields under `PROTOCOL_VERSION = 1` (amended cleanly in place under the unreleased `0.1.0` policy). | First-class required authoritative fields; capabilities negotiate optional behaviors. |
| `loom-app-server` | Server-level session ownership, connection fan-out, replay buffers, pending interaction routing, and authoritative snapshot assembly. | Replace backend and session registry; add host authentication and policy. |
| `loom-app-client` / `loom-tui` | Consume canonical `PROTOCOL_VERSION = 1` snapshots, cursors, and required `execution`/`frame` correlation; preserve local UI state, detect gaps and epochs, request resync. | Inner event variant payloads remain unchanged. |
| `loom-coding-agent` | Storage locations, fsync policy, retention and garbage collection, plan and preference persistence, approval recorder, continuation policy. | Never a harness dependency; reference host choices only. |

No harness crate may default a state directory name, assume a workspace layout, or hard-code coding-agent concepts such as plan files, `.loom`, or coding tool names.

---

## 4. Canonical Session Log

### 4.1 Identities

The log uses explicit identities from [Execution Context](execution-context.md) and the protocol layer:

- `session_id` identifies the durable container.
- `branch_id` identifies a stable branch within the session. It is not derived from a leaf pointer, the latest entry, or a recent non-job record.
- `entry_id` and `parent_id` place an immutable record in the tree.
- `invocation_id` identifies one input-to-response cycle; the app-server's `turn_id` maps to it.
- `operation_id` identifies a logical tool, search, command, or callback operation; `parent_operation_id` records structured nesting.
- `attempt` identifies one physical execution within an operation; model retries use the same `model_call_id` and increment the attempt.
- `tool_call_id` is the provider-issued call identity.
- `interaction_id` identifies a durable suspension such as approval, confirmation, or user input.
- `client_request_id` is a client-supplied idempotency key for write requests.

The runtime assigns identity from authenticated server state. Client metadata, extension payloads, and model output cannot stamp session ownership or authority.

### 4.2 Record domains

Every durable fact belongs to a typed record domain. Protocol-shaped JSON belongs in core record types; extension-specific payloads remain namespaced opaque records.

| Record | Purpose |
| :--- | :--- |
| Message records | User, assistant, tool results, and their content blocks. |
| Invocation records | Input admission, invocation start/completion, status, and trigger. |
| Operation records | Operation intent, operation outcome, and logical/attempt linkage. |
| Suspension records | Pending interaction, resolution, and grant reference. |
| State delta records | Branch-scoped durable state changes from Execution Context (`base_revision: CommitSeq`). |
| Compaction records | Summary, inclusive `first_kept_entry_id`, token metadata, and model checkpoint. |
| Session metadata records | Host and extension metadata, preferences, and explicit tombstones. |
| Usage records | Model and tool usage attributed to invocation and operation. |
| Notification records | Bounded model-visible notices such as task and subagent completion. |
| Branch records | Branch creation, branch head, and fork provenance. |

A new durable fact that affects recovery, authority, or model input earns a typed record; during unreleased `0.1.0` development, `CURRENT_SCHEMA_VERSION = 2` is amended cleanly in place rather than bumping artificial version numbers. Ad hoc extension state stays opaque and namespaced; it cannot mutate core semantics.

### 4.3 Atomic commit protocol

A logical write is a **commit**: a set of records plus the resulting branch head, made visible together.

```text
Record(s)
...
Commit {
    commit_seq,
    writer_epoch,
    branch_id,
    head,
    record_ids,
    payload_hash,
    durability
}
```

Rules:

1. Only records covered by a complete `Commit` are visible to projections. A trailing record without a commit is an uncommitted tail and is discarded or repaired on open.
2. The head pointer is part of the commit, never a separate trailing record. This removes the entry/leaf tear window.
3. A commit that claims record IDs whose bytes are missing, a payload hash mismatch, a dangling parent, or corruption before the tail fails closed. The store reports a structured corruption error and does not guess or silently skip mid-file damage.
4. `CommitSeq` is assigned inside the commit and is monotonic for the session across branches and restarts.
5. `writer_epoch` must match the store's current lease. An older writer receives a fenced-write conflict.
6. Validation and optimistic-concurrency checks run before any durable write. A failed commit produces no partial durable state.
7. Migrations read the old format, write a complete new file in the same directory, flush and rename atomically, and only then replace the pointer. They never truncate in place.

Bare append with a separate leaf record is no longer the canonical format. Under the unreleased `0.1.0` policy, `CURRENT_SCHEMA_VERSION = 2` is amended cleanly in place so the atomic `Commit` envelope is the canonical v2 format for all new writes; a minimal offline reader/converter handles pre-envelope bare-JSONL local development logs.

### 4.4 Durability levels

"Written" is not one guarantee. The store distinguishes:

| Level | Meaning | Typical use |
| :--- | :--- | :--- |
| `Process` | The write passed the OS page cache and survives process termination. | Conversation messages, compaction checkpoints, optional progress. |
| `PowerLoss` | Data is flushed to stable storage and directory entries are synced where files are created or renamed. | Input admission, operation intent, terminal outcomes, approval resolution, grant references. |

`flush()` never implies power-loss durability. Each commit names its required level; the host chooses default and maximum policies. If a strict commit fails, the runtime stops advancing memory, stops model sampling, and surfaces a storage failure rather than showing state that is not durable.

### 4.5 Schema evolution and retention

- Every record carries its schema version. Readers ignore unknown extension-namespaced records but fail closed on unknown core records with a recent `min_reader_version`.
- Under the unreleased `0.1.0` policy, `CURRENT_SCHEMA_VERSION = 2` and `PROTOCOL_VERSION = 1` are amended cleanly in place to establish the atomic `Commit` envelope and first-class required wire fields. Post-release, schema changes will prefer additive optional fields; changes that cannot be safely ignored will bump the record schema and update `schema.json` and contract tests.
- Session listing reports unreadable sessions with a diagnostic instead of silently hiding them.
- Retention, archival, compression, and deletion are host policies. Deleting a session must state what happens to child sessions, blobs, notices, and approvals; cascading cleanup is explicit and reversible where possible.
- Physical compaction of old prefixes happens only after a new snapshot is materialized and a new log epoch is published, so old cursors never read a half-rewritten prefix.

---

## 5. Write Path and Commit Points

### 5.1 Input admission

The commit point for user input is admission, before the model sees it:

```text
turn/start or session input
  -> server authenticates principal and builds SessionContext
  -> validate client_request_id and store its digest atomically
  -> transform_input with Context (hooks/middleware may fail)
  -> input.claim (if claimed, acknowledge without persisting a model-bound turn)
  -> commit admission + user message + InvocationStarted
  -> acknowledge accepted
  -> publish client event
  -> start model call
```

Repeating the same `client_request_id` returns the original admission result; it never creates a second turn. If `input.claim` claims the transformed input, the runtime acknowledges the request without persisting a model-bound user message or starting an invocation. A transform hook failure records an input rejection rather than an accepted user message. The app-server no longer emits a durable message event before the canonical commit and a pending-message memory overlay.

### 5.2 Model calls

- Streaming deltas are transient and carry invocation, step, and item correlation. They are not canonical records and do not advance the durable sequence.
- A completed assistant message is committed before any dependent tool execution or next model call.
- Model retries stay within one invocation and `model_call_id`, incrementing `attempt`; `RetryMiddleware` remains the sole retry owner.
- On hard crash, an unfinished model attempt is an interrupted attempt. Partial stream text is not promoted to a complete message. A resumed run does not resume a provider stream; it may start an explicit continuation only under host policy.
- Provider usage is committed in the same logical unit or keyed idempotently to the model attempt so recovery never double-charges.

### 5.3 Operations and tools

A tool call is a logical operation with two durable phases:

1. **Intent**, committed after argument normalization, hook rewrites, schema validation, final permission evaluation, and approval binding:

   ```text
   OperationIntent {
       operation_id, tool_call_id, source_ordinal,
       attempt, final_arguments_digest,
       policy_fingerprint, extension_generation,
       idempotency_key, replay_safety
   }
   ```

2. **Outcome**, committed when execution reaches a terminal result, including completed, denied, cancelled, timed out, or interrupted:

   ```text
   OperationOutcome {
       operation_id, tool_call_id, attempt,
       status, result, error_kind, effect_receipts
   }
   ```

Parallel tools commit intents in assistant source order before any sibling starts. Both phases flow through an explicit `OperationCommitPort` invoked at the loop/batch boundary (after preflight/approval binding for intents, and as each call settles for outcomes); middleware never writes canonical session JSONL. Outcomes are keyed by `operation_id` and `tool_call_id`, so a crash cannot lose a finished sibling because another sibling or the batch failed. Batch projections order results by source ordinal.

`Hook::after_tool_call` runs only when a tool body returns a result. Synthetic recovery outcomes do not trigger it. A post-approval argument rewrite re-runs schema validation and permission evaluation, and the approval digest binds the final arguments.

A tool outcome is not an exactly-once external side effect. A non-replay-safe operation that may have started is never re-run automatically; the log records an interrupted outcome with `outcome_unknown: true`, and the model is told the effect may have occurred. Tools that claim replay safety must provide stable idempotency keys to their external system; the key is derived from session, branch, logical operation, and attempt lifecycle, not from a new process identifier.

### 5.4 Suspensions, state, and notifications

- Approval, confirmation, and user-input interactions commit a suspension record bound to the operation, final argument digest, policy fingerprint, extension generation, and deadline before the client is prompted. Resolution is a compare-and-set commit; the waiter is woken and subscribers are notified only after it is durable.
- Durable session state commits as `StateDelta` records (with `base_revision` unified on monotonic `CommitSeq`) in source order after parallel operations finish, per [Execution Context](execution-context.md). Overlays are discarded for suspended attempts; the resumed attempt commits its changes once.
- Task and subagent notifications commit the bounded notification record before waking or steering the session. The record's identity is the wake idempotency key so a crash between append and wake does not lose the wake or duplicate the turn.
- Approval grants that become rules are written by the host recorder outside the session log; the session records the grant reference and decision source. A failed rule persistence never leaves a half-applied permission.

### 5.5 Compaction and history boundaries

- Compaction is an appended record, never an in-place rewrite. `first_kept_entry_id` is inclusive. A boundary never splits a tool call from its result or cuts inside a linked operation batch.
- Microcompaction and request-only normalization change only the request projection and never enter the canonical log.
- A newer compaction on the same branch supersedes older ones; a background summarizer result that is stale relative to the branch head is discarded rather than rolling the model context backward.
- Branch switches and forks keep all old entries. Old branches remain auditable and replayable; handles referencing them remain scoped and authorized rather than silently becoming global.

---

## 6. Derived State and Projections

### 6.1 Three projections

Every consumer gets an explicitly named projection:

| Projection | Input | Consumer |
| :--- | :--- | :--- |
| Model projection | Active branch, latest compaction, request normalization, explicit `S3` contributors | Provider request |
| Client projection | Active branch, client-visible entries, pending interactions, branch-scoped summaries | UI snapshot and history listing |
| Audit projection | All entries and commits, including hidden, compacted, and superseded records | Diagnostics, export, recovery tooling |

`Snapshot.messages` is a client projection and must not be documented or used as the model-visible transcript. Request normalization for provider pairing remains pure and never mutates the log.

### 6.2 Snapshot and cursor

A snapshot carries the identity it reflects: `commit_seq`, `writer_epoch`, `branch_id`, `head`, client transcript, branch-scoped extension state, pending interactions, and a bounded active-invocation summary.

- A reconnect cursor is an authoritative commit position plus a stream position, not an independently numbered event counter that can drift from the log.
- A gap, epoch change, branch switch, or resync request replaces local authoritative state with a new snapshot. Local UI state such as composer draft, scroll position, or modal dismissal is client-owned and merged only where the protocol says so.
- Delta events are correlated with invocation and item identity, not used to reconstruct canonical history.
- A slow subscriber receives an explicit `resync_required` or bounded-queue disconnect rather than silently losing durable notifications. Network sends never run while holding the session state lock.
- Query pagination cursors for lists and history are separate from stream cursors and are bound to their query scope.

### 6.3 Rebuildable indexes

List, search, pagination, and usage summaries may live in SQLite or another host index. They are derived state:

- The canonical log is written first; the index catches up from it.
- An index write failure never makes a canonical commit fail silently; it is visible as projection lag or a degraded state and is repaired on next open.
- A missing or corrupt index is discarded and rebuilt. It is never the only copy of a durable fact.
- Index projections carry `commit_seq` so readers know which log position they represent.

---

## 7. Ownership, Concurrency, and Multiple Processes

One session has at most one live execution owner at a time across clients, hosts, and processes.

- **Server ownership.** The app-server owns a server-level session registry. Multiple connections subscribe to the owner, send commands through the owner, and receive fan-out events. A connection does not own a second runtime.
- **Single writer.** A host or process acquires a writer lease before cold resume and increments `writer_epoch`. Another writer opening the same session either attaches to a live owner, opens read-only, or fails with `SessionAlreadyActive`. It never performs stale recovery or writes with a stale epoch.
- **Takeover.** Explicit takeover waits for or fences the previous owner, increments the epoch, and starts recovery. A slow old writer that wakes later is rejected on its next commit.
- **Client disconnect.** By default a connection leaving does not cancel a shared turn; it removes its subscription and leaves the owning runtime running. A host may configure cancel-on-last-disconnect for single-client stdio mode. Pending interactions remain live while the owner is alive and replay to resumed clients.
- **Filesystem reliability.** Cross-process locking relies on OS locks on local storage. On filesystems that do not provide reliable locking, the host advertises read-only or fails closed instead of pretending multiple writers are safe.
- **Secondary hosts.** A host can provide its own store, lease provider, and ownership model through the `SessionStore` and runtime seams. An in-memory or no-session mode runs turns without acquiring writers or writing files; disabling persistence never disables conversation execution by default.

---

## 8. Recovery

### 8.1 Explicit modes

Recovery is not one operation. The runtime exposes separate intents:

| Mode | Behavior |
| :--- | :--- |
| **Read** | Pure read from a cold session. No writer lease, no runtime registry entry, no recovery side effects, no file writes. |
| **Attach** | Join an already-live owner, subscribe to its events, and replay pending requests. |
| **Resume load** | Cold-load a session: acquire writer, validate log, rebuild projections, close orphan operations (marking them interrupted), re-check suspensions, reconcile tasks/subagents, publish a snapshot. It **never** executes automatic side effects, tool retries, or model calls. |
| **Continue work** | Host-explicit start of a new invocation after resume load. Closes any abandoned invocation as `Interrupted`, starts a **new `invocation_id`** linked via `parent_invocation_id` / `root_invocation_id`, and follows normal admission and policy checks. |

Protocol mapping uses canonical `PROTOCOL_VERSION = 1` operations (amended cleanly in place): `session/read` is the pure read; `session/resume` performs attach or resume load and returns its snapshot; continuing work is a separate explicit request or host policy decision. Resume must not surprise a caller with model spending or side effects. The `SessionStartReason::Resume` extension lifecycle event is emitted for resume load and `Initial` only for a genuinely new session.

### 8.2 Cold resume algorithm

```text
1. Acquire or attach ownership; validate writer epoch.
2. Validate schema, commit markers, payload hashes, branch references, and tail.
3. Rebuild projections from the latest valid compaction and active branch suffix.
4. Rebuild branch-scoped state, metadata, usage, and pending interactions.
5. Close orphan operations according to the recovery matrix below.
6. Re-check suspension validity, policy, generation, and grants.
7. Reconcile background tasks, child sessions, notifications, and budgets.
8. Emit extension SessionStartReason::Resume; skip disabled extensions entirely.
9. Publish a consistent snapshot with commit identity.
10. Stop. Host policy may explicitly start a continuation or wake turn.
```

### 8.3 Recovery matrix

| Crash or disconnect point | Recovered state | Automatic work | Never done |
| :--- | :--- | :--- | :--- |
| Before input admission commit | Nothing accepted | None | Treat the input as accepted |
| After admission, before model call | User message and invocation start | None unless host continues | Duplicate the user message |
| Mid model stream | Completed items only; attempt marked interrupted | None; a new model call needs explicit continuation | Resume provider stream or fake a complete message |
| After assistant tool call, before intent | Tool call present, operation not started | Close as not started | Run the tool |
| Intent committed, no outcome, non-replay-safe | Operation intent with `outcome_unknown` | Commit interrupted outcome; pairing restored | Re-run the tool automatically |
| Intent committed, no outcome, replay-safe allowed by host | Operation intent, stable idempotency key | **None on `Resume load`** (leave closed/pending continuation). Optional idempotent retry runs **only** inside explicit host-triggered `Continue work` with new `attempt`, current policy + digest re-check, and restart limit | Retry during `Resume load`, without stable key, without policy/digest validation, or beyond host policy |
| Outcome committed, client did not receive it | Terminal outcome | Re-project outcome and notify client | Execute the tool again |
| Pending approval or input | Durable suspension | Replay to resumed clients; re-check policy and digest | Apply a late grant to an unvalidated call |
| Partial state delta batch | No uncommitted overlay | Start from committed revision | Commit a partial overlay |
| Compaction crash | Old compaction or full log remains | Recompute or retry summarization | Truncate committed entries |
| Branch switch or fork crash | Old branch and new head remain | Re-resolve active branch | Delete old branch history |
| Background task running | Durable task record | Backend-specific reattach if capable; otherwise mark interrupted | Assume a process handle is alive |
| Subagent active | Child session and lineage records | Restore identity; load child on demand | Spawn a second child or leave `running` forever |
| Second writer or client | Live owner remains authoritative | Attach, read-only, or conflict | Run stale recovery against a live owner |

### 8.4 Replay safety and continuation

Every operation declares or is assigned a replay classification by host policy. A hint such as `idempotent_hint` is advisory; it is not permission to rerun. Cold `Resume load` never executes tools or side effects automatically. Optional replay-safe idempotent retry runs **only** inside an explicit host-triggered `Continue work` invocation, requires an explicit capability or host allowlist and a stable idempotency key, and re-runs current policy and `argument_digest` validation before starting a new `attempt` with the same logical `operation_id`.

Two recovery paths remain strictly distinct:

- **Suspension resume** (resolving `ConfirmationRequired`, `CredentialRequired`, or `UserInput`, in process or after crash) re-instantiates the **same logical `invocation_id`** and `operation_id` with a new `attempt`.
- **Crash continuation (`Continue work`)** closes the abandoned invocation as `Interrupted` before starting a **new `invocation_id`** linked via `parent_invocation_id` and `root_invocation_id`. It verifies that environment and permissions are not wider than at the interrupted point, and injects a generic recovery note: the conversation was interrupted and the model should inspect current state before repeating actions that may already have completed. It does not replay the agent loop, does not restore invocation scratch state, and does not silently resend the original user prompt. Hosts that want no automatic continuation leave the session idle after resume load.

---

## 9. Delegation, Tasks, and Approvals across Recovery

- **Approvals.** Pending interactions are durable suspensions, but live waiters are not. Resolution is a single-use compare-and-set against the authoritative session, invocation, and operation. A stale suspension is stale only when no live owner exists, not when a new client loads the session. On resume, policy, argument digest, and extension generation are re-checked; a removed grant or hardened policy denies or re-prompts. Rule grants persist through the host recorder with a capability that reflects reality.
- **Background tasks.** The task record and terminal notification follow [Background Tasks](background-tasks.md). Process handles are never durable. Reattach is a backend capability keyed by a stable external identity; otherwise a task that was running becomes `Interrupted` and its notification is delivered idempotently using its record identity.
- **Subagents.** Child sessions, `ParentChildRecord`, and notifications follow [Subagent](subagent.md). Resume restores lineage and identity, reconciles any child left `running` by the previous process, and does not duplicate a spawn when the parent retries with the same stable request identity. Shared rollout budget is reconstructed from committed usage, never from an in-memory counter that resets on restart.
- **Extension jobs.** Durable job records use a stable `branch_id` for idempotency rather than the most recent entry. A failure to write a started or terminal record is not swallowed or marked written; recovery runs consistently on every resume and branch switch, and disabled extensions allocate no host service and scan no records.
- **Context handles.** Artifact and session-entry handles are scoped and authorized at use time. Handle knowledge is not a capability; cross-session access needs an explicit host policy. Large media and outputs remain artifact references in the log rather than inline blobs.

---

## 10. Protocol and Client State

- Under the unreleased `0.1.0` policy, `PROTOCOL_VERSION` remains `1` and is amended cleanly in place so authoritative correlation, commit, revision, and interaction identity fields (`execution`, `frame`, `commit_seq`, `writer_epoch`, `expected_revision`, `session_id`, `invocation_id`, `operation_id`, `attempt`, `argument_digest`, `reason`, `suggestions`, `scope_options`, `remaining_timeout_ms`) are first-class required fields—never hidden in optional additive fields. Capabilities negotiate optional behaviors.
- `Snapshot` carries commit identity (`commit_seq`, `writer_epoch`, `branch_id`, `head`) and branch-scoped state. `SessionEventParams` carries required `execution` and `frame` correlation. Clients treat an authoritative snapshot as the base and replay only events strictly after its cursor.
- Write requests accept `client_request_id` for idempotent retry. Mutations of head, branch, metadata, or settings carry `expected_revision: CommitSeq` (unified with `StateDelta.base_revision`); conflicts return structured error data with the current `CommitSeq` revision and identity, never last-write-wins.
- `interaction/resolve` targets the authoritative session, invocation, and operation rather than scanning other runtimes. A second resolution returns a structured already-resolved result. All subscribed clients receive a resolved notification and the losing client resyncs.
- On gap, epoch mismatch, unknown cursor, or `resync_required`, the client replaces server-authoritative state with a fresh snapshot. It does not retry a lost write blindly. It keeps local draft and view state until the protocol says the server owns that field.
- Client-owned state (composer draft, scroll, modal dismissal tracking) is separate from server-authoritative transcript and pending interactions. Server projections never absorb transient client UI state.

---

## 11. Failure Semantics and Security Invariants

1. **Canonical log contains no secrets.** Raw credentials, tokens, authorization headers, and client secrets never enter session records, checkpoints, propagation metadata, traces, or model messages. Credential leases and opaque references live outside state.
2. **Identity is host-stamped.** Model output, extension payloads, and client metadata cannot claim session, branch, invocation, principal, or permission identity.
3. **Persist before observe.** A commit that a client is told about, a model reads next, or a tool side effect depends on is durable before the event, acknowledgement, or execution is published.
4. **Fail closed on corruption and ambiguity.** Missing payload behind a commit, dangling references, unknown core schema, stale writer epoch, unknown lease, and invalid suspension digest are errors. The runtime does not guess or continue with a divergent in-memory copy.
5. **History is immutable.** Corrections, compactions, branch switches, and reverts append records. Only explicit host retention or garbage collection removes old data after publishing a new epoch or snapshot.
6. **Bounded records.** Large outputs and media are content-addressed artifacts with bounded previews and explicit truncation markers. Payloads, state values, baggage, and notification text have host-configured ceilings. Session and state files use restrictive permissions; directories and files follow host security policy.
7. **No automatic side effects on resume.** Resume loads state; only explicit host policy starts continuation, wake, queue delivery, or background reattachment.
8. **Recovery is visible.** Interrupted operations produce structured outcomes with reasons the user and model can inspect, rather than disappearing or being silently retried.
9. **Secondary-host composability.** Every store, lease provider, recovery policy, retention rule, and approval recorder can be replaced or disabled without `loom-coding-agent`.

Structured error mapping keeps `LoomError` conventions: `SessionAlreadyActive` and `SessionConflict` use `ErrorKind::Conflict` with specific `details.code` values (`session_active`, `writer_fenced`, `stale_revision`); corrupt or unsupported sessions use structured storage errors rather than generic I/O failures; timeout and cancellation remain distinct kinds.

---

## 12. Implementation Order

New core execution and persistence code should live in dedicated modules rather than growing files near the repository's 1,000-line ratchet.

1. **Store commit primitives.** Add the atomic `Commit` envelope (`CURRENT_SCHEMA_VERSION = 2` amended cleanly in place, plus a minimal offline reader/converter for pre-envelope bare-JSONL local logs), branch identity, writer lease and epoch fencing, durability levels, schema metadata, and the shared store conformance suite in `loom-session` and tests.
2. **Commit boundaries in runtime.** Route input admission (after `input.claim`), model completion, `OperationCommitPort` (batch source-order intents / per-call outcomes at the loop boundary, never from middleware), suspension resolution, `StateDelta` (`base_revision: CommitSeq`), notifications, and compaction through commits with explicit durability and failure blocking. Keep `loom-core` free of I/O.
3. **Ownership and projections.** Move session ownership to a server-level registry, separate read/attach/resume/continue, unify snapshot and cursor identity, remove pending-input overlays and derived-sequence drift, and make projections rebuildable.
4. **Recovery policy and delegation.** Implement the recovery matrix, replay-safe policy (inside explicit `Continue work` only), suspension resume vs continuation lineage, approval re-check, task/subagent reconciliation, and extension job/branch fixes.
5. **Protocol and clients.** Amend `PROTOCOL_VERSION = 1` cleanly in place with first-class required snapshot/cursor/idempotency/conflict/interaction fields, regenerate `docs/protocol/schema.json`, add capability gating, pending replay and resync, and client separation of authoritative and local state.
6. **Derived indexes and retention.** Add optional rebuildable indexes, bounded pagination, archival/compression, blob and session cleanup with explicit host policies.

Each step starts with failing regression tests for the concrete crash or concurrency window it closes.

---

## 13. Verification Strategy

Tests remain deterministic and offline, using `ScriptedProvider`, memory stores, fault-injecting store decorators, and temporary directories.

### Store and protocol tests

- Memory, file, and any external store pass one conformance suite: atomic visibility of a commit, crash-tail truncation, mid-file corruption rejection, hash mismatch rejection, schema migration atomicity, branch head consistency, and monotonic `CommitSeq`.
- Every byte offset truncation of a commit tail, including inside multi-byte UTF-8, recovers without losing a committed commit and without gluing the next record onto a partial line.
- Two processes or two store instances race to acquire writer ownership: one wins, the other attaches, reads only, or receives `SessionAlreadyActive`; a takeover fences the old epoch.
- A failed index or projection write never loses a committed record and is repaired on reopen.

### Recovery and execution tests

- Fault injection before and after every commit point demonstrates: accepted input is never lost; completed tool outcomes are never lost; non-replay-safe operations are never re-run; replay-safe operations receive the same stable idempotency key and respect a restart limit; synthetic recovery outcomes skip `Hook::after_tool_call`.
- A crash after an outcome commit but before client delivery reconnects from a snapshot with the outcome present and the tool body executed once.
- A model stream crash never promotes partial text to a complete message and never causes duplicate usage.
- Pending approval and credential suspensions replay only to live owners, re-check policy and digest on resume, and cannot be satisfied by a late grant after cancellation.
- Task and subagent recovery marks abandoned work interrupted, reattaches only with backend capability, and idempotently schedules a wake using the notification identity.

### Branch, state, and compaction tests

- Branch switches and forks preserve old entries, keep extension state revisions monotonic through `CommitSeq`, and deliver branch-scoped state to online clients.
- Session state survives process reconstruction and compaction; invocation state disappears; a resumed suspended attempt commits its overlay once while completed siblings keep their results.
- Compaction boundaries never split a tool call/result pair; stale background summaries are discarded rather than moving context backward; old branches remain readable.

### Secondary-host tests

- A host without `loom-coding-agent` injects its own `SessionStore`, writer lease, recovery policy, clock, and approval recorder, and passes the ownership and recovery tests.
- Disabling extensions or durable state produces no storage scans and no extension job recovery while turns still execute; a no-session mode never creates files or writers.

---

## 14. Deliberate Design Trade-offs

1. **Append-only log with commit markers over bare JSONL.** Bare append is easy to inspect but cannot atomically move a head with records or distinguish committed from uncommitted tails; commit markers add format complexity to remove ambiguity.
2. **JSONL canonical log over SQLite canonical store.** JSONL stays inspectable and host-portable, at the cost of indexes, pagination, and crash-safe commits needing explicit design. SQLite remains an optional derived index rather than the authority.
3. **Single writer with fencing over optimistic multi-writer.** One owner simplifies recovery, callbacks, and branch heads; multi-process concurrency trades simplicity for contention and stale-owner recovery that agents rarely need.
4. **Intent/outcome records over batch-end tool messages.** Two extra commits per tool cost I/O, but they distinguish not-started, started-unknown, and completed outcomes and avoid duplicate side effects after a crash.
5. **No automatic continuation by default.** A user who opens a session pays no tokens and triggers no side effects until choosing to continue; code-assisted continuation remains an explicit host policy.
6. **Explicit continuation turn over code replay.** Replaying the old agent loop with new extension generations, models, and non-deterministic sampling is unsound; reconstructing context and starting a fresh invocation with a recovery note is auditable.
7. **At-least-once external effects, never exactly-once claims.** A local log cannot guarantee an external write happened once; the contract records uncertainty and requires tools to provide stable idempotency keys where the external system supports them.
8. **Separate projections and explicit snapshots over shared mutable views.** Duplicate projection logic is a cost, but it prevents UI presentation, model context, and audit views from quietly changing one another.

Recovery becomes a bounded, testable operation: validate a log, reconstruct deterministic projections, close or re-check ambiguous work, and start new work only when the host says so.

## References

- [Execution Context Architecture](execution-context.md)
- [Approval and Permission Architecture](approval.md)
- [Background Tasks Architecture](background-tasks.md)
- [Subagent Architecture](subagent.md)
- [Context Engineering Architecture](context-engineering.md)
- [Extension System Architecture](extension-system.md)
- [OpenAI Codex app-server protocol](https://github.com/openai/codex/blob/11be221f5a8623e7a9e32b446a26106eec7ccca4/codex-rs/app-server/README.md)
- [OpenAI Codex ThreadStore](https://github.com/openai/codex/blob/11be221f5a8623e7a9e32b446a26106eec7ccca4/codex-rs/thread-store/README.md)
- [pi-durable specification](https://github.com/earendil-works/pi/blob/ce15659d41909fb4e43b6df9f5a069815f881fe3/packages/durable/docs/spec.md)
- [Temporal Activity Definition: idempotency and at-least-once](https://docs.temporal.io/activity-definition)
- [LangGraph Persistence](https://docs.langchain.com/oss/python/langgraph/persistence)
