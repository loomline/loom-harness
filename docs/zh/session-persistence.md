# `loom-harness` 会话持久化与恢复架构

[English](../session-persistence.md) | 中文

> 配套设计记录：[2026-12-23-session-persistence.md](../../.agents/notes/implemented/architecture/2026-12-23-session-persistence.md) | 跨领域方案：[系统优化方案](system-optimization-plan.md)
>
> 状态：拟议架构。本文定义目标契约，不代表这些 API 已经落地。执行身份、状态作用域、挂起与子任务派生见[执行上下文架构](execution-context.md)；审批生命周期与授权见[审批与权限架构](approval.md)；后台工作见[后台任务架构](background-tasks.md)；子会话见[子 Agent 架构](subagent.md)；模型投影与句柄见[上下文工程架构](context-engineering.md)。

Agent 会话必须在关闭终端、重新连接客户端、升级二进制以及在工具调用中途崩溃之后仍然存活。这些事件暴露出两个容易混淆的持久性问题。**会话持久化**回答哪些消息、分支、决定与会话级数据是持久事实。**执行持久化**回答进程死亡之前，外部副作用已经推进到哪一步。一个 harness 可以持久化所有消息，却仍然丢失一次文件写入的进度；也可以记录每个工具结果，却丢失用户正在编辑的分支。

`loom-harness` 将二者作为建立在同一份规范日志之上的独立契约：

- **规范会话日志（canonical session log）** 是持久会话事实的唯一事实源。它是一份只追加、感知分支的不可变记录日志，以原子单元提交。
- **派生态（derived state）** 包括任何模型投影、客户端 transcript、列表索引、搜索表、缓存或事件重放缓冲。它始终可以由规范日志重建，丢弃是安全的。
- **活执行状态（live execution state）** 指内存中的流、回调、取消句柄、进程句柄与连接。绝不通过假装旧进程仍在运行来恢复它们。

核心规则是：

> 恢复确定性地从已提交日志记录重建会话状态，并显式决定是否执行。它绝不通过 agent loop 重放历史，也绝不因为进程重启就重新执行副作用。

---

## 1. 为什么持久化与恢复需要显式契约

考虑一条具体的崩溃轨迹：

```text
用户提交 prompt
  -> app-server 发出 user message 事件并放入 pending buffer
  -> RuntimeSession 启动 turn，但会话日志尚未接受输入
  -> 模型返回两个并行工具调用
  -> 第一个工具写文件并成功
  -> 第二个工具仍在执行
  -> 进程死亡
  -> 客户端重连，拿到由会话日志构建的 snapshot
```

snapshot 中没有 user message，即使客户端已经被告知 turn 已经开始。assistant tool-call 消息在磁盘上，但成功的工具结果被缓冲在内存中、从未提交。恢复时请求规范化看到两个没有结果的调用，把两者都标记为 interrupted。模型于是被诱导重复一次已经发生过的写入。第二个连接打开同一会话时，还可能否掉第一个连接上正在等待的活审批，因为系统把“新连接加载了会话”当成了“已经没人在等待”。

这些失败模式属于架构问题，而不是表面问题：

1. **两个事实源具有不同的提交点。** app-server 事件 journal、内存 pending 输入缓冲与会话 JSONL 各自推进，因此 snapshot 可能声称一条规范日志从未接受的消息。
2. **写入时机掩盖了执行进度。** 工具结果缓冲到 batch 结束才写入；某个调用失败、任务被 abort 或进程死亡时，这些结果全部丢失。
3. **在途操作处于歧义状态。** 已持久化的 tool call 没有结果时，无法区分“尚未开始”“已开始并完成”与“已开始且结果未知”。把三者都当成 interrupted 会诱发重复副作用。
4. **所有权挂在连接与进程上。** 每连接一个 runtime map 会让两个写者同时操作同一会话，各自拥有自己的序列号、回调与陈旧待处理策略。
5. **派生态被误当成权威。** 事件序列、UI transcript、revision 计数器与列表缓存被当作持久事实，即使它们可能落后、重置或与日志不一致。
6. **历史无界或被原地重写。** 整文件重写与追溯性修改制造崩溃窗口并破坏可审计性；缺少压缩边界与保留规则时，日志会无限增长。

### 与现有扩展缝的关系

该提案扩展现有契约，而不是取代它们：

- `Entry`、`EntryKind` 与 schema v2 位于 `crates/loom-session/src/entry.rs`；分支投影、压缩应用以及客户端/模型投影位于 `crates/loom-session/src/session.rs`。
- `SessionStore` 与 `FileSessionStore` 位于 `crates/loom-session/src/store.rs`；store 已经提供事务方法，但若干 trait 默认实现并非原子，文件后端也没有跨进程写者锁。
- `crates/loom-runtime/src/session/mod.rs` 中的 `RuntimeSession::resume` 恢复分支、压缩视图与模型选择；turn 的写入时机位于 `crates/loom-runtime/src/session/turn.rs`。
- app-server 拥有 `crates/loom-app-server/src/journal.rs` 中的派生事件 journal、`runtime.rs` 中的每 runtime 状态、`turn.rs` 中的待处理用户输入，以及 `broker.rs` 中的待处理交互解析。
- `crates/loom-artifacts` 中的 `BlobStore` 与 `ArtifactRef` 为大型工具输出与媒体提供内容寻址存储。
- `crates/loom-subagent` 中的 `ParentChildRecord` 与 `SubagentNotification` 是最早的持久委派与通知记录。
- `crates/loom-runtime/src/extensions/abi_services/jobs.rs` 中的扩展 job 已经会持久化 started 与 terminal 记录并做分支级幂等；契约还需要更强的写入失败与分支身份规则。

