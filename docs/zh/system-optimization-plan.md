# `loom-harness` 系统优化方案与跨领域架构

[English](../system-optimization-plan.md) | 中文

> 配套设计记录：[2026-12-23-system-optimization-roadmap.md](../../.agents/notes/proposed/architecture/2026-12-23-system-optimization-roadmap.md)
>
> 状态：`docs/` 下 11 份子系统架构规范的权威跨领域方案与冲突裁决索引。本文协调跨子系统契约，定义共享的跨领域标准（持久化、线协议、可观测性、crate 拓扑），确立四大工程治理支柱，并将实现统一纳入一条按依赖排序的路线图（Phase 0–6）。

`loom-harness` 是面向多类未来应用的微内核 + 插件式 Rust agent harness 框架；`loom-coding-agent` 仅是其中一个参考宿主，绝不是产品中心。11 份独立的子系统文档定义了 harness 的目标能力。若缺少统一的协调层，独立起草的子系统规范会在流水线顺序、失败策略、预算记账与交付排期上发生漂移。

本文即该协调层。每当子系统文档与旧章节在跨领域边界上存在分歧时，以第 1–4 节的统一契约为准。

---

## 1. 架构底座与全局边界

### 1.1 双底座

两大基础底座锚定了整个 harness 生命周期；其余所有子系统都在它们之上组合，而不是各自发明平行的上下文、作用域或持久化通道：

1. **执行上下文（[execution-context.md](execution-context.md)）** — 覆盖完整执行生命周期的单一控制面与服务面契约：输入准入、hooks、middleware、模型尝试、工具、联网搜索、审批、扩展回调、命令、后台任务、压缩与子 Agent 委派。彻底消除环境可变槽位（`active_scope`）、最深活跃调用启发式与 root-session 回退。
2. **规范会话日志（[session-persistence.md](session-persistence.md)）** — 建立在原子 `Commit` 信封、单调 `CommitSeq`、`writer_epoch` fencing 租约、显式 `OperationIntent`/`OperationOutcome` 预写提交，以及三大纯投影（`Model`、`Client`、`Audit`）之上的唯一持久事实源。派生索引与事件缓冲始终可重建、可丢弃。

```mermaid
flowchart TD
    EC["执行上下文（控制面与服务面底座）"]
    SL["规范会话日志（原子提交与恢复底座）"]
    CE["上下文工程（S0-S3 投影、缓存、压缩）"]
    HM["Hooks 与 Middleware + 扩展 ABI/RPC"]
    AP["审批与策略（挂起与作用域授权）"]
    MP["模型与 Provider 层（WireApi / ProviderId / 目录）"]
    TSM["工具、技能与 MCP（目录与 loadout）"]
    SA["子 Agent（全新隔离与 ChildExecutionSpec）"]
    BT["后台任务（loom-tasks）"]
    PR["App-Server 协议、客户端与统一可观测性"]

    EC --> HM
    EC --> AP
    EC --> MP
    EC --> TSM
    EC --> SA
    EC --> BT
    SL --> CE
    SL --> AP
    SL --> SA
    SL --> BT
    SL --> PR
    HM --> AP
    HM --> CE
    MP --> CE
    TSM --> CE
    AP --> PR
    SA --> PR
    BT --> PR
```

### 1.2 全局边界与 0.1.0 演进策略

