# `loom-harness` 执行上下文架构

[English](../execution-context.md) | 中文

> 配套设计记录：[2026-12-23-execution-context.md](../../.agents/notes/implemented/architecture/2026-12-23-execution-context.md) | 跨领域方案：[系统优化方案](system-optimization-plan.md)
>
> 状态：拟议架构。本文定义目标契约，不代表这些 API 已经落地。与[会话持久化架构](session-persistence.md)（规范原子提交日志底座）共同构成 `loom-harness` 的双底座。模型请求投影、前缀缓存、压缩与 `S0`–`S3` 契约见[上下文工程架构](context-engineering.md)。

Agent 需要两类截然不同的上下文。第一类是发送给模型的信息：指令、会话消息、工具 Schema、提醒、检索片段与压缩历史。第二类是执行 Agent 自身所需的信息：当前属于哪个会话和调用周期、工具能读取哪些状态、可以使用哪些服务、剩余多少时间与预算、如何申请凭据或确认，以及子任务与父任务如何关联。

`loom-harness` 将第二类称为**执行上下文（Execution Context）**。它是覆盖完整执行生命周期的控制面与服务面契约，而不只服务于 agent loop。其范围包括输入准入、hooks、middleware、模型尝试、工具、联网搜索、审批、扩展回调、命令、任务、压缩、后台工作与子 Agent 委派。所有其他子系统都组合在该契约之上，而不是各自发明并行的身份、作用域或取消通道。

最核心的规则是：

> 执行上下文绝不隐式发送给模型。模型上下文只是执行数据与规范历史经过显式、受预算控制的投影。

---

## 1. 为什么需要统一的执行上下文

即使请求投影器设计得再好，也可能在模型返回工具调用后立即丢失执行身份。考虑下面这条轨迹：

```text
用户请求
  -> app-server 创建 turn_id = "turn-7"
  -> RuntimeSession 刷新扩展 scope
  -> Agent 只携带 cancellation token 启动，没有 invocation 身份
  -> 两个工具并行执行
  -> RPC 扩展使用“当前活跃 scope”处理其中一个工具
  -> 工具申请凭据并发起嵌套搜索
  -> 派生一个子 Agent
  -> 父 turn 被取消
```

如果没有共享的执行契约，每个箭头都是一个独立的转换问题。app-server 知道 `turn-7`；core loop 只知道数字轮次；工具只知道 `call_id`；RPC 适配器只知道最近写入的 scope；凭据提示无法可靠定位原始操作；子 Agent 得到了新会话，却可能继续持有 root 绑定的服务。

由此产生的是架构问题，而不是局部补丁问题：

1. **身份碎片化。** Session、Agent、run、app-server turn、loop turn、模型尝试、工具调用与嵌套操作缺少统一血缘。
2. **隐式作用域归因。** 可变的 `active_scope` 与构建期绑定让并发工作的身份取决于最近执行了哪个回调。
3. **控制传播中断。** 命令、hook、RPC、job 与审批边界创建新的 cancellation token，使工作脱离调用者。
4. **状态缺少生命周期语义。** Host metadata、session metadata、transcript、扩展状态与工具捕获字段，都无法替代类型化的 app/user/session/invocation 状态。
5. **服务过度暴露或服务丢失。** 工具要么在构建时捕获权限过大的 root 服务，要么在执行时完全拿不到 artifact、memory、credential 与交互服务。
6. **委派不安全。** 复制父上下文可能泄漏状态与权限；重新创建 root 上下文又会丢失血缘、预算与策略。

执行上下文通过统一的 invocation 模型和显式的受限视图解决这六类问题。

### 与现有扩展缝的关系

该提案扩展已有契约，而不是另建一套并行的 prompt 机制：

- `ToolContext` 当前在 `crates/loom-core/src/tool.rs` 中携带调用级字段与 cancellation。
- `AbiExecutionScope` 当前在 `crates/loom-ext/src/abi/scope.rs` 中携带扩展的 session/agent/workspace 身份与 host metadata。
- `ModelRequest` 携带模型输入数据；在未发布的 `0.1.0` 清理重构策略下，其独立的 `cancel` 字段原地移除，改由 `ModelAttemptContext` 承担（不做双载体折中）。
- `ScopedServiceRouter` 已在 `crates/loom-ext-host/src/router.rs` 中提供 capability 与 generation 检查。
- `ChildSessionMode::Fresh` 已在 `crates/loom-subagent/src/contracts.rs` 中确立 transcript 隔离。

新系统补齐的，是贯穿这些扩展缝的公共执行语义。

---

## 2. 四个数据面及其边界

只有先区分四类数据，执行上下文才不会重新变成巨型杂烩。

| 数据面 | 示例 | 序列化与生命周期 | 模型可见性 |
| :--- | :--- | :--- | :--- |
| **本地服务** | Store、client、credential broker、clock、event sink、memory backend | 进程本地、不可序列化、注入并按能力收窄 | 绝不自动进入 |
| **传播元数据** | 执行 ID、trace parent、有界 baggage、剩余超时、opaque call lease | 小型、可校验、可跨进程选择性传输 | 绝不自动进入 |
| **执行状态** | App 偏好、用户状态、会话状态、invocation 暂存、operation 暂存 | 具有显式 scope 的 JSON；仅按声明持久化 | 仅通过显式投影 |
| **模型上下文** | `S0` 指令与工具、`S1` 基线、`S2` transcript、`S3` 工作尾部 | 由上下文工程治理的请求级投影 | 显式发送给模型 |

四个平面回答四个不同问题：

- **服务：**“这个操作可以做什么？”
- **元数据：**“这是哪个操作，它与其他工作有什么关系？”
- **状态：**“这次执行产生或记住了哪些数据？”
- **模型上下文：**“这次模型尝试应该读取什么？”

工具写入 `last_search_handle` 状态，不代表它自动出现在 prompt 中。Hook 或 projector 必须有意识地把它渲染到 `S3`，或者由后续工具读取并有选择地返回内容。反过来，transcript 压缩不会清除 invocation 状态，清理 invocation 状态也不会改写规范历史。

