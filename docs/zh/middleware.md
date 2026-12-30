# `loom-harness` 的 Middleware 体系

[English](../middleware.md) | 中文

> 配套设计记录：[2026-12-23-middleware-system.md](../../.agents/notes/implemented/architecture/2026-12-23-middleware-system.md)
>
> 横切计划：[系统优化计划](system-optimization-plan.md) · 持久化：[会话持久化](session-persistence.md)
>
> 本文描述 0.1.0 整洁破坏性重构策略下的目标 middleware 架构（例如
> `Middleware::after_assistant_message` 这类遗留方法将被退役，而非保留为
> 永久垫片）。它与 [Hooks](hooks.md)、[Approval](approval.md)、
> [Execution Context](execution-context.md)、
> [Context Engineering](context-engineering.md) 互补。现有 `Middleware`
> 洋葱的形状是正确的，并且仍是唯一的环绕通知机制；本文把它的挂载点、
> 排序、限制、wire 协议和生命周期明确规定下来。

agent harness 有两种截然不同的拦截方式。要么在管线上提供一个*具名点*（观察、
变换、门控、认领一个值），要么允许一层*环绕一次调用*，决定底层操作是否执行、
何时执行、执行多少次。`loom-harness` 已经把前者（扁平 hooks）与后者
（`Middleware` 洋葱）分开。缺少的是 hooks 架构为扁平链带来的同等严谨：
封闭的环绕点目录、显式的上下文与取消、带硬性调用上限的可重复继续体、逐
attempt 的提交规则、确定性排序、跨运行时的统一类型化 wire schema，以及对
生效请求的可观测性。

---

## 1. 为什么 Middleware 需要自己的契约

当前 `Middleware` 暴露四个方法（`model_call`、`tool_call`、`compaction`、
`system_prompt`），外加一个线性的 `after_assistant_message` 回调
（[`middleware.rs`](../../crates/loom-core/src/middleware.rs)）。洋葱组合方式
是正确的，[`loom-runtime/src/middleware.rs`](../../crates/loom-runtime/src/middleware.rs)
中的 `MiddlewareStack` 也固定了内建 slot 顺序。在统一契约下，
`model_call` 使用 `Media -> Retry -> Compaction -> Budget -> Extension`，
`tool_call` 拥有 `OutputBudget -> Retry? -> Extension`，`compaction` 仅围绕
摘要使用 `Retry -> Extension`。仍存在五个缺口（第六个——原始
`CompactionMiddleware` 旁路——已在 `main` 上修复）：

1. **没有显式调用上下文。** middleware 方法只收到请求；取消、deadline、
   attempt 身份、执行 scope 与剩余预算都缺失或靠环境获取。
   `IsolatedMiddleware::model_call` 与 `compaction` 每次新建
   `CancellationToken::new()`
   （[`adapters.rs`](../../crates/loom-script/src/isolated/adapters.rs)），RPC
   middleware 无法传播共享 deadline。
2. **继续体语义是隐式且不一致的。** `ModelCallNext` 可重复调用
   （`Arc + Clone`），`ToolCallNext` 却是 `FnOnce`；没有任何东西限制重复
   `next` 次数、区分被放弃的 attempt 与被采纳的 attempt，也没有规定重试
   是否会重跑带副作用的工具。
3. **挂载点与排序的所有权被拆开。** `loom-core` 保存扁平的
   `Vec<Arc<dyn Middleware>>`；`loom-runtime` 按六变体 `MiddlewareSlot`
   排序；扩展永远按注册顺序位于最内层。没有 matcher、stage、`once`、
   scope 或快照计划，顺序不变量只存在于注释里。
4. **适配器漂移。** Lua middleware 接受临时拼凑的表 patch，还能改写工具参数；
   RPC middleware 使用 `phase: "request"` / `phase: "response"` 和
   `action: "continue" | "rewrite" | "short_circuit" | "error"` 与
   `wrap_response`
   （[`contributions.rs`](../../crates/loom-ext-rpc/src/adapter/contributions.rs)）。
   两个运行时对同一场景不会产生相同决策，RPC 也只暴露了 `model_call`。
5. **历史上的压缩旁路（已在 `main` 解决）。** `model_call` 上的
   `CompactionMiddleware` 此前直接调用原始 `next(request.clone())`，绕过了
   投影管线。在 `main` 上，它已经产出 `ModelEvent::ContextReplaced` 以重新
   进入 `RequestProjector`
   （[`loom-compaction/src/lib.rs`](../../crates/loom-compaction/src/lib.rs)，
   见 [Context Engineering](context-engineering.md)）。剩余的职责划分是：
   将主动阈值/溢出触发保留在 `model_call` 上，同时为摘要调用提供独立的
   `compaction` 环绕点。
6. **没有 attempt 级可观测性。** 一个 middleware 调用三次 `next` 最终只产生
   一条终态消息，没有链信息、被采纳 attempt、短路或缓冲开销的记录。

对生产级 agent harness 的调研表明，其他系统也正是在这些角落出问题：