| 维度 | 约束决策 | 架构后果 |
| :--- | :--- | :--- |
| **0.1.0 重构与版本号** | **彻底破坏性重构；未发布版本号保持原地不变** | 内部 Rust trait（`Hook`、`Middleware`、`Tool`、`ModelRequest`、`PermissionRequest`、`CompactionHandler`）移除遗留双路径（`before_tool_call` vs `before_tool_call_typed`、`Middleware::after_assistant_message`、`ModelRequest.cancel`）。由于 `0.1.0` 尚未发布，`PROTOCOL_VERSION = 1`、`ABI_API_VERSION = 1`、lockfile 版本 `1` 与 `CURRENT_SCHEMA_VERSION = 2` 均**原地规整演进**为一等必填字段与原子 `Commit` 信封（附带用于现有本地裸 JSONL 日志的最小离线读取器），而不是增加可选字段变通方案或人为递增版本号。 |
| **沙箱边界** | **沙箱不在 `loom-harness` 范围内** | `loom-harness` 不提供 `loom-sandbox` crate、不定义 `SandboxPolicy`/`SandboxBackend` 契约，也不内置平台沙箱后端（Seatbelt、Landlock、bubblewrap、容器、虚拟机）。OS/容器/VM 隔离严格属于外部宿主/环境职责，围绕可注入执行缝（`ShellBackend`、`TaskBackend`、自定义工具包装器、进程外 RPC runner）施加。宿主必须诚实声明：审批提示与策略规则属于 UX 与策略控制，而非 OS 隔离边界。 |
| **参考宿主默认模式** | **`loom-coding-agent` 默认 `permission_mode` 为 `default`** | 工作区只读调用放行；变更性工具与 shell 命令提示确认。`bypass` 为显式 opt-in 配置或 CLI 标志（且仍强制执行 `deny` 规则、受保护路径与宿主上限）。Harness crate 不定义默认权限模式。 |
| **工作区 Crate 拓扑** | **仅新增可选 `loom-tasks`**（29 → 30 个 crate） | 不新增 `loom-sandbox`，也不拆出独立的 `loom-telemetry` crate。统一可观测性纯类型位于 `loom-core`；聚合与导出位于 `loom-runtime`。 |
| **微内核纯净度** | **严格的二级宿主可组合性** | 每项能力都必须能够在不依赖 `loom-coding-agent` 的情况下启用、替换与完全禁用。任何 harness crate 不得硬编码 `.loom`、plan-mode 内部逻辑、coding 工具名（`ask_user`、`enter_plan_mode`、`exit_plan_mode`、`bash`）或厂商/模型默认值。 |
| **文档权威性** | **英文 `docs/*.md` 为权威来源；稳定后批量同步 `docs/zh/`** | 全部 11 份子系统文档对照 `main` 校准章节级状态（`Implemented`、`Partially Implemented`、`Proposed`、`Deferred`），并在 `.agents/notes/proposed/architecture/` 下维护配套设计记录。 |

---

## 2. 权威冲突裁决（C1–C14）

对全部 11 份子系统规范的跨文档审计暴露出 14 项具体冲突与红线泄漏。`docs/` 下的每份文档均遵循以下约束性决策：

