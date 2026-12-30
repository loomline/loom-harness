# `loom-harness` 后台任务架构

[English](../background-tasks.md) | 中文

> 配套设计记录：[2026-12-23-background-tasks.md](../../.agents/notes/implemented/architecture/2026-12-23-background-tasks.md)
>
> 状态：拟议架构。本文定义目标契约，不代表这些 API 已经落地。横切契约、冲突裁决与交付阶段由[系统优化计划](system-optimization-plan.md)统筹。任务身份、血缘、控制、状态与服务遵循[执行上下文架构](execution-context.md)；持久提交与恢复遵循[会话持久化与恢复架构](session-persistence.md)；权限重审遵循[审批与权限架构](approval.md)；生命周期钩子点遵循[Hooks 架构](hooks.md)与[中间件架构](middleware.md)；通知投影遵循[上下文工程架构](context-engineering.md)与[子代理架构](subagent.md)；工具暴露遵循[工具、技能与 MCP 架构](tools-skills-mcp.md)。

Agent 经常需要生命周期超过单次工具调用的工作：构建、测试套件、开发服务器、文件监听、长耗时下载或交互式会话。同步工具会阻塞当前 turn 与模型上下文；超时杀进程会丢弃有用成果；在一次性调用背后偷偷启动的进程，后续既无法观察、也无法输入或停止。后台任务（background task）就是让 harness 显式启动这类工作、将其作为一等记录追踪、将有界结果投递回会话，并按清晰的所有权策略完成清理的能力。

`loom-harness` 让这一能力保持领域无关。任务是长运行工作的通用单元：子进程、shell 会话、远程命令或宿主作业。进程与 shell 机制留在可替换后端中；任务契约拥有身份、生命周期、输出、完成投递、授权、持久化与清理。任何次级宿主都能在不依赖 `loom-coding-agent` 的情况下启用、替换或禁用它。

核心规则是：

> 启动任务是一次显式的分离调用（detached invocation）；它绝不是射后不管的工具调用，也绝不会在启动后获得隐式持续授权。

---

## 1. 为什么后台任务需要显式契约

看一条具体 trace：

```text
用户要求 Agent 运行测试套件，同时保持开发服务器运行
  -> bash 工具启动测试套件
  -> 测试套件需要 4 分钟，超过工具超时
  -> 工具超时并杀死整个进程组
  -> 模型同时启动的开发服务器进程在 turn 结束时也被杀死
  -> 模型在前台重试测试套件，再次阻塞当前 turn
  -> 用户询问结果时，既无运行中进程，也无任何输出留存
```

每一处失败都源自缺失的边界：

- **生命周期：** `ToolContext.cancel` 是 run 令牌的子令牌，工具更新仅在调用活跃期间存在。任何活得比调用更久的工作都必须拥有独立的取消令牌与注册表条目，否则要么随 turn 死掉，要么在无追踪状态下泄漏。
- **投递：** 调用已经结束，完成的后台命令没有可返回的目标。完成事件必须在唤醒或 steer 会话之前先持久化通知条目，否则会话空闲时已完成的工作就会搁浅。
- **输出：** 无界的进程输出会淹没上下文与内存。模型需要增量有界读取；UI 需要状态；完整日志需要产物句柄。
- **授权：** 批准一次启动，并不等于批准之后写入运行中 shell 的每一个字节。后续控制操作是新的特权动作，拥有自己的执行身份与策略评估。
- **所有权：** 分离工作引出了 turn 作用域模型无法回答的问题：在打断、切换分支、分叉、重载、禁用、删除会话或进程重启时分别发生什么？每种情况都需要明确答案。

后台子代理已经为子会话解决了投递那一半问题：先持久化通知条目，再向父会话 steer、入队或唤醒，并带有 RAII 收尾与数量上限。本文将该模式泛化为通用任务，并补齐子代理不需要的部分：进程后端、增量输出、交互式 stdin、逐操作权限重审，以及面向宿主的状态与控制面。

### 与现有扩展缝的关系

该方案扩展现有契约，而不是替换它们：

- `crates/loom-core/src/tool.rs` 中的 `ToolContext` 携带调用身份、取消令牌与实时更新；`ToolResult` 提供 `structured_output` 承载机器可读句柄。
- `crates/loom-tools/src/shell.rs` 中的 `ShellBackend` 已可替换；`LocalShellBackend` 负责进程组与 drop 时终止。
- `loom-runtime` 与 `loom-app-server` 中的 `BackgroundInputHook`、`RuntimeSession::run_wake_turn` 与 app-server 的 `handle_wake_signal` 已支持投递唤醒输入。
- `loom-session` 中的 `EntryKind::SubagentNotification` 及其投影是持久、模型可见通知的先例。
- `ScopedJobService` 与 `RuntimeJobExecutor` 为扩展作业提供了持久记录、幂等性与恢复模式。
- `UiDescriptor`、`SessionInfo.metadata`、`CommandFacet` 与宿主渲染器注册表提供通用展示接缝。

