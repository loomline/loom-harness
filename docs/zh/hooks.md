# `loom-harness` 的 Hooks 体系

[English](../hooks.md) | 中文

> 配套设计记录：[2026-12-23-hooks-system.md](../../.agents/notes/implemented/architecture/2026-12-23-hooks-system.md)
>
> 横切计划：[系统优化计划](system-optimization-plan.md) · 基础底座：[执行上下文](execution-context.md)
>
> 本文描述 0.1.0 整洁破坏性重构策略下的目标 hooks 架构（放弃
> `before_tool_call` 与 `before_tool_call_typed` 这类双轨并存的历史路径，
> 而非保留永久垫片）。第 4 节将重构前的 `Hook` 方法映射到目标目录，便于
> 迁移对照。

agent harness 的成败取决于它的拦截面。扩展能提供的每一种能力——权限门、
prompt 塑形、上下文注入、模型路由、压缩策略、进度上报、审计——归根结底都是
agent 循环中一个位置恰当、行为良好的 hook。如果每个 hook 点都各自发明返回值
约定、排序规则和失败行为，扩展就会退化为特殊情况的脆弱组合，而每新增一个
拦截点都会放大这种不一致。

本文描述 `loom-harness` 的统一 hooks 架构：所有 hook 点共享的五种 dispatch
语义、完整的 hook 点目录、确定性的注册与生命周期规则、显式的失败与取消契约、
横跨三种扩展运行时的统一 wire schema，以及让次级宿主无需 `loom-coding-agent`
即可启用、替换或禁用每个 hook 点的微内核分层。

---

## 1. 为什么需要统一的 Hooks 架构

`loom-harness` 已经把拦截（`Hook` trait 方法）与环绕通知（`Middleware`
洋葱链）分开。这个划分是正确的，予以保留。当前设计缺少的是这些方法周边的
*统一词汇*：多个 handler 的结果如何组合、哪些错误终止运行、哪些错误仅被记录、
注册如何排序与撤销，以及决策如何在内嵌 Rust、隔离 Lua VM、进程外 RPC 扩展
之间一致地传递。

对生产级 agent 系统的调研表明，hooks 架构失败的地点正是这些未规定的角落，
而不是 hook 目录本身：

| 外部教训 | 对本设计的结论 |
| :--- | :--- |
| Gemini CLI 的 hooks 在 ACP 路径上完全不触发；OpenClaw 的 hooks 在外部运行时被跳过；Cursor 遗漏整个工具族 | 拦截必须位于 **`loom-core` 循环的唯一管线**上。所有宿主、传输与子代理路径都天然经过它，不存在可以绕过 hooks 的"模式"。 |
| Google ADK 在相邻 hook 上用 `None`/`{}`/truthy 返回表达相反含义；Claude Code 用进程退出码编码决策 | 所有决策都是**类型化的 serde 枚举**，在 Rust、Lua、RPC 之间一致。不用 truthiness 哨兵，不用退出码协议。 |
| Claude Code、Gemini、Cursor 默认 fail-open，安全门在 hook 出错时静默失效；VS Code 则刻意让通知 fail-open 以保护活性 | 失败策略**按 hook 点声明**：拦截默认 fail-closed（第 2、4 节显式声明 `FailOpen` 的活性/回退边界例外除外），通知 fail-open。扩展不可改写。 |
| LangChain 的 `request.override` 是请求态，而 Vercel 的 `prepareStep` 会隐式改写持久循环状态 | 载荷类型上区分 **request-only 投影**与**持久化动作**，二者不能互相冒充。 |
| MAF 将审批绑定到参数，审批后的改写构成 TOCTOU 漏洞 | 所有参数变换都在权限评估**之前**完成，任何改写后重新校验、重新审批（已是 loom 现有不变量）。 |
| Claude Code 在 Stop hook 死循环之后不得不引入 `stop_hook_active` 加 8 次续行上限；Tapable 的 loop hook 没有迭代上限 | 每个"继续运行"的决策都携带**激活标记与硬性上限**。 |
| OpenClaw 把会话内容访问、prompt 修改、模型请求拦截作为独立权限门控 | 能力按**数据面细分**，而不是一个笼统的 `hook:register`。 |
| VS Code 使用单 listener 预算、共享 dispatch 预算、熔断计数，以及跨进程重物化的取消令牌 | 超时、取消、熔断是**一等的 dispatch 机制**，不是各适配器的私货。 |