| 外部教训 | 对本设计的结论 |
| :--- | :--- |
| LangChain `wrap_model_call` / `wrap_tool_call` 可零次、一次或多次调用 `handler`；被重试的 attempt 会丢弃先前的状态更新 | `next` 是类型化、可重复、带硬性调用上限的继续体；只有被采纳的 attempt 提交状态与可观察结果，被放弃的 attempt 仍计入 token 消耗。 |
| Microsoft Agent Framework、Semantic Kernel、Strands 记录了忘记 `next`、隐藏重试 span、hook 对重试调用只触发一次等问题 | attempt 计数与逐 attempt 上报是一等公民；hooks 只环绕被采纳的结果触发一次，逐 attempt 细节通过 attempt report 传递。 |
| Codex `PreToolUse` hooks 并发执行，block 取 OR、改写取最后完成者；其扩展拦截器仅覆盖响应且为 LIFO | 串行、全序的 middleware 链；没有并发改写竞争；请求与响应阶段都类型化并有文档。 |
| Claude Code 并行执行匹配 hooks 并按优先级合并决策；退出码失败默认 fail-open | middleware 永不并行；每个环绕点 fail-closed，不可配置为 fail-open。 |
| Pi 的工具链是替换而非环绕；provider 响应 hook 仅观察；重放依赖事务性边界编辑 | middleware 只拥有控制流；类型化请求/响应阶段保持可重放；事务性持久编辑留在 hooks 与 execution effects。 |
| Google ADK 首个非 `None` 返回会隐藏后续观察者；OpenAI 保持生命周期 hook 只观察，把阻断交给 guardrails | 决策是类型化的值，不用 truthiness；授权属于 policy/approval 而非 middleware；可观测性记录 middleware 之后的生效结果。 |
| LangChain PII 脱敏曾出现流式 token 未脱敏、trace 仍记录原文的问题 | 请求态覆盖层与持久状态是分开的类型；缓冲式响应拦截必须显式声明并上报，绝不静默。 |
| AgentScope 区分 Onion、Transformer、Tool source、Notification、Gate；NOOA 增加重入守卫；agent-kit 每次变更后都校验 | 五种 hooks dispatch 语义与 middleware 洋葱保持分离；参数每次改写后都重新校验；重入环绕受调用上限与 scope 约束。 |

---

## 2. Middleware 的位置

`loom-harness` 有四个拦截面。每个回答不同的问题，一个特性只属于其中一个：

| 表面 | 它回答的问题 | Dispatch | 示例 |
| :--- | :--- | :--- | :--- |
| **Hooks**（[Hooks](hooks.md)） | "这是具名点上的一个值；请观察、变换、门控或认领它。" | `Notify`、`Transform`、`Gate`、`Claim`——扁平、串行、固定点 | prompt 塑形、上下文注入、工具预检门、压缩否决、生命周期事件 |
| **Middleware**（本文） | "环绕这次调用；决定操作是否执行、何时执行、执行多少次，以及采纳哪个结果。" | `Around`——洋葱，首注册者最外层，显式 `next` | 重试、回退、缓存、短路、超时、流包装、模型/工具替换 |
| **Policy / Approval**（[Approval](approval.md)） | "此操作是否被授权；被批准的精确动作是什么？" | 确定性规则 + 审批挂起 | 权限规则、命令/路径 scope、参数摘要审批绑定 |
| **Execution Context**（[Execution Context](execution-context.md)） | "谁在执行，以何种身份、取消、deadline、服务与状态执行？" | 显式上下文传播 | invocation/attempt 身份、scoped 状态、effects、服务 |

防止这些表面互相重叠的规则：

1. **线性变换是 hooks，不是 middleware。** 如果一层恰好调用一次 `next`，
   它属于对应的 `Transform` hook 点（`prompt.assemble`、`context.transform`、
   `model.request`、`tool.before`、`tool.after`、`compact.before`）。
   middleware 只用于单次调用链无法表达的控制流。
2. **授权是 policy/approval，不是 middleware。** 对工具而言，middleware 在
   预检与权限门之后运行，且永不改写已批准的工具参数或执行身份。它只能以
   附带 provenance 的类型化结果短路执行，且 provenance 对循环可见。
3. **持久变更由 hooks、execution effects 或 core 端口完成，不由
   middleware 完成。** middleware 只操作拥有的请求/attempt 值，永不写规范
   transcript、session JSONL、context epoch 或扩展状态。持久操作预写
   （`OperationIntent` / `OperationOutcome`）位于循环/批次边界调用的
   `OperationCommitPort` 上（在任何同级工具执行前按 assistant 源顺序写入
   全部批次 intent，各调用落定时写入 outcome；见
   [会话持久化](session-persistence.md)），绝不放在 `tool_call`
   middleware 内。
4. **没有并行 middleware，也没有 fail-open middleware。** 环绕点串行且
   fail-closed；活性来自显式 fallback middleware 或宿主直接省略 middleware，
   绝不来自静默跳过失败层。
5. **一次操作只有一类拦截。** 一个特性不会在同一逻辑点同时拥有 hook 与
   middleware；下方目录把每个环绕点映射到唯一的可调用操作。

### 在请求管线中的位置