---

## 2. 术语与边界

| 术语 | 含义 |
| :--- | :--- |
| **Task（任务）** | 由工具或宿主派生的通用长运行工作单元，由 `TaskId` 标识，在所属会话的任务注册表中追踪。 |
| **Task backend（任务后端）** | 注入的执行器，实际负责派生、写入、终止与流式读取工作（本地 shell/PTY、远程命令、宿主作业、测试替身）。 |
| **Task record（任务记录）** | 会话作用域的任务状态：身份、血缘、状态、时钟、输出、授权描述符与通知状态。 |
| **Task notification（任务通知）** | 任务终态的持久、有界、模型可见摘要，追加到会话日志并投影为合成用户消息。 |
| **Background subagent（后台子代理）** | 拥有独立转录与工具的子 Agent 会话；仍归[子代理架构](subagent.md)所有，不是任务。 |
| **Extension job（扩展作业）** | 由 `loom-ext-host` 拥有的扩展作用域模型补全作业；保持不变且彼此独立。 |
| **Turn/invocation** | [执行上下文架构](execution-context.md)定义的一次输入到最终响应周期；任务是链接到派生它的 invocation 的分离 invocation。 |

任务不是 shell，不是会话，也不是 Agent。shell 命令是最常见的后端，因此示例使用命令，但契约字段保持通用。

---

## 3. 分层与归属

该能力由一个可选能力 crate 加少量通用宿主接缝构成。`loom-core` 不做修改。

| Crate | 职责 |
| :--- | :--- |
| `loom-core` | 不变。循环返回结构化工具结果，让控制工具走常规 preflight 与中间件，并通过宿主唤醒 turn 延续会话。 |
| `loom-tasks`（新增，可选） | 路线图唯一新增的可选 crate。任务契约、注册表、生命周期与时钟、输出缓冲、完成 sink、清理、上限与修剪、可选持久记录存储、可注入 `TaskBackend`/`TaskSpawner`、可选 `task.*` 通知钩子点。 |
| `loom-tools` | 可分离的 shell/PTY 后端机制，以及建立在任务服务之上的通用任务控制工具实现。shell 注解留在 shell 工具上，以便策略层发现。 |
| `loom-session` | 一等 `TaskNotification` 与任务记录领域，通过原子 `Commit` 信封提交（就地修订 `CURRENT_SCHEMA_VERSION = 2`），并在 `S2` 投影为合成用户消息。 |
| `loom-runtime` | 为 `BackgroundInputHook` 注册唤醒通知器、在空闲与摘要报告中纳入后台工作、通过 `RuntimeHooks` 与 `SessionOptions` 注入任务服务。 |
| `loom-app-server` | 独立于扩展启用状态的唤醒监听器；空闲状态传播；宿主命令与描述符透传。 |
| `loom-protocol` | 无必需改动。后续可按增量方式添加可选的通用任务 facet，`PROTOCOL_VERSION` 保持不变。 |
| `loom-ui-contract` | 复用 `UiSlot`、`UiDescriptor` 与 `progress`；不新增任务专用描述符类型。 |
| `loom-tui` | 不变。状态使用描述符；通知与任务工具使用宿主渲染器；控制使用宿主命令。 |
| `loom-coding-agent` | shell 后台工具接线、默认值、审批注解、宿主 `BackgroundInputHook`、唤醒器接线、状态描述符、`tasks` 命令、转录与工具渲染器。 |
| `loom-embed` / `loom-secondary-host` | 嵌入层任务唤醒 turn 收敛；注入后端与禁用开关的次级宿主测试。 |

为什么选 `loom-tasks` 而不是更低层或更高层：

- **不是 `loom-core`：** 注册表需要 spawner、定时器、输出存储与唤醒投递；core 是零 I/O 的，不能依赖 Tokio。循环已经暴露了所有必需原语。
- **不是 `loom-ext-host`：** 扩展作业按扩展能力与代次路由，且仅执行模型补全。让它们模型可见会给扩展开一条隐式进入对话的通道。
- **不是 `loom-subagent`：** 子代理注册表围绕子会话、manifest 与返回信封建模。通用任务没有转录。
- **不是 `loom-coding-agent`：** 完成投递、持久通知、权限重审与唤醒接缝是通用契约，否则每个次级宿主都必须重复实现。

---

## 4. 任务身份、记录与状态机

### 4.1 核心类型

`loom-tasks` 中的目标契约类型：

```rust
pub struct TaskId(pub String);

pub enum TaskState {
    Queued,
    Running,
    Exited(TaskExit),
    Failed(TaskError),
    Cancelled(TaskCancelReason),
    TimedOut,
    Interrupted, // recovered after process restart
}

pub struct TaskRecord {
    pub id: TaskId,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub execution: ExecutionRef,        // lineage from Execution Context
    pub origin_call_id: Option<CallId>, // spawning tool call, when any
    pub kind: TaskKind,                 // host-supplied label
    pub label: String,                  // bounded display label
    pub metadata: BTreeMap<String, Value>, // host extension data
    pub state: TaskState,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub clocks: TaskClocks,
    pub output: TaskOutputState,
    pub authority: LaunchAuthorityDescriptor,
    pub notified: bool,
}
```