| ID | 冲突 | 权威裁决 |
| :--- | :--- | :--- |
| **C1** | **Middleware 槽位顺序与 `Compaction` / `OutputBudget` 归属**（`context-engineering`、`middleware`、`model-provider`） | `model_call` 上的 `CompactionMiddleware` 已发出 `ModelEvent::ContextReplaced` 以重新进入 `RequestProjector`（不再保留原始 `next(request)` 旁路）。`model_call` 槽位顺序为 **`Media -> Retry -> Compaction -> Budget -> Extension`**。`OutputBudgetMiddleware` 严格属于 **`tool_call`**（`OutputBudget -> Retry? -> Extension`）。专用的 **`compaction`** around-point 仅包裹摘要调用（retry/fallback/cache）。 |
| **C2** | **`model.request` hook 返回 `Ask`**（`hooks` vs `approval`、`model-provider`） | `model.request` 返回 `Ask` 时走统一的确认挂起（`SuspensionRequest::ConfirmationRequired`）。缺少审批 broker 或被拒绝时 fail closed。 |
| **C3** | **`model_call` middleware 在 `model.request` 之后改写请求**（`middleware` vs `model-provider`） | 出站请求头专属于 `model.headers`。若 `model_call` middleware 在 `model.request` 之后改写 `model`、`tools` 或 `messages`，runtime 必须重跑目录校验与最终 gate 摘要验证，防止 middleware 绕过 `model.request`。 |
| **C4** | **持久通知（`SubagentNotification` / `TaskNotification`）归属 `S2` 还是 `S3`**（`context-engineering`、`subagent` vs `background-tasks`、`model-provider`） | 持久化的完成通知严格归属 **`S2`**（只追加的合成 user 消息，受统一的 **6,000 字符**返回预算 + `BlobStore` 溢出 + `untrusted` 来源标记约束，且排除在 microcompact 批量驱逐之外）。**600 token 的 `S3` 外部子预算**仅治理单次调用的瞬态项（如运行中任务的实时状态摘要、外部检索片段）。 |
| **C5** | **媒体解析与模型能力门控职责划分**（`context-engineering`、`middleware` vs `model-provider`） | 拆分职责：可选的 `MediaMiddleware` 上移至 **`loom-runtime`**（不再是 `loom-coding-agent` 私有），且仅执行 **`MediaSource::Artifact -> Base64` 解引用**。媒体能力与协议限制校验下沉到 **`loom-providers`** 请求边界（读取有效 `ModelInfo`，在网络 I/O 前以 `UnsupportedMedia` fail closed）。 |
| **C6** | **封闭 Hook 目录缺口**（`hooks` vs `middleware`、`background-tasks`、`extension-system`） | [hooks.md](hooks.md) 的封闭 hook 目录正式纳入 **`model.attempt_start` / `model.attempt_end`**（`loom-core`，`Notify`）以及 **`task.spawned` / `task.progress` / `task.ended`**（可选 `loom-tasks`，`Notify`，与 `subagent.*` 对称，禁用时零开销）。 |
| **C7** | **`hooks.md` 失败策略表自相矛盾**（`hooks` §2 vs §4） | `Transform` 与 `Claim` 切面默认为 **`FailClosed`**；活性/兜底边界例外（**`turn.end`**、**`run.before_settle`**、**`compact.summary`**）由切面契约显式声明为 **`FailOpen`**（记录错误、继续或回退，且参与连续失败计数隔离）。 |
| **C8** | **重复执行载体与扩展 `tool_call` 响应阶段**（`execution-context` vs `middleware`） | 执行上下文是 `ExecutionRef`、`ExecutionFrame` 与 `ExecutionControl`（`cancel`、`deadline`、`budget`、`trace`）的单一事实源。`MiddlewareContext` 是引用活跃执行上下文、切面元数据与 `Next` 预算的轻量只读视图——绝不持有 `cancel`/`deadline`/`attempt` 的第二份副本。扩展（Lua/RPC）的 `tool_call` middleware 保持 pre-call 语义（`Proceed \| ShortCircuit \| Error`）；工具执行后的结果改写归属 `tool.after`（进程内 Rust 宿主 middleware 如 `OutputBudgetMiddleware` 仍可包裹返回值）。 |
| **C9** | **延迟/MCP 工具激活与 `ContextEpoch`**（`context-engineering` vs `tools-skills-mcp`） | 严格二分：延迟工具或 MCP 工具组的首次激活严格**尾部追加**并保持粘性，**不开启新 `ContextEpoch`**（记录为预期的工具前缀扩展）。任何活跃工具的移除、schema 变更、替换、重排或安全撤销（包括变更活跃工具的 `tools/list_changed`）均递增 `catalog_generation` 并**开启新 `ContextEpoch`**。非活跃工具组的后台刷新不变更 epoch。 |
| **C10** | **`loom-subagent` 硬编码 coding 工具名与 handle reader 命名**（`subagent`、`context-engineering`、`execution-context`） | 从 `crates/loom-subagent/src/host.rs` 移除硬编码的 `SUBAGENT_EXCLUDED_TOOLS`（`ask_user`、`enter_plan_mode`、`exit_plan_mode`）与 `exit_plan_mode` 特判；子会话排除项通过 `ToolScope::Main` 加宿主注入的 `excluded_tools`/策略 hooks 表达，并由 `tools/check_boundaries.py` 守护。文档显式说明：**`ScopedBlobStore`**（`blob:` 白名单）已在 `main` 实现，目标设计将其演进为同时覆盖 `blob:` 与 `entry:` 句柄的 **`ScopedHandleReader`**。 |
| **C11** | **`OperationIntent` / `OperationOutcome` 预写归属**（`session-persistence` vs `middleware`） | Middleware 绝不写入规范会话 JSONL，且并行批次要求在任何兄弟执行前按 assistant 源顺序提交全部 `OperationIntent` 记录。将操作预写从 `tool_call` middleware 移出，改为在 loop/batch 边界调用的显式 core/runtime **`OperationCommitPort`**（preflight/审批绑定后批量提交源顺序 intent；各调用结算时逐个提交 outcome）。 |
| **C12** | **未发布版本策略下的原子 `Commit` 信封**（`session-persistence` vs 0.1.0 策略） | `CURRENT_SCHEMA_VERSION` 保持 `2`，`PROTOCOL_VERSION` 保持 `1`，两者原地规整演进，使原子 `Commit` 信封与权威关联字段成为规范的 0.1.0 格式（附带用于预信封本地开发日志的最小离线读取/转换器）。 |
| **C13** | **重启时 `invocation_id` 复用与新建**（`execution-context` vs `session-persistence`） | 显式区分两条恢复路径：**挂起恢复（Suspension resume）**（解析 `ConfirmationRequired` / `CredentialRequired` / `UserInput`，进程内或崩溃后）以新的 `attempt` 重新实例化**同一个逻辑 `invocation_id`** 与 `operation_id`。**崩溃续做（`Continue work`）**在将遗弃的 invocation 关闭为 `Interrupted` 后，创建通过 `parent_invocation_id` / `root_invocation_id` 关联的**新 `invocation_id`**。 |
| **C14** | **可重放自动重试 vs 无副作用 `Resume load` + revision/准入对齐**（`session-persistence`、`execution-context`、`hooks`） | 冷 **`Resume load`** 绝不自动执行工具或副作用——只校验、重建投影、关闭孤儿 intent 并重检挂起。可选的 `replay-safe` 幂等重试**仅**在宿主显式触发的 **`Continue work`** invocation 内运行，并重新执行当前策略与摘要校验。`StateDelta.base_revision` 与协议 `expected_revision` 统一对齐到单调 **`CommitSeq`**。输入准入顺序为 `input.transform -> input.claim -> commit admission`（被认领的输入直接确认，不持久化模型绑定 turn）。 |