新契约补齐缺失的提交协议、所有权规则、恢复策略与投影边界。

---

## 2. 术语与数据平面

| 平面 | 示例 | 生命周期与所有者 | 恢复规则 |
| :--- | :--- | :--- | :--- |
| **规范日志** | 消息、分支、压缩、状态增量、操作 intent/outcome、挂起记录、用量、通知 | 持久、只追加、由会话拥有 | 唯一事实源；校验并确定性重放 |
| **派生态** | 模型请求投影、客户端 transcript、列表/搜索索引、事件缓冲、用量汇总 | 可重建、可丢弃 | 丢弃并从规范日志重建 |
| **活运行状态** | 模型流、回调、等待者、取消令牌、进程句柄、连接 | 进程内、进程本地 | 从不恢复；重建句柄或标记中断 |

| 术语 | 含义 |
| :--- | :--- |
| **会话（Session）** | 一段持久对话及其分支的容器。 |
| **条目（Entry）** | 带有 `id` 与 `parentId` 的不可变规范记录，或挂到分支上的类型化控制记录。 |
| **提交（Commit）** | 一次原子规范写入，使一组记录与一个分支 head 一起变为可见。 |
| **分支（Branch）** | 具有稳定显式标识的一条历史线，带有当前 head 条目。移动 head 或 fork 会创建或切换分支，但不删除条目。 |
| **提交序号（Commit sequence）** | 提交时分配的会话级单调计数器；跨分支与重启都不会倒退。 |
| **写者 epoch（Writer epoch）** | 每次获取写者所有权时递增的 fencing token。携带旧 epoch 的写入会被拒绝。 |
| **投影（Projection）** | 从已提交记录与分支计算视图的纯函数，例如模型输入、客户端 transcript 或审计历史。 |
| **快照（Snapshot）** | 连同其所反映的提交身份一起交付给客户端的投影。 |
| **逻辑操作（Logical operation）** | 一次工具调用、搜索、命令或嵌套动作，在挂起与重试期间拥有稳定的 `operation_id`。 |
| **尝试（Attempt）** | 逻辑操作在某个进程内的一次物理执行。重试或恢复会产生新的 attempt。 |
| **续做（Continuation）** | 恢复后由宿主策略显式启动的新 invocation，用于继续被中断的工作。 |

会话不是进程、文件句柄或客户端连接。多个客户端可以查看同一个会话，但任一时间只有一个 server 拥有执行权。

---

## 3. 分层与职责归属

| 层 | 职责 | 次级宿主控制方式 |
| :--- | :--- | :--- |
| `loom-core` | `OperationCommitPort`、操作结果分类、事件身份、tool-call 配对规范化、结构化错误的最小纯契约。无存储、路径、锁或 I/O。 | 继续通过现有扩展缝注入 provider、store 与策略。 |
| `loom-session` | 规范记录 schema（`CURRENT_SCHEMA_VERSION = 2` 原地规整演进）、提交信封、分支身份、纯投影、压缩应用、离线预信封裸 JSONL 读取/转换器，以及带一致性测试套件的 `SessionStore` trait。 | 替换 store 实现、选择内存 store，或省略持久状态服务。 |
| `loom-runtime` | 会话装配、提交协调、在 loop/batch 边界调用的 `OperationCommitPort` 实现（preflight/审批绑定后按源顺序批量提交 intent，各调用结算时逐个提交 outcome；middleware 绝不写入规范会话 JSONL）、挂起/恢复编排、写者所有权、恢复策略执行、扩展状态提交。 | 注入自定义 store、租约提供者、恢复策略或时钟；禁用恢复与持久扩展状态。 |
| `loom-artifacts` | 内容寻址 blob、有界读取、受限适配器与引用校验。 | 替换或禁用 blob 后端；GC 由宿主负责。 |
| `loom-compaction` | 上下文感知的摘要与压缩决策；提交仍由 runtime/session 负责。 | 替换 handler 或禁用压缩，而不丢失 invocation 身份。 |
| `loom-tasks`（可选） | 任务记录、后端、输出缓冲、终态通知、恢复能力。 | 启用、替换或禁用后台任务；harness 不含 shell 或进程假设。 |
| `loom-subagent` | 子会话血缘、`ParentChildRecord`、通知、共享预算记账。 | 替换派生策略；禁用子会话与通知。 |
| `loom-ext` / `loom-ext-host` | 基于 ABI 作用域的持久扩展状态与 job 服务；generation 检查；lease 感知的服务调用。 | 禁用扩展时做到零存储扫描、零 job 恢复；注入自定义服务。 |
| `loom-protocol` | 在未发布 `0.1.0` 策略下，于 `PROTOCOL_VERSION = 1` 原地规整演进仅负责线协议的 snapshot、事件信封、cursor、幂等、冲突与交互字段。 | 一等必填的权威字段；能力协商可选行为。 |
| `loom-app-server` | 服务器级会话所有权、连接 fan-out、重放缓冲、待处理交互路由、权威 snapshot 组装。 | 替换后端与会话注册表；添加宿主认证与策略。 |
| `loom-app-client` / `loom-tui` | 消费规范 `PROTOCOL_VERSION = 1` 的 snapshot、cursor 与必填 `execution`/`frame` 关联，保留本地 UI 状态，检测缺口与 epoch，请求重新同步。 | 内部事件变体载荷保持不变。 |
| `loom-coding-agent` | 存储位置、fsync 策略、保留与垃圾回收、plan 与偏好持久化、审批 recorder、续做策略。 | 绝不是 harness 依赖；仅作为参考宿主选择。 |