`TaskKind` 与 `label` 由宿主或工具提供。`loom-tasks` 绝不解释命令字符串、工作目录或 shell 名称；这些都属于不透明元数据。`TaskRecord` 不包含活进程句柄、取消令牌、密钥或完整权限快照；这些只存在于活动注册表条目中，并在收尾（finalization）时丢弃。

`TaskRegistry` 按 `(session_id, task_id)` 寻址。活动注册表为进程作用域、内存态；持久状态是可选且宿主注入的（第 10 节）。`TaskSpawner` 独立于调用方执行 `BoxFuture`，与子代理 spawner 一致；`TaskBackend` 提供进程级操作：

```rust
pub trait TaskBackend: Send + Sync {
    fn spawn(&self, spec: TaskSpec, cancel: CancellationToken) -> BoxFuture<'static, Result<Box<dyn RunningTask>>>;
    fn list(&self) -> Vec<RunningTaskInfo>;
}

pub trait RunningTask: Send + Sync {
    fn read(&self, cursor: OutputCursor, wait: Option<Duration>) -> TaskRead;
    fn write(&self, input: TaskInput) -> Result<()>;
    fn interrupt(&self) -> Result<()>;
    fn terminate(&self) -> Result<()>;
    fn output_handle(&self) -> Option<OutputHandle>;
}
```

后端负责 PTY 与管道的选择、stdin 语义（非 TTY 会话只接受中断字节；TTY 会话接受原始输入）、进程组或 Job Object 销毁、平台差异以及退出后排空（drain）上限。不支持某项操作的后端返回结构化的 unsupported 错误，不做模拟。

### 4.2 身份与血缘

派生的任务携带派生 invocation 的 `ExecutionRef`，以及按[执行上下文架构](execution-context.md)在 `ExecutionTrigger::BackgroundWake` 或宿主提供的触发标签下关联的 invocation。`parent_invocation_id` 指向派生它的 invocation；`root_invocation_id` 保持为会话根。血缘是用于关联、追踪与清理的元数据，绝不是授权。子代理内部启动的任务携带子会话的 `session_id`，而非根会话，因此取消子代理会取消它的任务。

### 4.3 状态机

```text
spawn
  |
  v
Queued ---> Running ---> Exited | Failed | Cancelled | TimedOut
              ^   |                 |
              |   +--- write/poll --+   (still Running)
              |                     |
              +---------------------+
                        |
        终态记录保留至被读取回收或达到 retention TTL
                        |
                        +--> 通知持久化一次 --> 投递一次
                        |
                        +--> 移除；后续操作返回 unknown-task
```

- 收尾（finalization）在每条路径上**恰好运行一次**。若 runner 在执行中途被 drop，RAII guard 会执行收尾；后端或回调内的 panic 转为带结构化错误的 `Failed`，绝不传播进会话。
- 终态记录可被 `task_output` 读取一次（或在宿主配置了保留策略时保留其产物直至保留期届满）。移除后，后续操作返回 `unknown task`。
- 转换到终态时，先持久化通知条目，再进行任何唤醒或 steer。若进程在记录状态与投递之间崩溃，`notified` 标记加上条目身份可保证恢复后的投递恰好一次。
- 只有终态与 `Interrupted` 记录是持久化候选。`Queued` 与 `Running` 是活动状态。

---

## 5. 时间、取消与清理

### 5.1 五种时钟

契约保留五种彼此独立的时钟；将它们混为一谈会产生纯轮询设计中常见的活性与 Token 成本故障。

| 时钟 | 回答的问题 | 默认来源 |
| :--- | :--- | :--- |
| **Spawn yield window（启动等待窗口）** | 派生工具调用在返回句柄前最多等待多久？ | 工具调用参数，受宿主策略钳制 |
| **Wait window（等待窗口）** | 单次 `task_output` 最多等待多久的新输出或终态？ | 工具调用参数，受宿主策略钳制 |
| **Idle timeout（空闲超时）** | 多久没有输出即判定任务停滞？ | 可选宿主策略 |
| **Wall-clock lifetime（总时长上限）** | 任务允许的最大总存活时间。 | 可选；交互式宿主可不设上限，无人值守宿主设上限 |
| **Retention TTL（保留时长）** | 终态记录及其输出可继续读取多久？ | 宿主策略 |

`loom-tasks` 定义这些时钟并用注入时钟强制执行；默认值由宿主选择。编码 Agent 拥有自己的默认值（第 13 节）。派生 invocation 传播过来的 deadline 不会自动限制分离任务：分离（detach）正是活过该 invocation 的显式决定。宿主仍可根据值守模式传入总时长上限。