上下文工程中的“Working Memory”输入也映射到这些平面，而不是另建一套状态存储。长生命周期的 plan/goal 数据与 mode policy 通常位于 `Session` state 或现有 runtime session 字段；单次 invocation 的防循环计数与暂存数据位于 `Invocation` state；剩余 rollout budget 是 `ExecutionControl` 中的控制句柄，而不是 JSON state value。`S3` contributor 显式读取这些来源，再渲染有界、非敏感的投影。

---

## 3. 核心模型：环境、会话、调用周期与视图

### 3.1 结构总览

```mermaid
flowchart TD
    H["HostEnvironment：进程服务与工厂"] --> S["SessionContext：会话身份、分支、存储、策略"]
    S --> I["InvocationContext：一次输入到响应的调用周期"]
    I --> R["ReadonlyContext：不可变指令/投影视图"]
    I --> C["Context：hooks、callbacks、middleware"]
    C --> T["ToolContext：工具身份与工具专属动作"]
    I --> M["ModelAttemptContext：provider、retry、headers"]
    C --> D["ChildExecutionSpec"]
    D --> CS["新的 SessionContext"]
    D --> CI["新的 InvocationContext"]
```

`HostEnvironment` 与 `SessionContext` 属于 runtime 组装层。Core loop 消费 `InvocationContext`，并派生受限视图。与单次 invocation 无关的重型依赖仍应在工具或 provider 构造时注入；执行上下文不是普通依赖注入的替代品。

### 3.2 `HostEnvironment`

进程级组合根负责：

- provider 与 model catalog；
- extension host 与 service factory；
- 可选的 app/user state backend factory；
- tracer、clock 与 host execution policy；
- 全局资源与权限上限。

它不会整体传给工具，而是负责构造更窄的 session 与 invocation 环境。

### 3.3 `SessionContext`

会话执行环境负责：

- `session_id`、活跃 branch/leaf、Agent 身份与 workspace/layout 数据；
- session store、blob store 与 session state accessor；
- host 盖章的 principal 与 trust 信息；
- 有效权限上限；
- session 级服务 facade；
- session 生命周期的 cancellation 与 cleanup。

Branch switch 或 fork 会派生新的 session 视图。已有 invocation 保留原有 branch 身份，绝不通过可变的“当前 session”槽位重新猜测自己是谁。

### 3.4 `InvocationContext`

Invocation 是一次完整的“输入到最终响应”周期。它包括该请求内的 steering、模型重试、工具批次、压缩与审批/认证挂起。独立子 Agent 和脱离前台的后台任务会获得与原 invocation 关联的新 invocation。

目标结构示意：

```rust
pub struct InvocationContext {
    identity: InvocationIdentity,
    control: ExecutionControl,
    services: Arc<dyn ExecutionServices>,
    state: Arc<dyn StateAccessor>,
    initial_input: AgentInput,
}

pub struct InvocationIdentity {
    pub session_id: String,
    pub branch_id: Option<String>,
    pub agent_id: String,
    pub invocation_id: String,
    pub parent_invocation_id: Option<String>,
    pub root_invocation_id: String,
    pub trigger: ExecutionTrigger,
}

pub struct ExecutionControl {
    pub cancel: CancellationToken,
    pub deadline: Option<Deadline>,
    pub drain: DrainSignal,
    pub budget: Option<ExecutionBudgetHandle>,
    pub trace: TraceContext,
}
```

App-server 当前表示“请求到响应”的 `turn_id` 直接成为 `invocation_id`。Core loop 的数字 `turn` 改名或重新解释为 `step_index`，不再充当第二个 invocation 标识。

`ExecutionTrigger` 描述工作为何存在，例如 `UserInput`、`Steer`、`ExtensionCommand`、`ManualCompaction`、`ExtensionJob`、`BackgroundWake`、`Subagent` 或 `Custom(String)`。Trigger 是标签与策略输入，不是客户端可以自行声明的授权凭据。

### 3.5 按能力收窄的视图

```rust
pub struct ReadonlyContext {
    // Identity, immutable state snapshot, and explicitly read-only services.
}

pub struct Context {
    invocation: Arc<InvocationContext>,
    frame: ExecutionFrame,
    effects: EffectCollector,
}

pub struct ToolContext {
    base: Context,
    call: ToolCallIdentity,
}
```

| 视图 | 使用方 | 状态修改 | 服务 | 特殊能力 |
| :--- | :--- | :---: | :--- | :--- |
| `ReadonlyContext` | Instruction provider 与 projector | 否 | 显式只读子集 | 无 |
| `Context` | Hooks、callbacks、middleware、commands | 仅缓冲 delta | 受限 state/artifact/memory/interaction 服务 | 受控 effects |
| `ToolContext` | 工具实现与工具回调 | 仅缓冲 delta | 同 `Context`，按调用进一步收窄 | 凭据、确认、嵌套调用、工具进度 |
| `InvocationContext` | Agent runner 与 runtime controller | 提交协调 | Host 允许的完整 invocation 服务 | Drain、完成与 invocation 生命周期 |
| `ModelAttemptContext` | Provider、retry、request-header hook | 否 | 不提供通用服务注册表 | 尝试身份、取消、deadline、trace |
| `MiddlewareContext` | Model/tool/compaction middleware | 否（委托给当前活跃视图） | 活跃执行上下文的只读视图 | 切面元数据与有界 `Next` 预算；绝不重复携带 `cancel`/`deadline`/`attempt` |

与 ADK 当前 Python alias 不同，`Context` 与 `ToolContext` 是不同的 Rust 类型。在工具之外调用 `request_credential` 会在编译期无法成立，而不是运行时才抛出 `ValueError`。`ReadonlyContext` 暴露不可变快照，而不是在浅层只读 map 背后继续暴露可变 session。`MiddlewareContext` 是指向当前活跃执行上下文的轻量只读视图，附加切面元数据与 `Next` 预算——绝不是 `cancel`、`deadline` 或 `attempt` 的第二个载体。

`ModelRequest` 仍是经过 model middleware 传给 `ModelProvider::stream` 的唯一值，其中携带 `ModelAttemptContext`；在未发布的 `0.1.0` 清理重构策略下，原有的 `ModelRequest.cancel` 字段原地移除，因此只有一个 cancellation 载体（不做双载体折中）。Retry 保留请求 payload 与 model-call 身份，但派生下一次 attempt context。Request-header hook 同样消费这个 attempt 视图，而不是 `ReadonlyContext`。

