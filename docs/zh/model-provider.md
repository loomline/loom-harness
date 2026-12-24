# `loom-harness` 模型与提供方层架构

[English](../model-provider.md) | 中文

> 配套设计记录：[2026-12-23-model-provider-layer.md](../../.agents/notes/proposed/architecture/2026-12-23-model-provider-layer.md)
>
> 横切规划：[系统优化计划](system-optimization-plan.md)
>
> 状态：拟议架构。本文定义模型与提供方层的目标契约，不代表这些 API 已经落地。本文建立在[上下文工程](context-engineering.md)、[执行上下文](execution-context.md)、[中间件](middleware.md)、[钩子](hooks.md)、[工具、技能与 MCP](tools-skills-mcp.md)与[子代理](subagent.md)之上，并保留历史设计记录中已经确定的决策。

模型与提供方层是 harness 循环与各模型厂商之间的接缝。它负责把与厂商无关的 `ModelRequest` 转成提供方期望的精确报文，把提供方的流还原为按 block 索引的 `ModelEvent` 和一个终态 `Message`，并描述每个模型具备哪些能力。循环、压缩、结构化输出、子代理以及各宿主都依赖这条接缝，而不需要知道对面是哪家厂商。

---

## 1. 为什么这一层需要独立设计

一个朴素设计会把三件互相独立的事情绑在一起：**wire 协议**、**提供方账号/端点**、**模型能力**。改动其中之一就会迫使另外两者跟着改。

下面是当前代码中已经暴露的具体问题：

- OpenAI Chat Completions 的 `gpt-5` 与 OpenAI Responses 的 `gpt-5` 共用同一个模型 id。`ModelCatalog::builtin()` 以 id 为键并按 id 去重，两种协议变体互相覆盖；要使用 `openai-responses` 只能靠 provider 或虚拟模型绕开，而不是靠键本身区分。
- `OpenAiRequestFlavor` 是单个枚举（`Auto`/`OpenAi`/`OpenAiCompatible`/`DeepSeek`），由 base URL 推断。某个兼容网关如果既需要 `max_completion_tokens` 又不需要 `developer` 角色，或者把推理内容放在另一个字段名里，就会落在枚举值之间，只能在代码里新增变体。
- 接入一个 Anthropic 兼容网关，需要保留 Anthropic 的 wire 形状却更换 base URL、headers 与鉴权。协议是可复用的；厂商名并不是正确的抽象。
- 扩展 ABI 接受 `ProviderContribution.catalog_models`，但运行时只选用 `contribution.provider`。扩展即使注册了 provider 及其模型，如果宿主不另外写配置，模型选择仍然会失败。
- `loom-providers` 与 `loom-compaction` 各自维护 chars-per-token 和媒体 token 常量，各自漂移，导致预算估算与提供方 usage 不一致。
- 媒体能力门控位于编码 agent 的 `MediaMiddleware`，而不是提供方边界。跳过编码 agent 栈的二级宿主可能把模型不接受的媒体发出去，收到的是厂商报错而不是结构化的 `UnsupportedMedia` 失败。

目标方案把三条轴拆开：

```
WireApi            anthropic-messages | openai-chat | openai-responses | 扩展自定义
ProviderId         一个已配置的端点：base_url、auth、headers、compat、models
ModelCatalog 条目  能力、定价、推理等级、缓存、结构化输出
```

**adapter** 以 wire 协议为键；**provider** 是绑定到 adapter 的配置；**模型条目** 是绑定到 provider/model 对的能力元数据。三者互不拥有。

---

## 2. 当前状态

本节记录已经存在的内容，使方案可以被当作一份增量来阅读。

**核心契约**（[`crates/loom-core/src/provider.rs`](../../crates/loom-core/src/provider.rs)）：