任何 harness crate 都不得默认状态目录名、假定工作区布局，或硬编码 plan 文件、`.loom`、coding 工具名等 coding-agent 概念。

---

## 4. 规范会话日志

### 4.1 身份标识

日志使用来自[执行上下文架构](execution-context.md)与协议层的显式身份：

- `session_id` 标识持久容器。
- `branch_id` 标识会话内稳定分支。它不能由 leaf 指针、最新条目或最近一条非 job 记录推导。
- `entry_id` 与 `parent_id` 把不可变记录放入树中。
- `invocation_id` 标识一次输入到响应的周期；app-server 的 `turn_id` 映射到它。
- `operation_id` 标识逻辑工具、搜索、命令或回调操作；`parent_operation_id` 记录结构化嵌套。
- `attempt` 标识操作内的一次物理执行；模型重试沿用同一 `model_call_id` 并递增 attempt。
- `tool_call_id` 是 provider 颁发的调用身份。
- `interaction_id` 标识审批、确认、用户输入等持久挂起。
- `client_request_id` 是客户端为写请求提供的幂等键。

runtime 从已认证的服务器状态分配身份。客户端元数据、扩展载荷与模型输出不能伪造会话所有权或权限。

### 4.2 记录域

每个持久事实都属于类型化记录域。协议形态的 JSON 放在核心记录类型中；扩展专属载荷保留为带命名空间的不透明记录。

| 记录 | 用途 |
| :--- | :--- |
| 消息记录 | 用户、assistant、工具结果及其内容块。 |
| Invocation 记录 | 输入准入、invocation 开始/完成、状态与触发来源。 |
| 操作记录 | 操作 intent、操作 outcome 以及逻辑/attempt 关联。 |
| 挂起记录 | 待处理交互、解析结果与授权引用。 |
| 状态增量记录 | 来自执行上下文的分支级持久状态变更（`base_revision: CommitSeq`）。 |
| 压缩记录 | 摘要、inclusive `first_kept_entry_id`、token 元数据与模型检查点。 |
| 会话元数据记录 | 宿主与扩展元数据、偏好以及显式 tombstone。 |
| 用量记录 | 归属到 invocation 与操作的模型、工具用量。 |
| 通知记录 | 有界的模型可见通知，例如任务与子 Agent 完成。 |
| 分支记录 | 分支创建、分支 head 与 fork 来源。 |

影响恢复、权限或模型输入的新持久事实需要类型化记录；在未发布的 `0.1.0` 开发期间，`CURRENT_SCHEMA_VERSION = 2` 原地规整演进，而非人为递增版本号。临时扩展状态保持不透明并带命名空间，不能修改核心语义。

### 4.3 原子提交协议

一次逻辑写入是一个**提交（commit）**：一组记录加上结果分支 head 一起变为可见。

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

规则：

1. 只有被完整 `Commit` 覆盖的记录才对投影可见。末尾没有 commit 的记录属于未提交尾部，打开时丢弃或修复。
2. head 指针属于提交本身，绝不再是一条独立的尾随记录。这消除了条目与 leaf 指针之间的撕裂窗口。
3. 提交声称的记录 ID 字节缺失、payload hash 不符、parent 悬空，或尾部之前的数据损坏时，必须 fail closed。store 报告结构化损坏错误，不猜测，也不静默跳过文件中部损坏。
4. `CommitSeq` 在提交内分配，对会话跨分支、跨重启保持单调。
5. `writer_epoch` 必须匹配 store 当前租约。旧写者会收到 fenced-write 冲突。
6. 校验与乐观并发检查在任何持久写入之前完成。失败的提交不产生部分持久状态。
7. 迁移读取旧格式，在同一目录写入完整新文件，flush 后原子 rename，最后才替换指针。绝不原地截断。

裸追加加独立 leaf 记录不再是规范格式。在未发布的 `0.1.0` 策略下，`CURRENT_SCHEMA_VERSION = 2` 原地规整演进，使原子 `Commit` 信封成为所有新写入的规范 v2 格式；最小化的离线读取/转换器用于处理预信封的本地开发裸 JSONL 日志。

### 4.4 持久级别

“写入了”并不是一种保证。store 区分：

| 级别 | 含义 | 典型用途 |
| :--- | :--- | :--- |
| `Process` | 写入已通过 OS 页缓存，能在进程终止后存活。 | 会话消息、压缩检查点、可选进度。 |
| `PowerLoss` | 数据刷入稳定存储，文件创建或重命名时同步目录项。 | 输入准入、操作 intent、终态 outcome、审批解析、授权引用。 |

`flush()` 绝不暗示断电级持久性。每次提交声明其要求的级别；宿主选择默认与最高策略。严格提交失败时，runtime 停止推进内存、停止模型采样，并暴露存储故障，而不是展示并未持久化的状态。

### 4.5 Schema 演进与保留

- 每条记录携带 schema 版本。读端忽略未知扩展命名空间记录，但对未知核心记录或高于支持的 `min_reader_version` 必须 fail closed。
- 在未发布的 `0.1.0` 策略下，`CURRENT_SCHEMA_VERSION = 2` 与 `PROTOCOL_VERSION = 1` 原地规整演进，以确立原子 `Commit` 信封与一等必填线协议字段。发布后，schema 变更将优先使用加法可选字段；无法安全忽略的变更将升级记录 schema，并同步更新 `schema.json` 与契约测试。
- 会话列表对不可读会话返回诊断，而不是静默隐藏。
- 保留、归档、压缩与删除是宿主策略。删除会话必须说明子会话、blob、通知与审批如何处理；级联清理是显式行为，并在可能时保持可逆。
- 旧前缀的物理压缩只在新 snapshot 物化并发布新日志 epoch 之后进行，确保旧 cursor 不会读到被半重写的前缀。