[Hooks](hooks.md#5-请求管线中的-hook-点) 与
[Context Engineering](context-engineering.md) 的统一投影管线将 middleware
放在 `next` 有意义的调用点：

```mermaid
flowchart TD
    Proj["RequestProjector + 扁平 hooks: context.transform, context.inject, model.convert, model.request"] --> MW["model_call middleware 洋葱"]
    MW --> Stream["provider.stream()（单次 attempt）"]
    Stream --> Resp["model.response hook（被采纳的完整 Message）"]
    Resp --> Pre["工具预检：校验、tool.before、权限门"]
    Pre --> TMW["tool_call middleware 洋葱"]
    TMW --> Body["工具主体（单次 attempt）"]
    Body --> After["tool.after hook（被采纳结果）"]
    Gate["compact.before Gate"] --> CMW["compaction middleware 洋葱"]
    CMW --> Summ["compact.summary claim 或默认摘要器"]
    Summ --> CompactNotify["compact.after / compact.failed Notify"]
    PA["prompt.assemble hook"] --> SMW["system_prompt middleware 洋葱"]
    SMW --> Prompt["最终 SystemPrompt"]
```

middleware 必须保持的排序不变量：

- `model_call` middleware 在请求投影 hooks 与 `model.request` /
  `before_provider_request` **之后**、provider 调用**之前**运行；终态
  `Message` 在进入 transcript 前仍要经过 `model.response` hook。
- `tool_call` middleware 在串行预检（参数强制转换、schema 校验、
  `tool.before`、重新校验、fail-closed 权限/审批门）**之后**、工具主体
  **之前**运行；`tool.after` 只对被采纳结果运行一次。
- `compaction` middleware 只环绕摘要操作。持久历史替换与重投影属于 `Agent`
  的重投影循环与 `RequestProjector`（[Context Engineering](context-engineering.md)）；
  任何 middleware 不得用原始 `next(request)` 绕过投影器。
- `system_prompt` middleware 环绕最终 prompt 值；普通 section 变换留在
  `prompt.assemble`。

---

## 3. 环绕点目录

目录是封闭的。新增环绕点必须对应单次调用链无法表达的具体操作，并在
`loom-secondary-host` / `loom-embed` 提供次级宿主证明。

| 点 | 环绕对象 | 请求视图 | 响应 | `next` 重复 | 内建 slot 顺序（由外到内） |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `model_call` | 一次 provider 流式 attempt | `ModelRequest`（含 `ModelAttemptContext`） | `ModelStream` | 仅宿主 retry/fallback middleware，有上限 | `Media -> Retry -> Compaction -> Budget -> Extension` |
| `tool_call` | 一次工具主体调用 | 已批准的 `ToolCallContext`（参数不可变） | `ToolResult` | 仅宿主显式开启、幂等/只读工具、有上限 | `OutputBudget -> Retry? -> Extension` |
| `compaction` | 一次摘要调用 | `Vec<Message>` 准备视图 | `Result<String, LoomError>` | 仅宿主 retry/fallback，有上限 | `Retry -> Extension` |
| `system_prompt` | 最终 prompt 装配值 | `SystemPrompt` | `Result<SystemPrompt, LoomError>` | 单次调用（宿主缓存/回退除外），有上限 | `Extension` |

### 3.1 `model_call`

- **输入**是投影 hooks 之后的完整 `ModelRequest`，包括 tools、`system`、
  messages、`ephemeral_tail`、params，以及由
  [Execution Context](execution-context.md) 提供的 `ModelAttemptContext`。
- **输出**是 `ModelStream`。middleware 可以改写请求、调用一次 `next`、包装或
  过滤返回的流，或以合成流短路。合成流必须结构完整：以恰好一个终态
  `ModelEvent::Message` 或 `ModelEvent::Error` 结束，并遵守取消令牌。
- **改写仅限请求态且须重新校验。** 修改 `messages`、`tools`、`system`、
  `params` 或 `ephemeral_tail` 只影响本次 attempt；永不持久到规范历史，永不
  改变执行身份。出站请求头独占归属于 `model.headers` hook，绝不属于
  `model_call` middleware。若 `model_call` middleware 在 `model.request`
  之后改写了 `model`、`tools` 或 `messages`，运行时必须重新运行 catalog
  校验与最终门控摘要校验，使 middleware 无法绕过 `model.request`（堵住
  门控后 TOCTOU）。
- **重试所有权保持单一。** `RetryMiddleware` 仍是 provider 调用周围的唯一
  重试所有者，并保持其不变量：只有首个非元数据 `Error` 且尚未发出内容、
  分类为可重试时才重试；退避期间取消产生 `RetryEnd(cancelled)` 与 cancelled
  错误。其他宿主 middleware 可以申请宿主授予的 `allow_multiple_next` 能力；
  扩展 middleware 不可。
- **流处理模式**按注册声明：
  - `passthrough`——原样转发下游流；
  - `wrap_stream`（仅进程内 Rust）——返回变换后的流；middleware 必须通过
    丢弃上游流来传播取消；
  - `requires_complete_response`——宿主先缓冲完整终态响应再调用 middleware；
    TTFT 开销会被上报，绝不静默。
- **周边 hooks：** 投影 hooks 与 `model.request` 在洋葱之前运行；
  `model.response` 运行于被采纳的终态 `Message`；逐 attempt 观察使用
  `model.attempt_start` / `model.attempt_end` notify hooks（或 attempt report），
  被放弃的 attempt 永不追加到历史。

### 3.2 `tool_call`

- **输入**是已批准的 `ToolCallContext`：call id、工具名、已校验参数、origin、
  审批摘要、取消与执行上下文。参数在 middleware 内不可变。参数改写属于
  `tool.before`，因为任何改写都必须按规范参数摘要重新解析、重新校验、重新
  审批；允许 middleware 在审批后改写会重新打开 approval 系统刚堵上的 TOCTOU
  漏洞。
- **输出**是 `ToolResult`。进程内 Rust 宿主 middleware（例如
  `OutputBudgetMiddleware`）可以短路、包装或修改被采纳结果，并让调用超时。
  `tool_call` 上的扩展 wire middleware（Lua/RPC）严格仅限调用前
  （`Proceed | ShortCircuit | Error`）；执行后的工具结果改写归属于
  `tool.after` hook（第 6.2 节）。
- **重试与副作用。** 扩展 middleware 只允许单次调用。只有宿主授予
  `allow_multiple_next` 且工具可安全重复（`idempotent_hint` 或
  `read_only_hint`，由宿主核验），宿主 middleware 才能多次调用 `next`；
  否则第二次调用在结构上被拒绝。工具重试属于宿主策略，绝不属于不受信任的
  扩展。
- **短路 provenance。** 短路结果标记为 `synthetic` 并带 middleware 名。它不
  运行工具主体，因此跳过 `tool.after`，但仍发出正常的终态工具通知，以保持
  call/result 配对与 UI 状态一致。
- **周边 hooks：** 预检与 `tool.before`（含重新校验与权限）在洋葱之前运行；
  `tool.after` 只对被采纳结果运行一次；来自主体的 `tool.progress` 通知原样
  流过。

### 3.3 `compaction`

- **输入**是准备好的 `Vec<Message>` 视图；**输出**是摘要字符串。该点服务于
  摘要调用周围的重试、回退模型选择、缓存与自定义摘要控制流。
- **hook 协作：** `compact.before`（`Gate`）在洋葱之前运行并可取消本次压缩；
  `compact.summary`（`Claim`）在终态摘要器处被查询，因此 middleware 能环绕、
  重试或绕过它；`compact.after` / `compact.failed` 通知在被采纳结果之后
  触发。
- **持久替换在 middleware 之外。** middleware 返回摘要；调用方
  （compaction handler / projector）负责包含式 `first_kept_entry_id` 与
  epoch 提升的持久转换。任何 middleware 不得直接替换历史。

### 3.4 `system_prompt`

- **输入与输出**是 `SystemPrompt` 值；失败 fail-closed。该点仅服务于环绕
  控制流（宿主 prompt 缓存、回退装配）；section 变换留在 `prompt.assemble`
  （`Transform`）。
- 它环绕 `prompt.assemble` hooks 之后产生的终态 prompt 值。middleware 可以
  短路或调用一次 `next`（宿主缓存/回退可在上限内重复调用）；永不修改
  transcript。

### 3.5 刻意不设 Around 的候选点

| 候选点 | 为何不设 Around | 需求归属 |
| :--- | :--- | :--- |
| `run` / `turn` | 循环是流而不是可重复调用；强制继续是有界动作而非重试 | Hooks `turn.end`（`ForceContinue`，有上限）、`run.before_settle` / `run.settled`、`input.claim` |
| 独立的 `stream` 点 | 流是 `model_call` 的响应类型；单独设点会重复请求/attempt 上下文 | `model_call` 流模式（`wrap_stream`、`requires_complete_response`） |
| `input` | 输入消费是认领与变换，不是可重复调用 | `input.transform` / `input.claim` hooks |
| `provider_request` | wire 塑形是固定管线位置上的 fail-closed 变换/门 | `model.request` hook（`before_provider_request`） |
| `subagent` | 委派是带子运行时的生命周期，不是进程内调用包装 | `subagent.*` hooks 与子代理结果契约 |
| `summarizer` | 与 `compaction` 是同一操作的另一个名字 | `compaction` |

---

## 4. 上下文、继续体、Attempt 与提交语义

### 4.1 `MiddlewareContext`

每个 middleware 方法都收到一个轻量只读视图，指向活跃的
[Execution Context](execution-context.md)，并携带点位元数据与 `Next` 调用
预算——绝不复制第二份 `cancel`、`deadline` 或 `attempt` 载体：

```rust
pub struct MiddlewareContext<'a> {
    pub execution: &'a ExecutionRef,         // session、invocation、branch；middleware 不可改写
    pub control: &'a ExecutionControl,       // cancel、deadline、budget、trace 的唯一事实来源
    pub attempt: Option<&'a ModelAttemptContext>, // 仅 model_call 存在；按 attempt 派生
    pub point: MiddlewarePoint,
    pub next_budget: u32,                    // 此注册剩余的 Next 调用预算
}
```

接收请求/响应值的 middleware 将其保留为第一个参数；`system_prompt`、
`compaction` 及任何新点显式接收 `&MiddlewareContext`
（[Execution Context §7.2](execution-context.md)）。执行身份、审批摘要、
取消与 deadline 均是对活跃 Execution Context 的只读借用。

### 4.2 类型化 `Next`

`next` 变为类型化、可克隆的继续体，而不是原始回调别名：

```rust
pub struct Next<Req, Resp> { /* point、attempt 计数器、调用上限、上下文 */ }

impl<Req, Resp> Next<Req, Resp> {
    pub async fn call(&mut self, request: Req) -> Resp;
    pub fn attempts(&self) -> u32;
    pub fn remaining(&self) -> u32;          // 剩余调用预算
    pub fn context(&self) -> &MiddlewareContext;
}
```

- `call` 递增 attempt 计数器，派生下一个 `ModelAttemptContext` / 操作 attempt，
  发出 attempt span，并强制注册的 `max_next_calls` 上限。超出上限返回该点的
  类型化限制错误；绝不 panic，也绝不静默重复。
- 支持零次（短路）、一次（透传或包装）、多次（仅宿主授予）调用 `next`，
  使环绕契约跨各点统一。
- `next` 与所属注册绑定认证：middleware 不能复用其他层的继续体，也不能绕过
  剩余链。

### 4.3 Attempt、采纳与提交

- **被采纳 attempt 规则。** 只有 middleware 返回其响应的 attempt 才可观察：
  其终态 `Message` 进入 transcript、触发 `model.response` 并更新
  `ContextReport`；其 `ToolResult` 运行 `tool.after`；其摘要由 compaction
  handler 持久化。
- **被放弃的 attempt 仍计入消耗。** 每个 attempt 的 provider usage 都记录到
  共享预算/用量账本，并作为 attempt 遥测上报，重试无法隐藏 token 开销。
- **无部分状态泄漏。** middleware 永不写持久状态；请求是拥有值，被放弃的
  attempt 无法把半应用的修改留给被采纳 attempt 或规范日志。维护缓存或计数器
  的宿主 middleware 必须按 attempt 键控，或仅在采纳时提交；运行时在 attempt
  report 中提供采纳/放弃信号。
- **仅请求态投影。** `model_call` 与 `system_prompt` 改写都是临时值。持久
  动作（注入条目、强制继续、编辑会话状态）留在 hooks 与 execution effects，
  并遵循各自的 provenance 规则。

### 4.4 取消、Deadline 与超时

- 每次 middleware 调用都收到 invocation/attempt 子令牌以及来自
  `ExecutionControl` 的剩余 deadline。宿主编排围绕进程内 await 对令牌做
  select；provider 流与工具主体已遵守取消。
- Lua 与 RPC 适配器同时收到由令牌派生的取消和以时长序列化的剩余 deadline。
  放弃时（超时或父取消），适配器**总是**为在途 middleware 调用发送
  `$/cancel`，与 hooks 契约一致。
- middleware 超时对该点 fail-closed；派生工作的进程内 Rust middleware 必须
  自行在取消时停止（宿主无法杀死线程），适配器则跨进程边界执行 deadline
  并丢弃迟到响应。
- 请求被移动进 `next`，超时的 middleware 无法继续修改共享请求值；共享内部
  状态由 middleware 自负其责，并由其声明的 scope 覆盖。

---

## 5. 注册、排序与生命周期

### 5.1 注册描述符

```rust
pub struct MiddlewareRegistration {
    pub name: String,                    // 每点唯一；用于追踪、归责、按名禁用
    pub point: MiddlewarePoint,          // 封闭目录
    pub slot: MiddlewareSlot,            // 宿主分配；扩展获得扩展 slot
    pub stage: i32,                      // 默认 0；同一 slot 内越小越先运行
    pub matcher: Option<MiddlewareMatcher>, // 宿主求值的谓词
    pub max_next_calls: u8,              // 受点上限与宿主策略钳制
    pub stream_mode: StreamMode,         // passthrough | wrap_stream | requires_complete_response
    pub scope: ScopeId,                  // 宿主、会话、扩展 generation、命名组
}
```

### 5.2 排序

- 排序是全序键：`(slot_order, stage, registration_seq)`，并列按 FIFO。刻意
  不提供 `before: <name>` / `after: <name>` 约束；按名字相对插入会带来排序
  怪癖，且无法跨运行时移植。
- **Slot 顺序由宿主拥有。** 内建 middleware slot 编码不可被插件重排的组合规则
  （例如媒体解析在重试之前，使媒体错误永不重试；重试在预算之外，使重试调用
  处于同一预算内；输出预算在扩展工具包装之内）。扩展注册被限制在宿主暴露的
  扩展 slot 与 band 中，不能请求高于宿主上限的 slot。
- **内建替换。** 高优先级层中的同名注册（如今 Lua/package 覆盖内建）确定性地
  替换内建并继承其 slot 位置；其他扩展留在扩展 band，按
  `(stage, registration_seq)` 排序。内建名保留；非替换冲突在加载时失败。
- **每点顺序示例（`model_call`）：**
  `Media (-200) -> Retry (-100) -> Compaction (-50) -> Budget (0) ->
  Extension (100)`；`OutputBudget` 严格属于 `tool_call`
  （`OutputBudget -> Retry? -> Extension`），`compaction` 仅环绕摘要
  （`Retry -> Extension`）。宿主可按名禁用或新增宿主 slot，但不能把扩展移到
  `Media` 之上。

### 5.3 Matcher

- matcher 是基于类型化事实的封闭、宿主求值谓词；不匹配的调用永不派发到
  Lua 或 RPC。
  - `tool_call`：工具名、namespace 与注解派生事实（复用 `loom-policy` glob：
    `read_only_hint`、`idempotent_hint`、`destructive_hint`、
    `shell_command_arg`、`path_arg`）。
  - `model_call`：provider id 与 model id（可选）；不支持参数级载荷表达式。
  - `compaction` / `system_prompt`：无 matcher（单一可调用操作）。
- 拒绝任意对消息载荷的正则和参数级表达式语言：它们在无法解析时 fail-open，
  还会迫使每个事件跨运行时边界。

### 5.4 快照、Scope 与 Generation

- 注册变更编译为不可变的逐点派发计划。每次派发持有快照；派发中注册或撤销
  只影响后续派发。
- 注册返回幂等的 `Subscription`。scope 在 reload、会话结束或 RPC 连接死亡时
  批量撤销。middleware 不提供 `once`：环绕是会话或 generation 级行为，不是
  一次性事件。
- 扩展 generation 直接映射到计划：reload 原子换入计划；持有旧 generation 的
  回调或继续体以 `stale extension generation` 失败；缺失能力要求在加载时
  fail-closed。
- **禁用开关。** 宿主级禁用（`without_extensions`、
  `[extensions] enabled = false` 或逐名 middleware 配置）在计划编译前过滤
  注册。被禁用的扩展 middleware 不会被构造也不会被调用；按名禁用的进程内
  宿主 middleware 被跳过且不调用其方法。

---

## 6. Lua 与 RPC 扩展的类型化 Wire 协议

现有临时载荷（Lua 表 patch，可带可选 model/messages/params 键；RPC
request/response 阶段加 action 字符串与 `wrap_response` 布尔）替换为两个
运行时共享的一套类型化 schema。

### 6.1 支持的扩展点

扩展可以跨 wire 为 **`model_call`** 与 **`tool_call`** 注册 middleware。
`system_prompt` 与 `compaction` 的环绕行为保留为进程内 Rust 宿主 middleware；
扩展通过 `prompt.assemble` 塑形 prompt，通过 `compact.before` /
`compact.summary` 参与压缩。不支持的点和流模式在 RPC 握手/加载时被拒绝，
不会在运行时被忽略。

### 6.2 决策类型

类型化的逐点 serde 枚举镜像 hooks 决策协议；同一组类型序列化为 Lua 表与
RPC JSON：

```rust
pub enum ModelCallDecision {
    Proceed { request: Option<ModelRequestPatch> }, // 沿链继续
    ShortCircuit { message: Message },              // 合成终态响应
    Error { error: WireError },                     // 类型化失败，fail-closed
    // 仅完整响应阶段：
    Accept,
    Replace { message: Message },
}

pub enum ToolCallDecision {
    Proceed,
    ShortCircuit { result: WireToolResult },        // 合成，带 provenance
    Error { error: WireError },
}

pub enum StreamMode { Passthrough, RequiresCompleteResponse } // wrap_stream 仅限 Rust
```

- `ModelRequestPatch` 是类型化、逐字段替换（model、system、messages、tools、
  params），不是任意 JSON merge。出站请求头独占归属于 `model.headers`。
  改写 `model`、`tools` 或 `messages` 会在派发前重新运行 catalog 校验与
  最终门控摘要校验。
- `tool_call` wire middleware 严格仅限调用前（`Proceed | ShortCircuit |
  Error`）：载荷携带不可变的已批准工具名/参数，绝不接受参数改写或响应阶段
  变异。执行后的工具结果改写归属于 `tool.after`（只有进程内 Rust 宿主
  middleware，如 `OutputBudgetMiddleware`，才包装 `ToolResult`）。扩展返回
  参数改写或响应 patch 属于协议错误。
- 完整响应拦截显式声明（`RequiresCompleteResponse`）：宿主缓冲终态响应、
  调用响应阶段，并记录缓冲/TTFT 开销。仅改请求的 middleware 永不缓冲。
- 扩展 middleware 的 `max_next_calls` 为 **1**；多次调用重试/回退只允许宿主
  在进程内 Rust middleware 授予。这保持单一重试所有者不变量，并让扩展行为
  确定。

### 6.3 循环与取消

- 宿主 → 扩展：类型化 `middleware/<point>` 请求，带载荷、scope、attempt
  索引、剩余 deadline、取消关联 id 与流模式。
- 扩展 → 宿主：类型化决策加可选响应阶段标记。宿主校验决策、应用它，并返回
  一个类型化结果。
- 取消：扩展收到取消通知（RPC 上为 `$/cancel`，Lua 中为取消令牌），宿主在
  放弃时总是发送。被取消调用不产生被采纳结果。
- Lua 与 RPC 对同一场景使用同一 `MiddlewareDescriptor` / 注册 schema 与类型化
  枚举，产生逐字节相同的决策。

### 6.4 能力与信任

- `middleware:register` 仍是基础授予，并由 manifest 声明的数据面能力在加载
  时增强并强制执行：
  - `model:request`——检查/修改模型请求字段（默认不授予，包含捆绑扩展）；
  - `tool:intercept`——拦截已批准的工具调用（独立于 `context:read`）；
  - `context:read`——查看载荷中的会话内容。
- 能力要求在加载时 fail-closed；不支持的声明属于加载错误；缺失能力阻断注册，
  而非降级行为。
- 项目层扩展携带覆盖脚本内容与注册参数的 definition hash；hash 变化重新触发
  信任审查，叠加在 `trust_project` 之上。用户层扩展按其安装即受信任。
- middleware 获得绑定 generation 的 scope 令牌；来自旧 generation 的回调、
  `next` 继续体句柄与缓存载荷都会被拒绝。

---

## 7. 失败、超时、限制与可观测性

### 7.1 失败映射

所有环绕点 fail-closed。middleware 错误与 panic 是分开的通道：`Err` 是失败
的层，返回值是答案。

| 点 | middleware 错误 | middleware panic | 短路 |
| :--- | :--- | :--- | :--- |
| `model_call` | 带阶段的终态 `ModelEvent::Error`；外层 retry/fallback 可处理，否则运行以 `error` 结束 | 被守卫：`AgentEvent::Error` kind `internal`；运行以 `error` 结束 | 结构完整的合成流；`model.response` 仍对其终态 `Message` 运行 |
| `tool_call` | 带阶段 `Middleware` 的错误 `ToolResult`（对模型可见的清洗文本）；循环继续 | 被守卫：`AgentEvent::Error` kind `internal`；运行以 `error` 结束 | 带 provenance 的合成结果；跳过 `tool.after`；发出终态工具通知 |
| `compaction` | fail-closed：`compact.failed` 通知，压缩中止，进入调用方错误路径 | 被守卫的运行错误 | 摘要返回调用方；持久转换仍由调用方负责 |
| `system_prompt` | fail-closed：prompt 装配错误，运行不发起模型调用 | 被守卫的运行错误 | 返回值；无持久变更 |

### 7.2 限制与取消

- **逐注册超时**（可选，宿主钳制）加上 `MiddlewareContext` 中的共享点
  deadline。后续层看到剩余预算，永远不会获得全新的完整超时。
- **`max_next_calls`** 每注册，受点与宿主上限钳制。默认：`model_call` 宿主
  retry/fallback 3，扩展 1；`tool_call` 输出/扩展 1，宿主幂等重试 2；
  `compaction` 2；`system_prompt` 1。结构化错误携带点、注册名与上限。
- **取消**通过 `next`、流（丢弃即取消上游）、工具主体、Lua 子令牌与 RPC
  放弃时 `$/cancel` 传播。取消后仍持有工作的 middleware 必须在返回前停止。
- **无熔断，无 fail-open。** 与 `Notify` hooks 不同，middleware 永不因重复
  出错被跳过；损坏的层在该点失败。需要活性的宿主组合显式 fallback 或省略
  该层。

### 7.3 可观测性

- 每次调用，运行时记录一个 `MiddlewareReport`（存入 `ContextReport` 或作为
  tracing/诊断数据发出；只含 hash 与计数，绝不含消息正文）：

```rust
pub struct MiddlewareReport {
    pub point: MiddlewarePoint,
    pub chain: Vec<String>,             // 实际运行的有序层名
    pub next_calls: u32,                // 对内侧链的调用次数
    pub adopted_attempt: Option<u32>,   // 被采纳结果所属 attempt
    pub short_circuited_by: Option<String>,
    pub buffered: bool,                 // requires_complete_response 生效
    pub ttft_cost_ms: Option<u64>,
    pub error: Option<WireError>,       // 类型化失败摘要
    pub cancelled: bool,
}
```

- Tracing spans：`middleware.call`（每次进入，`model.call` / `tool.call` 的
  子 span），带 attempt 字段 `middleware.attempt`、`middleware.adopted`、
  `middleware.next_calls`，以及短路与失败的事件字段。
- Notify hooks `model.attempt_start` / `model.attempt_end` 用 frame 身份上报
  每次 provider attempt（含被放弃者）；终态 `model.response` / `model.call_end`
  仍只针对被采纳 attempt。工具通知仍按调用；重试的工具主体通过 attempt span
  与被采纳结果可见。
- 载荷捕获遵循 trace 策略（省略/脱敏白名单）；可观测性记录生效的 middleware
  之后请求摘要，而非原始消息正文。

---

## 8. 内建 Middleware 与所有权

### 8.1 现有内建到目标模型的映射

| 当前实现 | 点 | Slot | 目标行为 |
| :--- | :--- | :--- | :--- |
| `MediaMiddleware` / `DynamicMediaMiddleware`（可选 `loom-runtime`，目前位于 [`media.rs`](../../crates/loom-coding-agent/src/media.rs)、[`host/hooks.rs`](../../crates/loom-coding-agent/src/host/hooks.rs)） | `model_call` | `Media`（最外层） | 在重试前**仅**解引用 `MediaSource::Artifact -> Base64`，使 artifact 解析错误永不重试。模型媒体能力与协议上限校验位于 `loom-providers` 请求边界（在网络 I/O 前以 `UnsupportedMedia` fail closed）。 |
| `RetryMiddleware`（[`retry.rs`](../../crates/loom-core/src/retry.rs)） | `model_call` | `Retry` | 唯一重试所有者；对首个非元数据、未输出内容、可重试的错误运行；接收取消与 attempt 账本；保留 `RetryEnd` 语义。 |
| `CompactionMiddleware`（[`loom-compaction/src/lib.rs`](../../crates/loom-compaction/src/lib.rs)） | `model_call`（+ 用于摘要器的 `compaction`） | `model_call` 上的 `Compaction`；`compaction` 上的 `Retry -> Extension` | **`main` 上已无原始旁路：** `model_call` 上的 `CompactionMiddleware` 驱动主动阈值/溢出触发，并产出 `ModelEvent::ContextReplaced` 以重新进入 `RequestProjector`（[Context Engineering](context-engineering.md)）。独立的 `compaction` 环绕点仅环绕摘要调用（配合 `compact.before` / `compact.summary` hooks）。 |
| `BudgetMiddleware`（[`budget.rs`](../../crates/loom-coding-agent/src/budget.rs)） | `model_call` + 用量账本 | `Budget` | 提醒注入保持为请求改写；用量记录与耗尽检查从线性 `after_assistant_message` 移到被采纳 attempt 用量路径 / `model.response` hook。 |
| `OutputBudgetMiddleware`（[`loom-artifacts/src/lib.rs`](../../crates/loom-artifacts/src/lib.rs)） | `tool_call`（严格；绝不挂在 `model_call`） | `OutputBudget` | 包装被采纳工具结果的进程内 Rust middleware；artifact receipt 与 `ContextHandle` 保留是结果契约的一部分；宿主可选。 |
| `IsolatedMiddleware`（[`adapters.rs`](../../crates/loom-script/src/isolated/adapters.rs)） | Lua 桥接 | `Extension` | `model_call` / `tool_call` 的类型化 wire 决策；无参数改写；真实取消令牌与 deadline；缓冲响应模式；按 generation scope 绑定。 |
| `RpcAbiMiddleware`（[`contributions.rs`](../../crates/loom-ext-rpc/src/adapter/contributions.rs)） | RPC 桥接 | `Extension` | 与 Lua 相同的类型化 schema 与决策类型；放弃时 `$/cancel`；握手时拒绝不支持的点。 |
| `SystemPromptCaptureMiddleware`、`ModelRequestCaptureMiddleware`（[`session/build.rs`](../../crates/loom-runtime/src/session/build.rs)） | `system_prompt` / `model_call` | 宿主诊断 slot | 诊断捕获，仅宿主，按需启用；在 trace 策略下记录摘要/生效请求。 |
| `MarkerMiddleware` / `CountingMiddleware`（测试、次级宿主） | 测试 | 测试 slot | 用于在不依赖 `loom-coding-agent` 的情况下证明启用/替换/禁用与排序。 |

作为 middleware 方法的 `Middleware::after_assistant_message` 退役；它是扁平的
响应后观察/变换。用量记录属于 attempt 账本，其他消费者使用 `model.response`
Transform hook 或 `model.call_end` Notify hook。

### 8.2 Crate 所有权与次级宿主组合

| 层 / Crate | 拥有的职责 | 次级宿主启用 / 替换 / 禁用 |
| :--- | :--- | :--- |
| `loom-core` | `Middleware` trait、`MiddlewareContext`、类型化 `Next`、逐点 `MiddlewareRegistry`/快照计划、attempt/采纳契约、限制、fail-closed/panic 隔离、相对预检/权限/hooks 的顺序；零 I/O | 默认为空注册表；每点可选；无 coding-agent 概念或工具名 |
| `loom-compaction` | `CompactionHandler`、`CompactionMiddleware`（`model_call` 上的 `ModelEvent::ContextReplaced` 触发）、摘要契约与 `compaction` 环绕点集成 | 替换 handler/summarizer；禁用 compaction middleware |
| `loom-artifacts` | `OutputBudgetMiddleware` 作为可选 `tool_call` middleware（绝不挂在 `model_call`）与 `ContextHandle` receipt | 省略 middleware 或将 `output_budget_chars = None` |
| `loom-providers` | 请求边界处的媒体能力与协议上限校验（网络 I/O 前以 `UnsupportedMedia` fail closed） | 通过目录 `ModelInfo` 替换或配置 |
| `loom-runtime` | `MiddlewareSlot` 宿主 slot 目录、可选 `MediaMiddleware`（仅 `Artifact -> Base64` 解引用）、按 `(slot, stage, seq)` 编译 `MiddlewareStack`、matcher、逐点预算/限制、快照计划、扩展 generation scope、`MiddlewareReport`、Lua/RPC 贡献接线、`ModelAttemptContext` 传播 | 宿主配置 slot/限制/按名禁用；省略或替换扩展桥接；禁用开关不构造适配器 |
| `loom-ext` | 共享类型化 middleware ABI：注册描述符、决策枚举、`WireError`、`StreamMode`、能力（`middleware:register`、`model:request`、`tool:intercept`、`context:read`）、definition-hash 信任钩子 | 纯零 I/O ABI；宿主自行实现或绕过适配器 |
| `loom-script` | 基于共享 schema 的 Lua middleware 适配器：类型化表、取消令牌、deadline、generation scope、有界载荷 | feature 门控 `scripting`；宿主禁用时不构造 Lua VM 适配器 |
| `loom-ext-rpc` | RPC middleware 适配器：类型化 JSON、请求/响应阶段、放弃时 `$/cancel`、握手点/模式校验 | 可选适配器；宿主禁用时不构造进程 |
| `loom-coding-agent` | 通过 `MiddlewareStack` 注册宿主 middleware（预算、压缩驱动、输出预算）及可选的 `loom-runtime` `MediaMiddleware`；配置默认 slot/限制；无 harness 级假设 | 仅参考宿主；harness crates 永不依赖它 |
| `loom-secondary-host` / `loom-embed` | 测试在不依赖 `loom-coding-agent` 的情况下启用、替换、完全禁用每个 middleware 点，以及排序、限制、取消、Lua/RPC 等价性 | 纯 harness 证明面 |
| `loom-testing` / `loom-evals` | 脚本化 provider 的 middleware 场景、attempt/采纳断言、缓冲 TTFT 上报断言 | 确定性离线验证 |

### 8.3 跨 harness 的组合规则

- **子代理**通过与 hooks 和权限相同的派生路径继承父级生效 middleware 栈与
  slot 上限；子派生只收窄（绝不扩大）middleware 能力与限制。
- **扩展 reload** 随扩展 generation 原子换入 middleware 计划；旧 generation
  回调失败；会话级 middleware 状态在 reload/switch 时重置。
- **禁用开关**优先于注入与预加载的 middleware：被禁用的 middleware 不被构造
  也不被调用，管线表现得如同该层不存在。

---

## 9. 示例轨迹

### 9.1 带采纳 attempt 记账的重试

```text
model_call 链: Media -> Retry -> Compaction -> Budget -> Extension("cache")
1. Media 仅解引用 MediaSource::Artifact -> Base64（artifact 解析错误不重试）；provider 边界在网络 I/O 前校验媒体能力。
2. Retry 调用 next -> Compaction 检查阈值/溢出（仅在需要时发出 ContextReplaced）-> Budget 注入提醒 -> Extension 缓存未命中 -> provider attempt 0
3. Attempt 0 以可重试 Error 结束（未发出内容）。RetryMiddleware 分类，在可取消退避计时器上等待。
4. Retry 再次调用 next -> Extension 未命中 -> provider attempt 1 -> 终态 Message
5. 被采纳 attempt = 1。model.response 运行于该 Message。用量账本对两个 attempt 计费；MiddlewareReport 列出链与 next_calls=2；attempt 0 仅通过 model.attempt_end 上报。
```

### 9.2 不破坏配对的工具短路

```text
tool_call 预检: 校验参数 -> tool.before -> 权限/审批（摘要绑定）
1. tool_call 链: OutputBudget -> Extension("policy-cache")
2. Extension 返回 ShortCircuit(ToolResult { content, synthetic: true, middleware: "policy-cache" })。
3. 工具主体不运行；跳过 tool.after；tool.end 通知带 synthetic provenance 发出。
4. 循环为 assistant 的工具调用记录配对 ToolResult；模型看到策略可见结果。
```

---

## 10. 不变量总结

- Middleware 仅限 Around；扁平变换/门控/认领是 hooks；授权是 policy/approval；身份/状态/effects 是 execution context。
- 四个封闭环绕点：`model_call`、`tool_call`、`compaction`、`system_prompt`。
- 串行、按 `(slot, stage, registration_seq)` 全序；宿主拥有 slot 顺序；扩展限制在扩展 slot；快照计划；generation scope。
- `next` 类型化、有界，且仅在宿主授予多次调用时可重复；provider 周围的重试仍归 `RetryMiddleware` 所有。
- middleware 在工具预检/审批之后运行，不能改写已批准的工具参数或执行身份。
- 仅请求态修改；只有被采纳 attempt 提交可观察输出；被放弃 attempt 仍计入 token 消耗。
- 所有环绕点 fail-closed；无并行派发；无 middleware 熔断；panic 被隔离并以内部错误结束运行。
- 取消与 deadline 通过每个运行时传播；远程适配器放弃时发送 `$/cancel`。
- Lua 与 RPC 共享 `model_call` / `tool_call` 的一套类型化 schema；不支持的点或模式在加载/握手时失败；能力 fail-closed。
- 每次调用上报生效链、attempt 次数、采纳、短路、缓冲开销与失败，不记录消息正文。