---

## 3. 统一跨领域契约

### 3.1 规范会话日志与原子提交（`loom-session`、`loom-runtime`）

完整语义见 [session-persistence.md](session-persistence.md)。跨领域契约摘要：

- **原子 `Commit` 信封**（Schema v2 原地演进）：不可变记录与 `Commit { commit_seq, writer_epoch, branch_id, head, record_ids, payload_hash, durability }` 原子提交，消除条目与 leaf 指针之间的撕裂窗口。打开时丢弃末尾未提交片段；日志中部损坏 fail closed。
- **一等类型化记录域**：消息、invocation、操作（经 `OperationCommitPort` 的 `OperationIntent` / `OperationOutcome`）、挂起（`SuspensionRecord` / `SuspensionResolved`）、分支级 `StateDelta`（`base_revision: CommitSeq`）、压缩（inclusive `first_kept_entry_id`）、元数据、用量、通知（`SubagentNotification` / `TaskNotification`）、分支与 `ParentChildRecord`。
- **单写者所有权与 fencing**：服务器级会话注册表为每个会话维护最多一个活写者（`writer_epoch` fencing）；多客户端连接经所有者订阅与 fan-out。
- **四种显式恢复模式**：`Read`（纯冷读，无租约）、`Attach`（挂接活所有者）、`Resume load`（冷加载，关闭孤儿，重检挂起，零自动副作用）、`Continue work`（带恢复提示的显式新 invocation）。
- **三种纯投影**：`Model`、`Client` 与 `Audit`；可选 SQLite/列表/搜索索引严格属于带 `commit_seq` 标记的可丢弃派生态。

### 3.2 App-Server 协议与扩展 ABI/RPC（`loom-protocol`、`loom-ext`、`loom-ext-rpc`）

- **App-Server 协议（`PROTOCOL_VERSION = 1`，原地规整演进）**：
  - 将 `turn_id` 与 `invocation_id` 统一。`SessionEventParams` 携带一等 `execution: ExecutionRef` 与 `frame: ExecutionFrame`。
  - `Snapshot` 携带 `commit_seq`、`writer_epoch`、`branch_id`、`head`、客户端 transcript、分支级状态与待处理交互。写请求携带 `client_request_id` 保证幂等；变更请求携带 `expected_revision: CommitSeq`。
  - `InteractionPending` 与 `InteractionResolve` 要求权威 `session_id`、`invocation_id`、`operation_id`、`attempt`、`argument_digest`、`reason`、`suggestions`、`scope_options` 与 `remaining_timeout_ms`。移除 `interaction/resolve` 中的跨 runtime 广播扫描。
  - `model/list` 返回一等 `api`、`capabilities`（模态、推理级别、提示缓存、结构化输出）与可选 `pricing`。
  - 子会话暴露真实 `child_session_id` 加通用 `relationship` 元数据；移除 root-session ID 改写。
  - 从代码重新生成 [`docs/protocol/schema.json`](../protocol/schema.json)，并在 CI 中强制零漂移。
- **扩展 ABI / RPC（`ABI_API_VERSION = 1`，原地规整演进）**：
  - 每个 native、Lua 与 RPC 回调都接收显式逐调用 `AbiExecutionView` 与绑定到 `(extension_id, generation, session_id, invocation_id, operation_id)` 的不透明 `CallLease`。删除环境 `active_scope` 与最深活跃调用启发式。
  - Rust、Lua 与 RPC 共享同一套 `serde` 决策 schema（`Verdict`、`ToolGate`、`ToolResultAction`、`TurnEndAction`、`ModelCallDecision`、`ToolCallDecision`）与严格单文档 JSON。握手阶段校验 `api_version`、`host_compat` 与精确支持的 hook/middleware 集合。

### 3.3 统一可观测性与诊断（`loom-core`、`loom-runtime`）

纯元数据报告与审计契约位于 `loom-core`；聚合、tracing 与可选诊断导出位于 `loom-runtime`。严格排除原始机密、凭据、call lease 以及完整的敏感消息/参数载荷：