---

## 5. 写入路径与提交点

### 5.1 输入准入

用户输入的提交点是准入，发生在模型看到输入之前：

```text
turn/start 或 session input
  -> server 认证主体并构建 SessionContext
  -> 校验 client_request_id 并原子记录其摘要
  -> 使用 Context 执行 transform_input（hook/中间件可能失败）
  -> input.claim（若被认领，则确认而不持久化模型绑定 turn）
  -> 提交 admission + user message + InvocationStarted
  -> 确认已受理
  -> 发布客户端事件
  -> 发起模型调用
```

重复发送同一个 `client_request_id` 会返回原受理结果，绝不创建第二个 turn。若 `input.claim` 认领了转换后的输入，runtime 直接确认请求，而不持久化模型绑定的用户消息或启动 invocation。transform hook 失败时记录输入拒绝，而不是一条已接受的用户消息。app-server 不再在规范提交之前发出持久消息事件并依赖 pending-message 内存补丁。

### 5.2 模型调用

- 流式 delta 是瞬态的，携带 invocation、step 与 item 关联。它们不是规范记录，也不推进持久序列。
- 完整的 assistant 消息在任何依赖它的工具执行或下一次模型调用之前提交。
- 模型重试留在同一 invocation 与 `model_call_id` 内，仅递增 `attempt`；`RetryMiddleware` 仍是唯一重试所有者。
- 硬崩溃时，未完成模型尝试成为 interrupted attempt。部分流文本不会被提升为完整消息。恢复后的运行不续接 provider 流；只有在宿主策略允许时才显式启动续做。
- provider 用量与模型尝试在同一逻辑单元提交，或以模型尝试为键做幂等，确保恢复不会重复计费。

### 5.3 操作与工具

工具调用是一个拥有两个持久阶段的逻辑操作：

1. **Intent**，在参数规范化、hook 改写、schema 校验、最终权限评估与审批绑定之后提交：

   ```text
   OperationIntent {
       operation_id, tool_call_id, source_ordinal,
       attempt, final_arguments_digest,
       policy_fingerprint, extension_generation,
       idempotency_key, replay_safety
   }
   ```

2. **Outcome**，在执行到达终态时提交，包括 completed、denied、cancelled、timed out 或 interrupted：

   ```text
   OperationOutcome {
       operation_id, tool_call_id, attempt,
       status, result, error_kind, effect_receipts
   }
   ```

并行工具的 intent 在任何兄弟开始前按 assistant 源顺序提交。两个阶段都通过 loop/batch 边界调用的显式 `OperationCommitPort` 执行（intent 在 preflight/审批绑定之后，outcome 在每个调用结算时）；middleware 绝不写入规范会话 JSONL。outcome 以 `operation_id` 与 `tool_call_id` 为键，这样某个兄弟或整个 batch 失败时，已完成的兄弟结果不会丢失。batch 投影按源顺序排列结果。

`Hook::after_tool_call` 只在工具体返回结果时运行。恢复合成的 outcome 不触发它。审批后的参数改写会重新运行 schema 校验与权限评估，审批摘要绑定最终参数。

工具 outcome 不代表外部副作用 exactly-once。可能已经开始执行的不可重放操作绝不会自动重跑；日志记录带有 `outcome_unknown: true` 的 interrupted outcome，模型会被告知副作用可能已经发生。声明可重放的工具必须向外部系统提供稳定幂等键；该键从会话、分支、逻辑操作与 attempt 生命周期派生，而不是来自新的进程标识。

### 5.4 挂起、状态与通知

- 审批、确认与用户输入交互在提示客户端之前提交挂起记录，绑定操作、最终参数摘要、策略指纹、扩展 generation 与 deadline。解析是一次 compare-and-set 提交；等待者在解析持久化之后才被唤醒，订阅者随后收到通知。
- 持久会话状态按[执行上下文架构](execution-context.md)在并行操作结束后以源顺序提交 `StateDelta` 记录（`base_revision` 统一对齐到单调 `CommitSeq`）。挂起尝试的 overlay 被丢弃；恢复后的 attempt 只提交一次其修改。
- 任务与子 Agent 通知在唤醒或 steer 会话之前提交有界通知记录。记录的身份就是唤醒幂等键，因此追加与唤醒之间崩溃既不会丢失唤醒，也不会重复 turn。
- 成为规则的审批授权由宿主 recorder 写在会话日志之外；会话记录授权引用与决定来源。规则持久化失败绝不会留下半生效的权限。

### 5.5 压缩与历史边界

- 压缩是追加记录，绝不是原地重写。`first_kept_entry_id` 为 inclusive。边界绝不拆分 tool call 与其结果，也不切入关联操作 batch 内部。
- microcompact 与仅请求侧规范化只改变请求投影，绝不进入规范日志。
- 同一分支上的新压缩覆盖旧压缩；背景摘要若相对分支 head 已陈旧，则被丢弃，而不是把模型上下文倒退。
- 分支切换与 fork 保留所有旧条目。旧分支仍可审计、可重放；引用它们的句柄仍受作用域与授权约束，不会静默变成全局可用。

---

## 6. 派生态与投影

### 6.1 三种投影