- `ModelProvider` 只有 `name()` 与 `stream(ModelRequest) -> ModelStream`；不存在 `ModelResponse` 类型，终态单位是 `ModelEvent::Message(Message)`。
- `ModelRequest` 携带 `model`、`system`、`messages`（S1+S2）、`ephemeral_tail`（S3）、`prompt_cache_key`、`tools`、`params`、`cancel` 以及压缩重试计数。`ModelParams` 携带 `max_tokens`、`temperature`、`thinking`、`response_schema`、`top_p`、`stop`、`tool_choice` 与 `extra`（最后合并，冲突时覆盖标准字段）。
- `ContentBlock` 覆盖 text、带不透明签名的 thinking、tool call、tool result、media（`Base64`/`Url`/`Artifact`）、hint 与 custom。`Message` 记录 `provider`/`model` 来源，供适配器在 handoff 时丢弃外源 `Thinking`。
- `Usage` 含 `input_tokens`、`output_tokens`、`cache_read_input_tokens`、`cache_creation_input_tokens` 与 `budget_units`；`prompt_tokens()` 把缓存 token 加回输入。
- `ModelEvent` 按 block 索引（`TextDelta`、`ThinkingDelta`、`SignatureDelta`、`ToolCallStart`、`ToolCallArgsDelta`、`BlockEnd`），并以唯一的 `Message` 或 `Error` 结束。
- `LoomError` 按 `ErrorKind` 分类，可重试类为 `RateLimit`、`Upstream`、`Network`、`Timeout`。`RetryMiddleware` 是唯一重试拥有者；提供方只做一次尝试。

**适配器与工厂**（[`crates/loom-providers/src/lib.rs`](../../crates/loom-providers/src/lib.rs)）：

- 模块布局：`spec.rs`、`factory.rs`、`transport.rs`、`provider_core.rs`、`catalog/{mod,overlay}.rs`、`anthropic/{adapter,count_tokens,mod,models,provider,request,stream}.rs`、`openai/{mod,models}.rs`、`openai/chat/{adapter,compat,mod,provider,request,stream}.rs`、`openai/responses/{adapter,mod,provider,request,stream/{mod,events}}.rs`。
- `ProviderFactory` 以规范 `WireApi` 键（`anthropic-messages`、`openai-chat`、`openai-responses` 或宿主注册的自定义协议）映射到无状态的 `WireAdapter` 构造器。`ModelCatalog::builtin()` 委托给 `ProviderFactory::builtin().builtin_catalog()`。
- `ProviderConfig` 携带 `provider`、`api`、可选 `base_url` 以及用于协议专有选项的开放 `options` map（`prompt_cache`、`compat`）。`ProviderSpec` 汇总 `ProviderConfig`、`Option<ProviderAuthSpec>`（`Standard` 或 `Custom`）、headers、HTTP client、能力/目录、流空闲超时与 header 钩子。
- 共享 `ProviderCore` 在全部 5 处身份位置（`name()`、输出 `Message.provider`、`outbound_blocks` 外部 thinking 过滤、`ProviderRequestContext.provider` header 钩子与 `effective_capabilities` 目录查找）统一 `provider_name`，同时为 HTTP/流报错保留固定的协议 `error_label` 前缀。共享 `transport.rs` 集中处理 SSE 流式传输、鉴权/header 应用、错误分类与空闲超时。
- 三个内置提供方：`AnthropicMessagesProvider`、`OpenAiChatProvider`（由可组合的 `OpenAiChatCompat` 开关配置，`request_flavor` 预设作为简写保留）与 `OpenAiResponsesProvider`。共享模块覆盖请求构造、SSE 解码、参数映射、错误分类、retry-after 解析、鉴权/API-key 存储、header 钩子、媒体限额、token 计数、目录/覆盖层/选择与定价估算。
- Anthropic 插入最多三个 ephemeral `cache_control` 断点（最后一个 tool、system、S0–S2 最后一个允许的 block），对 thinking 预算做 clamp，开启 thinking 时省略 temperature，跳过不支持的 block 时保持 dense index。
- OpenAI Chat 推导 `reasoning_effort`，支持三种 reasoning delta 字段名回放，把 tool result 媒体提升到后续 user 消息，并把 inclusive 的 OpenAI prompt token 归一化为 exclusive input 加缓存计数。
- OpenAI Responses 发送 `store: false`，把 system 映射为 `instructions`，通过加密内容回放 reasoning item，透传 `prompt_cache_key`，并把 `.done`/completed 状态视为权威。
- 目录：`ModelCatalog` 为每个模型维护 declared 与 effective 能力；`ModelCatalogOverlay` 支持移除、虚拟模型与覆盖；`refresh_from_url` 做条件刷新；`ModelSelectionHook` 校验替换；`ModelPricing` 做成本估算。

**运行时与宿主**：