1. **规范 Tracing Span 层级**：`agent.invocation` → `agent.step` → `{model.call -> model.attempt -> middleware.call, tool.call -> middleware.call, hook.dispatch, extension.callback, subagent.invocation, task.run, session.commit}`，每个 span 标记 `ExecutionRef` 与 `ExecutionFrame`。
2. **`ContextReport`**：`context_epoch`、`epoch_switch_reason`、`s0`–`s3` token 估算、前缀摘要与 `lcp_bytes`、`S3` 裁剪计数、压缩/溢出计数、provider 缓存命中率，以及内嵌 `HookDispatchSummary`（派发、超时、隔离、续接上限拒绝、取消计数）。
3. **`MiddlewareReport`**：`point`、有序 `chain`、`next_calls`、`adopted_attempt`、`short_circuited_by`、`buffered`、`ttft_cost_ms`、`error`、`cancelled`。
4. **一等审计事件**：`ApprovalAuditEvent`（执行引用/帧、工具/动作身份、`argument_digest`、规则/原因、决策、来源、作用域、过期时间、执行结果）与 `HookAuditRecord`（序号、切面、注册名、决策、原因、内容哈希）。

### 3.4 Crate 拓扑与单一来源归属

- **仅新增一个可选 crate**：`crates/loom-tasks`（通用脱离后台任务注册表、五时钟状态机、有界首尾缓冲、完成投递，零 shell/coding 假设）。
- **单一来源 token/媒体常量**：`loom-compaction` 是共享 chars-per-token 与媒体 token 常量的唯一所有者；`loom-providers` 直接消费。
- **媒体分离**：`MediaMiddleware`（仅 `Artifact -> Base64` 解引用）上移至可选 `loom-runtime`；媒体能力与限制校验位于 `loom-providers` 请求边界。

---

## 4. 四大工程治理支柱（E1–E4）

功能演进与四项工作区级工程改进同步推进：

### E1. 预拆分 950+ 行热点模块（1,000 行 ratchet 卫生）
当前有超过 25 个 `.rs` 文件的非注释行数落在 966 至 1,000 行之间，紧贴 `tools/check_file_size.py` 红线（`tools/file-size-baseline.json` 为空）。在将新契约落入这些 crate 之前，按内聚性将热点生产文件与测试文件拆回 500–700 行工作区间，不新增基线条目：
- 生产热点：`crates/loom-app-client/src/client.rs`（1000）、`crates/loom-subagent/src/runtime.rs`（997）、`crates/loom-protocol/src/schema.rs`（996）、`crates/loom-runtime/src/mcp/manager.rs`（993）、`crates/loom-providers/src/openai_responses_stream.rs`（992）、`crates/loom-ext-rpc/src/adapter/transport.rs`（991）、`crates/loom-ext-rpc/src/adapter/contributions.rs`（966）、`crates/loom-tui/src/transcript/mod.rs`（982）。
- 测试热点：`crates/loom-subagent/tests/background.rs`（999）、`crates/loom-subagent/tests/lifecycle_races.rs`（996）、`crates/loom-app-server/tests/session_flow.rs`（984）、`crates/loom-core/tests/agent_loop.rs`（983），以及 `loom-coding-agent/tests/{subagent_definitions,subagent_delegate,session,subagent_messaging,subagent_budget,tools,packages}.rs`。

### E2. 工作区依赖收敛、工具链锁定与 Feature-Flag 矩阵
- 将重复依赖（`tokio`、`reqwest`、`tracing`、`uuid`、`sha2`、`toml`、`mlua`、`regex`、`globset` 等）集中到根 `Cargo.toml` 的 `[workspace.dependencies]`（目前仅集中了 9 个 crate）。
- 添加 `rust-toolchain.toml`，在本地开发与 CI 间锁定工作区 Rust 工具链。
- 在 CI 与 `tools/check_changes.py` 中增加 **feature-flag 编译矩阵**，覆盖 `loom-runtime` 与 `loom-embed` 的 `--no-default-features`、每个独立 feature（`extensions`、`packages`、`mcp`、`app-server`、`scripting`、`tasks`）以及 `--all-features`，确保禁用特性时零开销。

### E3. 自动化契约与一致性 CI 门禁
- **协议 schema 漂移门禁**：CI 断言生成的 JSON Schema 与 `docs/protocol/schema.json` 一致。
- **强化 `tools/check_boundaries.py`**：扫描 harness crate 中硬编码的 coding 工具名（`ask_user`、`enter_plan_mode`、`exit_plan_mode`），确保 `loom-tasks` 零 shell/coding 字符串，阻止 `loom-providers` 重复定义 token/媒体常量，并禁止 harness crate 引入平台沙箱依赖。
- **共享一致性测试套件（`loom-testing`）**：
  - 跨运行时扩展一致性矩阵：对 Native、Lua 与 RPC 适配器运行同一套脚本场景，校验决策、顺序、取消与错误隔离的字节级一致性。
  - `SessionStore` 一致性测试套件：由 `MemorySessionStore`、`FileSessionStore` 与次级宿主 store 共享（原子提交可见性、字节偏移崩溃尾部截断、文件中部损坏 fail closed、写者 fencing）。