---

## 2. 三种扩展样式，五种 dispatch 语义

扩展以三种样式与循环交互。前两种走扁平的有序 handler 链；第三种是现有的
middleware 洋葱链，保持不变。

- **Observe（观察）**——生命周期与遥测通知。返回值被忽略；失败被记录，永不致命。
- **Intercept（拦截）**——在定义好的点上变换、门控或认领一个值。决策类型化；
  失败遵循该点声明的策略。
- **Wrap（环绕）**——带显式 `next` 继续体的环绕通知，可调用零次、一次或多次
  （重试、回退、缓存、短路）。即现有的 `Middleware`：首注册者最外层。

每个扁平 hook 点恰好声明五种 dispatch 语义之一。该声明属于 hook 点的契约，
而不是注册时的选项。

| Dispatch | Handler 返回 | 组合规则 | 失败策略 | 并发 |
| :--- | :--- | :--- | :--- | :--- |
| `Notify` | `Result<(), HookError>` | 全部 handler 按序执行；返回值忽略 | **FailOpen**：记录到扩展错误表，继续 | 串行（可选有界并行） |
| `Transform` | `Result<Option<T>, HookError>` | Waterfall：`None` 保留现值，`Some(v)` 替换并传给下一环 | 默认 **FailClosed**（工具域为 `ToolError`）；活性边界 `turn.end` 按点契约显式声明为 **FailOpen**（可纳入连续失败熔断） | 仅串行 |
| `Gate` | `Result<Verdict, HookError>` | 首个非 `Continue` 裁决短路全链 | **FailClosed** | 仅串行 |
| `Claim` | `Result<Option<R>, HookError>` | 首个 `Some(r)` 获胜（"已处理"），其余 handler 跳过 | 默认 **FailClosed**；活性/回退边界点（`run.before_settle`、`compact.summary`）按点契约显式声明为 **FailOpen**（可纳入连续失败熔断） | 仅串行 |
| `Around` | `next(req)` 调用 0..N 次 | 洋葱链；首注册者最外层 | FailClosed | 现有 `Middleware` |

三条设计规则保证语义在跨运行时下依然成立：

1. **决策与失败是两条通道。** `Ok(Verdict::Deny)` 是刻意的策略回答；
   `Err(HookError)` 是扩展故障。二者在审计记录、持久化行为与 UI 呈现上
   严格区分。否决永远不必伪装成错误，错误也绝不静默变成否决。
2. **`Option<T>` 取代 truthiness。** `None` 永远表示"无意见"；`false`、`0`、
   空列表等合法值永无二义。
3. **不做并行 bail，不做通用不动点循环。** 跨三种延迟不同的运行时做并行
   首胜者仲裁是不确定性的来源，而无上限的重派发循环是挂死隐患。"让 agent
   继续运行"表达为 `turn.end` 与 `run.before_settle` 上有上限的动作
   （见第 3 节），而不是通用循环原语。

---

## 3. 决策类型

一小组共享枚举覆盖整个目录。同样的类型序列化为 Lua table 与 RPC JSON，
三种运行时讲同一种协议。

```rust
enum Verdict {
    Continue,
    Deny { reason: String },
    Ask { reason: String },
}

enum ToolGate {
    Allow,
    Rewrite { arguments: serde_json::Value }, // 重解析 + 重校验
    DenyToModel { reason: String },           // 模型可见的策略错误；循环继续
    Ask { reason: String },
    AbortRun { reason: String },              // 致命；运行终止
}

enum ToolResultAction {
    Continue,
    Replace(ToolResult),
    Block { reason: String },                 // Permission 错误结果；链路终止
}

struct TurnEndAction {
    items: Vec<ContextItem>,                  // 持久化，带 provenance
    control: TurnControl,
}

enum TurnControl {
    Continue,
    ForceContinue,                            // 受续行上限约束
}
```

`DenyToModel` 与 `AbortRun` 编码了按 seam 区分的恢复规则：工具 seam 的否决
产出经过净化的、模型可见的策略错误，循环继续；模型或输入 seam 的否决终止
运行。由否决产生的合成工具结果携带 provenance 元数据，使 UI 与审计能区分
策略回答与真实工具失败——同时保证 provider 永远不会看到没有配对结果的调用。

---

## 4. Hook 点目录