- [`loom-runtime/src/provider.rs`](../../crates/loom-runtime/src/provider.rs) 通过 `ProviderFactory` 与 `ProviderBuildRequest`（内置 `KeySource` 区分 `ApiKeyStore` 与闭包查找以保持严格的环境变量隔离）构造提供方：同名扩展 contribution，其次 `provider_policy`，最后配置 `build_provider`。`SessionOptions::with_provider_factory` 支持注入自定义工厂；`prompt_cache` 按 provider > 全局 > 目录解析。未在配置中显式声明的内置提供方也会遵守 `base_url_env_key`；未显式设置 compat 时保持为 `None`，由 `OpenAiChatProvider` 按默认 base URL 延迟推断。
- [`loom-runtime/src/catalog.rs`](../../crates/loom-runtime/src/catalog.rs) 通过 `validate_providers_with_factory` 校验提供方，以注入的基础目录加上 `[providers.<name>.models]` 和 `[models.<id>]` 构建有效目录，解析 model/provider 优先级，按有效 `WireApi::AnthropicMessages` 默认化 `max_tokens`，并对 thinking 做 clamp。
- [`loom-runtime/src/session/selection.rs`](../../crates/loom-runtime/src/session/selection.rs) 先运行 `model_select` 再运行 `thinking_select`，对目录校验，按 `WireApi::AnthropicMessages` 默认化 `max_tokens`，并在 `switch_model` 时重建 provider。
- `loom-embed` 暴露 `EmbeddingBuilder::with_provider_factory`，并重新导出 `ProviderFactory`、`WireAdapter`、`ProviderConfig`、`ProviderSpec`、`ProviderAuthSpec`、`ProviderBuildRequest` 与 `validate_providers_with_factory`。
- `loom-coding-agent` 将提供方构造统一到 `config::build_provider(config, resolved, request)`，通过 `Config::load_paths_with_factory` 校验配置，并在子代理派生时透传 `services.provider_factory()`。
- `loom-protocol` 的 `model/list` 只暴露四个字段（`id`、`provider`、`context_window`、`max_output_tokens`），另有 `session/set_model`、`session/set_thinking`。
- 扩展通过 `provider:register` 与 `ProviderContribution` 注册提供方；Lua 暴露 `loom.register_provider`、`loom.model.complete` 以及 header/request 钩子。

**已知缺口**：

1. 目录仅以模型 id 为键；协议变体互相冲突。
2. 扩展的 `catalog_models` 未合入有效目录。
3. `refresh_from_url` 与 `AnthropicMessagesProvider::count_tokens` 仅在库内可用，未接入运行时。
4. OAuth/凭据存储只是库能力；provider 构造路径从不选用 OAuth，除 token 自身过期检查外没有 401 刷新路径。
5. `OpenAiChatCompat` 已作为可组合开关在 `OpenAiChatProvider` 上落地；旧版 `request_flavor` 预设作为配置简写保留。
6. token/媒体估算常量在 `loom-providers` 与 `loom-compaction` 中重复。
7. 媒体门控由 `loom-coding-agent` 施加，而非提供方请求边界，也未按 effective 模型能力判断。
8. Anthropic 上 `response_schema` 被静默忽略，而不是按能力选择结构化输出策略。
9. `ModelRequest` 直接携带 `cancel`，而不是带 deadline/trace 的 attempt 上下文。
10. 模型/提供方层没有可选路由或 fallback 缝；选择只在调用前评估一次。
11. 上下文与中间件报告（缓存命中、attempt 报告）只走 tracing；协议侧除 usage 汇总外暴露很少。
12. `[providers]` TOML 配置尚未暴露 auth/headers/timeout 字段；请求签名类提供方（SigV4、ADC）目前需通过编程方式传入 `ProviderAuthSpec::Custom`。

---

## 3. 分层归属

| 层 | 拥有 | 不得包含 |
|---|---|---|
| `loom-core` | `ModelProvider`、内嵌 `ModelAttemptContext` 的 `ModelRequest`、`ModelEvent`、消息/usage/stop reason、`ModelParams`/`ThinkingConfig`/`ToolChoice`、`LoomError`、`RetryMiddleware` | 厂商名、HTTP/SSE、目录/鉴权/定价、模型默认值、配置路径 |
| `loom-providers` | wire 适配器、compat 开关、请求/流转换、鉴权提供方与存储、目录类型/覆盖层/定价、token 计数、媒体限额、错误分类 | 会话/宿主策略、路由决策、prompt provenance 格式化 |
| `loom-compaction` | 压缩与提供方共用的 token/媒体估算器的单一拥有者 | 提供方 wire 知识 |
| `loom-runtime` | 提供方构造、目录分层/刷新、扩展目录合并、模型解析与角色、选择链、缓存键、summarizer、可选 `MediaMiddleware`（仅执行 `Artifact -> Base64` 解引用）、宿主缝（可选路由缝为 Deferred / 后续规划） | 厂商/浏览器登录流程、编码默认值 |
| `loom-ext` ABI | `ProviderContribution`、`provider:register`、`model:call` 作业契约 | 具体提供方 |
| `loom-protocol`、`loom-app-server`、`loom-app-client`、`loom-tui` | `model/list` 一等能力/定价字段（在 `PROTOCOL_VERSION = 1` 下原地修订）、会话 model/thinking 状态、usage/context 事件 | 厂商名或特定模型 UI |
| `loom-embed` | 可注入的 provider、目录、鉴权存储、模型解析器、配置 | 契约定义 |
| `loom-coding-agent` | 默认 provider/model 配置、环境键、浏览器 OAuth 宿主、角色映射、内置目录 | 别的宿主也需要放进 harness crate 的内容 |