每个消费者获得显式命名的投影：

| 投影 | 输入 | 消费者 |
| :--- | :--- | :--- |
| 模型投影 | 活动分支、最新压缩、请求规范化、显式 `S3` 贡献者 | Provider 请求 |
| 客户端投影 | 活动分支、客户端可见条目、待处理交互、分支级摘要 | UI snapshot 与历史列表 |
| 审计投影 | 所有条目与提交，包括隐藏、已压缩与被覆盖记录 | 诊断、导出、恢复工具 |

`Snapshot.messages` 是客户端投影，不得被文档化或用作模型可见 transcript。用于 provider 配对的请求规范化保持纯函数，绝不修改日志。

### 6.2 Snapshot 与 cursor

snapshot 携带其所反映的身份：`commit_seq`、`writer_epoch`、`branch_id`、`head`、客户端 transcript、分支级扩展状态、待处理交互，以及有界活动 invocation 摘要。

- 重连 cursor 是权威提交位置加流位置，而不是可能漂移的独立编号事件计数器。
- 出现缺口、epoch 变化、分支切换或重新同步请求时，用新 snapshot 替换本地权威状态。composer 草稿、滚动位置、modal 关闭状态等本地 UI 状态归客户端所有，只在协议规定的地方合并。
- delta 事件关联 invocation 与 item 身份，不用于重建规范历史。
- 慢订阅者会收到显式 `resync_required` 或有界队列断开，而不是静默丢失持久通知。网络发送绝不在持有会话状态锁时执行。
- 列表与历史的查询分页 cursor 与流 cursor 分离，并绑定到其查询作用域。

### 6.3 可重建索引

列表、搜索、分页与用量汇总可以放在 SQLite 或其他宿主索引中。它们属于派生态：

- 先写规范日志，索引随后追赶。
- 索引写入失败绝不让规范提交静默失败；它以投影滞后或降级状态可见，并在下次打开时修复。
- 缺失或损坏的索引被丢弃并重建。它绝不是任何持久事实的唯一副本。
- 索引投影携带 `commit_seq`，让读取者知道它代表的日志位置。

---

## 7. 所有权、并发与多进程

一个会话在同一时间跨客户端、宿主与进程最多只有一个活执行所有者。

- **服务器所有权。** app-server 拥有服务器级会话注册表。多个连接订阅所有者、通过所有者发送命令，并接收 fan-out 事件。一个连接不拥有第二个 runtime。
- **单写者。** 宿主或进程在冷恢复前获取写者租约并递增 `writer_epoch`。另一个写者打开同一会话时，要么挂接到活所有者，要么只读打开，要么返回 `SessionAlreadyActive` 失败。它绝不执行陈旧恢复，也不使用旧 epoch 写入。
- **接管。** 显式接管会等待或隔离前一个所有者，递增 epoch 并开始恢复。稍后苏醒的慢旧写者在下一次提交时被拒绝。
- **客户端断线。** 默认情况下连接离开不会取消共享 turn；它只移除自己的订阅，所有者 runtime 继续运行。宿主可以为单客户端 stdio 模式配置最后连接断开时取消。只要所有者存活，待处理交互保持有效，并向恢复连接的客户端重放。
- **文件系统可靠性。** 跨进程锁依赖本地存储上的 OS 锁。文件系统不能提供可靠锁时，宿主声明只读或 fail closed，而不是假装多写者安全。
- **次级宿主。** 宿主可以通过 `SessionStore` 与 runtime 扩展缝提供自己的 store、租约提供者与所有权模型。内存或无会话模式在不获取写者、不写文件的情况下运行 turn；默认禁用持久化绝不等于禁用会话执行。

---

## 8. 恢复

### 8.1 显式模式

恢复不是单一操作。runtime 暴露独立的意图：

| 模式 | 行为 |
| :--- | :--- |
| **Read** | 从冷会话纯读取。不获取写者租约，不进入 runtime 注册表，不触发恢复副作用，不写文件。 |
| **Attach** | 挂接到已有活所有者，订阅其事件，并重放待处理请求。 |
| **Resume load** | 冷加载会话：获取写者、校验日志、重建投影、关闭孤儿操作（标记为 interrupted）、重检挂起、对账任务/子 Agent、发布 snapshot。它**绝不**自动执行副作用、工具重试或模型调用。 |
| **Continue work** | resume load 之后由宿主显式启动新 invocation。它将任何遗弃的 invocation 关闭为 `Interrupted`，启动通过 `parent_invocation_id` / `root_invocation_id` 关联的**新 `invocation_id`**，并走正常准入与策略检查。 |

协议映射使用规范的 `PROTOCOL_VERSION = 1` 操作（原地规整演进）：`session/read` 是纯读取；`session/resume` 执行 attach 或 resume load 并返回 snapshot；继续工作由独立显式请求或宿主策略决定。恢复绝不能意外产生模型费用或副作用。恢复加载发出扩展生命周期 `SessionStartReason::Resume`，只有真正的新会话才发 `Initial`。

### 8.2 冷恢复算法

```text
1. 获取或挂接所有权；校验 writer epoch。
2. 校验 schema、提交标记、payload hash、分支引用与尾部。
3. 从最新有效压缩与活动分支后缀重建投影。
4. 重建分支级状态、元数据、用量与待处理交互。
5. 按下述恢复矩阵关闭孤儿操作。
6. 重新检查挂起有效性、策略、generation 与授权。
7. 对账后台任务、子会话、通知与预算。
8. 发出扩展 SessionStartReason::Resume；完全跳过已禁用扩展。
9. 发布带提交身份的一致 snapshot。
10. 停止。宿主策略可显式启动续做或唤醒 turn。
```