### 5.2 取消

- 任务持有独立的 `CancellationToken::new()`，绝不从 `ToolContext.cancel` 或 run 令牌派生。
- 父 turn 取消、turn 结束与 turn 打断**不会**取消任务（与后台子代理策略一致）。
- 取消一次**等待**（`task_output` 被取消或其等待窗口届满）只结束该次等待；任务继续运行。
- `task_stop` 发送终止信号；后端终止整个进程组（Unix）或 Job Object 树（Windows），并等待宿主配置的销毁时限。
- 作用域取消只级联到任务自身的后代。会话关闭时按有界 await 排空唤醒任务，然后取消并终止所有任务及其进程组。
- 除非显式宿主生命周期策略另有规定，切换分支或分叉会取消在离开分支上创建的活动任务，与扩展作业行为一致。
- 禁用任务服务时不注册工具、不启动任务、不执行恢复扫描；禁用优先于注入或预加载的服务。

### 5.3 清理与上限

- 上限由宿主配置：每会话最大活动任务数与最大保留终态记录数，带近期保护；修剪优先淘汰终态记录，绝不驱逐正持有交互锁的任务。修剪会终止被驱逐的活动任务并写入其终态。
- 每个任务的输出缓冲有界；后端的退出后排空等待有界，避免持有管道不放的分离后代卡死轮询或关闭。
- 删除会话与关闭宿主会终止所有任务，并按产物存储的保留规则释放产物。

---

## 6. 面向模型的工具

任务契约保持通用；面向模型的工具由宿主注册，并像其他工具一样可发现：`ToolCatalog` 条目、由宿主盖章的 `ToolOrigin`、loadout 暴露方式（直接或延迟的 `tasks` 分组），以及由 `loom-policy` 评估的注解。

### 6.1 启动（Spawn）

参考 shell 工具保留同步行为并增加后台模式，或者宿主注册一个兄弟 spawn 工具；无论哪种方式，进入后台时都使用注入的 `TaskBackend`。

- 启动参数包括任务载荷（对 shell 而言是现有 `command`、可选 `workdir`、可选秒级 `timeout` 以及后台标志）、可选启动等待窗口、可选输出 Token 上限，以及 PTY 分配等后端选项。spawn 工具保留 `shell_command_arg` 与 `workdir_arg` 注解，使 `loom-policy` 规则与危险命令启发式无需知道工具名即可生效。
- 调用在启动等待窗口内等待并抽取初始输出。若任务在窗口内结束，则返回终态结果与退出元数据，不返回 task id。若仍在运行，则返回 `task_id` 与目前已观察到的输出；结构化输出携带句柄与状态，文本携带受限摘要。
- 启动是修改型工具，声明 `ExecutionMode::Sequential`。每次启动都会拉起新进程；它不是持久化 shell 解释器。保留状态需要显式使用交互式会话（或后端定义的会话），而非共享 shell 状态。
- 仅当宿主启用该能力时，任务工具才会进入工具 loadout。通用任务控制工具位于 `loom-tools`，建立在任务服务之上，不包含任何 shell 概念。

### 6.2 控制与观察

| 工具 | 用途 | 模式 |
| :--- | :--- | :--- |
| `task_output(task_id, cursor?, wait_ms?)` | 读取自 cursor 起的新输出，可选在等待窗口内等待，终态时返回状态与退出信息。 | 只读；可并行运行 |
| `task_input(task_id, text, eof?)` | 向交互式任务写入 stdin。非 TTY 任务只接受中断控制。 | Sequential |
| `task_stop(task_id)` | 终止任务及其进程组。 | Sequential |
| `task_list()` | 列出活动与保留的任务及其标签、状态与存活时长。 | 只读 |

- 输出读取采用增量 cursor 模式；模型不会重复收到已经消费的字节，除非显式从头读取（仍受上限约束）。
- 已完成任务的最后一次 `task_output` 返回终态、退出码或失败原因、耗时及剩余输出，然后移除记录。移除后的操作返回 `unknown task`，id 永不复用。
- 控制工具的结果与错误都是结构化的：unknown task、not interactive、unsupported by backend、already terminal、denied by policy、permission expired 等。
- 任务控制工具遵循正常的 loadout 收窄：子代理只能继承父派生 loadout 授予它的部分。

---

## 7. 输出模型与上下文集成

任务为三类消费者产出输出：模型（有界的增量工具结果与终态通知）、UI（实时状态与可选增量 delta），以及恢复（完整日志产物）。

### 7.1 缓冲与产物