每一项改动的分层检验标准：本仓库之外的二级宿主能否仅通过公开 trait、描述符或注入服务启用、替换、配置或禁用它，而不碰 `loom-coding-agent`？如果不行，改动就在错误的层。

---

## 4. 核心契约

契约层只做最小变更。既有类型仍是词汇表；本方案只增加一个执行字段，并把当前隐含的语义写实。

### 4.1 提供方与流

```rust
pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;
    fn stream(&self, request: ModelRequest) -> ModelStream;
}
```

- 只做一次尝试。提供方不做内部重试、不做 fallback、不持有跨请求状态。
- 流按 block 索引发出与最终 `Message.content` 对齐的增量，最后恰好发出一个终态 `ModelEvent::Message` 或 `ModelEvent::Error`。协议损坏、JSON 截断或终态前 EOF 都转为结构化错误。
- 丢弃流会在传输层允许时取消上游请求；合成流同样必须响应取消。
- `ModelEvent::Message` 是转录单元；增量绝不修改历史。

### 4.2 请求与 attempt 上下文

`ModelRequest` 仍然是经模型中间件传到 `ModelProvider::stream` 的唯一值。它内嵌一个 `ModelAttemptContext`：

- attempt 身份（`model_call_id`、`attempt` 索引）；
- `CancellationToken`；
- 剩余 deadline（跨进程传递剩余 duration）；
- trace/span 标识。

现有 `cancel` 字段迁入该上下文。重试保持 payload 与 `model_call_id` 不变，只递增 `attempt`。attempt 局部取消不会把整个 invocation 标记为 cancelled；操作超时表现为 `ErrorKind::Timeout`，不冒充取消。

### 4.3 Usage 规范形式

`Usage` 是归一化契约，不是厂商形状：

- `input_tokens` 不含缓存 token；`cache_read_input_tokens`、`cache_creation_input_tokens` 单独记录；提供方如此报告时，`output_tokens` 包含 reasoning/thinking token。
- `prompt_tokens()` = input + cache read + cache creation。适配器把各协议语义归一化到此形式：Anthropic 原生即为加性；OpenAI/Gemini 把缓存作为 prompt token 子集，由适配器减去。
- 提供方报告 `budget_units` 时，下游优先于加权 token 记账。
- 被放弃的 attempt 仍上报 usage 并计入预算，即使它从未进入转录。

### 4.4 错误

`LoomError` 保留分类与结构化字段（`kind`、`retryable`、`retry_after_ms`、`provider_code`、`phase`、`details`）。HTTP status 放在 `details.http_status`，不作为顶层字段。分类只扩展、不替换：

- `529 overloaded` 映射为 `Upstream`（可重试）。
- `408`、`409` 映射为可重试传输/上游类。
- 带计费/额度 code 且无 `Retry-After` 的 429 不可重试；带重试提示的限流 429 可重试。
- context-length 失败映射为 `ContextOverflow`，走压缩路径而非普通重试。
- 结构化提供方错误 code 优先于消息字符串启发式。

---

## 5. Wire 适配器与提供方实例

### 5.1 wire 协议是适配器键

`WireApi` 标识 wire 契约而非厂商：

- `anthropic-messages`
- `openai-chat`
- `openai-responses`
- 扩展自定义标识，通过提供方 contribution 或宿主注入注册

配置 `kind` 映射到 `WireApi`。提供方实例形如：

```toml
[providers.my-gateway]
api = "openai-chat"            # wire 协议
base_url = "https://gateway.example/v1"
api_key_env = "MY_GATEWAY_KEY"
prompt_cache = true
compat = { max_tokens_field = "max_tokens", supports_developer_role = false }
```

提供方的身份是其 `ProviderId`（配置名）。两个提供方可以共享一个 `WireApi`；一个提供方可以暴露多个模型。