- **二级宿主证明矩阵（`loom-secondary-host` + `loom-embed`）**：每个阶段均交付零 `loom-coding-agent` 依赖的启用 / 替换 / 禁用证明。

### E4. 统一可观测性与离线评测
- 交付统一的 Span 树、`ContextReport`、`MiddlewareReport`、`ApprovalAuditEvent` 与 `HookAuditRecord`（第 3.3 节），由 `loom-evals` 中的确定性离线断言与线协议级缓存模拟器支撑（Anthropic、OpenAI Chat 与 OpenAI Responses 的热前缀命中率 `>= 90%`）。

---

## 5. 统一分阶段实施路线图（Phase 0 – Phase 6）

本路线图用单一权威依赖图替代各文档中重叠的实施顺序。每项行为变更都以回归测试先行。

```mermaid
flowchart TD
    P0["Phase 0：工程底座与热点文件预拆分"] --> P1["Phase 1：执行上下文底座 + 原子会话持久化"]
    P1 --> P2["Phase 2：Hooks 与 Middleware 统一 + ABI/RPC Lease 与一致性"]
    P1 --> P4A["Phase 4A（并行）：模型与 Provider 三轴解耦"]
    P2 --> P3["Phase 3：审批挂起与策略加固"]
    P2 --> P4B["Phase 4B（并行）：工具、技能与 MCP 加固"]
    P3 --> P5["Phase 5：子 Agent 派生清理 + loom-tasks"]
    P4A --> P5
    P4B --> P5
    P5 --> P6["Phase 6：服务器所有权、协议、前端、可观测性与评测"]
```