### 8.3 恢复矩阵

| 崩溃或断连点 | 恢复后的状态 | 自动工作 | 绝不执行 |
| :--- | :--- | :--- | :--- |
| 输入准入提交之前 | 没有内容被接受 | 无 | 把输入当成已接受 |
| 准入之后、模型调用之前 | 用户消息与 invocation 开始 | 除非宿主续做，否则无 | 重复用户消息 |
| 模型流中途 | 仅完整条目；尝试标记 interrupted | 无；新模型调用需要显式续做 | 续接 provider 流或伪造完整消息 |
| assistant tool call 之后、intent 之前 | tool call 存在，操作未开始 | 关闭为未开始 | 运行工具 |
| intent 已提交、无 outcome、不可重放 | 带有 `outcome_unknown` 的操作 intent | 提交 interrupted outcome；恢复配对 | 自动重跑工具 |
| intent 已提交、无 outcome、宿主允许可重放 | 操作 intent、稳定幂等键 | **`Resume load` 期间无**（保持关闭/待续做）。可选幂等重试**仅**在宿主显式触发的 `Continue work` 内执行，使用新的 `attempt`、重新校验当前策略与摘要，并受重启上限约束 | 在 `Resume load` 期间重试、无稳定键重试、无策略/摘要校验重试或超出宿主策略 |
| outcome 已提交、客户端未收到 | 终态 outcome | 重新投影 outcome 并通知客户端 | 再次执行工具 |
| 待处理审批或输入 | 持久挂起 | 向恢复连接的客户端重放；重检策略与摘要 | 把迟到授权应用到未校验调用 |
| 部分状态增量 batch | 无未提交 overlay | 从已提交 revision 开始 | 提交部分 overlay |
| 压缩崩溃 | 旧压缩或完整日志仍在 | 重新计算或重试摘要 | 截断已提交条目 |
| 分支切换或 fork 崩溃 | 旧分支与新 head 都在 | 重新解析活动分支 | 删除旧分支历史 |
| 后台任务运行中 | 持久任务记录 | 后端有能力时按后端重挂；否则标 interrupted | 假设进程句柄仍活着 |
| 子 Agent 活动 | 子会话与血缘记录 | 恢复身份；按需加载子会话 | 再派生一个子会话或永远停在 `running` |
| 第二写者或客户端 | 活所有者保持权威 | 挂接、只读或返回冲突 | 对活所有者执行陈旧恢复 |

### 8.4 可重放性与续做

每个操作声明或由宿主策略分配重放分类。`idempotent_hint` 之类提示只是建议，不是重跑许可。冷 `Resume load` 绝不自动执行工具或副作用。可选的 replay-safe 幂等重试**仅**在宿主显式触发的 `Continue work` invocation 内运行，要求显式能力或宿主白名单及稳定幂等键，并在以同一逻辑 `operation_id` 启动新 `attempt` 前重新执行当前策略与 `argument_digest` 校验。

两条恢复路径保持严格区分：

- **挂起恢复（Suspension resume）**（解析 `ConfirmationRequired`、`CredentialRequired` 或 `UserInput`，无论进程内还是崩溃后）以新的 `attempt` 重新实例化**同一个逻辑 `invocation_id`** 与 `operation_id`。
- **崩溃续做（`Continue work`）**在启动通过 `parent_invocation_id` 与 `root_invocation_id` 关联的**新 `invocation_id`** 之前，先将遗弃的 invocation 关闭为 `Interrupted`。它确认环境与权限没有比被中断点更宽，并注入通用恢复提示：对话被中断，模型应先检查当前状态，再决定是否重复可能已经完成的动作。它不重放 agent loop，不恢复 invocation scratch 状态，也不静默重发原用户 prompt。不希望自动续做的宿主在 resume load 后保持空闲。

---

## 9. 跨恢复的委派、任务与审批

- **审批。** 待处理交互是持久挂起，但活等待者不是。解析是针对权威会话、invocation 与操作的 compare-and-set。挂起仅在不存在活所有者时才算陈旧，而不是在新客户端加载会话时。恢复时重检策略、参数摘要与扩展 generation；被撤销的授权或收紧的策略会拒绝或重新询问。规则授权通过宿主 recorder 持久化，其能力声明必须反映事实。
- **后台任务。** 任务记录与终态通知遵循[后台任务架构](background-tasks.md)。进程句柄永不持久化。重挂是以后端能力为前提、以稳定外部身份为键的操作；否则运行中任务变为 `Interrupted`，并使用记录身份幂等地投递通知。
- **子 Agent。** 子会话、`ParentChildRecord` 与通知遵循[子 Agent 架构](subagent.md)。恢复还原血缘与身份，对账前一个进程遗留为 `running` 的子会话，并在父级以相同稳定请求身份重试时避免重复派生。共享 rollout 预算从已提交用量重建，绝不用重启即清零的内存计数器。
- **扩展 job。** 持久 job 记录使用稳定 `branch_id` 做幂等，而不是最近一条条目。started 或 terminal 记录写入失败不能被吞掉或提前标成已写；恢复在每次 resume 与分支切换中一致运行；禁用扩展时不分配宿主服务、不扫描记录。
- **上下文句柄。** Artifact 与会话条目句柄在使用时检查作用域与授权。知道句柄不等于拥有能力；跨会话访问需要显式宿主策略。大型媒体与输出在日志中保持 artifact 引用，而不是内联 blob。

---

## 10. 协议与客户端状态