---

## 4. 身份、血缘与控制语义

### 4.1 执行身份

公共 `ExecutionRef` 标识操作的稳定身份：

```rust
pub struct ExecutionRef {
    pub session_id: String,
    pub branch_id: Option<String>,
    pub agent_id: String,
    pub invocation_id: String,
    pub operation_id: Option<String>,
    pub parent_operation_id: Option<String>,
}
```

独立的 `ExecutionFrame` 标识当前处于 invocation 内的哪个位置：

```rust
pub enum ExecutionFrame {
    Invocation,
    Step { index: u32 },
    ModelCall { model_call_id: String },
    ModelAttempt { model_call_id: String, attempt: u32 },
    Operation { kind: OperationKind, attempt: u32 },
}
```

区分逻辑操作与物理尝试非常重要：

- 模型重试保持 `invocation_id` 与 `model_call_id`，只递增 `attempt`，并开启新的 provider span。
- 工具调用保留 provider 给出的 `tool_call_id`；逻辑 `operation_id` 在审批挂起期间保持稳定，恢复执行时产生新的 operation attempt。
- 嵌套工具获得新的 `operation_id`，其 `parent_operation_id` 指向调用工具。父子关系是结构化数据，不再只编码在格式化 call ID 字符串里。
- Compaction 与 summarization 是 invocation 内的辅助模型操作，不是新的用户 invocation。

### 4.2 Cancellation、deadline、drain 与完成

这些控制彼此相关，但不能混用：

| 机制 | 含义 | 作用范围 |
| :--- | :--- | :--- |
| **Cancellation** | 协作式中止当前工作，并停止发起依赖工作 | 父级仅级联到已链接子级 |
| **Deadline** | 允许执行的最晚时间；子级取继承值与本地上限的较小者 | Invocation、attempt、operation |
| **Drain** | 停止接收新工作，完成或持久化正在执行的工作 | Session、host、后台 worker |
| **End invocation** | 完成必需的结果配对与 effect 提交后结束当前 invocation | 单个 invocation |
| **Stop after batch/step** | 现有 loop 有界执行控制 | 单个 invocation |

Cancellation token 继续显式传递，并可跨线程与 runtime 工作。只有两种合法的新 root token：真正独立的 invocation 入口，或显式脱离前台的后台策略。Hook、RPC 适配器、命令或服务回调不能无缘无故创建新 root。

工具本地 timeout 只取消该工具 operation，不会隐式让父 `RunHandle` 报告整个 run 被取消。父级取消则会取消已链接的前台工具、模型流、交互与子 Agent。

跨进程时，deadline 传递的是**剩余时长**，而不是发送方的 wall-clock 时间戳。接收方据此计算本地 monotonic deadline，再应用自身更严格的上限。持久化 job 可以额外记录 wall-clock 策略，供重启决策使用。

### 4.3 显式传播，不使用环境权限

主要传播方式是显式参数，或已经流经 `ModelRequest`、`ToolCallContext`、`ToolContext`、hook context 与 service call 的字段。

Ambient task-local context 不是身份、策略、状态或服务的权威来源。`loom-core` 刻意不依赖 Tokio；隐式传播在手动 spawn、线程池、扩展 VM 与进程边界上也很容易失效。Tracing 可以维护便利的 ambient span，但执行正确性绝不能依赖它。

---

## 5. 分层执行状态

### 5.1 类型化 scope，而不是字符串前缀

```rust
pub enum StateScope {
    App,
    User,
    Session,
    Invocation,
    Operation,
}

pub struct StateKey {
    pub scope: StateScope,
    pub namespace: String,
    pub key: String,
}
```

| Scope | 生命周期与可见性 | 持久化 | 子 Agent 默认行为 |
| :--- | :--- | :--- | :--- |
| `App` | 应用级，由 host 定义 | 可选 host backend | 默认不可写，读取也需授权 |
| `User` | 同一 host 认证 principal 的跨会话状态 | 可选 host backend | 默认不可写，读取也需授权 |
| `Session` | 当前 session 与活跃 branch | 规范 state-delta 条目 | Fresh child 不继承 |
| `Invocation` | 一个 invocation 及其内部步骤 | 仅内存 | 新 child invocation 不继承 |
| `Operation` | 一个工具、搜索、命令或回调 | 仅内存 | 绝不继承 |

State value 是有界 JSON 数据，不能包含函数、连接、锁、live service object、cancellation token 或原始凭据。Namespace 防止无关扩展意外共享 key；scope 是类型字段，因此不存在利用冒号 key 绕过校验的通道。

`Invocation` 对应 ADK 的 `temp:` 概念，但从一开始就放在独立的 invocation store 中，而不是先写入共享 session map、持久化前再剥离。`Session` 状态感知 branch，并通过重放当前分支已提交的 delta 重建。

### 5.2 状态修改是 effects，而不是共享 map 原地变更

```rust
pub struct StateDelta {
    pub key: StateKey,
    pub operation: StateOperation,
    pub base_revision: Option<CommitSeq>,
}

pub enum StateOperation {
    Set(serde_json::Value),
    Delete,
    Append(Vec<serde_json::Value>),
    CounterAdd(i64),
}

pub struct ExecutionEffects {
    pub state: Vec<StateDelta>,
    pub artifacts: Vec<ArtifactRef>,
    pub end_invocation: bool,
    pub suspension: Option<SuspensionRequest>,
}
```

每个 callback 或工具都在不可变已提交快照上获得私有 overlay。读取能看到已提交数据与当前操作自己的写入；并行操作看不到彼此尚未提交的写入。

提交算法如下：