- 每个任务拥有用于未读输出的有界头尾缓冲，以及用于完成转录的保留缓冲，大小由宿主配置（参考默认值 1 MiB）。被丢弃的中间字节会计数并报告；读取超出上限时返回带省略计数的截断标记，而不是静默丢失边界。
- 后端或宿主可将完整输出日志写入产物存储；其句柄附着在通知上，并通过[执行上下文架构](execution-context.md)的产物门面以 `ContextHandle::Artifact` 暴露。大输出绝不直接复制进转录。
- 实时输出 delta 仅面向 UI 消费者，会话停止监听时即停止；模型接收工具结果，不接收推送 delta。
- 输出读取结果与其他工具输出一样标记为可压缩（`ResultCompactability`），因此输出预算中间件可以压缩它们。

### 7.2 通知投影

终态投递遵循[上下文工程架构](context-engineering.md)：

- 持久化的 `TaskNotification` 条目严格位于 **`S2`**，以只追加的合成用户消息形式受统一返回预算约束（前台、后台、协调者与失败路径统一 6,000 字符，超限尾部截断并溢出到 `BlobStore`），携带不可信来源标记，且不参与 microcompact 批次淘汰——与后台 `SubagentNotification` 条目完全一致。
- 只有临时的活动运行中任务状态摘要（以及其他逐调用外部条目）计入 600-token 的 **`S3`** 外部子预算。
- 通知条目不进入系统提示，也不属于 `ExecutionEnvelope` 传播范围。

---

## 8. 完成投递与唤醒

完成投递沿用与后台子代理相同的持久投递路径，并泛化为通用任务：

1. 任务进入终态时构建有界的 `TaskNotification`（task id、kind、label、终态、退出摘要、耗时、输出句柄、origin call id 以及适用时的用量/成本元数据）。
2. 宿主的 `TaskCompletionSink` 将 `EntryKind::TaskNotification` 追加到所属会话日志。持久化**先于**任何投递尝试。
3. 若任务所属会话未被活动宿主持有，投递止于 `Persisted`。
4. 若会话活跃：活跃 turn 按宿主策略将通知作为入队或 steer 输入接收（默认入队，与子代理投递一致）；空闲会话接收基于条目的唤醒输入，以触发标签 `background` 在持久投影上运行唤醒 turn。
5. 唤醒输入在与子代理通知相同的有界唤醒语义下预留槽位：连续唤醒上限、预留槽位计费，以及过载时仅入队。

通知只投递一次。条目追加时设置 `notified`；恢复时若发现终态记录尚无通知条目，则补投一次。这修复了纯轮询模型中“会话空闲时结束的任务永远不会被看见”的故障。

模型仍可随时轮询、等待、写入 stdin 与停止。推送负责活性；轮询负责交互与大输出/流式输出。

---

## 9. 审批与授权

后台执行将授权拆分为两个时刻，两者都受[审批与权限架构](approval.md)约束。

### 9.1 启动

启动是一次普通工具调用。它按助手源顺序通过串行 preflight：参数强制转换与校验、`before_tool_call` 改写与重校验、fail-closed 权限闸门，以及策略询问时的审批挂起。审批绑定最终校验后的参数，`loom-policy` 规则匹配依赖工具注解（`shell_command_arg`、`workdir_arg`）而非工具名。后台启动的命令与前台命令一样，按用户看到的命令进行审批。

### 9.2 启动后控制

启动审批授权的是**启动**，不是之后任意交互。`task_input`、`task_stop` 与其他特权控制操作属于[审批与权限架构](approval.md)下的非工具特权动作：每次操作都携带任务的执行身份、自身的 `operation_id` 与 attempt，并针对**当前**策略重新评估。

- 任务保留一份 `LaunchAuthorityDescriptor`：启动时使用的权限 profile、策略指纹、提权标志以及判断兼容性所需的已授予能力——绝不包含密钥、审批授权记录、活句柄或完整策略快照。
- 每次控制操作都会将保留的描述符与当前策略比对：
  - 若涉及当前策略不再覆盖的提权或保留授权，必须在输入执行前发起审批挂起（`RequireEscalated` / `WithAdditionalPermissions`），遵循常规授权作用域与一次性规则。
  - 若策略收紧到运行中进程无法满足的程度（例如启动后新增了拒绝读取限制），无法事后追补；控制被拒绝，并提示模型启动新任务。
  - 若策略兼容，且会话模式与授权允许，则无需提示直接放行。
- 在没有交互式 broker 的宿主中（或在默认拒绝 UI 与输入的子会话中），`Ask` 解析为结构化拒绝，fail closed。绝不静默放行。
- 审批载荷限制待审查输入大小；超限或不可表示的输入在审批或执行前即被拒绝。
- 取消待处理审批解析为 `Cancelled` 并产生终态；审批截止时间届满解析为 `TimedOut`。
- 后台任务控制遵循同样的不可传递规则：子任务或子代理不能获得父不持有的授权。

### 9.3 执行期边界

启动后，进程在后端于启动时强制执行的环境与工作目录下运行。`loom-harness` 不提供沙箱契约、`SandboxPolicy` 或平台沙箱后端；OS/容器/VM 隔离由宿主在 `TaskBackend` 外部施加。harness 只授权或拒绝后续输入与终止，`loom-tasks` 绝不声称自己执行了未执行的隔离。