| 阶段 | 核心交付物 | 主要 Crate | 退出门禁 |
| :--- | :--- | :--- | :--- |
| **Phase 0：工程底座** | 拆分 950+ 行热点文件；集中 `[workspace.dependencies]`；添加 `rust-toolchain.toml`；新增 CI feature-flag 矩阵、`schema.json` 漂移门禁与强化后的 `check_boundaries.py` 规则。 | 工作区根目录、`tools/`、`.github/`、热点模块 | `python tools/check_changes.py --all` 全绿；拆分热点模块低于 800 行；feature 矩阵通过。 |
| **Phase 1：执行上下文与原子持久化** | `ExecutionRef`/`ExecutionFrame`/`ExecutionControl`、按能力收窄的视图（`ReadonlyContext`、`Context`、`ToolContext`、`ModelAttemptContext`）、`StateScope`/`StateDelta`/`ExecutionEffects`、`SuspensionRequest`、`AgentEventEnvelope`、`OperationCommitPort`；`loom-session` 原子 `Commit` 信封、`CommitSeq`、`writer_epoch` fencing、`Process`/`PowerLoss` 持久级别、一等记录域、`Model`/`Client`/`Audit` 投影、`SessionStore` 一致性测试套件；`loom-runtime` 准入优先提交、批量 intent + 逐调用 outcome 提交、状态 overlay + 源顺序冲突检测、显式 `Read`/`Attach`/`Resume load`/`Continue work` 分离。 | `loom-core`、`loom-session`、`loom-artifacts`、`loom-compaction`、`loom-runtime`、`loom-testing` | `SessionStore` 一致性（含字节偏移崩溃尾部截断与日志中部损坏）、每个提交点的故障注入测试、写者 fencing、并行状态冲突测试、二级宿主证明。 |
| **Phase 2：Hooks、Middleware 与 ABI/RPC 一致性** | 五种 hook 派发语义 + 完整封闭目录（含 `model.attempt_*`、`task.*`）+ 显式 `FailOpen` 例外（`turn.end`、`run.before_settle`、`compact.summary`）+ 隔离 + 端到端取消；统一 middleware 槽位（`model_call` 保留 `Compaction`，`tool_call` 拥有 `OutputBudget`，`compaction` 包裹摘要）+ 轻量只读 `MiddlewareContext` + 有界 `Next<Req, Resp>` + `model_call` 改写重校验 + `MiddlewareReport`；ABI/RPC v1 清理重构（`CallLease`、移除 `active_scope`、Rust/Lua/RPC 共享 `serde` 决策、数据面能力分级、候选重载失败时保留旧 generation、扩展 job 稳定 `branch_id` 与不吞掉写错误）。 | `loom-core`、`loom-compaction`、`loom-ext`、`loom-ext-host`、`loom-script`、`loom-ext-rpc`、`loom-runtime`、`loom-testing` | Native/Lua/RPC 一致性矩阵字节级一致；陈旧 lease 与重载回滚测试通过；二级宿主启用/替换/禁用证明。 |
| **Phase 3：审批挂起与策略加固** | 审批建模为 `SuspensionRequest::ConfirmationRequired`（含 `model.request` 的 `Ask` 与特权非工具 RPC/命令）；规范 `argument_digest` 绑定 + 执行前复核；并行 batch 挂起聚合；`loom-policy` `deny > ask > allow` 来源优先级、`deny_unknown_fields`、符号链接解析路径匹配 + 写入时复核、复合命令子规则 + 禁用启动器前缀、禁止静默退化为全工具“always”、受保护路径；原子单调授权持久化 + `ApprovalAuditEvent`；`loom-coding-agent` 默认 `permission_mode = default`。 | `loom-core`、`loom-policy`、`loom-runtime`、`loom-session`、`loom-coding-agent` | 审批后改写 TOCTOU 测试、符号链接逃逸测试、原子授权回滚测试、崩溃/恢复复核、二级宿主策略替换/禁用证明。 |
| **Phase 4A：模型与 Provider 解耦** *（与 Phase 3 并行）* | `WireApi` / `ProviderId` / 复合键 `(api, provider, model_id)` 目录；可组合 `compat` 开关替代 `OpenAiRequestFlavor`；合并扩展 `catalog_models`；`AuthProvider::apply_auth` 请求签名 + 401 刷新一次策略；`loom-compaction` 单一来源 token/媒体常量；`loom-providers` 边界媒体能力校验 + 可选 `loom-runtime` 中的 `MediaMiddleware`（仅 `Artifact -> Base64`）；流空闲超时 + 529/408/409/quota-429 错误分类；能力驱动的 `structured_output`。 | `loom-core`、`loom-providers`、`loom-compaction`、`loom-runtime` | wiremock compat 矩阵、复合键共存、单一来源估算器测试、离线线协议缓存模拟器（热前缀命中率 `>= 90%`）。 |
| **Phase 4B：工具、技能与 MCP 加固** *（与 Phase 3 并行）* | 按 C9 将 `ToolCatalog` generation 联动至 `ContextEpoch`（延迟/MCP 首次激活尾部追加不切 epoch；活跃工具移除/变更/撤销递增 generation + epoch）；MCP 调用绑定 `(catalog_generation, server, tool, client)`；`SKILL.md` 校验 + 正文加载上限；MCP 凭据层隔离、`list_changed` 失败保留旧工具、随进度重置的空闲超时与取消传播。 | `loom-core`、`loom-tools`、`loom-resources`、`loom-mcp`、`loom-runtime` | fake MCP 生命周期/刷新/冲突/取消测试、skill 信任/去重测试、二级宿主 MCP/Skills 禁用证明。 |
| **Phase 5：子 Agent 清理与 `loom-tasks`** | 移除 `loom-subagent` 硬编码 coding 工具名（`ToolScope::Main` + 宿主注入排除项）；`ChildExecutionSpec` 携带真实 `child_session_id`、工作区根目录快照、默认拒绝子级审批/UI/输入（显式不可传递授权）、将 `ScopedBlobStore` 演进为 `ScopedHandleReader`（`blob:` + `entry:`）、跨全部 4 条路径统一 `ChildReturnEnvelope` + 6K 预算、`loom-subagent` 中的可复用委派工具、`subagent.*` hooks、重启对账孤儿 `running` 子会话 + 从已提交用量重建共享预算；新增 `crates/loom-tasks`（五时钟、独立取消、有界首尾缓冲 + artifact 溢出、`S2` `TaskNotification` + 通用唤醒、派生后控制复核、重启 `Interrupted` 恢复）。 | `loom-subagent`、`loom-tasks`（新增）、`loom-tools`、`loom-session`、`loom-runtime`、`loom-coding-agent` | 子级隔离与不可传递授权测试、重启对账测试、`loom-tasks` fake-backend + 进程组清理 + 唤醒收敛测试、二级宿主全链路证明。 |
| **Phase 6：服务器所有权、协议、前端与最终签收** | `loom-app-server` 服务器级会话所有权注册表（多连接 fan-out、`Read`/`Attach`/`Resume`/`Continue`、移除 pending-input 内存补丁与派生 seq 漂移、独立于扩展的唤醒监听器、权威 `interaction/resolve`、待处理重放与超时、活跃任务时的空闲状态上报）；原地规整演进 `loom-protocol`（`PROTOCOL_VERSION = 1`）+ 重新生成 `docs/protocol/schema.json`；`loom-app-client`/`loom-tui`/`loom-acp` 弹窗队列、缺口/epoch 快照采用 + 本地 UI 分离、拒绝反馈、作用域预览、诚实能力声明；可选可重建派生索引；统一可观测性导出；同步 `docs/architecture.md`、`docs/protocol.md` 与 `docs/zh/`；完整端到端 `loom-evals` 场景。 | `loom-protocol`、`loom-app-server`、`loom-app-client`、`loom-tui`、`loom-acp`、`loom-embed`、`loom-evals`、`docs/` | `python tools/check_changes.py --all`（fmt、clippy、全工作区测试、文件大小、边界、agent-notes、schema 漂移、feature 矩阵）全绿；多客户端重连与 `loom-secondary-host` 全量通过。 |