### 5.2 用 compat 开关替代 flavor 分叉

兼容网关的差异集中在少量可枚举的点上。它们是提供方上的配置开关，按 base URL 给出确定性默认值：

| compat 键 | 控制内容 |
|---|---|
| `supports_developer_role` | system 以 `developer` 还是 `system` 发送 |
| `max_tokens_field` | `max_completion_tokens` 与 `max_tokens` |
| `reasoning_effort` | 是否接受/发送 reasoning effort |
| `reasoning_field` | 推理增量字段名（`reasoning_content`、`reasoning`、`reasoning_text`） |
| `usage_in_streaming` | 是否请求并解析流式 usage（`stream_options.include_usage`） |
| `finish_reason` | 流是否必须带 `finish_reason` |
| `tool_result_name` | tool 消息是否要求 tool name |
| `assistant_after_tool_result` | 需要时是否补一条合成 assistant 消息 |
| `cache_control_format` | 兼容网关上的 Anthropic 风格 `cache_control` |
| `thinking_format` | `enable_thinking` 或其他推理开关 |

兼容服务器长尾的新行为通过新增带默认值的开关解决，不再分叉适配器或新增厂商枚举值。

### 5.3 适配器职责

每个适配器严格只是 wire 翻译器：

1. **校验**：任何网络调用前，按 effective 模型能力（`ModelInfo`）与协议限额检查媒体，不满足时以 `UnsupportedMedia` fail closed。提供方只接受 `Base64` 与 `Url` 来源；`loom-runtime` 中的可选 `MediaMiddleware` 仅处理 `MediaSource::Artifact -> Base64` 解引用。不拉取 URL、不缩放图片、不做占位替换。
2. **编码**：把 `ModelRequest`（system、messages、ephemeral tail、tools、params、thinking、schema）映射为确定性 wire JSON。序列化顺序确定（有序 map），使相同请求产生相同字节。
3. **缓存放置**：显式断点只插在 S0–S2 内，绝不落到合并后的 S3 尾部；协议支持时透传 `prompt_cache_key` 与 retention。
4. **解码**：把 SSE（或协议等价物）解析为带 dense index 的按 block 索引起点的事件；不透明 reasoning 签名/item 原样保留；把提供方终态事件视为权威。
5. **归一化**：usage、stop reason、tool-call 参数错误。
6. **分类**：把 HTTP、传输、流错误归入 `LoomError`；只尝试一次，retry hint 仅作为数据。

Anthropic、OpenAI Chat、OpenAI Responses 保留各自当前协议行为（thinking clamp、redacted thinking、reasoning 回放、媒体提升、inclusive usage 归一化、`store: false`）。Gemini `generateContent`、Bedrock Converse 等新协议作为 `loom-providers` 中的适配器模块或经扩展缝注册的第三方提供方引入，都不需要修改 core。

---

## 6. 模型目录与选择

### 6.1 复合身份

目录条目以 `(api, provider-or-default, model id)` 为键，而不是只用模型 id。内置条目注册在各自协议命名空间下。`ModelRef { provider, model }` 标识一个已配置模型，目录把它解析为唯一的 `ModelInfo`。

`ModelInfo` 携带：

- `context_window`、`max_output_tokens`；
- 输入/输出模态；
- `tool_call`；
- `reasoning` 及支持的 effort 等级；
- `prompt_caching` 模式；
- `structured_output: native | tool | none`；
- `pricing`：每百万 token 的 input、output、cache read、cache write 价格（未知价为 `None` 而非 0），附带来源/版本标记；
- 别名与来源信息。

`declared` 与 `effective` 能力保持区分；请求校验使用 effective 集合。

### 6.2 分层与刷新

优先级从低到高：

1. 内置目录快照；
2. 当前 generation 的扩展 `catalog_models`；
3. 配置 `[providers.<name>.models]` 与 `[models.<id>]`（虚拟模型可继承 base 模型）；
4. 可信项目配置（`trust_project`）；
5. 宿主/会话环境覆盖。

覆盖整体校验后原子应用；覆盖失败保留原目录不变。远程目录刷新（`refresh_from_url`、ETag/304）与可选网关 `/models` 发现需宿主显式开启。刷新失败或畸形时保留上次快照并发出诊断；绝不虚构能力。未知模型除非显式配置，否则 fail closed。

扩展 generation 加载时，`ProviderContribution.catalog_models` 合入有效目录；reload 原子替换，失败时回滚 agent 构建。

### 6.3 解析与选择