---

## 10. 持久化、恢复与分支

### 10.1 持久记录

与[会话持久化与恢复架构](session-persistence.md)一致，`loom-tasks` 是路线图唯一新增的可选 crate；任务持久化复用规范会话日志，不引入单独的存储引擎或版本号提升：

- **原子 `Commit` 信封（就地修订 `CURRENT_SCHEMA_VERSION = 2`）：** 模型可见的 `TaskNotification` 条目与持久任务记录都通过原子 `Commit` 信封提交，具备单调 `CommitSeq`、`writer_epoch` 栅栏与载荷哈希。
- **模型可见完成通知：** `TaskNotification` 是 Schema v2 中的一等类型化记录领域，以稳定边框投影为 `S2` 合成用户消息，像子代理通知边框一样被识别，并由宿主转录渲染器渲染。它也可通过会话历史工具搜索/读取。字段保持通用：task id、kind、label、state、text、output handle、origin call id 与可选元数据。会话 schema 不包含任何 shell 字段。
- **任务状态：** 持久任务记录通过宿主注入的记录存储在规范会话日志上原子提交。记录按分支作用域存储、沿活跃分支读取，并以 `(session_id, kind, branch_id, idempotency_key)` 为键实现启动幂等。`loom-tasks` 与其他 harness crate 绝不硬编码应用命名空间。
- `TaskNotification` 位于 `ExecutionEnvelope` 之外；恢复从持久条目重建身份、状态与副作用并重新计算服务，与[执行上下文架构](execution-context.md)要求完全一致。

### 10.2 恢复

- 默认策略：不重新附着 OS 句柄。恢复时，宿主扫描当前分支的非终态记录，并追加一条原因为 `"resumed"` 的终态 `Interrupted` 记录，镜像扩展作业恢复行为并清理宿主世界状态中的过期句柄。
- 若宿主的后端确实支持重新附着，可通过显式生命周期策略启用；重新附着会重新校验授权，且后端必须在授予控制前核实句柄确实属于同一任务。
- 恢复期间，若终态记录尚无通知条目，则补发一次通知。当崩溃发生在追加之后时，`notified` 标记与条目身份可防止重复投递。

### 10.3 分支、分叉、重载与删除

- 任务绑定到会话与分支身份。默认情况下，离开或分叉分支会取消在离开分支上创建的活动任务；通知落在创建任务的分支上。宿主生命周期策略可选择跨分支保留任务，但必须明确文档说明通知投影到何处。
- 扩展宿主重载不影响通用任务；禁用任务能力则会。会话关闭时排空并终止任务；删除会话按保留策略移除其持久记录与产物。
- 子会话的任务属于子作用域：子会话收尾、取消或重载都会取消它们，其通知写入子会话；仅当宿主配置了转发时，子会话才按现有子事件契约向父会话转发事件。

---

## 11. Hooks、扩展与子代理

### 11.1 生命周期 hooks

可选的通知型钩子点镜像子代理家族：

- `task.spawned` — 任务注册并开始运行后触发，携带 task id、kind、血缘。
- `task.progress` — 有界的进度或输出摘要更新，受速率限制。
- `task.ended` — 终态确定并收尾后、投递前触发。

它们正式纳入[Hooks 架构](hooks.md)的封闭 hook 目录，作为 `Notify` 点（`FailOpen`，归可选的 `loom-tasks` 所有，与 `subagent.*` 对称，禁用时零开销）：错误被记录并吞掉，不支持改写、门控或认领，除分发期限外不另设独立超时预算。不新增 Around 中间件点；任务控制工具走常规 `tool_call` 中间件链。

### 11.2 扩展

扩展继续使用 `JobService` 处理扩展作用域的模型作业。需要模型可见长运行工作的扩展通过 `ScopedServiceRouter` 与能力授权使用任务服务；回调按[执行上下文架构](execution-context.md)携带 `ExecutionScope` 与调用租约，过期代次 fail closed。任务工作绝不依赖扩展注册。

### 11.3 子代理

子会话内的任务归该子会话所有：子会话的策略与工具 loadout 决定它能看到哪些任务工具，其共享 `RolloutBudget` 计入消费任务通知所花费的模型 turn，子代理被 drop 或重载会取消其任务。子代理完成通知与任务完成通知是不同的条目种类，拥有不同的 kind 与边框；它们共享投递机制，不共享语义。

---

## 12. 协议、App Server 与 TUI

首版不新增协议方法，也不提升协议版本。

