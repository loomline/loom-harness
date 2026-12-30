# `loom-harness` 上下文工程架构

[English](../context-engineering.md) | 中文

> 配套设计记录：[2026-12-23-context-engineering-system.md](../../.agents/notes/implemented/architecture/2026-12-23-context-engineering-system.md) | 环境错误处理：[2026-12-27-environment-error-handling.md](../../.agents/notes/implemented/architecture/2026-12-27-environment-error-handling.md) | 横切规划：[系统优化计划](system-optimization-plan.md)
>
> 状态：**核心与 Harness 已实现（Implemented）**（已落地：`ephemeral_tail`、`S3BudgetGate`、带 fail-closed 校验与统一 Epoch 压力锚点的 `ContextBudget`、`ResultCompactability`、`ContextHandle`、`context_read`/`context_search`、批次 `microcompact`、覆盖 S2 不可信与 S3 的 `ProvenanceFormatter`、`FailureLoopGuard`（`"runtime:loop_guard"`）、`RuntimeErrorEvidenceHook`（`"runtime:error_evidence"`）、`CapabilityHealthHook`（`"runtime:capability_health"`）、`ToolGate::Unavailable`（含 `plan_ext` S0 稳定状态限制）、Tier 4 安全擦除（`erase_for_security`，含 `ToolResult.failure`、`InvocationEnded.error` 及内存态错误/循环/thrash 缓存）、位于 `loom-runtime` 的 `MediaMiddleware`、`ContextReport` 与 `ContextReportObserver`（含错误/重试/循环/synthetic/压缩遥测）+ `ObservabilityRecord::ContextSummary` / `DiagnosticSnapshot::context_report` + `loom-evals` `Expect` 报告断言、`SkillLoadCache` 压缩/Epoch/擦除失效联动、`ChildContextManifest`、`ScopedBlobStore` 与 `ScopedHandleReader`（`blob:` + `entry:`）、覆盖全部 4 条返回路径的 6,000 字符子 Agent 返回预算、wire 级缓存模拟器及离线评测场景，详见[第 8 节](#8-环境错误处理与恢复契约)）。剩余目标项：`S3ContextSource` 外部插件接线以及可选的 app-server `ContextReport` 诊断 RPC 导出。执行期身份、状态、服务、控制与委派由[执行上下文架构](execution-context.md)单独说明。

现代大语言模型在结构清晰、噪声受控的窗口里表现出色，但在杂乱膨胀的窗口里却异常脆弱。一旦给 Agent 塞进四十轮未经治理的终端输出、被淹没的指令、不断漂移的工具列表和过期提醒，它就会开始重复已经失败的命令、偏离早期约束、丢失报错根因，并在远超任务所需的时间与费用下反复试错。

防止这种退化的工程学科就是**上下文工程（Context Engineering）**：从第一性原理出发，系统性地设计每一轮模型调用中所有 Token 的写入、选择、压缩、隔离、缓存与度量生命周期。本文完整阐述 `loom-harness` 的上下文工程架构——涵盖三类记忆模型、四段逻辑结构、统一投影流水线、基于 Epoch 的前缀缓存、四层可恢复压缩、子 Agent 隔离边界以及报文级离线验证。

---

## 1. 为什么长程 Agent 需要上下文工程

提示词工程（Prompt Engineering）关注的是如何写好单次指令；上下文工程面对的是更底层、更持久的系统问题：如何在几十上百次模型调用、工具执行与子任务委派之间，高效治理一块**有界工作记忆**。

可以把上下文窗口理解为有限的运行内存（RAM），而不是只进不出的日志堆。放进窗口的每一个字节都在竞争两种稀缺的物理与经济资源：

1. **注意力预算（Context Rot / 上下文腐烂）。**
   Transformer 的注意力会在整个窗口内摊薄。随着 Token 总量增长、陈旧观察不断堆积，模型对早期约束的召回率下降，目标逐渐漂移，关键诊断信息也会被冗长的工具输出淹没。单纯把窗口做大只能延后溢出报错，无法消除注意力稀释。
2. **前缀缓存经济学（KV-Cache 复用）。**
   现代推理 API 会缓存完全相同的请求前导 Token 序列所对应的 KV 状态。命中热前缀通常可降低约 **90%** 的输入 Token 成本，并显著缩短首字延迟（TTFT）。但它的约束极其严格：**前缀失效陷阱（Prefix Invalidation Trap）**意味着匹配会在**第一个不一样的字节**处立刻中止——哪怕只改动了提示词前部的一行文字，服务端也必须重新计算后续所有 Token。

### 将行业四大支柱映射为八条工程不变量

成熟的 Agent 上下文体系普遍围绕 **Write（写入）**、**Select（选择）**、**Compress（压缩）**、**Isolate（隔离）** 四个支柱展开。`loom-harness` 将其落成八条可验证的工程不变量：

| 支柱 | `loom-harness` 不变量 | 工程含义 |
| :--- | :--- | :--- |
| **Write** | **无静默事实丢失** | 规范会话条目、工具输出、媒体与子 Agent 报告均持久化且可恢复，除非因安全策略被显式擦除。 |
| **Write** | **可恢复压缩** | 每一次输出预算截断、`microcompact` 摘要与持久化压缩都会留下可校验的恢复句柄，随时回溯原件。 |
| **Select** | **有界且感知信任的投影** | 模型看到的是经过预算、权限与信任过滤的视图，而非无界原始倾倒。 |
| **Select** | **持续的目标与错误可见性** | 当前目标、下一步行动、阻塞项与错误尾部根因始终留在高注意力区域，且不撑大静态前缀。 |
| **Compress** | **仅追加前缀稳定性** | 在同一个 `ContextEpoch` 内，已投射的缓存前缀字节在跨轮次调用中严格不变。 |
| **Compress** | **稳定且可扩展的工具面** | 暴露给模型的工具在 Epoch 内按追加顺序逐字节稳定；安全撤销永远高于缓存复用。 |
| **Isolate** | **微内核可组合性** | 每个策略、存储后端、读取工具、格式化器与检测器都可被二级宿主独立启用、替换或关闭，无需依赖 `loom-coding-agent`。 |
| **Verify** | **确定性可度量性** | 每次模型调用输出纯元数据 `ContextReport`，离线模拟器直接对真实序列化 wire JSON 验证缓存行为。 |

---

## 2. 核心模型：三类记忆与四段上下文（`S0`–`S3`）

在编排单条消息之前，harness 必须先区分**事实存于何处**与**什么进入下一次模型调用**。

### 三类记忆

1. **工作记忆（Working Memory，瞬态、按轮次）**
   运行时的活跃状态——当前目标、计划进度、模式标记、防循环计数与预算——在每次调用时投射为紧凑、可重新生成的视图。工作记忆绝不被当作规范历史。
2. **情景记忆（Episodic Memory，持久、规范）**
   仅追加的 `SessionStore` JSONL 会话日志，配合存放超大输出、媒体与子 Agent 产物的 `BlobStore` 内容寻址存储。两者共同构成会话事实的可校验单一真相源。
3. **可选外部 / 语义记忆（External / Semantic Memory，可插拔、非权威）**
   通过通用 `S3ContextSource` 扩展缝接入的跨会话检索、知识库或偏好索引。外部记忆默认关闭，受严格预算与来源标签约束，且绝不充当规范会话事实的唯一真相源。

### 四段逻辑上下文（`S0`–`S3`）

每次模型请求都将上述记忆按**变化频率**投射为四个逻辑分段：

```mermaid
flowchart LR
    S0["S0: Stable Prefix (Epoch 内冻结)"] --> S1["S1: Epoch Base (摘要基线 + 保留尾段)"]
    S1 --> S2["S2: Append-Only Transcript (不可变事实)"]
    S2 --> S3["S3: Ephemeral Working Tail (每轮重建)"]
```

| 分段 | 核心内容 | 严格排除项 | 变化频率 | 缓存角色 |
| :--- | :--- | :--- | :--- | :--- |
| **`S0` — Stable Prefix** | 角色与规范、权威指令文件（`AGENTS.md`、受信任门控的 `SYSTEM.md`/`APPEND_SYSTEM.md`）、静态工作区/环境摘要、技能元数据索引、当前 Epoch 暴露的工具 Schema。 | 可变计划正文、实时 git 状态、Token/轮次计数、检索片段，以及与 `request.tools` 重复的完整工具描述正文。 | Epoch 内恒定不变（仅允许在尾部追加延迟工具）。 | 长生命周期前缀缓存锚点。 |
| **`S1` — Epoch Base** | 持久化压缩生成的结构化摘要（目标、进度、决策、失败尝试与错误证据、读写过的资源、恢复句柄目录）加上保留的最近后缀。 | 无界原始日志与瞬态 `S3` 提醒。 | 持久化压缩时生成一次，本 Epoch 内不可变。 | 随历史前缀一起缓存。 |
| **`S2` — Append-Only Transcript** | 当前 Epoch 内追加的规范事实：用户消息、助手回复、配对的工具调用与结果、持久化扩展内容、有界的持久化通知（`SubagentNotification` / `TaskNotification`，6,000 字符上限 + `BlobStore` 溢出 + 不计入 `microcompact` 批次淘汰）及外存收据。 | 无界大块原始正文（溢出至 `BlobStore`）及每轮变化的动态提醒。 | 严格仅追加；已发出的条目在同一 Epoch 内不再原地改写。 | 增量缓存至最后一个 `S2` 内容块。 |
| **`S3` — Ephemeral Working Tail** | 目标摘要、1–3 个下一步、阻塞项、紧凑计划进度及句柄、剩余预算、模式约束、防循环轻提醒与每轮瞬态项（实时运行中任务状态摘要、外部检索片段）。 | 规范或持久化事实（`SubagentNotification` / `TaskNotification` 属于 `S2`）；历史缓存断点。 | 每次调用在 `S3BudgetGate`（默认 2,000 Token；瞬态外部项享 600 Token 子配额）下重建。 | 永远位于高近因注意力的未缓存尾部。 |

把稳定规则放最前（`S0`）、不可变事实放中间（`S1`+`S2`）、高频工作状态放末尾（`S3`），同时兼顾了**前缀缓存复用**（前部静止）与**近因注意力**（生成前紧邻最新目标、阻塞项与下一步）。

### 逻辑分段与 Provider 物理报文布局

`S0`–`S3` 是**逻辑契约**，物理 JSON 顺序依然由各家 Provider 适配器掌控：

```text
Anthropic Messages:    [ tools ] -> [ system ] -> [ messages (S1 + S2 | cache_bp | S3) ]
OpenAI Chat:           [ developer/system ] -> [ messages (S1 + S2 + S3) ] -> [ tools ]
OpenAI Responses:      [ instructions ] -> [ tools ] -> [ input (S1 + S2 + S3) ]
```

为了保证逻辑边界在三家报文格式之间绝不靠脆弱的倒序扫描猜测，`loom-core` 在 `ModelRequest` 上对 `S2` 和 `S3` 做**结构化分离**：

```rust
pub struct ModelRequest {
    pub model: String,
    pub system: Option<String>,                      // S0 渲染后的系统提示
    pub messages: Vec<Message>,                      // 仅含 S1 + S2
    pub ephemeral_tail: Vec<Message>,                // 仅含 S3（绝不打历史缓存断点）
    pub ephemeral_tail_meta: Vec<EphemeralItemMeta>, // S3 调度元数据（不上 wire）
    pub prompt_cache_key: Option<String>,
    pub tools: Vec<ToolDefinition>,                  // S0 工具 Schema（Epoch 内仅追加）
    // ...
}
```

来自 hook、扩展或外部检索的每条动态上下文项，都在来源信息之外携带统一的调度元数据：

```rust
pub struct ContextItem {
    pub content: Vec<ContentBlock>,
    pub provenance: MessageProvenance,   // { source, trust, kind }
    pub priority: u8,
    pub dedupe_key: Option<String>,
    pub estimated_tokens: Option<usize>,
}
```

这一分离让 Token 估算、归一化与 Provider 编码器从类型层面就能精确识别 `S2`/`S3` 边界。

---

## 3. 请求生命周期与统一投影流水线

`loom-harness` 中每一次模型尝试——无论正常轮次、主动压缩还是溢出恢复——都走完全同一条流水线：

```mermaid
flowchart TD
    In["用户输入 (初始 TurnMode::Prompt 或中途 steer)"] --> TI["Hook::transform_input"]
    TI --> Persist["写入规范记录 (JSONL 与内存一致)"]
    Persist --> Proj["RequestProjector (对账本与历史只读)"]
    Proj --> TC["Hook::transform_context (仅改请求草稿副本)"]
    TC --> S3["Hook::request_context + S3BudgetGate -> ephemeral_tail"]
    S3 --> Conv["convert_to_llm (仅请求副本)"]
    Conv --> BPR["Hook::before_provider_request (fail-closed)"]
    BPR --> MW["model_call 中间件洋葱 (Media -> Retry -> Compaction -> Budget -> Extension)"]
    MW --> Norm["最内层幂等 normalize_request_messages"]
    Norm --> Stream["provider.stream()"]
    MW -. "ContextReplaced (受 max_overflow_retries 限制)" .-> Proj
```

### 各阶段契约

1. **落盘前输入变换（`Hook::transform_input`）。**
   初始 `TurnMode::Prompt` 输入与中途插入的引导输入（`turn > 1` 的 steer）均在写入 `SessionStore` *之前*经过 `Hook::transform_input`。`RuntimeSession` 持久化变换后的规范消息（与 `Agent` 初始发射去重），保证内存与 JSONL 逐字节一致。若 turn 启动失败，待发 steer 原样重新入队，不会重复变换。
2. **只读投影（`RequestProjector`）。**
   `loom-core` 提供零 I/O 的 `RequestProjector` trait（未设置时默认为恒等投影），依据规范日志与会话的 `ProjectionLedger` 构建当前 `ContextEpoch` 下的 `S1`+`S2` 视图。
3. **草稿副本塑形（`Hook::transform_context`）。**
   `transform_context` 严格作用于当次请求的临时副本 `request_messages`，绝不篡改 `Agent` 的规范工作记忆。
4. **受控 `S3` 组装（`Hook::request_context` + `S3BudgetGate`）。**
   动态提醒、计划进度、防循环提示与外部检索条目经去重、预算裁剪与来源信封包裹后放入 `ModelRequest.ephemeral_tail`。
5. **请求态转换与发前校验。**
   `convert_to_llm` 将请求副本转换为 Provider 所需内容块，`before_provider_request` 执行 fail-closed 护栏。
6. **可组合中间件洋葱（`model_call`：`Media -> Retry -> Compaction -> Budget -> Extension`）。**
   可选的 `MediaMiddleware`（位于 `loom-runtime`）**仅执行 `MediaSource::Artifact -> Base64` 解引用**；模型媒体能力与协议限额校验位于 **`loom-providers`** 请求边界（读取有效 `ModelInfo`，并在网络 I/O 前以 `UnsupportedMedia` fail closed）。`RetryMiddleware` 在未产出任何内容前处理可重试错误；`CompactionMiddleware` 监控主动阈值与溢出错误（发出 `ModelEvent::ContextReplaced`，而非绕过 `RequestProjector`）；`Budget` 执行 Token 上限；`Extension` 运行扩展模型中间件。**`OutputBudgetMiddleware`** 严格运行在 **`tool_call`** 中间件点（`OutputBudget -> Retry? -> Extension`），不位于 `model_call`。
7. **基于 `ContextReplaced` 的重投影循环。**
   当压缩生成新基线——无论是发送前的主动触发，还是在吐出任何内容前遇到 context-overflow 错误后的被动恢复——它通过返回 `ContextReplaced` 交回控制权，而不在栈内私自发起 `provider.stream()`。`Agent` 更新规范 `messages`，递增尝试计数（受 `max_overflow_retries` 封顶），并回到 `RequestProjector` 入口重启完整流水线，确保 `MediaMiddleware` artifact 解析、`S3` 治理、`convert_to_llm`、`before_provider_request` 与最内层归一化对每次尝试一视同仁。

### 最内层归一化不变量

在 `provider.stream()` 正前方，`loom-core` 对 `S1+S2` 执行 `normalize_request_messages(&mut request.messages)`，保证任何 hook、中间件或重试都无法把非法消息序列送上网络。它守住五条不变量：

1. **中断助手边界**：中断的 assistant 回合从报文视图移除，同时保留为配对边界，防止复用的 `tool_call_id` 误配到更早的轮次。
2. **跨 `Role::User` 完整配对**：按 `tool_call_id` 跨越夹在中间的普通 `Role::User` 消息及混合 `Role::User(Text + ToolResult)` 消息配对 `ToolResult`，并将普通用户文本按原序延后到该工具批次之后，100% 保留真实结果与真实错误。
3. **显式合成标记**：仅当工具结果确实缺失时，才生成带 `synthetic: true` 标记的占位错误（与真实工具失败 `synthetic: false` 严格区分），供策略与评测精确识别。
4. **`Role::Tool` 内容块净化**：任何非 `ToolResult` 的顶层块（`Text`、`Hint`、`Media`）均迁移至紧随其后的 `Role::User` 消息并保留来源信息，确保 OpenAI Chat、OpenAI Responses 与 Anthropic 都不会静默丢弃内容。
5. **严格幂等**：`normalize(normalize(xs)) == normalize(xs)`。

```text
输入消息序列：
  Assistant: [ ToolCall("c1"), ToolCall("c2") ]
  User:      [ Text("顺便检查 auth.rs") ]
  User:      [ Text("hook 附注"), ToolResult("c1", is_error=false) ]
  Tool:      [ ToolResult("c2", is_error=true, "E0308 mismatched types"), Hint("retry hint") ]

归一化后的 wire 消息序列：
  Assistant: [ ToolCall("c1"), ToolCall("c2") ]
  Tool:      [ ToolResult("c1", is_error=false),
               ToolResult("c2", is_error=true, "E0308 mismatched types") ]
  User:      [ Text("顺便检查 auth.rs") ]
  User:      [ Text("hook 附注") ]
  User:      [ Hint("retry hint") ]
```

---

## 4. 前缀缓存架构：`ContextEpoch`、轻量账本与工具空间治理

高缓存命中率不是碰运气，而是靠一套清晰的状态契约精确定义“历史字节什么时候允许变化”。

### `ContextEpoch` 与内存态 `ProjectionLedger`

**`ContextEpoch`** 代表一段连续请求周期：在此期间，已经发往模型的 `S0`–`S2` 字节保持严格不可变。`RuntimeSession` 通过轻量的内存态 `ProjectionLedger` 维护这一不变量：

```rust
pub struct ProjectionLedger {
    pub epoch_id: u64,
    pub epoch_reason: EpochSwitchReason,
    pub system_digest: String,
    pub tool_schema_digest: String,
    pub exposed_tool_defs: Vec<(String, String)>,
    pub s1_compaction_entry_id: Option<EntryId>,
    pub last_leaf_id: Option<EntryId>,
    pub catalog_generation: Option<u64>,
    pub frozen_overrides: HashMap<FrozenOverrideKey, CompactedView>, // 以 (entry_id, block_path) 为键
    pub last_stable_prefix_bytes: Vec<u8>,
    pub last_request_at: Option<Instant>,
    // ... 内部 Epoch 锚点与初始化状态
}
```

凡是在当前 Epoch 内已经投射过的条目，都保持完全一致的形态（原文或 `frozen_overrides` 中的冻结视图）；新追加的条目仅在首次出现时确定其投影形态（原文或创建时 `OutputBudget` 截断 + 句柄）。

| 事件 | 是否开启新 `ContextEpoch` | 原因 |
| :--- | :--- | :--- |
| 追加新的 `S2` 条目 | **否** | 纯前缀延伸，历史字节不变。 |
| 重新生成 `S3`（`ephemeral_tail`） | **否** | `S3` 位于缓存历史前缀之外。 |
| 在尾部追加新激活的延迟工具 | **否** | 在 `ContextReport` 中记为预期的工具前缀扩展，而非非预期分叉。 |
| 持久化压缩（替换 `S1`） | **是** | 新摘要基线与保留后缀替代了原前缀。 |
| 仅请求态 `microcompact` 修改已发历史 | **是** | 压缩视图冻结进新 Epoch 的 `frozen_overrides`。 |
| `S0` 系统提示发生变化（含渲染后的 S0 技能索引摘要或可用性变化） | **是** | 缓存前缀根部改变（`SystemPromptChanged`）；仅 slash、仅正文或被预算省略的技能变更只替换 `ResourceSnapshotHandle`，不开启新 Epoch。 |
| 工具移除、替换或重排（含 `Hook::tool_loadout`） | **是** | 工具 Schema 序列改变（`ToolSchemaChanged` / `SecurityRevocation`）。 |
| 分支 / 叶子切换（`last_leaf_id` 分叉） | **是** | 当前路径分叉，旧账本立即作废。 |
| 安全擦除或宿主显式重置 | **是** | 必须建立干净边界。 |

`ProjectionLedger` 刻意仅驻留**内存**而不落盘至 JSONL：服务端 KV-Cache 空闲数分钟即会过期，且 `microcompact` 本质上是请求级投影（绝不篡改规范历史）。进程重启恢复会话时，`RuntimeSession` 直接从最新的压缩条目与规范 JSONL 分支开启新 Epoch；配合可注入时钟与配置，在线与测试环境均保持 100% 确定性。

### 报文级缓存机制

#### Anthropic：三断点布局与合并尾部 `"user"` 消息

`AnthropicMessagesProvider` 维护 **3 个 ephemeral `cache_control` 断点**：
1. `tools` 数组的最后一项；
2. `system` 系统提示块；
3. **`S1+S2`（`request.messages`）**中最后一个允许的内容块。

由于 Anthropic 要求消息在 `"user"` 与 `"assistant"` 之间交替，`Role::Tool` 会编码为 `"role": "user"`。当 `S2` 末尾是 `tool_result`（或 `user` 消息）且 `S3`（`ephemeral_tail`）同样编码为 `"role": "user"` 时，二者必须合并进同一条 `"user"` 消息的 `content` 数组。编码器会在**追加 `S3` 内容块之前**，将 `cache_control` 精确锚定在最后一个允许的 `S2` 内容块上：

```json
{
  "role": "user",
  "content": [
    {
      "type": "tool_result",
      "tool_use_id": "call_42",
      "content": "test failed: E0308...",
      "cache_control": { "type": "ephemeral" }
    },
    {
      "type": "text",
      "text": "[context-item source=\"goal\" trust=\"trusted\" kind=\"reminder\"]\nobjective=fix type mismatch\n[/context-item]"
    }
  ]
}
```

若在合并之后再给末尾块贴 `cache_control`，断点就会落到每轮变化的 `S3` 上并导致持续未命中。结构化的 `ephemeral_tail` 分离使这一锚定规则准确且可验证。

#### OpenAI Chat 与 Responses：路由亲和性与确定性序列化

OpenAI Chat 与 OpenAI Responses 适配器均使用稳定的 **`session_id`**（**而非** `context_epoch`）确定性生成 `prompt_cache_key`。当 `microcompact` 或持久化压缩切换 Epoch 时，`S1`/`S2` 发生变化而 `S0` 逐字节不变；绑定 `session_id` 可让 `S0` 跨 Epoch 持续享受缓存路由亲和性。

同时，序列化保持不启用 `serde_json` 的 `preserve_order`（使用按字母序排列的 `BTreeMap` 键），`ToolSearchTool` 使用 `BTreeSet` 渲染 `Available groups:`（保持 2,048 字节上限与整数延迟工具计数），确保 `S0` 报文跨次运行逐字节确定。

### 三级工具空间治理

工具可用性变化来自三类截然不同的原因，分别对应清晰的缓存与安全契约：

1. **安全/权限不可见工具**（权限撤销、卸载、扩展世代失效或 `Hook::tool_loadout` 移除）：**立即移除**并开启新 `context_epoch`（`SecurityRevocation` / `ToolSchemaChanged`）。安全边界永远优先于缓存复用。
2. **暂时不可用工具**（例如只读或计划模式下的受限操作）：保持 `S0` 中的工具 Schema **逐字节稳定**，由 `ToolGate::Unavailable` 在 preflight 返回结构化 `ErrorKind::ToolUnavailable`（`details.code = "tool_unavailable_in_state"`、`SideEffectState::NotStarted`）错误，并在 `S3` 附上 1 行当前模式提示。参考宿主 `plan_ext` 已切换为 `ToolGate::Unavailable` 加 1 行 `S3` 提示（不再隐藏 Schema 或修改 `S0`），并统一执行 `read_only && read_only_hint && !destructive_hint`。
3. **延迟工具（Deferred Tools）**：`Toolkit` 在当前 Epoch 内维护显式的**尾部追加粘性激活顺序**——初始激活工具在前，新激活的延迟工具严格追加在尾部且不每轮自动停用抖动。`ToolSearchTool` 通过可插拔的 `ToolSearchIndex` trait（默认使用 `toolkit_search.rs` 中的确定性 BM25）按需检索激活。

> **关于 Anthropic 报文顺序的权衡**：由于 Anthropic 将 `tools` 序列化在 `system` 与 `messages` 之前，尾部追加一个新激活的延迟工具仍会在该激活轮次使下游 `system` 和 `messages` 缓存失效一次（但先前的工具定义缓存仍保留）。粘性激活把这一成本限制为“每个新工具最多发生一次”，同时 `ContextReport` 会将其明确标为预期的工具前缀扩展。

---

## 5. 统一 Token 压力模型与四层可恢复压缩

长会话要保持敏捷，既需要准确度量完整请求的 Token 压力，也需要靠有句柄兜底的分层压缩逐级减压。

### `ContextBudget` 数学模型

Token 预算统一收敛在 `ContextBudget`：

```rust
pub struct ContextBudget {
    pub context_window: usize,
    pub max_output_tokens: Option<usize>,
    pub reserve_ratio: f64,           // max_output_tokens 为 None 时的兜底比例
    pub safety_margin_tokens: usize,
    pub microcompact_ratio: f64,      // soft_limit = floor(input_limit * microcompact_ratio)
    pub s3_max_tokens: usize,         // 默认 2_000
    pub s3_retrieval_max_tokens: usize, // 默认 600
}
```

派生上限为：

$$
\text{output\_reserve} =
\begin{cases}
\text{max\_output\_tokens} + \text{safety\_margin\_tokens} & \text{若已指定} \\
\lceil \text{context\_window} \times \text{reserve\_ratio} \rceil & \text{否则}
\end{cases}
$$

$$
\text{input\_limit} = \text{context\_window} \mathbin{\dot{-}} \text{output\_reserve}, \qquad
\text{soft\_limit} = \lfloor \text{input\_limit} \times \text{microcompact\_ratio} \rfloor
$$

针对即将发出的**完整请求**（`S0` 系统提示 + 工具 Schema + `S1` + `S2` + `S3`），有效压力为：

$$
\text{effective\_pressure} = \max\!\Big(\text{local\_estimate}(\text{full\_request}),\; \text{epoch\_anchor\_usage} + \text{local\_estimate}(\Delta_{\text{since anchor}})\Big)
$$

其中 `epoch_anchor_usage` 记录当前 `context_epoch` 内最近一次 Provider 返回的 `prompt_tokens`（在每次持久化压缩或 `microcompact` 切换 Epoch 时重置）。取两者最大值同时覆盖两种风险：新到的大块工具输出或新 Schema 会立刻通过增量反映出来，而真实分词器计费也能兜住乐观的本地估算。

压力升高时按五步阶梯升级：
1. 由 `S3BudgetGate` 裁剪低优先级 `S3` 条目；
2. 由 `OutputBudgetMiddleware` 外存新产生的超大工具输出；
3. 对符合条件的较早工具批次执行 `microcompact`（预估节省 `>= min_savings_tokens`，默认 `256`），开启新投影 Epoch；
4. 执行持久化压缩，开启新持久化 Epoch；
5. fail-closed：若受保护的 `S0` 加必需工具配对本身已超过 `input_limit`，直接返回明确的配置/预算错误，绝不静默删掉指令或破坏工具配对。

### 统一句柄 `ContextHandle` 与克制的读取工具面

每一层可恢复压缩都会留下可校验的 **`ContextHandle`**，统一覆盖两种存储无关的来源：

- **`Artifact`（`blob:<sha256>`）**：`BlobStore` 中的内容寻址对象，记录 `bytes`、`chars`、`lines`、`media_type`、`source`、`trust` 以及可选来源 `entry_id` / `tool_call_id`。
- **`SessionEntry`（`entry:<entry_id>`）**：`SessionStore` JSONL 中的规范条目，记录 `role`、`bytes`、`source`、`trust`。

外部 URL 仅作来源记录，绝不替代内容寻址快照；每次读取均校验摘要或条目存在性。

为了避免常驻多个元工具撑大 `S0`，可选的模型读取工具面仅包含两个零本地文件系统依赖的工具：
- **`context_read(handle, offset, limit)`**：统一读取 `blob:<sha256>` 与 `entry:<entry_id>`，返回 `{ content, next_offset, total_bytes, handle, has_more }`，默认单页上限 **16 KiB**。
- **`context_search(query, filter, range, limit)`**：注册为 `ToolExposure::Deferred`（启用时通过 `tool_search` 按需加载），检索压缩前的会话历史，返回带角色与来源的 `entry:<entry_id>` 片段，输出上限严格控制在 **1,500 估算 Token**。

### 四层压缩体系

| 层级 | 触发与机制 | 保护契约 |
| :--- | :--- | :--- |
| **1. 输出预算（`loom-artifacts`）** | 在创建时处理超大的新工具输出。运行时 `RuntimeConfig.output_budget_chars` 为 `Option<usize>`（二级宿主默认 `None`；参考宿主 `loom-coding-agent` 设为 **24–32 KiB**）。 | 普通输出保留**头 + 尾**；`is_error == true` 优先保留**尾部根因**；始终完整保留 `blob:<sha256>` 收据（体积、行数）。 |
| **2. 批次/Epoch 轻压缩（`loom-session` + `loom-runtime`）** | 仅在达到 `soft_limit` 或空闲缓存 TTL 过期（可配，如经由可注入时钟判定 5 分钟）时触发。按**工具批次**分组（默认保留最近 **5 个工具批次**，`min_savings_tokens = 256`）。持久化 `SubagentNotification` / `TaskNotification` 条目不计入淘汰边界。开启新投影 Epoch 并冻结视图至 `ProjectionLedger.frozen_overrides`。 | 默认保护报错（`is_error == true`）、`ContentBlock::Media` 与不可压缩工具。保留 `tool_call_id` 配对、头尾预览或紧凑占位及完整句柄（已外存保留 `blob:`，否则保留 `entry:`）。绝不修改 JSONL。 |
| **3. 持久化压缩（`loom-session` + `loom-compaction` + `loom-runtime`）** | 将更早历史摘要成新的 `S1` 基线，按 inclusive 语义原样保留 `first_kept_entry_id` 及之后的条目。 | `ProviderSummarizer::render_block` 保留尾部错误根因、artifact 收据、`entry:` ID 与媒体引用；摘要模板包含 `## Failed Approaches & Error Evidence` 与 `## Recovery Handles`。被压缩条目仍可经由 `context_search` 和 `context_read(entry:...)` 找回。 |
| **4. 安全擦除** | 宿主策略显式要求清除敏感内容。 | 唯一不可恢复的例外：显式记录擦除原因，清理目标 blob/条目，并强制开启新 `context_epoch`。 |

为使宿主无需在 harness crate 中硬编码工具名即可标记高噪声非只读工具（如 `loom-coding-agent` 中的 `bash`），`loom-core` 在 `ToolSpec` 上提供领域无关的元数据枚举：

```rust
pub enum ResultCompactability {
    Default,      // read_only_hint == true 时视为 Compactable，否则为 Protected
    Compactable,  // 宿主显式标记高噪声非只读工具的输出可压缩
    Protected,    // 永不参与 microcompact（报错与 Media 始终为 Protected）
}
```

### 权威指令与资源预算

- **`AGENTS.md` 工作区就近保留（32 KiB）**：在 `DEFAULT_CONTEXT_MAX_BYTES` 上限内，`AGENTS.md` 保持 `require_trust: false`（`SYSTEM.md` 与 `APPEND_SYSTEM.md` 保持 `require_trust: true`）。超出 32 KiB 时优先保留用户全局配置与离工作区最近的文件，从最外层祖先文件开始裁剪，确保含截断标记在内的总字节数严格在预算内。
- **技能元数据索引（16 KiB）**：`DefaultSkillIndexRenderer` 通过确定性两阶段公平降级（`full -> - <name> -> omitted`）将 `S0` 技能索引（含指引、条目、换行与 footer）严格封顶在 16 KiB（`DEFAULT_SKILLS_METADATA_MAX_BYTES`），区分 `Some(0)`（空索引 + 诊断）与 `None`（无上限），全内联技能时省略路径指引，并在 `skills_enabled = false` 或 `skill` 工具被过滤时省略 `# Skills`。
- **`SkillTool` 分页与 `BoundedSkillLoadCache` 去重**：`VerifiedSkillBodyReader` 执行 1 MiB 文件上限、24,000 B UTF-8 安全分页、`offset == 0` 附带 <= 4 KiB bundle 清单，并将分页 footer 固定在最末行以便与 `OutputBudgetMiddleware` 头尾截断协同保留 `blob:<sha256>` 与恢复偏移。`RuntimeSession` 持有默认 256 条上限的 `BoundedSkillLoadCache`，按 `(skill_name, expanded_body_digest, snapped_offset, page_bytes)` 去重（`refresh = true` 绕过）。缓存在模型切换与常规重建时保留，在有效资源重载、持久压缩（`ContextReportObserver`、`AgentEvent::CompactionEnd`、`CacheClearingCompactionHandler`）、`microcompact`、分支/会话切换（`switch_leaf`、`fork`、`switch_session`、`reset_to_new_session`、`shutdown`）以及每次子 Agent 派生与 `resume_child` 时清理或新建。

---

## 6. 注意力管理、来源隔离与防死循环策略

如果 `S3` 没有严格治理，注意力稀释很快就会在提示词最末尾卷土重来。`loom-harness` 通过三套可组合机制守住尾部秩序。

### `S3BudgetGate` 与注意力复述

所有进入 `ModelRequest.ephemeral_tail` 的 `S3` 条目——无论来自 `Hook::request_context`、计划状态、目标提醒、防循环提示还是外部 `S3ContextSource` 插件——都必须经过 `S3BudgetGate`。默认总上限为 **2,000 估算 Token**（宿主可配），其中 **600 Token 子配额**严格保留给**每轮瞬态项**（如实时运行中任务状态摘要、外部检索片段）。持久化完成通知（`SubagentNotification` / `TaskNotification`）严格属于 **`S2`**（受统一 6,000 字符返回预算 + `BlobStore` 溢出 + 不计入 `microcompact` 批次淘汰约束），绝不占用这一 600 Token `S3` 子配额。

超预算时按五步确定性裁剪：
1. 按 `dedupe_key` 去重；
2. 丢弃最低优先级的扩展提醒；
3. 截短外部检索与参考条目；
4. 将计划进度压缩为一行摘要 + 计划句柄；
5. 保留最高优先级核心项：目标、1–3 个下一步、活跃阻塞项、错误证据（优先级严格低于 `PRIORITY_GOAL`，确保紧预算下真实用户目标优先存活）与恢复句柄。

这种受控的**注意力复述（Attention Recitation）**让关键目标紧贴生成位置保持清晰，同时不膨胀 `S0`、不破坏 `S1`+`S2` 缓存前缀。

### 指令与数据分离（`ProvenanceFormatter`）

归因信封由 `loom-runtime` 投影层内可插拔的 `ProvenanceFormatter` trait 渲染——位于 `loom-providers` 之外，确保三家 Provider 适配器保持纯 wire 职责且产出完全一致的格式。

默认对 `S3` 注入项及显式标记为不可信的外部/检索内容包裹如下信封：

```text
[context-item source="external_retrieval" trust="untrusted" kind="snippet"]
<正文中的字面 [/context-item] 会被转义>
[/context-item]
```

转义正文中的字面 `[/context-item]` 可防止定界符伪造。普通工作区工具输出（如 `read_file`、`bash`）默认**不包裹**，避免平白增加 Token 噪声；有更严格需求的宿主可替换 `ProvenanceFormatter`。需要强调的是，来源信封仅提供供模型推理参考的**归因提示**，真正的安全授权边界始终在 `loom-policy`。

### 分层、错误感知的防死循环检测器

已实现为 `FailureLoopGuard`（`"runtime:loop_guard"`）：一个可选、宿主可关闭的 `S3` 贡献器与调用前升级门控，在有界滑动窗口（默认 `16`）内跟踪非 `synthetic` 工具执行，同时检测连续（`A-A`）与交错（`A-B-A-B`）循环：
- **`is_error == true`**：匹配重复达 **`>= 2`** 次触发；错误指纹基于 `(tool_name, canonical_args_hash, outcome_class)`（取自 `ToolFailure.{kind, phase, code}`，无结构化信息时取归一化首行），忽略完整输出正文，因此相同根因但报错文本变化的重试仍会命中。
- **`is_error == false`**：基于 `output_digest` 匹配重复达 **`>= 4`** 次触发（兼容合法的轮询与翻页）。

提醒次数受 `max_nudges: 3` 上限约束，仅写入 `S3` 而不篡改历史消息。可选升级（`escalate_after: 4`）支持 `NudgeOnly`（默认）、`DenyToModel`（`ErrorKind::Conflict` / `repeated_failure_loop`、`SideEffectState::NotStarted`）、`Ask`（复用 `ToolGate::Ask` / `PermissionBroker`，获批后重置计数）与 `AbortRun`（以 harness `FailureRecord` / `AbortTurn` 终止当前轮次）。

---

## 7. 子 Agent 上下文协议与隔离边界

只有同时收紧**子会话入口**与**父会话出口**，任务委派才能真正保持主上下文干净。

执行期身份、状态、服务、取消与预算派生由[执行上下文架构](execution-context.md)单独定义。下文的 `ChildContextManifest` 负责模型/任务交接；`ChildExecutionSpec` 负责执行派生，并根据 manifest 收窄执行上限，而不是重复其字段。

### `ChildSessionMode::Fresh` 隔离与 `ChildContextManifest`

`loom-subagent` 仅采用 **`ChildSessionMode::Fresh`** 模式——子会话绝不隐式 fork 父会话的历史、动态 `S3` 计划/目标提醒或隐式句柄。每次派发通过精炼的 `ChildContextManifest` 显式移交上下文：

- `task_brief`
- `context_refs: Vec<ContextHandleRef>`
- `constraints`
- `completion_criteria`
- `return_contract`
- `context_budget`
- `return_budget`

### 子侧安全与工具纪律

- **`ScopedHandleReader` + `ScopedBlobStore` 白名单**：子会话的 `context_read` 与 artifact 后端仅允许读取 `ChildContextManifest.context_refs` 显式授权的句柄以及子会话自身创建的句柄，对任何越权的父级 `blob:<sha256>` 或 `entry:<entry_id>` 访问执行 fail-closed 拒绝。
- **按需延迟工具纪律**：子会话仅激活其 `tools` 白名单显式列出或标记为 `default_active` 的工具；其余 `ToolExposure::Deferred` 工具留在 `tool_search` 背后。

### 结构化返回信封与统一预算

所有子会话返回均遵循统一的结构化信封：`summary`、`key_findings`、`changes_or_outputs`、`evidence_refs`、`open_issues`、`next_recommendation` 与 `child_session_id`。

统一的**返回预算**（默认 **6,000 字符**，宿主可配）同时约束全部四条返回路径：
1. 前台 `delegate` 返回结果；
2. 后台 `ChildNotification` 通知；
3. 子向父中期汇报 `send_message` / `report_to_parent`（`SubagentNotificationKind::Message`，已替代原 `RespondToCoordinatorTool`）；
4. 失败通知（始终保留尾部错误根因、`child_session_id` 以及溢出后的句柄）。

超大的调研报告（例如 50 KB）或 diff（例如 200 KB）完整溢出至 `BlobStore`，父上下文仅接收紧凑的结构化摘要与 `blob:<sha256>` 句柄。后台持久化通知（`SubagentNotification` 与 `TaskNotification`）留在 **`S2`**，且不会推动父会话的 `microcompact` 批次淘汰窗口。

---

## 8. 环境错误处理与恢复契约

> 状态：**Implemented** — 设计记录与代码审计证据见 [2026-12-27-environment-error-handling.md](../../.agents/notes/implemented/architecture/2026-12-27-environment-error-handling.md)。

当失败退化成无类型文本、丢失 `synthetic` 标记、在压缩中擦除根因或盲目重放副作用操作时，上下文退化会迅速放大。Harness 将所有环境错误视为有类型、有路由、有界的上下文事实，同时保持 Provider 报文逐字节稳定。

### 分段落点与报文不变性

| 表面 | 错误表达 | 契约规则 |
| :--- | :--- | :--- |
| **Provider 报文（`S0`–`S2`）** | 仅 `content` + `is_error`（按配置含 `tool_name`） | 编码器忽略 `ToolFailure` 与 `synthetic`，报文与前缀缓存键不变。 |
| **`S0` / `S1`** | 不放动态错误 | 临时状态限制走 `ToolGate::Unavailable` + 1 行 `S3` 提示，不改 `S0`（参考宿主 `plan_ext` 统一执行 `read_only && read_only_hint && !destructive_hint`）。 |
| **`S2` 对话历史** | `ToolResult { synthetic, failure: Option<ToolFailure>, ... }` | 由 `tool_batch`、`AgentEvent::ToolExecutionEnd`、`turn.rs`、`child.rs`、`suspension.rs` 共享同一构造路径。真实失败 `synthetic: false`；harness 占位（`MaxTokens`/取消/中止/废弃挂起）`synthetic: true`。 |
| **`S3` 临时工作尾** | `runtime:error_evidence` + 有界能力健康行 | 优先级设为 `PRIORITY_GOAL - 5`（`95`，仍属 `S3Category::GoalOrError`），紧预算下真实目标优先存活。按信任等级拆分：宿主/Provider 摘要标 `Trusted`；不可信工具/MCP/扩展错误文本与 hint 独立标 `Untrusted` 并走 `DefaultProvenanceFormatter`。 |
| **持久日志与协议** | `EntryKind::InvocationEnded.error: Option<FailureRecord>` + 脱敏 `loom-protocol` 事件 | 落盘、投影与下发前先经 `redact_text`（含 URL userinfo 脱敏）与 `redact_json`。Tier 4 `erase_for_security` 擦除 `ToolResult.failure`、`InvocationEnded.error` 及内存态错误/循环/thrash 缓存。 |

### 核心恢复契约

- **统一分类与维度**：所有错误归入 `FailureOrigin`、`ErrorKind`（扩展 `ToolUnavailable`、`CompactionThrashing`、`PolicyUnavailable`、`ContentFiltered`、`ApprovalTimeout`、`UserRejected`、`SuspensionExpired`、`BudgetExhausted`）、`ErrorPhase`（扩展 `Policy`、`Budget`）、`ErrorDisposition`、`SideEffectState`（`NotStarted`、`None`、`Committed`、`Unknown`）与 `ErrorVisibility`，由 `FailureRecord` / `ToolFailure` 承载。
- **副作用未知与禁止自动重放**：`SideEffectState` 对齐既有 `ReplaySafety` 与 `OperationOutcomeStatus::Interrupted { outcome_unknown }`。非只读调用进入工具体后发生失败/超时/取消/panic 且无显式结果确认时默认 `Unknown`，harness/recovery 严禁自动重放；模型再次发起调用默认不硬拦截，但通过 `S2`/`S3` 明确提示先检查状态（宿主可另加策略收紧）。
- **Provider 分类与重试边界**：
  - attempt-0 空流在 `!cancel.is_cancelled() && !attempt_replaced_context` 时重试；取消竞态在 `details.interrupted_error` 保留脱敏有界原错误摘要。
  - `stream_protocol_error` 拆分为可重试的 pre-content 传输/解码错误，以及不可重试的 `ErrorKind::ContentFiltered`（`refusal`、`sensitive`、`content_filter`）和终态语义停止（`response.cancelled`、未知 stop/finish reason）。
  - Anthropic `model_context_window_exceeded`：零内容阶段映射为 `ErrorKind::ContextOverflow`（`CompactAndRetry`）；已输出内容后映射为 `StopReason::MaxTokens`（保留 partial、拒绝 partial `tool_use` 并标记下轮检查压缩）。
  - 从原始 `HeaderMap` 解析响应头：显式 quota/billing/spend-cap 即使带 `Retry-After` 仍为不可重试 `QuotaExhausted`；`x-should-retry: false` 禁止同请求瞬时重试，但允许改变请求态的单次 401 OAuth 刷新与 `ContextOverflow` 压缩重投影；退避顺序为 `retry-after-ms` -> `Retry-After` -> 厂商 reset 头（OpenAI Go duration、Anthropic RFC 3339 / epoch）。
- **能力健康快照**：`CompositeExtensionHost` 提供非破坏性只读摘要（不消耗 `take_runtime_errors()`），按 `mcp`/`extensions` feature 门控。
- **压缩韧性与 thrash 检测**：`ProviderSummarizer` 通过注入 `RetryConfig` 复用 `loom-core` 重试 helper，保留 `[synthetic]`、`arguments_error` 与 `ToolFailure` 元数据且总长受 `max_chars` 约束；`is_error == true` 嵌套截断保留结构不拍平；轮内与跨轮低收益压缩触发 `ErrorKind::CompactionThrashing`。
- **主动审批超时与 turn 闭环**：`ProtocolPermissionBroker` 使用主动 `tokio::time::timeout_at` 产生 `ApprovalTimeout`（并行支持 `UserRejected` 与 `SuspensionExpired`）。`turn.rs` 仅在 assistant `store.append` 成功后登记 `pending_calls`，跳过活体 `SuspensionRecord`，并在 `loop_result.is_err()` 时尽力补齐结果与 `InvocationEnded.error`。

---

## 9. 可观测性、报文级缓存模拟与离线评测

上下文退化极少抛出运行时异常——一次非确定性的集合遍历或一个偏移的断点就足以让缓存命中率悄然腰斩。`loom-harness` 从三个层次保障可验证性。

### 每次请求的 `ContextReport`

每次模型调用都会生成一份纯元数据结构的 `ContextReport`（经由 tracing、runtime observer 或 app-server 诊断输出，绝不复制敏感正文）：

- `context_epoch`、`epoch_switch_reason`
- 各分段估算 Token：`s0_estimated_tokens`、`s1_estimated_tokens`、`s2_estimated_tokens`、`s3_estimated_tokens`、`total_estimated_tokens`、`input_limit`、`soft_limit`
- 前缀指纹：`system_digest`、`tool_schema_digest`、`stable_prefix_hash`
- 稳定性指标：`lcp_bytes`（相对上一请求的最长公共前缀字节数）、`prefix_lcp_ratio`（发送前 `lcp_bytes / prefix_bytes`，与 Provider `cache_hit_ratio` 区分）、`first_unexpected_divergence` 与 `tool_activation_extended`
- `S3` 统计：`s3_sources`、`s3_trimmed_count` 与 `s3_dropped_count`
- 投影压缩统计：`microcompacted_count` 与 `omitted_media_count`
- Provider 遥测：`input_tokens`、`cache_read_tokens`、`cache_write_tokens`、`cache_hit_ratio`（严格基于 Provider `Usage` 计算）与 `cold_start_or_ttl`（以及可选的 `hook_summary` 与 `middleware_report`）
- **错误遥测**（在发送前失败与压缩失败时同样输出终态报告）：`error_evidence_count`、`last_error_kind`、`retry_count`、`loop_nudge_count`、`loop_escalation_count`、`synthetic_tool_result_count`、`compaction_failure_count` 与 `compaction_thrash_count`。

### 报文级离线前缀缓存模拟器（`loom-testing`）

模拟器不满足于检查抽象的 `ModelRequest` 结构体，而是直接校验 `AnthropicMessagesProvider`、`OpenAiChatProvider` 与 `OpenAiResponsesProvider` **真正编码出来的 JSON 报文**：
- 验证 Anthropic 3 个 `cache_control` 断点的精确位置——确保合并尾部 `"user"` 消息时零断点落在 `S3` 上；
- 验证同一会话跨 `microcompact` 与持久化压缩 Epoch 时，OpenAI `prompt_cache_key` 保持稳定；
- 在覆盖 `S0` 稳定、`S3` 变更、粘性工具激活、计划编辑、轻压缩 Epoch 与持久化压缩 Epoch 的 40 步受控轨迹上，以 **`>= 90%` 热前缀缓存命中率**为目标进行断言。

### 请求级 `loom-evals` 十大确定性场景

`loom-evals` 扩展 `Expect` 以直接断言录制请求与 `ContextReport`，内置 10 个离线基准场景：

| # | 场景 | 验证不变量 |
| :--- | :--- | :--- |
| 1 | 50 步目标保持 | 目标、下一步与阻塞项持续留在 `S3`。 |
| 2 | 10 步后大输出恢复 | 输出溢出至 `BlobStore`，`context_read(blob:...)` 校验精确摘要。 |
| 3 | 错误尾部根因保留 | 报错尾部穿透 1–3 层压缩得以留存，模型据此定位修复。 |
| 4 | 重复动作防循环提示 | 按错误（`>= 2`）/ 非错误（`>= 4`）阈值仅通过 `S3` 发出建议提醒。 |
| 5 | 粘性工具激活 + 即时安全撤销 | 延迟工具尾部追加不扰动旧 Schema；撤销立即切换 Epoch。 |
| 6 | 50K 子报告 + 200K diff | 完整载荷溢出至 `BlobStore`，四条返回路径均严守 6,000 字符上限。 |
| 7 | 压缩后历史搜索与读取 | 延迟 `context_search` 查出 `entry:` 句柄，`context_read` 精确回读。 |
| 8 | 不可信 `S3` 注入与投毒隔离 | 三家 Provider 报文均正确包裹并转义闭合标签，权限不越界。 |
| 9 | 失控扩展超大 `request_context` | `S3BudgetGate` 将 `S3` 限制在 2,000 Token 内并保住目标与错误。 |
| 10 | 脱离 `loom-coding-agent` 的二级宿主 | 独立启用、替换并彻底关闭全部可选上下文策略。 |

---

## 10. 微内核分层与刻意的设计取舍

`loom-harness` 是面向多种应用形态（编码 CLI、语音助手、个人助理、领域工具）的领域无关微内核。每项能力均落在最小归属层，外部宿主无需 fork 即可启用、替换或彻底关闭：

| 层级 / Crate | 归属职责 | 二级宿主控制方式 |
| :--- | :--- | :--- |
| `loom-core` | `ModelRequest.ephemeral_tail`、`RequestProjector`、`Agent` 重投影循环、最内层 `normalize_request_messages`、`ResultCompactability`、粘性 `Toolkit` 激活、`ContextItem` 元数据（零 I/O） | 默认恒等投影器；`ephemeral_tail` 可选；零编码 Agent 假设 |
| `loom-artifacts` | `ContextHandle::Artifact`、头尾/错误尾部截断、`OutputBudgetMiddleware`、分页 `BlobStore` 读取器 | 替换 `BlobStore` 后端或置 `output_budget_chars = None` |
| `loom-session` | 规范条目、`ContextHandle::SessionEntry`、批次 `microcompact`、历史搜索/读取辅助、inclusive 压缩 | 纯库函数，宿主按需调用 |
| `loom-compaction` | `ContextBudget`、Epoch 感知 Token 估算、`CompactionHandler` / 触发契约 | 替换估算器/处理器或完全禁用压缩中间件 |
| `loom-runtime` | `ContextEpoch`、`ProjectionLedger`、投影器、`ContextReportObserver`、`S3BudgetGate`、`ProvenanceFormatter`、防循环贡献器、`context_read` / 延迟 `context_search`、可选 `MediaMiddleware`（仅执行 `Artifact -> Base64` 解引用）、`ContextReport`、`ToolSearchIndex`、`AGENTS.md` 截断、`ProviderSummarizer`、`CacheClearingCompactionHandler` | 全部经由 runtime config (`Option<...>`) 开关或注入 |
| `loom-providers` | Anthropic `S2` 锚定 `cache_control`、OpenAI `prompt_cache_key`、`ephemeral_tail` 编码、`Role::Tool` 净化、模型媒体能力与协议限额校验（网络 I/O 前返回 `UnsupportedMedia`） | 按 Provider 配置缓存开关；严格纯 wire |
| `loom-subagent` | `ChildContextManifest`、结构化返回信封、覆盖全部 4 条路径的 6,000 字符上限与溢出、`ScopedBlobStore` + `ScopedHandleReader`（`blob:` + `entry:`）、延迟工具纪律 | 可配 `return_budget` / `BlobStore`；crate 本身可选 |
| `loom-resources` | 16 KiB 公平降级 `SkillIndexRenderer`、校验分页 24,000 B `SkillTool`、4 KiB bundle 清单、`ResourceSnapshotHandle`、`BoundedSkillLoadCache` 去重 | 可选能力 crate；渲染器、读取器、提供者与缓存均可替换或关闭 |
| `loom-coding-agent` | 参考宿主接线：实时计划摘要置入 `S3`、默认 `output_budget_chars`（24–32 KiB）、给 `bash` 等高噪声工具标注 `ResultCompactability::Compactable` | 仅作参考宿主，不被任何 harness crate 依赖 |

### 四项刻意的设计取舍

1. **不使用 Provider 原生 `allowed_tools`（`ToolChoice::AllowedTools`）。**
   Anthropic Messages API 不支持 `allowed_tools` 子集列表，OpenAI 兼容网关在支持度与 `tool_choice` 变化时的缓存行为上差异显著。保持 `S0` 工具 Schema 稳定，并通过 preflight 结构化 `tool_unavailable_in_state` 错误与 1 行 `S3` 模式提示来约束临时不可用状态，在三家 Provider 上行为完全一致且零 API 脆弱性。
2. **通过 `S3ContextSource` 外接语义记忆，而非内置重量级 `SemanticMemoryStore`。**
   不同应用（个人助理、语音助手、企业工具）对跨会话存储、过期与检索模型的需求截然不同。提供通用的 `S3ContextSource` 扩展缝、`S3BudgetGate` 与 `ProvenanceFormatter`，让任何外部记忆系统都能干净接入，同时避免在 harness crate 中固化一套推测性的存储抽象。
3. **绝不为防循环而随机改写历史模板。**
   改动历史消息文案会直接摧毁 KV-Cache 前缀并破坏确定性回放调试。基于 `S3` 的温和建议提示可以在不改变 `S0`–`S2` 任何字节的前提下打破死循环。
4. **将 `ProjectionLedger` 保留在内存，不将瞬态投影状态写入 JSONL。**
   Provider KV-Cache 在数分钟空闲后自然过期，且 `microcompact` 严格属于请求级投影，从不改写规范历史。内存态账本既避免了瞬态元数据让 JSONL 膨胀，又能保障在线会话的 Epoch 内不可变性以及恢复时的确定性新 Epoch 重建。

---

优秀的上下文工程把每一个 Token 都视为受契约约束的系统资源：依赖缓存之处保持逐字节静止，关乎注意之处按预算新鲜复述，需要压缩之处留下可校验句柄，跨 Agent 边界严格隔离，并最终在真实序列化报文上持续度量。当这些边界稳固成立时，第四十轮依然能像第一轮一样冷静、经济、清晰。