模型解析是宿主服务，不是 harness 解析器：

- harness 以不透明方式传递模型字符串。可注入的运行时 `ModelResolver` 把别名或角色（`default`、`fast`、`cheap`、`summarizer`、`compaction`、`subagent`）解析为 `{ provider, model, params }`，对目录校验，并在创建任何会话前失败。
- 解析优先级：会话/CLI 选择 > 环境 > 项目配置（可信）> 用户配置 > harness 默认。
- `model_select` 与 `thinking_select` 钩子每次选择时运行，结果必须解析到目录条目；拒绝或未知替换导致该轮失败。
- `switch_model` 在提供方变化时重建 provider 与 agent，并持久化模型变更。
- 子代理定义携带不透明模型字符串；宿主在派生之前解析。harness 不拆分 `provider/model` 语法。

---

## 7. 请求组装与前缀缓存

请求组装遵循[上下文工程](context-engineering.md)：

- S0（稳定指令、技能索引、tool schema）、S1（压缩基线）、S2（追加转录）映射到 `ModelRequest.messages`；S3（每调用工作尾部）映射到 `ephemeral_tail`。同一 `ContextEpoch` 内，先前发送的 S0–S2 字节逐字节相同。
- 流水线为 `RequestProjector` → `transform_context`（仅 scratch 副本）→ `request_context` + `S3BudgetGate` → `convert_to_llm` → `before_provider_request`（fail-closed）→ 中间件洋葱 ⇒ 最内层归一化 → `provider.stream`。
- 缓存策略由运行时从配置与稳定 `session_id`（不是 epoch）构造，由适配器翻译：
  - Anthropic：最多三个 `cache_control` 断点——最后一个 tool、system、S1+S2 最后一个允许 block——绝不落到合并后的 S3 尾部；可选 TTL。
  - OpenAI Chat/Responses：只要模型 `prompt_caching` 能力启用且存在 session key，就发送 `prompt_cache_key`；Responses 还传递 retention。`prompt_cache` 配置开关控制显式断点与 retention，不控制 key。
  - 兼容网关：`cache_control_format` 在网关期望 Anthropic 风格标记时选择显式缓存。
- 确定性序列化（有序 map/set）使 wire 字节可复现。
- 每次模型调用产出 metadata-only 的 `ContextReport`（分段、摘要、最长公共前缀字节数、提供方 input/cache-read/cache-write token、缓存命中率）。可选协议字段可暴露摘要；`PROTOCOL_VERSION` 保持 1。

---

## 8. 鉴权与凭据

提供方鉴权是请求签名缝，而不只是 header map：

```rust
pub trait AuthProvider: Send + Sync {
    /// Apply credential material or sign the outbound request parts.
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), LoomError>;
}
```

- 实现覆盖 API-key header、bearer token、OAuth bearer 以及请求签名（SigV4、ADC、网关合成鉴权）。鉴权钩子获得请求 parts，使签名可以覆盖 body。
- 凭据存储可注入（环境、文件、OS keyring、链式）。浏览器 OAuth 等交互流程归宿主；`loom-providers` 拥有 OAuth 客户端、token 刷新、skew 处理与刷新序列化。
- **401 刷新一次不把重试移入提供方**：attempt/中间件边界的凭据策略层可刷新一次并发出重试信号；提供方仍然只做一次尝试，`RetryMiddleware` 仍是唯一重试拥有者。
- secrets 不进入会话状态、JSONL、事件、trace 或模型 payload。配置通过注入存储或环境变量名引用凭据。

---

## 9. 可靠性：重试、超时、取消、路由

- `RetryMiddleware` 保持唯一重试拥有者。只有当首个非 metadata 事件是可重试错误且尚未产出内容时才重试，遵守带上限的 `retry_after_ms`，退避期间取消产生 `RetryEnd(cancelled)` 与 cancelled 错误。
- 不做 mid-stream resume：一旦产出任何内容，失败对该 attempt 就是终态。这延续错误分类记录中的决策，避免重复输出。
- 传输层增加 stream idle timeout；空闲流以 `ErrorKind::Timeout` 结束。丢弃流会取消上游工作。
- 错误分类遵循第 4.4 节；重试同时受尝试次数与剩余 deadline 约束。
- **可选路由/fallback 中间件 *（Deferred / 后续规划）***——位于 `RetryMiddleware` 之外的跨提供方/模型候选 fallback 明确延后至 Phase 0–6 范围之外（见[系统优化计划第 6 节](system-optimization-plan.md)）。后续引入时保持默认关闭，只在尚未产出任何内容时切换候选，每个候选仍通过同一个 `RetryMiddleware` 重试，丢弃外源提供方 reasoning，并记录被放弃的 attempt，不改变单一重试拥有者不变量。