---

## 6. 延后 / 未来轨道

为保持 Phase 0–6 紧扣核心微内核底座，以下五项能力明确延后至当前交付轨道之外：

1. **自动审批评审器（`auto` 模式 / `AutoReviewer`）** — 替代人工提示的有界 LLM 评审器（见 [approval.md](approval.md)）。
2. **高级包生态扩展** — 可移植 Agent Plugins 1.1 / Agent Skills / MCP 配置导入层、完整 semver `depends_on` 求解器，以及不可变 `<id>/<version|digest>` 缓存 + 跨更新 `data/<id>` 目录（见 [extension-system.md](extension-system.md)）。
3. **MCP 2026-07-28 无状态协议修订版** — `server/discover`、MRTR、`subscriptions/listen`、`ttlMs`/`cacheScope`（见 [tools-skills-mcp.md](tools-skills-mcp.md) 与 [extension-system.md](extension-system.md)）。
4. **可选模型路由 / Fallback Middleware** — 位于 `RetryMiddleware` 之外的跨 provider/model 候选回退（见 [model-provider.md](model-provider.md)）。
5. **Coding-Agent 内建能力迁移至 `NativeExtension`** — 将 `loom-coding-agent` 内建工具/hook/middleware/命令体迁经 `StaticRustAdapter`（见 [extension-system.md](extension-system.md)）。

---

## 7. 子系统规范索引

| 文档 | 当前状态（对照 `main`） | 配套拟议设计记录 | 主要路线图阶段 |
| :--- | :--- | :--- | :--- |
| [执行上下文](execution-context.md) | Proposed（基础底座） | [2026-12-23-execution-context.md](../../.agents/notes/proposed/architecture/2026-12-23-execution-context.md) | Phase 1、2、5、6 |
| [会话持久化与恢复](session-persistence.md) | Proposed（基础底座） | [2026-12-23-session-persistence.md](../../.agents/notes/proposed/architecture/2026-12-23-session-persistence.md) | Phase 1、3、5、6 |
| [上下文工程](context-engineering.md) | Mostly Implemented（Phase 1–3B 已合入 `main`） | [2026-12-23-context-engineering-system.md](../../.agents/notes/proposed/architecture/2026-12-23-context-engineering-system.md) | Phase 1、4A、4B、6 |
| [Hooks](hooks.md) | Proposed（基于已交付 `Hook` trait 的目标设计） | [2026-12-23-hooks-system.md](../../.agents/notes/proposed/architecture/2026-12-23-hooks-system.md) | Phase 2、6 |
| [Middleware](middleware.md) | Proposed（基于已交付洋葱模型的目标设计） | [2026-12-23-middleware-system.md](../../.agents/notes/proposed/architecture/2026-12-23-middleware-system.md) | Phase 2、6 |
| [扩展系统](extension-system.md) | Partially Implemented（ABI/host/adapter/package 已落地；lease/一致性/目录-epoch 拟议） | [2026-12-21-microkernel-extension-architecture-redesign.md](../../.agents/notes/implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md) | Phase 2、4B、5 |
| [审批与权限](approval.md) | Proposed | [2026-12-23-approval-system.md](../../.agents/notes/proposed/architecture/2026-12-23-approval-system.md) | Phase 3、5、6 |
| [模型与 Provider 层](model-provider.md) | Proposed（基于已交付 3 适配器的目标设计） | [2026-12-23-model-provider-layer.md](../../.agents/notes/proposed/architecture/2026-12-23-model-provider-layer.md) | Phase 4A、6 |
| [工具、技能与 MCP](tools-skills-mcp.md) | Partially Implemented（目录/loadout/搜索/技能/MCP 客户端已落地；generation-epoch 与信任加固拟议） | [2026-12-23-tools-skills-mcp.md](../../.agents/notes/proposed/architecture/2026-12-23-tools-skills-mcp.md) | Phase 4B |
| [子 Agent 架构](subagent.md) | Partially Implemented（`ChildContextManifest`/`ScopedBlobStore`/6K 预算已落地；`ChildExecutionSpec`/工具清理/可复用工具拟议） | [2026-12-23-subagent-system.md](../../.agents/notes/proposed/architecture/2026-12-23-subagent-system.md) | Phase 5、6 |
| [后台任务](background-tasks.md) | Proposed（新增可选 `loom-tasks` crate） | [2026-12-23-background-tasks.md](../../.agents/notes/proposed/architecture/2026-12-23-background-tasks.md) | Phase 5、6 |