命名为 `域.动作`，snake_case。"迁移参考"列将重构前的 `Hook` 方法或事件
映射到封闭目录；在 0.1.0 整洁破坏性重构策略下，旧的双轨路径将被移除，
而非保留为永久垫片。标注 **新增** 的点目前不存在。

### 输入与运行边界

| Hook 点 | Dispatch | 载荷与决策 | 失败策略 | 迁移参考 |
| :--- | :--- | :--- | :--- | :--- |
| `input.transform` | Transform | `&mut AgentInput`，准入提交之前 | FailClosed | `transform_input` |
| `input.claim` | Claim | `Handled` 消费并确认输入，不持久化面向模型的 turn（`input.transform -> input.claim -> commit admission`） | FailClosed | **新增** |
| `run.start` | Notify | 运行元数据 | FailOpen | `AgentStart` |
| `run.before_settle` | Claim | 即将空闲；可注入条目并请求 `ForceContinue` | FailOpen（点契约；可熔断） | **新增** |
| `run.settled` | Notify | 真正空闲，含取消与错误终态 | FailOpen | **新增** |
| `run.end` | Notify | `AgentEndReason` | FailOpen | `AgentEnd` |

### Turn 与模型

| Hook 点 | Dispatch | 载荷与决策 | 失败策略 | 迁移参考 |
| :--- | :--- | :--- | :--- | :--- |
| `turn.start` | Notify | turn 序号 | FailOpen | `TurnStart` |
| `turn.end` | Transform | `TurnEndAction { items, control }`；`ForceContinue` 有上限 | FailOpen（点契约；可熔断） | **升级**：现 `TurnEnd` 仅通知 |
| `prompt.assemble` | Transform | `&mut Vec<PromptSection>` | FailClosed | `on_system_prompt` |
| `context.transform` | Transform | request-only `&mut Vec<Message>` | FailClosed | `transform_context` |
| `context.inject` | Transform | 累积带 provenance 与 trust 的 `ContextItem` | FailClosed | `request_context` |
| `model.convert` | Transform | request-only 消息转换 | FailClosed | `convert_to_llm` |
| `model.select` / `model.thinking` | Gate + Transform | `Replace`/`Reject`；handler 之间做 catalog 校验 | FailClosed | `model_select`、`thinking_select` |
| `model.headers` | Transform | 累积出站请求头（独占 header 接缝） | FailClosed | `provider_headers` |
| `model.request` | Gate + Transform | `&mut ModelRequest`；`Deny` 以 `Permission` 错误中止；`Ask` 经审批服务路由为 `SuspensionRequest::ConfirmationRequired`（未配置审批 broker 或被拒绝时 fail closed） | FailClosed | `before_provider_request` |
| `model.response` | Transform | 完整 assistant `Message`，入转录之前 | FailClosed | `after_provider_response` |
| `model.call_start` / `model.call_end` | Notify | 观测（被采纳 attempt 边界） | FailOpen | `ModelCallStart`、`ModelCallEnd` |
| `model.attempt_start` / `model.attempt_end` | Notify | 上报每次 provider attempt（含重试与被放弃 attempt）及 frame 身份（`loom-core`） | FailOpen | **新增** |

### 工具

| Hook 点 | Dispatch | 载荷与决策 | 失败策略 | 迁移参考 |
| :--- | :--- | :--- | :--- | :--- |
| `tool.loadout` | Transform | 仅可收窄的上限变更；Deferred 激活 | FailClosed | `tool_loadout` |
| `tool.before` | Gate + Transform | 类型化 `ToolCallPayload`；`ToolGate` 决策；改写在权限评估前重校验 | ToolError | `before_tool_call_typed`（新增显式 `AbortRun`） |
| `tool.after` | Transform + Gate | `ToolResultAction`；共享工具超时预算 | ToolError | `after_tool_call_action` |
| `tool.progress` | Notify | 来自可选工具更新通道的部分结果 | FailOpen | **新增** |
| `tool.start` / `tool.end` | Notify | 覆盖成功、失败、拒绝与取消 | FailOpen | `ToolCallStart`、`ToolCallEnd` |

### 压缩（契约由 `loom-compaction` 拥有）

| Hook 点 | Dispatch | 载荷与决策 | 失败策略 | 迁移参考 |
| :--- | :--- | :--- | :--- | :--- |
| `compact.before` | Gate | preparation 视图；`Deny` 取消本次压缩 | FailClosed | **新增** |
| `compact.summary` | Claim | 返回的摘要替代默认 LLM 摘要 | FailOpen（点契约；回退默认摘要；可熔断） | **新增** |
| `compact.after` / `compact.failed` | Notify | 结果或失败原因 | FailOpen | **新增** |