---

## 10. Usage、成本与预算

- 规范化后的 `Usage` 驱动 `RolloutBudget`（先看 `budget_units`，否则加权 token）、`ContextBudget` 与 `SessionUsageSummary`。
- 定价随模型存放在目录中。`cost_usd` 保持可选；未知价为 `None` 而非 0。成本是估算，不是计费回执。
- 提供方侧 token 计数（例如 Anthropic `count_tokens`）是可选能力，运行时可在启发式估算前使用。
- token 与媒体估算常量迁到单一拥有者（`loom-compaction`）；`loom-providers` 消费它们，消除请求预算与提供方 usage 之间的漂移。
- 输出上限默认取自 `ModelInfo.max_output_tokens`。会话级与 rollout 级预算是宿主策略；适配器不因预算阻塞。

---

## 11. 扩展、协议与嵌入缝

- **扩展**：`provider:register` 与 `ProviderContribution { name, provider, catalog_models }`。优先级：宿主注入 provider > 当前 generation 扩展 provider（同名确定替换）> 配置/内置 provider。reload 原子替换，失败时回滚 agent 构建；扩展原始配置完整透传到 provider。
- **协议**：在 `0.1.0` 未发布策略下，原地干净修订 `PROTOCOL_VERSION = 1`，使 `model/list` 暴露一等的 `api`、`capabilities`（模态、推理等级、prompt caching、结构化输出）以及可选 `pricing`；`session/set_model` 与 `session/set_thinking` 对目录校验；usage 与可选上下文摘要走既有事件。
- **嵌入**：`EmbeddingBuilder` 接受 `with_provider`、`with_model_catalog`、`with_auth_store`、`with_model_resolver` 与 `with_config`。无法解析模型/提供方时构造 fail closed。
- **二级宿主证明**（不依赖 `loom-coding-agent`）：fake provider 替换、注入目录覆盖、扩展注册 provider 并合并 `catalog_models`、自定义请求签名鉴权、禁用扩展宿主，各自在拥有它的 crate、`loom-embed` 或 `loom-secondary-host` 中有测试。可选路由/fallback 中间件测试归属 **Deferred / 后续规划**（[系统优化计划第 6 节](system-optimization-plan.md)）。
- **边界**：厂商名、默认模型名、环境变量名、`.loom` 默认值与浏览器登录留在 `loom-coding-agent`。harness crate 永不引入这些内容。

---

## 12. 开放问题裁决

以下决定解决现有设计文档中与模型/提供方相关的分歧：

| 问题 | 决定 |
|---|---|
| `ModelRequest` 形状与 `ModelAttemptContext` | attempt 上下文作为 `ModelRequest` 的内嵌字段；`cancel` 迁入其中。 |
| 模型中间件改写范围 | 出站请求头独占归属 `model.headers`。若 `model_call` 中间件在 `model.request` 之后改写了 `model`、`tools` 或 `messages`，运行时必须重跑目录校验与最终 gate 摘要验证，防止中间件绕过 `model.request`。 |
| `model.request` 钩子的 `Ask` | 作为 `SuspensionRequest::ConfirmationRequired` 走审批服务；无 broker 或拒绝即 fail-closed。 |
| 子代理 `model` 字段 | harness 保持不透明；运行时 `ModelResolver` 在会话创建前解析并校验。 |
| 扩展 provider 优先级与目录 | 宿主注入 > 扩展 > 配置/内置；扩展 `catalog_models` 合入有效目录；reload 失败回滚。 |
| OpenAI `prompt_cache_key` | 能力启用且存在 session key 即发送；配置只控断点/retention。 |
| 持久通知与 S3 预算 | 持久化完成通知（`SubagentNotification` / `TaskNotification`）严格留在 **`S2`**（仅追加的合成 user 消息，受统一 6,000 字符返回预算 + `BlobStore` 溢出 + `untrusted` 来源 + 不计入 `microcompact` 批次淘汰约束）。 |
| S3 总预算与外部子预算 | 总量 2,000 token；600 token 的 `S3` 外部子预算**仅约束每轮瞬态项**（实时运行中任务状态摘要、外部检索片段）；普通 `S3` 可使用未用的外部额度。 |