- 在未发布的 `0.1.0` 策略下，`PROTOCOL_VERSION` 保持 `1` 并原地规整演进，使权威关联、提交、revision 与交互身份字段（`execution`、`frame`、`commit_seq`、`writer_epoch`、`expected_revision`、`session_id`、`invocation_id`、`operation_id`、`attempt`、`argument_digest`、`reason`、`suggestions`、`scope_options`、`remaining_timeout_ms`）成为一等必填字段——绝不隐藏在可选加法字段中。能力协商可选行为。
- `Snapshot` 携带提交身份（`commit_seq`、`writer_epoch`、`branch_id`、`head`）与分支级状态。`SessionEventParams` 携带必填的 `execution` 与 `frame` 关联。客户端以权威 snapshot 为基础，只重放严格位于其 cursor 之后的事件。
- 写请求接受 `client_request_id` 以支持幂等重试。对 head、分支、元数据或设置的修改携带 `expected_revision: CommitSeq`（与 `StateDelta.base_revision` 统一）；冲突返回带当前 `CommitSeq` revision 与身份的结构化错误数据，绝不 last-write-wins。
- `interaction/resolve` 以权威会话、invocation 与操作为目标，而不是扫描其他 runtime。第二次解析返回结构化 already-resolved 结果。所有已订阅客户端收到解析通知，落败客户端重新同步。
- 出现缺口、epoch 不匹配、未知 cursor 或 `resync_required` 时，客户端用新 snapshot 替换服务器权威状态。它不盲目重试丢失的写请求。在协议规定服务器拥有某字段之前，客户端保留本地草稿与视图状态。
- 客户端拥有的状态（composer 草稿、滚动、modal 关闭跟踪）与服务器权威 transcript、待处理交互分离。服务器投影绝不吸收瞬态客户端 UI 状态。

---

## 11. 失败语义与安全不变量

1. **规范日志不含机密。** 原始凭据、令牌、authorization header 与 client secret 绝不进入会话记录、检查点、传播元数据、trace 或模型消息。凭据租约与不透明引用存放在状态之外。
2. **身份由宿主签发。** 模型输出、扩展载荷与客户端元数据不能声明会话、分支、invocation、主体或权限身份。
3. **先持久，后可见。** 会告知客户端的提交、会被模型下步读取的提交、工具副作用所依赖的提交，都必须先在事件、确认或执行发布之前持久化。
4. **损坏与歧义时 fail closed。** 提交背后的 payload 缺失、引用悬空、未知核心 schema、陈旧 writer epoch、未知租约、无效挂起摘要都是错误。runtime 不猜测，也不带着分叉的内存副本继续。
5. **历史不可变。** 纠正、压缩、分支切换与回退都追加记录。只有显式宿主保留策略或垃圾回收才会在发布新 epoch 或 snapshot 后移除旧数据。
6. **记录有界。** 大型输出与媒体是内容寻址 artifact，带受限预览与显式 truncation marker。载荷、状态值、baggage 与通知文本有宿主配置的上限。会话与状态文件使用受限权限；目录与文件遵循宿主安全策略。
7. **恢复不自动产生副作用。** 恢复只加载状态；只有显式宿主策略才启动续做、唤醒、队列投递或后台重挂。
8. **恢复必须可见。** 被中断操作产生带原因的结构化 outcome，用户与模型都能检查，而不是消失或被静默重试。
9. **次级宿主可组合。** 每种 store、租约提供者、恢复策略、保留规则与审批 recorder 都能在不依赖 `loom-coding-agent` 的情况下替换或禁用。

结构化错误映射保留 `LoomError` 约定：`SessionAlreadyActive` 与 `SessionConflict` 使用 `ErrorKind::Conflict` 与具体 `details.code`（`session_active`、`writer_fenced`、`stale_revision`）；损坏或不支持的会话使用结构化存储错误而不是泛化 I/O 失败；timeout 与 cancellation 保持不同 kind。

---

## 12. 实施顺序

新的核心执行与持久化代码应放入独立模块，而不是继续扩大接近 1,000 行 ratchet 的文件。

1. **Store 提交原语。** 在 `loom-session` 与测试中添加原子 `Commit` 信封（`CURRENT_SCHEMA_VERSION = 2` 原地规整演进，附带用于预信封本地裸 JSONL 日志的最小离线读取/转换器）、分支身份、写者租约与 epoch fencing、持久级别、schema 元数据，以及共享 store 一致性测试套件。
2. **Runtime 提交边界。** 让输入准入（在 `input.claim` 之后）、模型完成、`OperationCommitPort`（在 loop 边界按源顺序批量提交 intent、逐调用提交 outcome，绝不从 middleware 写入）、挂起解析、`StateDelta`（`base_revision: CommitSeq`）、通知与压缩都经过带显式持久级别和失败阻断的提交。保持 `loom-core` 无 I/O。
3. **所有权与投影。** 将会话所有权移到服务器级注册表，拆分 read/attach/resume/continue，统一 snapshot 与 cursor 身份，移除 pending-input 补丁与派生序列漂移，并使投影可重建。
4. **恢复策略与委派。** 实现恢复矩阵、可重放策略（仅限显式 `Continue work` 内）、挂起恢复与续做血缘分离、审批重检、任务/子 Agent 对账，以及扩展 job/分支修复。
5. **协议与客户端。** 原地规整演进 `PROTOCOL_VERSION = 1`，加入一等必填的 snapshot/cursor/幂等/冲突/交互字段，重新生成 `docs/protocol/schema.json`，加入能力门控、待处理重放与重新同步，并分离客户端权威状态与本地状态。
6. **派生索引与保留。** 增加可选可重建索引、有界分页、归档/压缩，以及带显式宿主策略的 blob 与会话清理。