### 会话、子代理、任务与自定义事件

| Hook 点 | Dispatch | 说明 | 迁移参考 |
| :--- | :--- | :--- | :--- |
| `session.before_switch` / `.before_fork` / `.before_tree` | Gate | 现有可否决的会话变更 hook | `AbiSessionMutationHandler` |
| `session.start` / `session.shutdown` | Notify | shutdown 在共享全局预算内排水 | 生命周期事件，补充预算语义 |
| `subagent.spawned` / `.ended` / `.progress` | Notify | 由 `loom-subagent` 发射，携带子会话 id | **新增** |
| `task.spawned` / `task.progress` / `task.ended` | Notify | 由可选 `loom-tasks` 发射（与 `subagent.*` 对称；禁用时零开销） | **新增** |
| `custom.emit` | Notify | 扩展自定义事件，桥接到 bus | 修复 `HookEvent::Custom` 从无发射方的问题 |

### 流式

`model.response` 固定在完整终态 `Message` 上——这是保证转录完整性的正确
默认值。流内拦截（增量脱敏、reasoning 标签提取）属于具备流变换能力的
`Around` middleware。任何声明 `requires_complete_response()` 的拦截都会强制
**缓冲输出**：循环先收齐完整响应、执行裁决，然后才释放事件，并在运行元数据
中报告首 token 延迟代价。明确不支持逐 delta 独立脱敏，因为匹配会跨越
chunk 边界。

---

## 5. 请求管线中的 Hook 点

目录落在[上下文工程](context-engineering.md)所述的统一投影管线之上。每次模型
尝试——普通调用、压缩重投影或溢出重试——都经过完全相同的 hook 点，因此
没有任何路径能绕过门控：

```mermaid
flowchart TD
    In["用户输入（初始或 steering）"] --> IT["input.transform (Transform)"]
    IT --> IC{"input.claim (Claim)"}
    IC -->|"handled"| End["被消费，不调用模型"]
    IC --> Persist["持久化规范用户消息"]
    Persist --> PA["prompt.assemble (Transform)"]
    PA --> TL["tool.loadout (Transform，仅收窄)"]
    TL --> Proj["RequestProjector（只读）"]
    Proj --> CT["context.transform (Transform，request-only)"]
    CT --> CI["context.inject (Transform) -> S3BudgetGate"]
    CI --> MC["model.convert (Transform)"]
    MC --> MR{"model.request (Gate + Transform)"}
    MR -->|"deny"| Abort["运行终止：Permission 错误"]
    MR -->|"ask"| Suspend["SuspensionRequest::ConfirmationRequired"]
    Suspend -->|"approved"| MW["Middleware 洋葱链 (Around)"]
    Suspend -->|"denied / no broker"| Abort
    MR -->|"continue"| MW
    MW --> Stream["provider.stream()"]
    Stream --> MResp["model.response (Transform，完整 Message)"]
    MResp --> TB{"tool.before (Gate + Transform)"}
    TB -->|"deny/ask"| Synth["合成策略工具结果"]
    TB --> Exec["执行（进度：tool.progress）"]
    Exec --> TA["tool.after (Transform + Gate)"]
    TA --> TE["turn.end (Transform：items + control)"]
    TE -->|"ForceContinue（有上限）"| Proj
    MW -. "ContextReplaced（有上限）" .-> Proj
```

已生效的排序保证继续作为不变量：

- `tool.before` 在顺序 preflight 中按 assistant 源顺序执行，**先于**任何
  执行、先于工具 middleware 洋葱链；参数改写会重解析、重校验、重审批。
- `tool.after` 仅在工具体真正返回后执行，处于剩余工具超时预算之内；
  preflight 失败、拒绝、超时、取消与 panic 都会跳过它。
- `StopReason::MaxTokens` 批次跳过所有工具 hook 点，并产生合成
  `InvalidRequest` 结果，保持调用/结果配对。
- 通知覆盖每一种终态——成功、错误、拒绝、取消——绝不静默丢失结束事件。

---

## 6. 注册、排序与生命周期