中间件 slot 顺序统一为：`model_call` 上为 `Media -> Retry -> Compaction -> Budget -> Extension`（可选 `loom-runtime` 中的 `MediaMiddleware` 仅执行 `MediaSource::Artifact -> Base64` 解引用；`CompactionMiddleware` 驱动主动阈值/溢出触发并发出 `ModelEvent::ContextReplaced`），`tool_call` 上为 `OutputBudget -> Retry? -> Extension`（`OutputBudget` 绝不位于 `model_call`），`compaction` around 点上为 `Retry -> Extension`，仅包裹摘要调用（见[中间件](middleware.md)）。

---

## 13. 参考：OpenAI Codex 的模型与提供方层

姊妹仓库 Codex（`../third-party/codex`）采取了不同取舍：单一 wire 协议，为编码产品深度集成。

| 维度 | Codex 实现 |
|---|---|
| crate 拆分 | `model-provider-info`（纯配置类型）、`model-provider`（trait、工厂、鉴权、能力、Bedrock/Vertex 适配器）、`codex-client`（HTTP、重试、SSE）、`codex-api`（Responses HTTP/WebSocket 协议、错误、限流）、`models-manager`（目录、缓存、ETag）、`login`（OAuth、token、存储）、`core` 客户端编排 |
| 协议 | 只支持 Responses API；Chat Completions 与旧 Ollama Chat 已移除并明确拒绝 |
| 提供方抽象 | 提供方类型 + 端点 + 鉴权；Bedrock 与 Vertex 为专用适配器；自定义提供方是带 Responses 兼容 `base_url` 的配置条目 |
| 目录 | `ModelInfo` 来自内置 `models.json`、配置覆盖与服务端 `/models`（ETag、按身份分区缓存）；能力、prompt 模板、截断策略、上下文与压缩阈值都是目录数据 |
| 鉴权 | `AuthProvider::apply_auth` 可对整请求签名（SigV4、ADC）；401 刷新一次；OAuth PKCE/设备码；凭据存储支持 file/keyring |
| 传输 | 带 idle timeout 与重连的 SSE；带增量续传与 WS→HTTP fallback 的 Responses WebSocket；sticky routing；zstd |
| 推理 | effort 等级、summary、加密 reasoning 回放、verbosity、service tier |
| Usage | input/cached/cache-write/output/reasoning/total 加 rollout budget units；本地不做货币化成本计算 |
| 重试 | HTTP 重试加按提供方配置限额的流重试；429 走限流路径；context/policy/quota/auth/budget 终止不重试 |

**值得借鉴**：协议键适配器加提供方配置化；能力驱动的 `ModelInfo` 目录与条件刷新；可签名鉴权；stream idle timeout；结构化限流处理；含缓存与预算单位的规范 usage。

**不可照搬**：只支持单一 wire；OpenAI 专有类型（`ResponseItem`、`ResponseEvent`、prompt 模板）泄漏到共享契约；提供方分支（`is_openai`、Bedrock/Vertex 判断、URL 嗅探）；无本地定价；目录身份/刷新复杂度给外部宿主带来负担。

Codex 优化的是单一 Responses wire 与单一产品；`loom-harness` 优化的是可替换宿主的多协议微内核。它借鉴目录、鉴权与传输模式，不复制 OpenAI/Codex 的协议模型。

---

## 14. 验证

- `loom-core`：`ModelAttemptContext` 迁移、取消、deadline、attempt 身份的契约测试；重试中间件语义不变。
- `loom-providers`：请求映射、compat 开关矩阵、流缺陷、错误分类（529、408/409、配额 429、overflow）、retry-after、OAuth/API-key 鉴权、请求签名、目录覆盖/刷新、媒体限额、结构化输出策略，以及离线 wire 缓存模拟器（热前缀命中率 >= 90%）的 wiremock 测试。
- `loom-runtime`：解析器/别名/角色测试，目录分层与扩展 `catalog_models` 合并，model/provider 切换重建，summarizer，S3 预算，可选路由关闭/开启行为。
- `loom-protocol`、`loom-app-server`、`loom-tui`：`model/list` 一等能力/定价字段在 `PROTOCOL_VERSION = 1`（0.1.0 未发布策略）下原地干净修订；选择校验在服务端完成。
- `loom-embed`、`loom-secondary-host`：不依赖 `loom-coding-agent` 注入/替换/禁用 provider、目录、鉴权与解析器；无法解析时 fail closed。
- 全量门禁：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings`、`cargo test --workspace --all-features`、`python tools/check_file_size.py`、`python tools/check_boundaries.py`、`python tools/verify_agent_notes.py`。