1. 操作结束后，依据 batch 的提交前视图，校验每个 delta 的 scope、namespace、value、大小与 base revision。
2. 按 assistant tool-call 的 source order 收集 effects，而不是按完成顺序。
3. 检测同一并行 batch 对同一个 key 的多次写入。默认返回结构化 `StateConflict`；只有 `Append`、`CounterAdd` 等已声明的可交换操作可以自动合并。
4. 确定性地合并非冲突 delta。任意递归 JSON deep-merge 不是隐式冲突策略。
5. 将整个 batch 视为一个乐观并发单元：写入前，针对每个受影响 backend，将共享 `base_revision`（统一对齐到[会话持久化架构](session-persistence.md)中的单调 `CommitSeq`）检查一次。Batch 内互不冲突的写入不会导致彼此过期；后续 sequential 工具从最新提交视图开始。
6. Session 级 delta 携带执行身份写入规范 JSONL；app/user delta 通过 host backend 以等价乐观并发方式提交。校验与 revision 失败发生在写入前，因此不会产生部分持久提交。
7. 得到提交结果后才发布 effects 与后续事件。Invocation 和 operation scope 始终只留内存。

独立的 session、app、user backend 之间没有分布式原子保证。如果一个 backend 已写入后另一个发生 I/O 失败，系统会以携带执行身份的 partial batch commit 暴露该结果，并由所属 host 负责恢复或补偿；“无部分提交”的保证只覆盖写入前的校验与 revision 冲突。

需要跨操作严格 read-after-write 的工具声明 `ExecutionMode::Sequential`。这复用现有执行模式契约，而不是给每次状态读取再套一层隐式锁。

### 5.3 持久化与重放

JSONL session log（Schema v2，按[会话持久化架构](session-persistence.md)原地演进为原子 `Commit` 信封）仍是持久会话事实的单一真相源。持久 state 由类型化或命名空间化的 state-delta 条目表示，记录：

- session 与 branch 身份；
- invocation 与 operation 身份；
- 预期与结果 `CommitSeq` revision；
- 规范化 delta payload；
- 由可注入 clock 提供的提交时间。

State-delta 条目不会投影成 user 或 assistant 消息。Host 策略可以通过安全擦除删除敏感状态值，并显式记录擦除事实。Invocation 与 operation state 在 teardown 时消失；session state 在 compaction 后仍然存在，因为 compaction 摘要的是模型历史，而不是改写执行状态历史。

---

## 6. 服务：类型化、可选、按能力收窄

`ExecutionServices` 与 `StateAccessor` 是 core 视图使用的纯 port trait；`loom-runtime` 提供具体 facade 与 state merge engine。`BlobStore` 等 service trait 仍归各自能力 crate 所有，并通过 adapter 接入视图，因此 `loom-core` 不依赖 `loom-runtime`、存储或网络实现。Facade 不可序列化，也不是暴露给扩展的“字符串到 `Any`”开放注册表。

| 服务 | 归属层 | 执行期规则 |
| :--- | :--- | :--- |
| State | `loom-runtime` 与 `loom-session` | Backend 可选；写入形成 delta |
| Artifacts | `loom-artifacts` | 受限读写、摘要校验、有界分页 |
| Memory | Host 提供的可选服务 | 非权威；显式搜索、显式投影 |
| Credentials | Host 提供的 broker | Opaque reference 与 scoped lease，绝不写入 state |
| Permission 与 user input | Core contract + runtime/app-server 实现 | 携带执行身份、cancel 与 deadline |
| Clock、tracing、events | Runtime | 仅元数据，由 host 配置 |
| 自定义扩展服务 | `loom-ext-host` | 沿用 `ScopedServiceRouter` 的 capability 与 generation 门控 |

### 6.1 Artifacts

Artifact 方法通过受限 facade 保存或加载数据，并在 operation effects 中记录现有 core `ArtifactRef` 收据。大数据通过 handle 传递，不复制进 state。Artifact 暴露给恢复工具或模型时，runtime 将收据映射为上下文工程的 `ContextHandle::Artifact`；session-entry handle 则走独立的 `ContextHandle::SessionEntry` 路径。两类 handle 的访问都是授权决策，知道摘要或 entry ID 本身不等于获得通用访问能力。

模型可以在工具结果中看到 handle，但只有通过 host 启用且带授权检查的 reader，才能读取底层内容。在 `main` 分支上，`ScopedBlobStore` 已为子会话强制执行 `blob:` 白名单；目标契约将其演进为同时覆盖 `blob:` 与 `entry:` 句柄的 `ScopedHandleReader`，防止通用 artifact 或 session-entry reader 绕过子会话授权。

### 6.2 Memory

执行期 memory search 与自动模型上下文检索，是同一潜在 backend 的两个不同消费者：

- `Context.memory().search(...)` 是工具或 callback 显式发起的 service call。
- `S3ContextSource` 属于拟议的上下文工程契约，是显式的请求投影贡献器。
- Session JSONL 始终是规范会话事实的权威来源；外部 memory 可选且非权威。

### 6.3 Credentials 与认证

原始 access token、refresh token、authorization code 与 client secret 绝不进入执行状态、session JSONL、传播元数据、trace 或模型消息。

认证流程为：

```text
ToolContext.request_credential(requirements)
  -> 记录 CredentialRequired suspension
  -> host 中介授权交互
  -> CredentialBroker 在执行状态之外保存 secret
  -> 如有需要，state 只保存 opaque credential reference
  -> 恢复后的工具获取绑定 operation、audience、scopes 与 expiry 的 lease
  -> 工具获得已认证 client 或窄权限 credential capability
```

子 Agent 不能任意兑换 credential reference。Grant 绑定 audience 与 operation，默认不可传递。

---

## 7. 端到端执行流水线

### 7.1 普通输入到响应流程

```mermaid
flowchart TD
    In["CLI / embed / app-server 输入"] --> Auth["Host 认证 principal 并构建 SessionContext"]
    Auth --> Inv["创建 InvocationContext；app-server turn_id = invocation_id"]
    Inv --> TI["transform_input 使用 Context"]
    TI --> Claim["input.claim（若被认领则确认而不持久化模型绑定 turn）"]
    Claim --> Persist["持久化 canonical input + InvocationStarted"]
    Persist --> Step["开始 agent step"]
    Step --> RO["ReadonlyContext 用于指令与投影"]
    RO --> Hook["Context 用于 transform 与 request hooks"]
    Hook --> Attempt["携带 ModelAttemptContext 的 ModelRequest 用于 middleware 与 provider"]
    Attempt --> Intents["OperationCommitPort：批量提交 OperationIntent（源顺序）"]
    Intents --> Tools["为每个工具调用派生 ToolContext"]
    Tools --> Outcomes["OperationCommitPort：各调用结算时逐个提交 OperationOutcome"]
    Outcomes --> FX["校验并确定性提交 ExecutionEffects"]
    FX --> Event["发出携带 ExecutionRef + ExecutionFrame 的不可变事件"]
    Event --> Next{"还有下一步？"}
    Next -->|是| Step
    Next -->|否| End["完成 invocation；丢弃 invocation/operation state"]
```