```rust
struct HookRegistration {
    name: String,              // 必填；用于追踪、归责、熔断
    point: HookPoint,          // 强类型目录条目
    stage: i32,                // 默认 0；小者先执行
    matcher: Option<Matcher>,  // host 端求值；不匹配不派发
    timeout: Option<Duration>, // 覆盖该点默认预算
    once: bool,
    scope: ScopeId,            // 扩展代际 / 会话 / 命名组
}
```

- **确定性排序。** handler 按 `(stage, registration_seq)` 排序，同级 FIFO。
  档位约定为 `EARLY = -100`、`DEFAULT = 0`、`LATE = 100`。刻意不提供
  `before: <name>` 约束——按名字相对插入是排序怪癖的来源；stage 是全序
  且可预期的。
- **matcher 在 host 端求值。** 基于工具名、namespace 与 annotation 派生事实
  的匹配谓词（复用 `loom-policy` 的 glob）在宿主内执行。不匹配的事件绝不
  发往 Lua VM 或 RPC 进程，避免每 turn 的跨运行时往返。拒绝任意 payload
  正则与参数级表达式语言；条件逻辑应放在 handler 内部。
- **快照派发计划。** 注册变更编译为不可变 `Arc<[TapEntry]>`；每次派发持有
  快照，因此派发中的注册/撤销只影响后续派发。扩展代际直接映射到计划：
  reload 原子替换计划，旧代际回调被拒绝。
- **撤销。** 注册返回幂等的 `Subscription`。`once` 条目在 await handler
  **之前**原子摘除，重入触发不会双发。scope 在 reload 时批量撤销；RPC
  连接崩溃时撤销其拥有的全部注册。
- **仅拥有者可派发。** 扩展只拿到注册句柄，永远没有能力自行触发 hook 点。
  `custom.emit` 是唯一受限的发射通道。
- **重复防护。** 同一扩展对同一点做无 matcher 的重复注册在加载期报错；
  不同扩展可自由共存。

一个动作只触发一族拦截点。特化通过 matcher 与 annotation 表达，绝不通过
会对同一操作重复触发的平行事件族表达。

---

## 7. 失败、超时、取消与熔断

### 永远双预算

每次 dispatch 携带单 handler 超时（按域默认：模型 30s、`tool.before` 15s、
通知 5s）**以及共享的 dispatch 总 deadline**。后续 handler 看到的是剩余预算，
而不是全新的完整超时——最坏延迟由 deadline 约束，而不是 handler 数量。
`session.shutdown` 在所有 handler 间共享一个全局排水预算（默认 2s），对
超时者记录后继续。

### 取消端到端贯通

每次调用都收到 `CancellationToken` 与绝对 deadline：

- **core**：所有 hook 的 await 对运行令牌做 `select`，补上当前非工具 hook
  挂起会无限拖延运行的缺口。
- **Lua**：hook 收到 run/turn 的子令牌，而不是全新不可取消的令牌（当前行为）；
  VM 的指令计数 hook 在取消时中断字节码，共享外层回调 deadline。
- **RPC**：deadline 序列化为 `timeout_ms`；取消以携带调用 id 的 `$/cancel`
  通知传递，并在扩展进程内重物化为本地令牌。超时或放弃调用时**必须发送
  cancel 通知**——放弃等待而让远端副作用继续执行，不是可接受的终态。
  未来任何 subprocess hook 扩展包都必须在独立进程组中启动，并在超时时
  杀死整组。

### 熔断屡次出错者

dispatcher 按注册跟踪连续错误与超时。超过阈值（默认 3 次）后，该注册在
本会话内被跳过并发出诊断事件。`Gate` 点及其他 fail-closed 拦截永不熔断
——安全门不能被自己的故障投票罢免。熔断只适用于 `Notify` 与显式声明为
`FailOpen` 的边界点（`turn.end`、`run.before_settle`、`compact.summary`），
在那里活性或回退才是点契约。

### 重试隔离与续行上限

`Around` middleware 多次调用 `next` 时，每次 attempt 的副作用（状态增量、
审计条目）按 attempt 缓冲，只有被采用的 attempt 才提交；被放弃的 attempt
其 token 消耗仍计入预算。`turn.end` 与 `run.before_settle` 的
`ForceContinue` 携带 `continuation_active` 标记：连续 8 次续行且其间没有
工具调用（宿主可配置）后，请求被拒绝并记录，使 stop-hook 死循环在结构上
不可能发生。

---

## 8. 载荷、持久化与审批绑定