- **唤醒：** app-server 独立于 `extensions_enabled` 创建唤醒监听器，`BackgroundInputHook` 接收唤醒通知器，由运行时汇总扩展与宿主的唤醒；使用 `RuntimeSessionBackend` 的次级宿主无需 coding-agent 接线即可获得唤醒投递。
- **空闲：** `is_session_idle` 与后端空闲报告纳入活动后台工作，使 settled 通知与空闲 UI 能反映运行中任务。
- **状态：** 宿主发布带 text、level 与可选 progress 的状态栏或页脚 `UiDescriptor` 以展示运行中任务计数；偏好元数据的客户端也可从 `SessionInfo.metadata` 读取计数。描述符保持声明式、有界与纯文本语义。
- **转录：** 宿主注册 `TranscriptItemRenderer` 识别任务通知合成消息并渲染为任务项，并为任务控制工具注册 `ToolRenderer`。TUI 本身不包含任何任务、shell 或编码逻辑。
- **控制：** 宿主通过 `CommandFacet`（`command/list` 与 `command/run`）注册 `tasks` 命令用于列出与停止任务。不新增 TUI 弹窗或动作。
- **未来的通用 facet：** 若不止一个宿主需要在线协议上提供一等任务列表、输出流或停止操作，可增加通用 `TaskFacet`，包含 `task/list`、`task/output` 与 `task/stop` 以及通用摘要事件。字段保持通用（task id、state、timestamps、progress、宿主展示元数据）；shell 命令与路径留在宿主元数据中。新增项保持可选且增量，`PROTOCOL_VERSION` 不变。

---

## 13. 限制与配置

所有限制与默认值都是宿主配置；`loom-tasks` 提供选项并按传入值强制执行。下表参考值是编码 Agent 默认值，不是 harness 常量：

| 设置 | 参考默认值 | 强制执行方 |
| :--- | :--- | :--- |
| 启动等待窗口 | 10 s；钳制在 250 ms–30 s | 工具参数钳制 |
| 非空 stdin 等待 | 250 ms；最大 30 s | 等待钳制 |
| 空轮询等待 | 最小 5 s；最大 300 s | 等待钳制 |
| 每会话最大活动任务数 | 64（软上限），最近 8 个受保护 | 注册表修剪 |
| 最大保留终态记录数 | 每会话 64 | 注册表修剪 |
| 每任务输出缓冲 | 未读与保留各 1 MiB 头尾缓冲 | 任务输出缓冲 |
| 模型输出 Token 上限 | 默认 10,000，受策略封顶 | 工具结果截断 |
| 实时 delta 大小 / 数量 | 每条 delta 8 KiB；按调用限制数量 | 仅 UI 流 |
| 控制审批载荷上限 | 8,000 字节 | 审批预检 |
| 通知文本预算 | 统一 6,000 字符，溢出存 blob | 返回预算 |
| 保留 TTL | 宿主配置 | 记录存储 |

无人值守宿主可设置总时长上限；交互式宿主可让交互任务无上限。宿主自行决定 `task_input` 是否要求 TTY 以及中断信号在后端中如何映射。

---

## 14. 失败语义与不变量

- **授权 fail closed：** broker 缺失、审批过期、代次陈旧或策略漂移都会以结构化错误拒绝控制，绝不静默放行。
- **身份由宿主盖章：** 任务血缘来自宿主 invocation，不信任插件自报声明；任务记录绝不被当作授权凭据。
- **恰好一次收尾与投递：** 终态只记录一次；通知条目先追加后投递；`notified` 标记加条目身份防止重复。
- **记录不含秘密：** 持久任务记录与通知不包含令牌、原始凭据、活句柄或完整策略快照。
- **有界传播与存储：** 通知文本、输出缓冲、delta、审批载荷与持久输出均有上限；发生省略时必须报告。
- **作用域取消：** 取消只级联到自身后代；每次控制调用都执行作用域检查。
- **无环境恢复：** 恢复从持久记录重建身份与状态，不从序列化服务或内存映射恢复；仅在显式策略下允许重新附着。
- **可见不授予能力：** 看到 task id 或通知绝不授予控制权；每次控制操作都重新评估权限。
- **确定性副作用：** 派生任务与输出副作用在派生时按源顺序提交；完成通知按会话内记录顺序投递。

---

## 15. 验证与次级宿主证明

- **核心契约测试（`loom-tasks`）：** 状态机转换；panic、drop、取消与超时路径上的恰好一次收尾；独立令牌在 run 取消后存活；交互锁串行化同任务操作而不同任务并行运行；增量 cursor 读取；有界缓冲省略计数；回收后返回 unknown task；上限与修剪规则。
- **后端测试：** stop 时终止进程组；退出后排空上限；非 TTY 中断与 TTY 输入对比；受支持平台上的销毁验证；注入假后端的确定性测试。
- **持久化测试（`loom-session`）：** `TaskNotification` 投影与合成边框；分支作用域；恢复将非终态记录标为 `Interrupted`；恢复期补发一次通知；保留与删除。
- **投递测试：** 先持久化后投递顺序；经 `BackgroundInputHook` 与 `EmbeddedSession::run_turn_with_settled` 触发空闲唤醒 turn；活跃时 steer/入队；唤醒上限与预留槽位；所有者绑定的无唤醒持久化。
- **审批测试：** 启动绑定最终参数及基于注解的策略匹配；控制操作携带自有操作身份重新评估；策略漂移拒绝；broker 缺失拒绝；载荷上限。
- **次级宿主证明（`loom-secondary-host`）：** 在没有 `loom-coding-agent` 的情况下注入假后端与 spawner，跑完一个任务直至完成、唤醒空闲会话并产出模型可见通知、在模拟重启后恢复 `Interrupted`、替换后端，以及禁用任务服务（不注册工具、不启动任务、不运行扫描）。
- **参考宿主测试（`loom-coding-agent`）：** shell 后台 spawn/output/input/stop 端到端；状态描述符与 `tasks` 命令；转录渲染器；子代理任务取消。
- **门禁：** 定向 crate 测试与 `python tools/check_changes.py --all`。