每一步都先写针对其消除的具体崩溃或并发窗口的失败回归测试。

---

## 13. 验证策略

测试保持确定性、离线，使用 `ScriptedProvider`、内存 store、故障注入 store 装饰器与临时目录。

### Store 与协议测试

- 内存、文件与任何外部 store 通过同一套一致性测试：提交原子可见、崩溃尾部截断、中部损坏拒绝、hash 不匹配拒绝、schema 迁移原子性、分支 head 一致性与单调 `CommitSeq`。
- 对提交尾部每个字节偏移截断（包括多字节 UTF-8 中间），恢复后不丢失已提交内容，也不会把下一条记录粘连到半行上。
- 两个进程或两个 store 实例竞争写者所有权：一个获胜，另一个挂接、只读或收到 `SessionAlreadyActive`；接管后旧 epoch 被 fencing。
- 索引或投影写入失败绝不丢失已提交记录，并在重新打开时修复。

### 恢复与执行测试

- 在每个提交点前后注入故障，证明：已接受输入不丢失；已完成工具 outcome 不丢失；不可重放操作绝不重跑；可重放操作拿到相同稳定幂等键并遵守重启上限；合成恢复 outcome 跳过 `Hook::after_tool_call`。
- outcome 提交后、客户端收到前崩溃时，重连 snapshot 包含该 outcome，且工具体只执行一次。
- 模型流崩溃绝不把部分文本提升为完整消息，也不导致重复计费。
- 待处理审批与凭据挂起只向活所有者重放，恢复时重检策略与摘要，取消后的迟到授权不能使其通过。
- 任务与子 Agent 恢复把被遗弃工作标记 interrupted，只在后端有能力时重挂，并使用通知身份幂等调度唤醒。

### 分支、状态与压缩测试

- 分支切换与 fork 保留旧条目，通过 `CommitSeq` 保持扩展状态 revision 单调，并向在线客户端交付分支级状态。
- 会话状态跨进程重建与压缩存活；invocation 状态消失；恢复的挂起 attempt 只提交一次 overlay，而已完成兄弟保留其结果。
- 压缩边界绝不拆分 tool call/result 对；陈旧背景摘要被丢弃而不是让上下文倒退；旧分支仍可读取。

### 次级宿主测试

- 不使用 `loom-coding-agent` 的宿主注入自己的 `SessionStore`、写者租约、恢复策略、时钟与审批 recorder，并通过所有权与恢复测试。
- 禁用扩展或持久状态时不扫描存储、不恢复扩展 job，turn 仍可执行；无会话模式绝不创建文件或写者。

---

## 14. 有意的设计取舍

1. **带提交标记的只追加日志优于裸 JSONL。** 裸追加易查看，但无法把 head 与记录原子提交，也无法区分已提交与未提交尾部；提交标记增加格式复杂度，换来确定性。
2. **JSONL 规范日志优于 SQLite 规范存储。** JSONL 保持可检查、可移植，代价是索引、分页与崩溃安全提交需要显式设计。SQLite 仍是可选派生索引而不是权威。
3. **带 fencing 的单写者优于乐观多写者。** 单一所有者简化恢复、回调与分支 head；多进程并发用简单性换取竞争与陈旧所有者恢复，而 agent 很少需要它。
4. **intent/outcome 记录优于批末工具消息。** 每个工具多两次提交有 I/O 成本，但能区分未开始、已开始结果未知与已完成，避免崩溃后重复副作用。
5. **默认不自动续做。** 用户打开会话不产生 token 费用、不触发副作用，直到选择继续；代码辅助续做仍是显式宿主策略。
6. **显式续做 turn 优于代码重放。** 用新扩展 generation、新模型与非确定性采样重放旧 agent loop 并不健全；重建上下文并以恢复提示启动新 invocation 可审计。
7. **外部副作用按 at-least-once 处理，不承诺 exactly-once。** 本地日志无法保证外部写入只发生一次；契约记录不确定性，并要求工具在外部系统支持时提供稳定幂等键。
8. **分离投影与显式 snapshot 优于共享可变视图。** 投影逻辑重复是成本，但避免 UI 展示、模型上下文与审计视图悄悄互相改变。

恢复因此成为一个有界、可测试的操作：校验日志、重建确定性投影、关闭或重检歧义工作，并且只在宿主明确要求时启动新工作。

## 参考资料

- [执行上下文架构](execution-context.md)
- [审批与权限架构](approval.md)
- [后台任务架构](background-tasks.md)
- [子 Agent 架构](subagent.md)
- [上下文工程架构](context-engineering.md)
- [扩展系统架构](extension-system.md)
- [OpenAI Codex app-server protocol](https://github.com/openai/codex/blob/11be221f5a8623e7a9e32b446a26106eec7ccca4/codex-rs/app-server/README.md)
- [OpenAI Codex ThreadStore](https://github.com/openai/codex/blob/11be221f5a8623e7a9e32b446a26106eec7ccca4/codex-rs/thread-store/README.md)
- [pi-durable specification](https://github.com/earendil-works/pi/blob/ce15659d41909fb4e43b6df9f5a069815f881fe3/packages/durable/docs/spec.md)
- [Temporal Activity Definition: idempotency and at-least-once](https://docs.temporal.io/activity-definition)
- [LangGraph Persistence](https://docs.langchain.com/oss/python/langgraph/persistence)