- **request-only 与持久化是类型上的区分。** `context.transform` 与
  `model.*` 拿到的是永远碰不到规范转录的投影副本。持久化写入只通过显式
  通道发生——`turn.end` 的 items、`compact.summary` 的结果、带 provenance
  的 `context.inject` 条目——并盖上 `extension:<id>` 与信任级别。
- **审批绑定最终参数。** `tool.before` 的改写发生在权限门之前；审批记录
  绑定最终参数的规范化 hash，此后任何变换都会使授权失效并强制重新评估。
  这是被测试的不变量，不是约定。
- **配对不可破坏。** 每条短路、拒绝、终止或压缩路径都为未执行的调用合成
  结果；转录中绝不允许出现有调用无结果。这是 core 层属性测试。
- **注入有预算。** 注入的上下文文本有单 hook 上限与聚合上限；溢出外溢到
  artifact 存储并原地留下引用，绝不静默截断。分隔符欺骗由与上下文系统
  共享的 `ProvenanceFormatter` 转义规则中和。
- **审计不复制载荷。** 决策记录包含序号、hook 点、决策、reason、内容
  hash——不含被拦截的内容。tracing 字段采用白名单。

---

## 9. 能力与信任

`hook:register` 仍是基础能力，之上叠加在 manifest 中声明、加载时强制检查的
数据面授权：

| 能力 | 覆盖 |
| :--- | :--- |
| `hook:register` | 全部 hook 点（前置能力） |
| `context:read` | 接收会话内容的点：`context.*`、`model.*`、`turn.end`、`compact.*` |
| `prompt:modify` | `prompt.assemble`、`context.inject` |
| `model:request` | `model.request`——**默认不授予**，包括 bundled 扩展 |
| `tool:intercept` | `tool.before`、`tool.after`（不需要 `context:read`） |

项目层扩展还携带对脚本内容与注册参数计算的**定义 hash**。hash 变化会重新
触发信任审查；未审查的定义被跳过。该规则在交互与 headless 模式下同等适用，
并叠加于 `trust_project` 之上——后者仍仅来自用户配置层。扩展永远不参与
项目信任决策。

次级宿主可通过 `ExtensionHostSpec` 与 `SessionOptions` 禁用整个 hook 点族或
整个运行时；与扩展现状一致，禁用开关优先于注入和预加载的宿主。

---

## 10. 三种运行时共享一套 Wire Schema

决策枚举与载荷类型是三个适配器逐字共享的 serde 契约：

| 关注点 | 内嵌 Rust | Lua VM | RPC 扩展 |
| :--- | :--- | :--- | :--- |
| 决策 | 原生枚举 | 镜像 serde 结构的 table | 镜像 serde 结构的 JSON |
| 类型化载荷 | 含 spec、origin、annotations 的 `ToolCallPayload` | 完整类型化 table（已有） | 完整类型化 JSON——补上当前 legacy 桥接的缺口 |
| 工具结果动作 | `Continue`/`Replace`/`Block` | 相同 | 相同——补上缺失的 `Block` |
| Loadout 键名 | — | `deny_namespaces` 等 | 与 Lua 对齐（消除现有单复数漂移） |
| Hook 覆盖 | 全部点 | 全部点 | 与 Lua 相同的支持集合，其余在握手时拒绝 |
| 取消 | 令牌 | 令牌 + 指令 hook | `timeout_ms` + `$/cancel` 调用 id |

fail-closed 点上的畸形返回是 hook 错误，绝不静默放行。wire 通道采用严格
单文档 JSON；不合规输出是错误，绝不自动提升为上下文。

---

## 11. 可观测性