因此，每次输入变换、模型尝试、权限检查、用户交互、工具调用、嵌套操作与事件，都能归因到同一个 invocation，而无需查询 ambient state。

### 7.2 Hooks 与 middleware

- Input、context、request、lifecycle 与 selection hooks 获得相应的受限视图。
- Model 与 tool middleware 接收轻量只读的 `MiddlewareContext`（引用当前活跃执行上下文、切面元数据与 `Next` 预算，绝不重复携带 `cancel`、`deadline` 或 `attempt`），以及 `ModelRequest` 或 `ToolCallContext`。Request-header hook 消费 `ModelRequest` 内嵌的 `ModelAttemptContext`。
- 操作 intent 与 outcome 预写提交通过 `OperationCommitPort`（见[会话持久化架构](session-persistence.md)）在 loop/batch 边界执行：preflight/审批绑定后按源顺序批量提交 `OperationIntent`，各调用结算时逐个提交 `OperationOutcome`。Middleware 绝不写入规范会话 JSONL。
- Compaction、system-prompt 与 after-assistant middleware 获得真实 invocation context 与 cancellation。
- Middleware 不能改写执行身份。
- Permission 之后如果改写工具名或参数，必须重新 resolve、schema validate 与 permission evaluate。Approval 记录绑定经过校验的参数摘要。

### 7.3 Agent loop 之外的工作

以下入口必须创建或恢复显式 invocation/operation，而不是合成一个无关的 root scope：

- 手动 compaction；
- extension command 与自定义 host RPC；
- extension job；
- background wake turn；
- provider summarization；
- approval 与 credential resume；
- host 定义的定时或主动工作。

它们的 trigger 与生命周期不同，但身份、服务、状态、取消与可观测性契约相同。

### 7.4 事件与可观测性

统一信封避免给每个 event variant 重复增加相同字段：

```rust
pub struct AgentEventEnvelope {
    pub execution: ExecutionRef,
    pub frame: ExecutionFrame,
    pub event: AgentEvent,
}
```

`ExecutionRef` 标识稳定血缘，`ExecutionFrame` 则区分发出事件的 step、model attempt 或 operation attempt。事件发出后仍保持不可变。Tracing span 自然映射为 `agent.invocation`、`agent.step`、`model.call`、`model.attempt`、`tool.call`、`extension.callback` 与 `subagent.invocation`。`ContextReport` 可以包含执行 ID，但绝不记录 state value、secret、call lease 或重复的消息正文。

这个 envelope 仅用于 host 内部。在未发布的 `0.1.0` 清理演进策略下，`PROTOCOL_VERSION = 1` 原地规整演进：内部的 `session/event` `event` 变体载荷保持原结构，而 `SessionEventParams` 携带一等必填的 `execution` 与 `frame` 字段（交互载荷也携带必填关联字段），使 `loom-app-client` 与 TUI 无需可选字段变通即可直接关联事件。

---

## 8. 工具动作与挂起

工具动作是由 host 消费的结构化 effects，而不是需要模型自行理解的控制字符串。

### 8.1 Credential 与 confirmation 请求

`CredentialRequired` 与 `ConfirmationRequired` 是 `SuspensionRequest` 的 variant，绝不是 `LoomError` 分类。`request_credential` 与 `request_confirmation` 只存在于 `ToolContext`，并生成绑定以下信息的结构化 suspension：

- canonical `tool_call_id` 与逻辑 `operation_id`；
- 已校验的工具名与参数摘要；
- 适用时的 extension identity 与 generation；
- invocation 与 parent-operation 血缘；
- expiry 与 cancellation policy。

原始参数继续保存在 canonical assistant tool call 中。Suspension record 引用该条目，不把参数复制到新的模型可见 synthetic message。

并行工具批次具有明确的 suspension 语义：

1. 除非 batch 被取消，每个已准入工具都执行到完成结果或 suspension；第一个 suspension 不会隐式取消 sibling。
2. 按 source order 收集 outcome。挂起时只提交已完成 sibling 的 state/artifact effects，并遵循 batch revision 规则。挂起 attempt 尚未提交的 overlay 会被丢弃，因此恢复后的 attempt 只提交一次这些修改。恢复所需的数据必须显式写入持久 suspension record；挂起前产生的副作用必须以逻辑 operation ID 保证幂等，或以其他方式编码到该记录中。
3. 已完成的 tool result 与 batch suspension record 以 canonical 形式持久化。聚合 batch 中所有 suspension request，在全部解析前不发起下一次模型调用。已完成 sibling 的 `end_invocation` 延迟到所有 suspension 解析后再决定；如果 batch 被取消则丢弃。
4. 已解析的操作以新 attempt 恢复，已完成 sibling 保留其持久结果。Pending interaction 在解析或取消后清理。
5. 如果 invocation 被取消，未解决操作收到结构化 `Cancelled` tool outcome；在任何后续模型请求前，由 normalizer 恢复合法的 tool-call/result 配对。

绝不能混淆两条恢复路径：