---

## 16. 有意为之的设计取舍

- **通用 crate 与 shell 后端分离：** 任务不认识 shell；编码 Agent 付出少量适配成本，换来其他宿主可复用的领域无关契约。
- **推送加轮询，而非二选一：** 持久推送解决工作搁浅；显式读取解决大输出与交互输出；代价是两条路径共享同一份记录。
- **任务保留至被读取回收：** 已完成任务在发出终态通知后仍可再读取一次；id 永不复用；代价是有界保留与修剪。
- **默认不重新附着：** 重启如实报告 `Interrupted`，而不是假装进程仍然存活；真正支持重新附着的宿主显式开启。
- **后续控制始终重审：** 长运行进程不能漂移到用户从未批准的权限；代价是每次控制操作增加一次审批检查或保留描述符比对。
- **首版不新增协议 facet 或 TUI 任务视图：** 现有通用接缝已能支撑单宿主且不带来线协议搅动；代价是更丰富的多宿主任务 UI 要等待通用 facet。
- **分离绑定会话与分支，而非 turn：** 后台工作活过 turn，但默认离开分支即取消其任务；需要跨分支任务的宿主必须显式说明策略与投影目标。
- **新增能力 crate 而非扩充 `loom-subagent` 或 `loom-ext-host`：** 保持子系统边界与禁用开关清晰，代价是一个新 crate 以及共享投递模式而非共享代码。

---

## 附录：与 Codex `unified_exec` 的对比

Codex 将后台命令执行实现为纯轮询的进程会话：

| 维度 | Codex `unified_exec` | 本设计 |
| :--- | :--- | :--- |
| 模型 API | `exec_command` 在 yield 后返回 `session_id`；`write_stdin` 写入 stdin 或轮询 | 后台启动返回 `task_id`；`task_output` 等待/读取；`task_input` 写入；`task_stop`；`task_list` |
| 完成投递 | 纯拉取；空闲时退出不会唤醒会话 | 持久 `TaskNotification` 先持久化再 steer/入队/唤醒；仍保留轮询 |
| 输出 | 1 MiB 头尾缓冲、增量待读抽取、10k Token 上限 | 相同的有界增量模型，外加完整输出的产物句柄 |
| 进程寿命 | 会话作用域，活过 turn 结束与打断，在 `/stop` 与关闭时杀死 | 会话/分支作用域，活过 turn 结束与打断，按策略在离开分支/分叉/关闭时取消 |
| 后续授权 | 每次写入对比保留的终端权限重审；不兼容漂移时提示“启动新终端” | 同样的重审机制，按审批契约下的特权动作建模 |
| 重启 | 句柄仅在内存中；重启清空陈旧世界状态；不重新附着 | 非终态记录转为 `Interrupted`；显式宿主策略可重新附着 |
| 能力门控 | 禁用 unified exec 时降级为一次性 schema | 禁用任务能力时不注册工具、不启动任何工作 |
| 宿主表面 | `thread/backgroundTerminals/list\|terminate\|clean`、TUI `/ps` 与 `/stop` | 优先使用现有描述符、命令与渲染器；确有需要时再加通用 facet |
| 职责分离 | 同时提供连接作用域的 `command/exec` 与 `process/spawn` API | 任务服务绑定会话模型；宿主本地进程 API 仍是宿主关注点 |

最主要的有意分歧在于推送完成：Codex 的纯拉取模型会让空闲期间完成的工作无人看见，且轮询消耗 Token。本设计保留 Codex 的增量输出与提前返回句柄模型，同时补上已由后台子代理验证过的持久通知与唤醒路径。

---

## 参考资料

- [系统优化计划](system-optimization-plan.md)
- [执行上下文架构](execution-context.md)
- [会话持久化与恢复架构](session-persistence.md)
- [审批与权限架构](approval.md)
- [Hooks 架构](hooks.md)
- [中间件架构](middleware.md)
- [上下文工程架构](context-engineering.md)
- [子代理架构](subagent.md)
- [工具、技能与 MCP 架构](tools-skills-mcp.md)
- [架构总览](../architecture.md)