hook 行为可通过[系统优化计划 §3.3](system-optimization-plan.md#33-统一可观测性与诊断loom-coreloom-runtime)
定义的统一可观测性契约来度量：

- **`HookAuditRecord`**——逐决策审计记录（`sequence`、`point`、注册名、
  `decision`、`reason` 与内容 hash），通过 tracing 与运行时观察者发射，
  默认排除原始被拦截载荷与凭据。
- **`ContextReport` 中的 `HookDispatchSummary`**——各点 handler 派发计数、
  超时、熔断、续行上限拒绝与取消的聚合统计。
- **跨运行时一致性**——`loom-testing` 中的离线一致性测试：对三种运行时
  重放相同的脚本化场景，断言同一注册计划产生逐字节一致的决策与排序。

---

## 12. 微内核分层与刻意的设计取舍

| 层 / Crate | 拥有的职责 | 次级宿主控制 |
| :--- | :--- | :--- |
| `loom-core` | 五种 dispatch 语义、决策枚举、循环内 hook 点（含 `model.attempt_start` / `model.attempt_end`）、配对与续行上限不变量、取消与预算机制 | 全部循环不变量无领域知识表达；不含 coding-agent 概念 |
| `loom-compaction` / `loom-session` | `compact.*` 契约与触发 | 可替换 handler 或整体禁用压缩 |
| `loom-subagent` | `subagent.*` 发射 | 可选 crate；子代理永不越出父策略 |
| `loom-tasks` | `task.spawned` / `task.progress` / `task.ended` 发射 | 可选 crate，与 `subagent.*` 对称；禁用时零开销 |
| `loom-runtime` | 注册表、快照计划、matcher 求值、能力门控、熔断、审计、会话生命周期点、跨运行时预算桥接 | 每个族都可通过 `ExtensionHostSpec`/`SessionOptions` 切换 |
| `loom-script` / `loom-ext-rpc` | 共享 wire schema 适配器；对齐的支持集合与取消 | 任一运行时可选；RPC 在握手时拒绝不支持的点 |
| `loom-coding-agent` | 仅内建 hook 的接线 | 参考宿主；harness crate 从不依赖它 |
| `loom-testing` / `loom-secondary-host` | 跨运行时一致性套件、无 coding-agent 的启用/替换/禁用证明 | 证明每个接缝独立可用 |

五项取舍是刻意的：

1. **不内建 subprocess command-hook 运行时。** Claude Code 式
   `settings.json` shell hooks 重复了 Lua 与 RPC 已经提供的能力，且隔离与
   取消更差。subprocess-hook 适配器可以作为外部扩展包实现，不属于内核。
2. **扩展永不决定信任。** 有些产品允许插件回答项目信任问题。loom 把
   `trust_project` 留在用户配置层，并在其上叠加定义 hash 审查——信任决策
   向用户侧移动，绝不向扩展侧移动。
3. **matcher 在 host 端求值，而非任意表达式。** 产品经验表明参数级表达式
   语言会在无法解析时 fail-open。基于类型化事实的封闭谓词词汇更小、
   可测试，并消除了大部分跨运行时流量。
4. **缓冲输出仅在显式要求时启用。** fail-closed 的输出强制要求在释放事件
   前拿到完整响应的裁决。将其做成 opt-in 声明，可在其他所有场景保留流式
   延迟，并在启用时报告代价。
5. **`Around` 保持为 middleware。** 把洋葱语义折进扁平 hook 链（返回值驱动
   的 `next`）会混淆两种心智模型，并使重试隔离无法推理。现有的划分被保留
   并强化，而不是统一成一个抽象。

---

## 13. 交付顺序

工作按依赖顺序落地，每一步都先写失败的回归测试，并附次级宿主证明：

1. **dispatch 与失败统一**：按点声明 dispatch 语义；通知改为 fail-open 并
   加熔断；core 取消 `select`；Lua 子令牌；RPC 放弃时发 cancel。针对现有
   表面的纯 core/runtime 改动。
2. **wire schema 统一**：serde 决策枚举由所有适配器共享；RPC 获得类型化
   载荷、`Block` 与对齐的支持集合；消除 loadout 键名漂移。
3. **边界行动点**：可行动的 `turn.end`（items 与有上限的 `ForceContinue`）；
   `run.before_settle`/`run.settled`；`input.claim`。
4. **压缩、attempt 与进度**：四个 `compact.*` 点；`model.attempt_start` /
   `model.attempt_end`；`tool.progress` 通道；`subagent.*` 与可选的
   `task.*` 通知。
5. **注册表升级**：stage、matcher、`once`、快照计划、能力分级、定义
   hash 信任。
6. **文档**：`docs/architecture.md` 补 dispatch 语义与目录表；随映射落地
   修正 `transform_context` 与 RPC 的过时描述。

---

好的 hooks 架构把每一次拦截都当作工程契约：决策类型化、组合确定性、
时间与续行有界、投影与持久化分明，并且无论扩展运行在哪种运行时都表现一致。
当这些边界成立时，为裸次级宿主编写的扩展，在完整参考 CLI 内的行为会完全
相同——而一个故障扩展永远无法拖垮一道安全门。