- **挂起恢复（Suspension resume）**（解析 `ConfirmationRequired`、`CredentialRequired` 或 `UserInput`，无论进程内还是重启后）以新的 `attempt` 重新实例化**同一个逻辑 `invocation_id`** 与 **`operation_id`**。
- **崩溃续做（`Continue work`）**在将遗弃的 invocation 关闭为 `Interrupted` 后，创建一个通过 `parent_invocation_id` 与 `root_invocation_id` 关联的**新 `invocation_id`**（见[会话持久化架构 §8](session-persistence.md#8-恢复)）。

最终响应后的新用户请求也会开启新 invocation。`Invocation` state 只在进程内挂起期间保留，进程重建后为空；崩溃安全恢复所需的数据必须放在持久 `Session` state 或持久 suspension record 中。

随后，Resume 必须完成以下全部步骤：

1. 从权威 host state 定位准确的 session、invocation 与 operation。
2. 重新检查 extension generation 与当前 permission policy。
3. 校验参数摘要与一次性 approval/credential grant。
4. 在同一个逻辑 operation 下创建新的 operation attempt。
5. 在结束或继续 invocation 前保持 tool-call/result 配对。

### 8.2 `end_invocation`

`end_invocation` 是协作式完成，只有在当前工具批次产生有效结果并提交 effects 后才生效，不能留下未配对 tool call，也不能绕过 canonical persistence。Cancellation 仍用于立即中止；drain 仍用于停止接收新工作。

---

## 9. 示例：跨步骤联网搜索

联网搜索工具展示了身份、状态、服务与投影为何必须协同工作。

```text
模型调用 "model-3" 返回工具调用 "call-9"
  -> core 派生操作 "op-9"，记录 parent model/step 血缘
  -> preflight 校验参数并评估 permission snapshot
  -> 如有需要，ToolContext 获取 search-scoped credential lease
  -> SearchProvider 在 min(invocation deadline, tool deadline) 下执行
  -> 完整响应保存为 blob "blob:abc..."
  -> 工具写入 Invocation 状态 search/last_handle = "blob:abc..."
  -> 工具返回有界摘要、provenance 与 handle
  -> effects 提交，ToolExecutionEnd 携带 invocation/op 身份
  -> 后续工具读取 search/last_handle 并分页读取 artifact
  -> projector 只把显式选中的片段渲染到 S3
```

Search provider 与 HTTP client 可以在构造时注入。Execution Context 提供每次调用会变化的内容：身份、取消、剩余 deadline、credential lease、state、artifact 访问与 trace 关联。

取消 `op-9` 会停止该操作的 HTTP 请求与 artifact 工作，但不会假装用户取消了整个 invocation。原始凭据与完整搜索响应都不会出现在传播元数据或 session state 中。

---

## 10. 子 Agent 派生与隔离

委派使用两个独立规范：

- **`ChildContextManifest`** 来自[上下文工程架构](context-engineering.md)（已在 `main` 实现），描述模型/任务数据：`task_brief`、`context_refs`、`constraints`、`completion_criteria`、`return_contract`、`context_budget` 与 `return_budget`。
- **`ChildExecutionSpec`** 描述执行派生：身份、状态、服务、策略、取消、deadline、预算与生命周期。它根据包括 `manifest.context_budget` 在内的值收窄执行上限，而不是重复定义该字段。

四个派生动词具有精确含义：

- **Inherit（继承）：** 从 immediate parent 延续安全的血缘或共享单调记账。
- **Reset（重置）：** 创建 child 自有的身份与状态。
- **Narrow（收窄）：** 将 parent/host 有效上限与 child 限制取交集。
- **Grant（授予）：** 由 host 策略为这个 child 显式加入原本不存在的能力。

| 上下文元素 | 派生规则 |
| :--- | :--- |
| Session 与 invocation ID | Reset；记录 immediate parent 与 root lineage |
| Transcript 与 session state | Reset；`ChildSessionMode::Fresh` 是唯一的 session mode |
| Invocation 与 operation state | Reset；绝不共享父级暂存 map |
| Trace 与 root lineage | Inherit，并创建 child span |
| Rollout budget | Inherit 共享单调预算；可增加 child cap |
| Permission 与 tool ceiling | 从 immediate parent 的有效值继续 Narrow |
| Deadline 与运行上限 | Narrow 为继承值与本地限制的较小者 |
| Artifact handle | Grant manifest 批准的 handle，加上结构化登记的 child 自建 handle |
| App/user state | 默认禁止写入；读取也需显式 Grant |
| Memory | 可选 scoped facade；不默认搜索父 session |
| Credentials | 绝不共享 secret；只授予 scoped broker/lease |
| Approval、UI 与 user input | 默认拒绝；可显式授予 child-scoped broker |
| Host metadata | Reset 后仅复制 host allowlist 中的值 |
| 前台 cancellation | 链接到 spawning tool operation |
| 后台 cancellation | 与 parent turn 脱离，但绑定 session/host 生命周期与 descendant policy |

Child 的所有工具、hook、middleware、header hook、job 与 service call 都使用真实 child `session_id`。目标设计中不再存在把 session ID 改成 root 的 `child_event_scope`。Root 关联通过 lineage 字段表达，而不是覆盖正在执行的 session 身份。

Child 不直接写入父级 effects 或 session state，只通过结构化 return 与 coordinator notification 返回。Handle grant 不可传递：grandchild 只能获得从 child 已授权集合中显式重新授予的 handle。

---

## 11. 进程、报文与恢复边界

### 11.1 `ExecutionEnvelope`

只有小型、显式的 envelope 可以跨进程：

```rust
pub struct ExecutionEnvelope {
    pub execution: ExecutionRef,
    pub traceparent: Option<String>,
    pub baggage: BTreeMap<String, String>,
    pub remaining_timeout_ms: Option<u64>,
    pub call_lease: Option<String>,
}
```

Baggage 必须有界、命名空间化、确定性强，并按传输方向与信任级别过滤。它绝不包含凭据、个人数据、权限决策或内部服务细节。接收方会清理非法或不可信值，而不是盲目覆盖可信的本地 metadata。

Envelope 绝不包含：

- live service handle 或 cancellation token；
- 完整 state snapshot；
- permission snapshot 或 approval decision；
- 原始 session store 或无限制 artifact 访问；
- secret。

### 11.2 Native、Lua 与 RPC 扩展

Native Rust 直接接收类型化 context。Lua 与 RPC 适配器接收对应 ABI 视图，并为每个 tool、hook、middleware、command 与 lifecycle callback 提供唯一 call identity。

扩展回调 host service 时必须携带 opaque `call_lease`。Host 生成不可预测的 token，并绑定 `(extension_id, generation, session_id, invocation_id, operation_id)`；在过期、取消或 teardown 前，只接受该扩展使用。Host 据此恢复权威 invocation 与 operation，再执行 generation、capability、scope、cancellation 与 deadline 检查。插件提交的 session ID 或权限声明会被忽略；未知、不匹配或过期 lease fail closed。Lease 在 trace、log、event 与 `ContextReport` 中一律脱敏。

共享可变的 `active_scope`、“选择当前最深调用”的启发式，以及回退到 `AbiExecutionScope::root(...)`，都不是该契约允许的恢复机制。

### 11.3 App server 与 MCP

App server 负责认证 client 并在服务端构造 invocation 身份。Client 可以提供 trace propagation 与 deadline，但不能盖章 session ownership、permission、extension generation 或 credential grant。在未发布的 `0.1.0` 策略下，`PROTOCOL_VERSION = 1` 原地规整演进，在 `SessionEventParams` 与交互载荷上携带一等必填关联字段，而非使用可选字段变通。

MCP server 不会获得 Loom state 或通用 host service。现有 MCP progress 与 cancellation 仍是控制路径；只允许增加 host 显式允许的有界 trace metadata。

### 11.4 Resume 与重建

持久化记录可以包含 execution lineage、state delta、逻辑 operation ID、suspension record、已校验参数摘要、artifact reference 与 budget/deadline policy；不能包含 live service、waiter、cancellation handle、span object 或 secret。

挂起恢复会重建 host 与 session 环境，重放活跃 branch 的持久状态，重新解析服务，重新检查 policy 与 extension generation，并在**同一个逻辑 `invocation_id` 与 `operation_id`** 下创建新的本地控制 handle 与 operation attempt。相比之下，崩溃续做（将遗弃 invocation 关闭为 `Interrupted` 后的 `Continue work`）会启动一个通过 `parent_invocation_id` 与 `root_invocation_id` 关联的**新 `invocation_id`**。旧进程中仅存内存的 `Invocation` 暂存不会恢复；崩溃安全输入必须来自持久 `Session` state 或 suspension record。后台工作只有在显式 host 生命周期策略下才会恢复。

---

## 12. 失败语义与安全不变量

1. **缺少授权即 fail closed。** 缺少 broker、未知 lease、过期 generation、无效 grant 或无法解析 principal 时，拒绝相应特权操作。
2. **身份由 host 盖章。** 模型参数、扩展 payload 与 client metadata 不能提升 session、agent、permission 或 principal 身份。
3. **Effects 必须确定。** 并行完成顺序不能决定持久状态；除非操作显式可交换，否则冲突写入失败。
4. **Cancellation 必须有明确作用域。** Operation cancel、invocation cancel、drain 与 completion 在事件和错误中保持可区分。
5. **Secret 不投影。** Secret 绝不进入 state、baggage、trace、canonical message 或 provider payload。
6. **不从环境猜测上下文。** Context 缺失就是错误；系统不会根据最近回调或最深活跃调用猜测。
7. **可见性不等于授权。** Tool exposure 与 metadata filtering 是人机工效控制，不能替代 preflight 与服务侧授权。
8. **执行状态不改写历史。** State delta 追加持久事实，不原地修改已投影 transcript，也不隐式改变 cache epoch。
9. **传播必须有界。** Metadata 数量、key/value 大小、state value、artifact page 与 operation payload 都有 host 上限。
10. **二级宿主可组合。** 所有可选 state、memory、credential、propagation 与 child policy 都能在不依赖 `loom-coding-agent` 的情况下替换或关闭。

错误映射必须明确：

- `StateConflict` 使用新增的领域无关 `ErrorKind::Conflict`，并设置 `details.code = "state_conflict"`；只有获取新的状态快照后才允许重试。
- `ContextLeaseExpired` 使用 `ErrorKind::Permission`，设置 `details.code = "context_lease_expired"`，并 fail closed。
- `DeadlineExceeded` 使用现有 `ErrorKind::Timeout`，设置 `details.code = "deadline_exceeded"`；`Cancelled` 保持现有 kind。
- `CredentialRequired` 与 `ConfirmationRequired` 是 `SuspensionRequest` variant，绝不是工具错误或 synthetic tool failure。

所有映射都保持现有 `LoomError.phase` 与 `LoomError.details` 约定。

---

## 13. Crate 责任与实施顺序

| Crate | 归属职责 | 二级宿主控制方式 |
| :--- | :--- | :--- |
| `loom-core` | Invocation/frame 身份、Context 视图（含轻量只读 `MiddlewareContext`）、纯 service-port、`OperationCommitPort` 与 state-accessor trait、state delta（`base_revision: CommitSeq`）/effect 契约、loop/tool/hook/middleware 传播、取消语义 | 注入 context factory 与 provider；零 I/O、零应用假设 |
| `loom-runtime` | Host/session/invocation 组装、具体类型化 service facade、`OperationCommitPort`（批量 intent / 逐调用 outcome 提交）、state overlay/merge/commit、command/job/compaction 接入 | 替换 factory/backend；关闭可选服务 |
| `loom-session` | 持久 state-delta 条目（`CommitSeq` revision）、原子 `Commit` 信封（`CURRENT_SCHEMA_VERSION = 2` 原地规整演进）与 branch replay | 选择 store 实现；可省略持久 state 服务 |
| `loom-artifacts` | Blob 实现与 scoped artifact adapter（`ScopedBlobStore` 演进为 `ScopedHandleReader`） | 替换或关闭 blob backend |
| `loom-compaction` | 感知 Context 的 compaction middleware/handler 传播与取消 | 替换 handler 或关闭 compaction，同时保留 invocation 身份 |
| `loom-ext` / `loom-ext-host` | ABI views、lease-aware service call、capability 与 generation enforcement | 自定义 adapter/service/scope policy，或不启用扩展 host |
| `loom-script` / `loom-ext-rpc` | 每次 invocation 的适配器传播与取消 | 可选 adapter；不使用 ambient authority |
| `loom-protocol` / `loom-app-server` | 原地规整演进 `PROTOCOL_VERSION = 1`：invocation 身份、必填 `execution`/`frame` 事件与交互关联、request cancellation、权威交互定位 | 自定义 backend 与 host 认证/策略 |
| `loom-app-client` | 消费 `SessionEventParams` 与交互上的一等 `execution`/`frame` 关联信息（内部事件载荷不变） | 自定义客户端或传输层 |
| `loom-subagent` | `ChildExecutionSpec` 与派生策略 | 替换/关闭 child service 与派生策略 |
| `loom-providers` | 消费 `ModelAttemptContext`；纯 wire 编码 | Provider 实现可替换，不持有执行服务 |
| `loom-coding-agent` | 参考宿主 state key、服务接线、联网搜索与委派示例 | 永远不是 harness 依赖 |

实施按以下顺序推进，每项行为变更都先加入会失败的回归测试：

1. **Core contracts。** 新增独立 execution 模块、invocation/frame 身份、受限视图、event envelope，并贯穿 loop、工具、hooks、middleware 与 permission interaction。
2. **Runtime state 与 services。** 加入 state overlay、确定性提交、持久 session delta、service facade，并覆盖 command、compaction、job 与 summarization。
3. **扩展边界。** Native、Lua、RPC 全部改为 per-call ABI context 与 lease，移除 ambient scope 恢复。
4. **App server 与 protocol。** 统一 `turn_id` 与 `invocation_id`，原地规整演进 `PROTOCOL_VERSION = 1`，加入一等必填的 `execution`/`frame` 关联字段、request cancellation 与权威交互关联。
5. **子 Agent 派生。** 实现 `ChildExecutionSpec`，移除 root-session scope 改写，执行 state/service/grant 隔离。
6. **端到端示例。** 通过联网搜索与二级宿主验证 credential、artifact、invocation state、cancel、resume 与显式模型投影。

新的 core execution 代码放在独立模块中，不继续扩张已接近仓库 1,000 行 ratchet 的文件。

---

## 14. 验证策略

测试保持确定性与离线，使用 `ScriptedProvider`、memory store、wiremock 与 fake propagator。

### Core contract 测试

- Preflight、permission、middleware、工具实现、after-hook 与事件观察到相同 invocation 与 parent lineage。
- 模型重试保持 model-call 身份，只递增 attempt；event envelope 通过 `ExecutionFrame` 区分不同 attempt。
- 并行工具获得隔离的 state overlay 与确定的 source-order 提交；同 key 写入冲突，不取决于完成顺序。
- 并行 batch 聚合多个 suspension，保留已完成 sibling 的结果，只提交一次已完成操作的 effects，丢弃挂起 attempt 的 overlay 以确保恢复后只提交一次，并在全部请求解析前不发起模型调用。
- 嵌套调用携带结构化 parent operation ID。
- Operation-local cancel 不会错误地把父 invocation 标记为取消。
- Middleware 不能改写执行身份；审批后的参数变化必须重新校验。

### Runtime 与持久化测试

- 一个工具写入 invocation state，后续工具可以读取；invocation teardown 后状态消失。
- Session state 在进程重建与 compaction 后保留，branch fork 只重放当前分支的 delta 路径。
- 校验失败与过期 revision 在任何持久写入前返回 `StateConflict`；独立 backend 间的 I/O 失败则报告为 partial batch commit，交由 host 恢复，而不是虚假宣称分布式原子性。
- Command、job、compaction 与 summarization 都携带显式 context 与真实 cancellation。

### 扩展与报文测试

- 共享 host 上的并发 native、Lua、RPC callback 不会跨 session 或 operation 串用身份。
- Service callback 必须提供有效 lease；未知 lease 与插件提交的权限声明 fail closed。
- Cancellation 与剩余 deadline 跨 RPC 传播时不创建新 root。
- App-server pending interaction 在取消后清理，并且只能对权威 session/operation 解析。

### 子 Agent 与二级宿主测试

- Child 获得新的 session/invocation state、收窄后的 policy、共享预算血缘，以及显式授予的 service/handle。
- 前台取消、后台脱离与 descendant cleanup 严格遵循配置矩阵。
- Grandchild 不传递继承 grant。
- 二级宿主无需 `loom-coding-agent` 即可替换或关闭 app/user state、memory、credential、propagator 与 child policy。
- 敏感执行状态与凭据绝不出现在捕获的 `ModelRequest` 中，除非 host 有意识地投影非敏感内容。

---

## 15. 刻意的设计取舍

1. **显式传播优先于 ambient 便利。** 通过 trait 与 request struct 传递 context 会增加签名变更，但能消除 last-writer-wins 归因和 task/thread/process 传播断点。
2. **独立视图类型优先于万能 Context。** 类型数量增加，但工具专属权限与只读约束由 Rust 类型系统保证。
3. **私有 overlay 与冲突错误优先于共享 last-writer-wins。** 并行工具不能随意覆盖同一个 key，但 replay 与调试保持确定性。
4. **类型化 scope 优先于字符串前缀。** Host 必须使用结构化 key，校验也无法通过命名技巧绕过。
5. **Opaque credential lease 优先于可序列化 auth state。** Resume 需要 broker，但 secret 不会成为 transcript 或 state 数据。
6. **新 child invocation 优先于共享父级暂存状态。** 父子数据传输必须显式使用 handle 与 manifest，这正是独立委派需要的隔离边界。
7. **小型 wire envelope 优先于序列化整个 Context。** 远程适配器必须通过受治理服务回调，但服务或权限图不会意外越过信任边界。
8. **Execution Context 与 Model Context 保持为两套系统。** 使用者需要理解两条投影路径，但运行时控制数据不会破坏 Token 预算或缓存稳定性。

执行上下文让每个操作可归因、每项服务能力可声明、每次状态转换可重放、每次子级派生默认收窄。上下文工程随后再决定：这些执行结果中的哪些非敏感内容，值得消耗模型的注意力。

## 参考资料

- [Google ADK：Agent Context](https://adk.dev/context/)
- [Google ADK：Session State](https://adk.dev/sessions/state/)
- [OpenAI Agents SDK：Context](https://openai.github.io/openai-agents-python/context/)
- [LangChain：Context](https://docs.langchain.com/oss/python/concepts/context)
- [LangGraph：Runtime](https://docs.langchain.com/oss/python/langgraph/runtime)
- [OpenTelemetry：Context Propagation](https://opentelemetry.io/docs/concepts/context-propagation/)
- [OpenTelemetry：Baggage API](https://opentelemetry.io/docs/specs/otel/baggage/api/)
- [gRPC：Deadlines](https://grpc.io/docs/guides/deadlines/)
- [gRPC：Cancellation](https://grpc.io/docs/guides/cancellation/)
- [gRPC：Metadata](https://grpc.io/docs/guides/metadata/)
