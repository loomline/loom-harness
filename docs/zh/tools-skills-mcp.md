# `loom-harness` 工具、技能与 MCP 架构

[English](../tools-skills-mcp.md) | 中文

> 配套设计记录：[2026-12-23-tools-skills-mcp.md](../../.agents/notes/implemented/architecture/2026-12-23-tools-skills-mcp.md)
>
> 相关设计记录：[上下文工程系统](../../.agents/notes/implemented/architecture/2026-12-23-context-engineering-system.md)、[执行上下文](../../.agents/notes/implemented/architecture/2026-12-23-execution-context.md)
>
> 状态：**部分已实现（Partially Implemented）**。`main` 上已落地：`Toolkit`/`ToolLoadout`、`tool_search`、`LazyGroupLoader`、统一技能管线（`SkillBuilder`、`SkillOriginScope`、`SkillRootSpec` Flat/Versioned、JSON `ManifestSpec`、16 KiB 两阶段公平降级 S0 索引、1 MiB / 24,000 B 验证分页正文读取、4 KiB bundle 清单、跳过代码跨度的 `args` 展开、`BoundedSkillLoadCache`、`ResourceSnapshotHandle`、独立 `reload_resources()` / `resource/reload`、lockfile 逐文件 SHA-256 完整性与 `SkillsRuntimeConfig` 策略缝）、`loom-mcp` 客户端与 `McpManager` 惰性连接。待落地加固项：工具目录代次与 `ContextEpoch` 联动、MCP 调用绑定 `(catalog_generation, server, tool, client)`，以及 MCP 凭据层隔离。
>
> 横切契约、冲突裁决与交付阶段由[系统优化计划](system-optimization-plan.md)统筹。请求投影、前缀缓存与 `S0`–`S3` 分段见[上下文工程架构](context-engineering.md)；执行身份、状态、服务与委派见[执行上下文架构](execution-context.md)；原子提交与恢复见[会话持久化与恢复架构](session-persistence.md)；工具调用的确认与授权见[审批与权限架构](approval.md)。

Agent 的能力只通过三扇门进入模型：**工具（Tools）** 是可以执行、产生副作用的函数；**技能（Skills）** 是描述流程与资源的指令包；**MCP** 是通往外部工具与资源服务器的协议适配层。三者看起来都只是“更多上下文”，实际却受完全不同的契约约束：工具要经过参数校验、权限判定与副作用提交；技能只携带指令，不携带权限；MCP 服务器由第三方实现，描述、注解与输出都不可信，且连接生命周期跨越整个会话。

`loom-harness` 是微内核加插件的 Agent harness。`loom-core` 只拥有最小循环与 provider 无关契约；基础工具、技能发现、MCP 客户端与生命周期编排都属于可选能力 crate 或宿主接线。本文定义这三类能力接入的目标架构，核心规则是：

> 能力注册 ≠ 模型可见 ≠ 可调用 ≠ 已授权。工具目录是宿主事实，模型可见工具面是每个 turn 从目录派生、受预算治理的投影；技能是指令而非权限；MCP 是外部能力适配器，不是新的工具种类。

---

## 1. 为什么需要统一的能力接入架构

考虑一个普通会话的启动瞬间：

```text
启动会话
  -> 6 个基础工具 + 6 个扩展/内置工具
  -> 已安装 3 个扩展包，各带若干工具与技能
  -> 配置了 4 个 MCP server，共 120 个远程工具
  -> 工作区与用户目录合计 40 个技能
  -> 模型发起一次工具调用
```

如果没有统一的目录与投影契约，每个箭头都会变成局部补丁问题：把所有工具一次性塞进 `S0` 会膨胀工具 Schema、挤占 Token、拖垮前缀缓存；只把技能描述塞进提示词又会丢失正文；把 MCP 服务器描述直接拼进系统提示会把不可信文本变成指令注入；把能力注册表和权限表合并成一个布尔值，会让“模型看得到”“可以被嵌套工具调用”“被用户策略放行”互相替代。

由此产生七类架构问题：

1. **工具空间膨胀与缓存抖动。** 扩展、包与 MCP 带来的工具数量远超单任务所需。工具列表每轮随连接状态抖动，会导致 `S0` 前缀反复失效。
2. **可见性、可调用性与授权混为一谈。** 模型不可见的工具仍可能被嵌套调用或宿主调用；模型可见的工具仍必须经过权限闸门。
3. **第三方内容不可信。** MCP 的工具描述、注解、服务器说明与返回内容都可能被恶意构造；技能正文是项目提供的指令，同样需要信任边界。
4. **按需可用与无阻塞执行冲突。** 惰性连接、延迟工具、搜索激活要求“此刻还没就绪”成为一等状态，而不是让整个 turn 卡住。
5. **技能被当成能力授权。** `allowed-tools` 之类的字段若不定义语义，容易让人误以为技能可以授予工具或绕过审批。
6. **MCP 细节渗入内核。** `mcp__` 命名、OAuth、stdio 进程、`mcp.json` 路径、注解信任开关不应出现在 `loom-core` 或通用循环里。
7. **目录漂移、重载与冲突。** 扩展重载、MCP `tools/list_changed`、包更新、同名工具、同名技能都会改变目录；调用必须绑定到确定的目录代次与服务器实例。

### 与现有扩展缝的关系

该架构扩展并固化已有契约，而不是另起一套能力系统：

- `Tool`、`ToolSpec`、`ToolAnnotations`、`ToolOrigin`、`ToolExposure`、`ToolScope`、`ExecutionMode` 与 `ResultCompactability` 已在 `crates/loom-core/src/tool.rs` 中定义。
- `Toolkit` 与 `ToolLoadout` 已在 `crates/loom-core/src/toolkit.rs`、`crates/loom-core/src/loadout.rs` 中提供分组、命名空间、延迟激活与仅收窄的上限策略。
- `tool_search`、可插拔 `ToolSearchIndex` 与 `LazyGroupLoader` 已在 `crates/loom-runtime/src/tools/tool_search.rs` 中提供。
- 基础文件与 shell 工具在 `crates/loom-tools`，通过 `ShellBackend`、`SearchBackend` 与 `with_file_mutation_lock` 支持后端替换和同文件串行写入。
- `SKILL.md` 发现、`ResourceSet`、`SkillTool` 与技能元数据预算在 `crates/loom-resources`；扩展发现钩子 `ResourceDiscoveryHook` 也已存在。
- `loom-mcp` 已提供 stdio 与 streamable HTTP 客户端、协议版本协商、命名清洗、`McpServerConfig`、`McpToolAdapter` 与 `OAuthTokenStore`。
- `loom-runtime::mcp` 已提供 `McpManager`、连接策略、惰性组加载、`tools/list_changed` 监听、重连与 `/mcp` 命令。
- 扩展工具通过 `loom-ext` 的 `ToolContribution` 注入，并由运行时叠加策略 `ToolOverlayPolicy` 决定替换与禁用。

本文补齐的是：目录、投影、信任与生命周期如何在这些扩展缝之间形成闭环。

---

## 2. 四个平面：能力目录、工具面、技能索引、MCP 注册表

只有先分清四类数据，能力接入才不会重新变成“把所有东西塞进 prompt”。

| 平面 | 内容 | 生命周期 | 模型可见性 |
| :--- | :--- | :--- | :--- |
| **工具目录（Tool Catalog）** | 已注册工具的 `ToolDescriptor`、分组、命名空间、来源、注解、Schema 与代次 | 会话内可因扩展重载、MCP 刷新、延迟组加载而更新；更新产生新目录代次 | 仅通过每轮 `ToolLoadout` 投影 |
| **工具面（Tool Loadout）** | 当前 turn 的活跃工具、上限、拒绝项、激活组与尾部追加的延迟工具 | 每个 turn 派生；只能在上限内收窄或激活，不引入新工具 | 活跃工具进入 `S0` 工具 Schema 与提示摘要 |
| **技能索引（Skill Catalog）** | 技能元数据（name、description、目录、来源、是否模型可调用）与正文来源 | 资源加载与发现钩子完成后确定；重载产生新索引与诊断 | 索引进入 `S0`；正文按需读取 |
| **MCP 注册表（MCP Registry）** | 服务器配置、连接状态、已发现的工具与资源、信任与过滤设置 | 惰性连接、断线重连、`list_changed` 刷新、配置 diff 驱动 | 服务器工具只有经目录与 `ToolLoadout` 激活后才可见 |

四个平面回答四个不同问题：

- **目录：**“这个部署里存在哪些能力，来自哪里？”
- **工具面：**“这一轮模型能看到并调用哪些工具？”
- **技能索引：**“有哪些流程知识可供发现，正文从哪里读？”
- **MCP 注册表：**“有哪些外部服务器，当前连上了哪些，暴露了什么？”

```mermaid
flowchart TD
    SRC["基础工具 / 扩展与包贡献 / 宿主动态工具"] --> CAT["ToolCatalog：描述符、分组、命名空间、来源、代次"]
    MCPR["McpRegistry：配置、连接、发现结果、过滤"] -->|连接与激活后注册| CAT
    CAT --> LOAD["ToolLoadout：上限、组、搜索激活、拒绝项"]
    LOAD --> S0["S0：模型可见工具声明与提示摘要"]
    SK["SkillCatalog：元数据索引与正文源"] --> S0
    SK -->|SkillTool 或 /skill: 命令| BODY["技能正文进入 S2"]
    S0 --> CALL["模型工具调用 -> preflight -> 权限 -> ToolContext"]
    CALL --> RES["ToolResult -> 输出预算 / ContextHandle -> S2"]

```

工具目录是事实来源，模型工具面只是投影。技能不注册为工具本身，只贡献索引与按需加载的正文。MCP 工具进入目录后就是普通 `Tool` 实现，只是 `ToolOrigin::Mcp(server)`。

---

## 3. 工具架构

### 3.1 契约：内核保持薄

`loom-core` 只保留模型循环与执行所需的最小契约：

- `Tool` trait 暴露 `name`、`description`、`parameters`、执行模式、可见性档位、命名空间、分组属性、注解、只读与并发安全标记以及 `execute(args, ctx)`。
- `ToolSpec` 承载与 provider 无关的描述符；`ToolDefinition` 只包含模型可见的 `name`、`description`、`parameters`。
- `ToolAnnotations` 是 advisory hints：`read_only_hint`、`destructive_hint`、`idempotent_hint`、`open_world_hint`、`file_edit_hint`、`shell_command_arg`、`workdir_arg`、`path_arg`。Provider 永远看不到这些字段，强制判定属于权限层。
- `ToolOrigin` 由宿主盖章，取值为 `Builtin`、`Extension(id)`、`Package(id)`、`Mcp(server)`、`Custom(label)`，用于优先级、子 Agent 过滤、来源展示与权限归因。
- `ResultCompactability` 是领域无关的结果压缩提示，供上下文工程决定旧结果是否可被 `microcompact`。

以下概念**不**进入 `loom-core`：`mcp__` 命名、MCP 配置或 OAuth、`codemode`、技能目录、模型目录（如某模型是否支持工具搜索）、具体工具名（`bash`、`apply_patch`、`read`）。这些都属于能力 crate 或宿主层。`ToolExposure` 只表达模型可见性档位；嵌套可调用性与授权是彼此独立的概念：

| 概念 | 归属 | 说明 |
| :--- | :--- | :--- |
| **模型可见性** | `ToolExposure` 与 `ToolLoadout` | 是否进入本轮模型工具声明，是否可被搜索 |
| **可调用面** | 宿主策略、`nested_tool` 限制与 `ToolOverlayPolicy` | 是否允许被宿主或嵌套工具调用；`Hidden` 工具默认只能由宿主调用 |
| **授权** | 权限闸门与策略引擎 | 即使可见、可调用，仍必须通过策略判定 |

可选展示与提示元数据（工具提示摘要、指南、UI 渲染器）放在运行时或宿主描述符中，不扩充 `loom-core` 的 `ToolSpec`。

### 3.2 注册、归属、覆盖与撤销

工具来源与归属规则：

1. **基础工具**由 `loom-tools` 构造，经 `loom-coding-agent` 或二级宿主注入；后端（shell、搜索、文件系统）可替换。
2. **扩展与包工具**通过 `ToolContribution` 携带显式 `ExtensionOrigin` 注册；运行时叠加层 `overlay_tools` 按确定性顺序合并，同名的外部注册只有满足 `ToolOverlayPolicy::allow_replace_base` 才能替换基础槽位，新名字追加到尾部，被 `is_disabled` 命中的基础工具移除，非内置替换不受禁用影响。
3. **MCP 工具**由 `loom-runtime::mcp` 在连接并发现后注册，归属为 `ToolOrigin::Mcp(server)`，名字带 `mcp__` 命名空间，不参与普通同名覆盖。
4. **上下文恢复工具**（`context_read`、`context_search`）由 `loom-runtime::tools` 显式启用，`context_search` 注册为 `Deferred`。
5. **宿主动态工具**由二级宿主通过公共 trait 或适配器注册，归属为 `Custom(label)`。

覆盖结果始终保留每个名字的胜出来源。同名外部注册冲突时，按 `ToolOverlayPolicy` 拒绝或替换并记录诊断，绝不静默丢弃或让后加载者覆盖内置策略而不留痕迹。

**撤销不是隐藏。** 扩展重载、包卸载、MCP 服务器移除或 `Hook::tool_loadout` 安全撤销都会生成新的目录代次；被移除的工具从目录消失，旧代次上的回调或调用以 `stale generation` / `tool_unavailable` 结构化失败。不允许像某些实现那样把撤下的工具重新注册为 `Hidden` 留下墓碑——`Hidden` 只表示“注册但模型不可见”，不是删除语义。

### 3.3 工具目录与每轮 `ToolLoadout`

**目录**（`ToolCatalog`）是会话级不可变快照：包含全部 `ToolDescriptor`（名字、描述、命名空间、可见性档位、来源、分组、默认活跃、只读标记、注解）、分组、命名空间与目录代次。延迟加载的组与 MCP 服务器完成后通过 `register_dynamic_group` 注册，产生新条目；搜索激活与分组激活记录在共享的激活状态中。

**工具面**（`ToolLoadout`）每轮从目录派生，规则只有收窄和激活：

- 所有非 `Hidden` 工具进入初始上限；`allow_only` 只能把上限与请求集合取交集；`disable` 写入拒绝集合且不可恢复。
- 分组默认活跃由 `ToolGroup.default_active` 决定；分组未激活时，其成员不进入模型工具声明。
- `Deferred` 工具默认不活跃，可被 `tool_search`、命名空间激活、分组激活或宿主 loadout 激活；`Hidden` 永远不进入模型声明。

| `ToolExposure` | 模型可见 | 可被搜索 | 默认活跃 | 用途 |
| :--- | :---: | :---: | :---: | :--- |
| `Direct` | 是 | 是 | 是（组未门控时） | 常用基础工具 |
| `Deferred` | 激活后是 | 是 | 否 | MCP 工具、延迟能力、可选恢复工具 |
| `ModelOnly` | 是 | 是 | 是 | 模型可见但不出现在用户工具列表 |
| `Hidden` | 否 | 否 | 否 | 仅宿主或显式嵌套调用可用 |

`tool_search` 在 `Deferred` 工具与待加载分组上执行确定性排序（默认 BM25，索引可通过 `ToolSearchIndex` 替换）。搜索命中把工具或分组激活并**尾部追加**到当前 `ContextEpoch` 的活跃工具序列末尾，绝不重排既有 Schema。新激活的延迟工具在激活轮次记为预期的工具前缀扩展，而不是非预期分叉；同 Epoch 内保持粘性，避免每轮抖动。

**待加载分组**是显式状态：`LazyGroupLoader::pending_groups` 报告尚未加载的分组（例如未连接的 `mcp:<server>`）；`load_groups` 负责加载并把工具、分组注册进 `Toolkit`。加载受取消令牌与调用 deadline 约束，不持有管理器长锁。加载失败返回结构化错误，工具不进入目录；已经加载成功的工具不受影响。若当前轮无法在预算内完成加载，搜索返回待定状态，下一轮随目录刷新再使用，而不是无限阻塞。

**安全撤销与暂时不可用必须区分**（与上下文工程的三级工具空间治理一致）：

1. 安全或权限撤销、扩展卸载、MCP 服务器删除：立即从目录移除并开启新 `ContextEpoch`（`SecurityRevocation` / `ToolSchemaChanged`）。
2. 暂时不可用（模式限制、条件不满足）：保持 `S0` 中 Schema 逐字节稳定，由 preflight 返回结构化 `tool_unavailable_in_state` 错误。
3. 延迟工具激活：尾部追加，粘性保持。

**Schema 预算**：单个工具描述、参数 Schema 与分组元数据都有字节上限；名称清洗与长度限制只在适配器（如 MCP）中处理，模型声明的序列化顺序必须确定（排序映射/集合，不依赖哈希迭代顺序）。`ToolSearchTool` 的描述与分组列表同样受字节上限约束。

### 3.4 Preflight、并行与执行

所有工具——基础、扩展、包、MCP、嵌套工具调用与技能读取工具——走同一条管线：

```text
模型返回工具调用（source order）
  -> 按顺序 preflight：参数强制转换与 JSON Schema 校验
  -> before_tool_call（可改写；改写后重新解析并重新校验）
  -> fail-closed 权限闸门（见审批与权限架构）
  -> 若批次内任一工具声明 Sequential，则整批串行；否则并行
  -> ToolContext 携带 invocation/operation 身份、取消、剩余 deadline、服务与状态视图执行
  -> 结果按 source order 收集并提交 effects（见执行上下文架构）
```

执行契约的关键点：

- `ToolContext` 由执行上下文派生，携带 `ExecutionRef`、`ExecutionFrame`、取消令牌、deadline、服务视图与状态 overlay；工具实现不能通过环境变量或 ambient 状态猜测身份。
- 工具实现只声明自身需求与行为：`execution_mode`（任何修改型工具必须声明 `Sequential`）、`is_read_only`、`is_concurrency_safe`、`annotations`、`scope`、`result_compactability`。权限模式与审批由宿主编排器注入，工具内部不做审批。外部 OS/容器隔离在 `loom-harness` 之外，由宿主在执行后端周围施加。
- 并发安全的文件写入通过按规范化路径的互斥锁（`with_file_mutation_lock`）或通用资源锁串行化同一资源；不同资源仍可并行。
- 工具执行失败、参数非法、未知工具或超出上限的调用返回结构化错误结果；工具 panic 由 core 隔离为错误结果并继续循环。

**结果与模型内容分离。** `ToolResult` 区分模型可见内容、错误标记与可选结构化输出。大输出在进入 `S2` 前统一经过输出预算：保留头尾、创建 `blob:<sha256>` 收据与 `ContextHandle`，模型只看到有界摘要与句柄；错误结果优先保留尾部根因（见上下文工程）。`structured_output` 保留给嵌套调用或程序化调用方，受总大小约束；它不是绕过预算进入模型的通道。UI 展示细节属于宿主层，不发送给 provider。

**嵌套工具调用**（如 `execute_tool`、代码模式）复用同一套校验、权限与事件链路，额外带结构化父 `operation_id` 血缘，受最大深度、最大记录数与预览长度限制（`crates/loom-core/src/nested_tool.rs`）。嵌套调用只能触达当前 `ToolLoadout` 上限内的工具；被拒绝或超出上限的工具不可达；`Hidden` 工具仅在宿主显式授权下可被宿主调用。嵌套调用的摘要与状态计入父操作的 effects，结果不伪装成模型发起的 assistant tool call。

### 3.5 信任、权限与提示注入

- **注解只是提示。** `ToolAnnotations` 不参与 provider 请求，也不能直接触发自动放行。权限层把宿主解析后的注解放进 `PermissionRequest` 作为决策输入；MCP 服务器自报的 `readOnlyHint` 默认**不**被信任（`trust_annotations` 默认 `false`），只有使用者显式开启信任后才映射为只读提示与 `is_read_only`。
- **工具描述与 Schema 是数据。** 扩展、包与 MCP 的描述、服务器 instructions、参数说明都要限制长度、清洗控制字符，并在提示中保留来源标签；它们不能覆盖系统指令或授予权限。
- **技能不授予能力。** 技能正文里的指令仍通过普通工具执行，受同一权限闸门约束；`allowed-tools` 仅解析为元数据，默认不执行白名单语义。
- **可见性不等于授权。** 模型无法调用未激活的延迟工具，但即使激活，仍必须通过 preflight 与权限判定；`ToolLoadout` 是注意力与 Schema 预算控制，不是安全边界。
- **审批绑定确定动作。** 审批针对经过全部改写、重新校验后的最终参数与摘要；执行身份、来源与扩展 generation 进入审批请求（见审批与权限架构）。

---

## 4. 技能架构

### 4.1 定位与格式

技能是面向 Agent 的**指令包**，遵循 Agent Skills 约定：一个目录至少包含 `SKILL.md`，文件以 YAML frontmatter 开头，正文为 Markdown，可选 `references/`、`scripts/`、`assets/`、`examples/`、`resources/` 子目录（也支持包 manifest 内不带 bundle 目录的裸 `.md` 文件，以及扩展内联或自定义 provider 提供的技能）。

所有来源的技能（磁盘根、JSON manifest、已安装包、`StaticRust`、Lua、RPC 与 `resource_discovery` hook）均通过 `loom_resources::SkillBuilder` 统一校验为 `Skill` / `SkillDefinition` 模型。

`SKILL.md` 字段规则：

| 字段 | 必填 | 约束与语义 |
| :--- | :---: | :--- |
| `name` | 条件必填 | `Flat` 目录默认取目录名，`Versioned` 布局默认取 `<package>` 目录名（显式提供时必须与逻辑目录名一致），包内裸 `.md` 默认取文件名 stem（`bundle_root = None`）；内联技能必须显式提供。最长 64 字符（`MAX_SKILL_NAME_LEN`），仅允许小写 ASCII 字母、数字和连字符，不能以连字符开头/结尾或包含连续 `--` |
| `description` | 是 | trim 后非空，最长 1024 字符（`MAX_SKILL_DESCRIPTION_LEN`）；允许 `\n`、`\r`、`\t`（渲染 S0 时折叠为单空格），拒绝其他 `char::is_control()` 与 `U+2028`/`U+2029` |
| `disable-model-invocation` | 否 | 严格布尔值（默认 `false`）。为 `true` 时从 S0 索引省略且 `SkillTool` 拒绝调用；仍可通过 `/skill:<name>` 显式调用 |
| `disable-slash-command` | 否 | 严格布尔值（默认 `false`）。为 `true` 时从 slash 菜单省略且命令解析器拒绝调用；仍在 S0 可见且可由 `SkillTool` 调用。与 `disable-model-invocation` 同时为 `true` 时无任何入口，并记录 warning 诊断 |
| `allowed-tools` | 否 | **仅解析为元数据，绝不构成能力授权。** 支持空白分隔字符串或字符串列表；不扩大也不自动授予工具权限 |
| `license` | 否 | 可选字符串，原样保留并在 `/skills show` 中展示 |
| `compatibility` | 否 | 可选字符串，1–500 字符（`MAX_SKILL_COMPATIBILITY_LEN`） |
| `metadata` | 否 | 可选键值映射；简单 YAML 标量（字符串、数字、布尔）自动转为字符串；拒绝 `null`、嵌套映射与序列。上限 64 条、总计 8 KiB（`MAX_SKILL_METADATA_ENTRIES` / `MAX_SKILL_METADATA_BYTES`） |
| 未知字段 | 否 | 有界保留于 `extra`（上限 32 键、总计 8 KiB：`MAX_SKILL_EXTRA_KEYS` / `MAX_SKILL_EXTRA_BYTES`），不做语义解释 |

补充校验与数据契约：

- Frontmatter 读取上限 64 KiB（`MAX_SKILL_FRONTMATTER_BYTES`）；发现阶段仅流式扫描 frontmatter 与正文字节/行数统计，不驻留正文。正文超过 24,000 字节（`WARN_SKILL_BODY_BYTES`）或 500 行（`WARN_SKILL_BODY_LINES`）时记录 warning 诊断但不拒绝。
- 普通扫描目录下不含 `SKILL.md` 的子目录静默跳过；显式声明的路径（包 manifest 或 discovery manifest）缺失 `SKILL.md` 时记录 `MissingSkillFile` 诊断。所有校验失败与同名覆盖统一写入 `ResourceDiagnostic`。
- `SkillOrigin` 由宿主盖章 `SkillOriginScope`（`Builtin`、`User`、`Project`、`UserPackage`、`ProjectPackage`、`Extension`、`Custom`）、可选 `provider_id`、`SkillTrust` 与用于诊断的 `SkillSourceLocation`。
- `SkillBodySource` 分为三类：
  - `File { skill_md, bundle_root, frontmatter_digest, integrity }`：按需读取并校验 `frontmatter_digest` 是否陈旧；已验证 lockfile 包附带逐文件 SHA-256 的 `FileIntegrity`。
  - `Inline { body, virtual_resources }`：随扩展 generation 不可变，可携带静态只读 `virtual_resources`（上限 64 条 / 64 KiB：`MAX_VIRTUAL_RESOURCE_ENTRIES` / `MAX_VIRTUAL_RESOURCE_BYTES`）。
  - `Custom(Arc<dyn SkillBodyProvider>)`：供二级宿主注入远端或非挂载正文提供者。
- 技能目录与 bundle 子树中的符号链接与非普通文件一律拒绝，防止逃出受信根。
- 技能正文是模型可见指令但不携带权限；技能中的脚本与资源修改必须通过常规工具执行并接受权限判定。

### 4.2 发现、来源与信任

`loom-resources` 不硬编码 `.loom` 或 `.agents/skills` 路径；宿主显式传入 `SkillRootSpec`（`Flat` 或 `Versioned { channel }`）与可选增量 JSON `ManifestSpec`（支持 `entries`、`inherits`、`exclude`；禁止通配符；上限 128 条目、继承深度 4、目录扫描深度 4、单文件 256 KiB、最多 64 个文件，检测循环并兼容菱形继承）。

按作用域分层的确定性优先级（从低到高）：

1. `Builtin`
2. `User` 本地：`~/.agents/skills < <config_dir>/skills < user extra dirs < user versioned dirs < user manifest`
3. `UserPackage`（已安装用户包）
4. `Project` 祖先目录：从仓库根外层向工作区逐层扫描（`collect_ancestor_skill_roots`）；每层内 `.agent/skills < .agents/skills < <state_dir>/skills`
5. `Project` 本地：`.agent/skills < .agents/skills < <state_dir>/skills < project extra dirs < project versioned dirs < project manifest`
6. `ProjectPackage`（已安装项目包，需 `trust_project`）
7. `Extension`（`StaticRust`、Lua、RPC 静态资源与 `resource_discovery` hook）
8. `Custom`

确定性合并与过滤顺序：

1. 拒绝 symlink 根目录。
2. **先执行 trust-gate 再做 canonical 去重**（跳过 `requires_project_trust && !project_trusted` 的 root，避免不可信项目 root 指向用户目录时在去重阶段吃掉用户 root）。
3. 对合格 root 做 canonicalize 并按规范路径去重，**保留最高优先级 spec**。
4. 对每个候选按 `(ResourceScope, ResourceKind)` 过滤（`ResourceFilterSet::allows`），使 `+user:skills/alpha` 不会误杀用户 prompts/themes，同时 `-package:*` / `-bundled:*` 精准命中包与内置作用域。
5. 对通过过滤的候选按优先级解析覆盖：高优先级同名技能被过滤时，低优先级候选自动回退。
6. 同名覆盖记录携带胜者/败者路径与真实 `provider_id` 的诊断；仅文件型技能向模型暴露规范绝对目录路径。

布局与 manifest 规则：

- **Flat 布局**默认仅扫描一层子目录，不做无界递归。
- **Versioned 布局**（`<root>/<package>/<version>/SKILL.md`）优先选择非空的配置通道目录（默认 `stable/`，禁止 symlink）；否则在合法 SemVer 子目录中选择最高版本（正式版优先于 prerelease）。若选中版本的 `SKILL.md` 损坏，该 package fail-closed，不静默回退旧版。
- **Discovery manifest** 增量补充 roots，不替换标准目录。`~` 展开仅允许用于 user manifest；project manifest 需 `trust_project`，`entries` 与 `inherits` 受仓库边界 confinement 约束，且 `exclude` 仅能排除项目作用域候选。启动阶段（`ManifestFailurePolicy::FailManifest`）坏 manifest 仅令该 manifest fail-closed；reload 阶段（`ManifestFailurePolicy::FailReload`）坏 manifest 令整次候选 reload 失败并保留旧快照。
- **已安装包**：lockfile 验证的已安装包（`linked: false`）在发现阶段单遍运行 `loom_packages::package_tree_manifest`，将逐文件 SHA-256 绑定至 `FileIntegrity`；`linked: true` 开发包与 `extra_package_dirs` 在调用时重读磁盘。纯资源包（无 `entry` 且无 `runtime`）与扩展宿主解耦，即使禁用扩展宿主也能正常发现与 reload。

信任边界与参考宿主 `[resources]` 层规则（`loom-coding-agent`）：

- `skills_enabled`、`include_agents_skills`、`include_legacy_agent_skills`（默认 `false`）与 `ancestor_discovery`（默认 `true`）跨层为**单调 `false`**：用户层关闭（或保持 `false` 默认值）后，项目层无法重新开启。
- `repo_boundary`、`versioned_channel`（默认 `"stable"`）、`reload_policy`（`"manual"` 或 `"before_turn"`）与 `watcher_enabled`（默认 `false`）为**仅用户层生效**，项目层配置会被忽略。
- `skills_metadata_max_bytes`（默认 `16384`）、`skill_body_page_bytes`（默认 `24000`）与 `skill_bundle_max_bytes`（默认 `4096`）为**仅允许收窄（`min`）**：项目层不能放宽上限，也不能传 `0` 关闭限制。
- 项目级 `extra_skill_dirs`、`versioned_skill_dirs` 与 `discovery_manifest` 要求 `trust_project = true`，禁止 `~` 与绝对路径，并强制仓库 confinement 校验。
- 不可信项目扩展不得贡献资源或执行 `resource_discovery` hook。静态与 hook 产出的扩展资源均按有效授权门控（`skill:register`、`template:register`、`theme:register` 或总括能力 `resource:register`；hook 注册要求 `hook:register`）。

### 4.3 渐进披露三层

```mermaid
flowchart LR
    L1["第一层：S0 技能索引（16 KiB 两阶段公平降级预算）"] --> L2["第二层：校验并分页读取 SKILL.md 正文（24,000 B 分页 + 参数展开）"]
    L2 --> L3["第三层：bundle 清单（offset=0 附带 4 KiB）与按需访问资源"]
```

**第一层：索引进入 `S0`。** 仅当 `skills_enabled` 为真且 `skill` 工具保留在会话工具面中时，才渲染非 `disable-model-invocation` 技能。渲染遵守字节预算（默认 `DEFAULT_SKILLS_METADATA_MAX_BYTES = 16 KiB`），区分 `Some(0)`（硬上限 0，返回空索引 + 诊断）与 `None`（无上限）。所有可见技能均为内联/纯内容（无本地目录）时省略 `SKILL_PATH_GUIDANCE`。

为保证总长度（含指引、条目、换行与 footer）严格不超预算且无尾部名字偏置，`DefaultSkillIndexRenderer` 采用**两阶段公平降级**：

1. 初始全部模型可见技能为 `full`（`- <name>: <normalized_description> (directory: <abs_path>)`，内联技能无 directory 后缀）。
2. 超限时在所有 `full` 条目中选择降级为 `name-only`（`- <name>`）后净节省字节最多的条目（相同时按名称升序），每步整串重算包含 footer 在内的精确总字节数。
3. 仍超限时在 `name-only` 条目中选择省略后净节省字节最多的条目（名称升序打破平局），直至满足预算或为空。
4. 最终按名称升序稳定输出，并记录结构化降级/省略诊断。

**第二层：校验并按需加载正文。** 两条路径：

1. **模型工具 `SkillTool`（名字 `skill`）。** 参数：`name`（必填）、`args`（可选）、`offset`（可选，展开后正文的 UTF-8 字节偏移）与 `refresh`（可选布尔，绕过会话去重缓存）。`SkillTool` 只读，持有实时 `ResourceSnapshotHandle` 与会话级 `SkillLoadCache`。每次读取文件时，`VerifiedSkillBodyReader` 复核无 symlink、普通文件、根目录 confinement、1 MiB 文件上限（`DEFAULT_MAX_SKILL_FILE_BYTES`）、与快照一致的 `frontmatter_digest`（若 frontmatter 变更则返回要求 reload 的结构化 stale 错误）以及已验证包的逐文件 SHA-256 完整性。
   - **跳过代码跨度的单遍 `args` 展开：** 传入非空 `args` 时，单遍展开 `$ARGUMENTS`、`$1..$9`、`${N}`、`${N:-default}` 与字面转义 `$$`，同时跳过 fenced code block（`` ``` `` / `~~~`）与行内反引号代码跨度；若非代码区无匹配占位符则末尾追加 `Arguments: <args>`。未传或传空 `args` 时原样返回正文。
   - **UTF-8 分页与 `OutputBudgetMiddleware` 协同：** 固定输出顺序为：(1) 头部元数据（仅文件型技能附规范目录），(2) 当前正文页（默认 24,000 字节 `DEFAULT_SKILL_BODY_MAX_BYTES`，按 UTF-8 边界对齐），(3) 第三层 bundle 清单（仅 `offset == 0` 附带），(4) 分页 footer（`next_offset`、`total_bytes`、短 `body_digest`）始终位于最末行，确保即便输出预算更紧并触发头尾截断，分页恢复信息与 `blob:<sha256>` 仍保留。
   - **去重与恢复：** `BoundedSkillLoadCache`（默认 256 条，`DEFAULT_SKILL_CACHE_MAX_ENTRIES`）以 `(skill_name, expanded_body_digest, snapped_offset, page_bytes)` 为键，仅在读取成功后写入。不同 `args` 或下一页 `offset` 正常未命中；`refresh: true` 强制刷新。
   - 对 `disable-model-invocation` 技能返回错误并提示 `/skill:<name>`（若同时禁用 slash 则提示不可用）。
2. **统一 `CommandRegistry` slash 命令。**
   - `/skill:<name> [args]` 为规范形式（`skill:` 前缀大小写不敏感保留给技能，扩展注册此前缀会被丢弃并记录诊断）。
   - 若 `<name>` 与服务端内置、扩展、模板或其他别名无冲突，自动附加 `/<name>` 至 `CommandInfo.aliases`（`overrides_local: false`；`loom-tui` 等前端会在非覆写别名与客户端本地命令冲突时抑制该别名，保留本地命令与 `/skill:<name>`）。
   - `disable-slash-command: true` 的技能既不生成命令描述符，也在解析器中显式拒绝。
   - 参考宿主（`loom-coding-agent`）注册 display 类命令 `/skills list | show <name> | reload`，展示生效列表、来源 scope/`provider_id`、S0 降级状态、元数据、诊断与 reload diff，不把技能正文或诊断注入模型上下文。

若宿主禁用或替换 `SkillTool`，文件型技能正文仍可由任意具备读取能力的工具按索引中的规范目录读取。宿主提示元数据不硬编码 `read` 或 `bash`。

**第三层：bundle 清单与按需访问资源。** 当 `offset == 0` 且技能存在 `bundle_root`（目录技能）或非空 `virtual_resources`（内联扩展技能）时，`SkillTool` 附带有界清单（`BundleManifestOptions`：允许子目录 `references/`、`scripts/`、`assets/`、`examples/`、`resources/`，默认最大深度 4、最多 256 项、最多 4 KiB 文本）。遇到 symlink 跳过并记录 warning；已验证 lockfile 包在输出前核对 `FileIntegrity` 中的 bundle 子树哈希。文件不自动读取也不自动执行，均由模型经普通工具与权限策略访问。纯内容技能与包内裸 `.md` 技能省略目录与 bundle 指引。

### 4.4 快照、重载、`ContextEpoch` 与缓存失效

`ResourceSnapshot` 固定 `generation`、`resources`（`ResourceSet`）、`rendered_model_index`、`model_index_digest`、`has_model_invocable_skills`、`command_generation` 与排序后的 `diagnostics`，通过 `ResourceSnapshotHandle` 共享给 S0 渲染、`SkillTool`、`CommandRegistry` 与 `SubagentContext`。

- **独立 `reload_resources()` 与 `resource/reload`：** `RuntimeSession::reload_resources() -> Result<ResourceReloadReport, LoomError>` 与 `resource/reload` RPC 不依赖扩展宿主（无扩展宿主同样可用）。重载要求会话处于空闲态（同时检查 `active_cancel` 与活跃 turn），完整构建并校验候选快照后原子替换 `ResourceSnapshotHandle`，返回 `added`、`updated`、`removed`、`invalid`、`generation`、`diagnostics`、`model_index_changed` 与 `commands_changed`。致命错误（如 `ManifestFailurePolicy::FailReload` 下的坏 manifest 或 `ResourceLoader` 失败）返回 `Err(LoomError)` 并完整保留旧快照。
- **`ContextEpoch` 纪律：** 仅当 `model_index_changed || skill_tool_visibility_changed` 时才调用 `rebuild_agent()` 并开启新的 `SystemPromptChanged` epoch；仅正文修改、仅 slash 变更或被预算省略条目的内部变化只原子替换快照句柄，避免无谓重建或重置 `DynamicCatalog::catalog_generation`。
- **自动重载策略与 watcher：** `ResourceReloadPolicy::Manual`（默认）仅在显式调用时重载；`ResourceReloadPolicy::BeforeTurn` 在每轮开始前检查脏标记/执行重载，若失败则保留旧快照、记录 warning 诊断并继续当前 turn。`loom-coding-agent` 中的可选文件系统 watcher（`watcher_enabled`，仅用户层）只在 `RuntimeSession` 上置原子脏标记，不在后台线程直接修改会话状态。
- **`SkillLoadCache` 失效矩阵：** 缓存实例由 `RuntimeSession` 持有并注入 `SkillTool`（不会因普通 `rebuild_agent` 被误清）。在模型切换、plan/权限变更、常规重建以及无变化或失败重载期间**保留**；在以下路径**清理**：
  1. 产生实际变化的 `reload_resources()`；
  2. `RuntimeRequestProjector` 通过 `ContextReportObserver` 观测到的持久压缩、microcompaction、分支切换或安全擦除，以及 `AgentEvent::CompactionEnd { outcome: Compacted, .. }` 与 `CacheClearingCompactionHandler`；
  3. 显式会话变更（`compact_with_options_and_cancel`、`switch_leaf`、`fork`、`switch_session`、`reset_to_new_session`、`shutdown`）；
  4. 子 Agent 派生与每次 `resume_child`（均分配全新的 `BoundedSkillLoadCache`）。

### 4.5 扩展与二级宿主

- 技能能力完全位于 `loom-resources` 与 `loom-runtime`；`loom-core` 与 `loom-subagent` 均对 `loom-resources` 零依赖（由 `tools/check_boundaries.py` 强制门禁）。
- 宿主通过 `SkillsRuntimeConfig`（`enabled`、`auto_register_tool`、`auto_inject_prompt`、`body_page_bytes`、`bundle_options`、`max_file_bytes`、`deduplicate`、`reload_policy`）配置技能，并可在 `RuntimeSession` 或 `EmbeddingBuilder` 上替换 `ResourceLoader`、`SkillIndexRenderer`、`SkillBodyReader`、`SkillBodyProvider` 与 `SkillLoadCache`。
- 禁用技能（`SkillsRuntimeConfig::disabled()` / `EmbeddingBuilder::without_skills()` / `[resources] skills_enabled = false`）同时短路全部 5 条路径，保证零磁盘/包/发现 I/O：跳过磁盘 skill roots（`ResourceLoadRequest { load_skills: false, .. }`）、跳过包内技能校验与读取、丢弃扩展 `ResourceKind::Skill` 贡献、省略 `skill:*` / `tool:skill` 能力广播，且不注册 `SkillTool`、S0 `# Skills` 与 `/skill:*` 命令。
- `loom-embed` 与 `loom-secondary-host` 在不依赖 `loom-coding-agent` 的前提下，基于非空磁盘+包+扩展技能集证明启用、策略替换、独立 `reload_resources()` / `resource/reload` 与零 I/O 禁用。

---

## 5. MCP 架构

### 5.1 分层与边界

MCP 分为三层，每层只依赖下层接口：

| 层 | 归属 | 职责 |
| :--- | :--- | :--- |
| **协议客户端库** | `loom-mcp` | stdio 与 streamable HTTP 传输、初始化握手与协议版本协商、请求/进度/取消、工具与资源发现、`tools/list_changed` 等通知、配置 schema 校验、命名清洗、MCP 类型到 `ContentBlock`/`McpCallResult` 映射、`OAuthTokenStore` trait、`${VAR}` 环境引用解析 |
| **生命周期编排** | `loom-runtime::mcp` | 宿主显式配置路径加载与信任合并、`McpManager` 连接、惰性组加载、重连、刷新监听、名字跨服务器消歧、分组组装、`/mcp` 命令与状态格式化 |
| **宿主接线** | `loom-coding-agent` 或二级宿主 | 选择配置文件路径与项目信任、注入 OAuth 存储、提供交互登录界面、把服务器工具接入会话工具面 |

`loom-core` 不感知 MCP；`loom-mcp` 不依赖 `loom-runtime`、`loom-core` 循环或任何应用。没有 MCP 配置的会话不创建管理器、不付出连接与加载成本。

协议与能力范围：

- 传输：stdio 子进程（参数、环境变量、`cwd`、环境 allowlist、进程组关闭）与 streamable HTTP（自定义头、响应侧 SSE、OAuth bearer）。HTTP 仅允许 HTTPS，回环地址可使用 HTTP。
- 当前默认初始化版本为 `2025-06-18`，协商接受 `2025-11-25`、`2025-06-18`、`2025-03-26`、`2024-11-05`。MCP `2026-07-28` 无状态协议修订版（`server/discover`、MRTR、`subscriptions/listen`、`ttlMs`/`cacheScope`）属于 **延期 / 远期跟踪（Deferred / Future Track）**（见[系统优化计划](system-optimization-plan.md) §6）；传输层保留版本适配缝，以便后续在不改动上层的前提下接入。
- 默认支持 tools、resources、progress、cancellation 与 `list_changed` 通知。**MCP prompts、sampling 与 elicitation 默认不接入**：它们分别涉及提示注入面、模型调用授权与用户交互，只能在宿主显式启用并接入审批/挂起契约后由独立扩展提供，不作为自动工具暴露。`_meta` 字段不作为语义来源。

### 5.2 配置与信任

配置采用 `mcpServers.<name>` 形状，由宿主显式传入用户配置文件与项目配置文件路径：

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

现有 `McpServerConfig` 字段与校验规则：

- stdio 与 HTTP 二选一：stdio 使用 `command`、`args`、`env`、`cwd`、`env_allowlist`；HTTP 使用 `url`、`headers`；两者都拒绝混用字段。明文 bearer token 不写入配置，只接受 `${VAR}` 引用或 OAuth 存储。
- `disabled`、`trust_annotations`（默认 `false`）、`connect_timeout_ms`、`request_timeout_ms`（必须大于零）、`tool_filter`（`allow`/`deny` 通配，`deny` 优先，也作用于 `read_resource`）。
- 服务器名清洗后不能包含命名空间分隔符 `__`，清洗后的命名空间不能冲突；否则 fail closed。
- `${VAR}` 引用通过显式环境或 `ApiKeyStore` 解析，缺失变量 fail closed 且报错只包含变量名，不包含已解析值；解析结果只在内存中使用，绝不写回配置文件。
- URL 必须是 HTTPS 或回环 HTTP；`url` 条目不能设置 `cwd`。配置文件 malformed 或条目无效时对该作用域 fail closed。

配置分层与信任：

- 项目配置仅在 `trust_project` 为真时读取；同名 server 的项目条目替换用户条目。
- 凭据相关字段（`env`、`headers` 中的秘密引用、OAuth 授权）只应由用户层或显式注入的设置提供；项目层不能把用户凭据重定向到其他端点。宿主 UI 必须展示服务器实际使用的端点与来源。
- 不附加任何默认配置路径到 harness crate；编码 Agent 使用其状态目录下的 `mcp.json`，二级宿主可注入 `McpConfig::Settings` 绕过文件。

### 5.3 生命周期、惰性连接与目录刷新

连接策略由 `McpConnectPolicy` 控制：

| 策略 | 行为 |
| :--- | :--- |
| `OnDemand`（默认） | 服务器保持 `Idle`，直到 `tool_search` 激活其分组、显式激活分组或执行 `/mcp connect`。普通 turn 绝不因未请求的服务器阻塞。 |
| `Background` | 会话创建后在后台开始连接，turn 只收取已完成结果，不等待。 |
| `Eager` | turn 在模型调用前等待所有已配置服务器连接完成（兼容旧行为，需显式选择）。 |

服务器状态为 `Idle`、`Pending`、`Connected { tools, resources }` 或 `Failed { error }`，并记录 `last_error`。状态通过 `/mcp` 命令、协议事件与宿主 UI 可观察。`McpManager` 持有连接与发现结果，状态变化不要求重建会话。

惰性激活流程：

1. `tool_search` 或显式分组激活请求 `mcp:<server>` 分组；`LazyGroupLoader::pending_groups` 报告待加载组。
2. 加载器在不持有管理器锁的情况下发起连接，受取消令牌、调用 deadline 与连接超时（默认 10 秒，可逐服务器覆盖）约束。
3. 连接完成并 `initialize` 成功后，分页拉取 `tools/list` 与可选的 `resources/list`；服务器不支持资源列表不算连接失败。
4. 发现结果经过滤、命名、注解信任处理后注册进目录，分组与工具在下一轮追加到尾部；若本轮已超时，则保留待定状态，不部分暴露工具。
5. 配置变化或会话重载时 `McpManager` 递增代次、关闭陈旧客户端（关闭 stdio 进程组），旧代次的工具调用失败并提示重新激活。

刷新与重连：

- 监听 `notifications/tools/list_changed` 与 `notifications/resources/list_changed`。刷新先计算新发现结果与旧目录的差异，成功时更新工具签名与分组；失败时保留旧工具并记录 `last_error`，不让可用能力凭空消失。
- 连接失败或断线按有界指数退避重连（默认最多 3 次）；重连失败进入 `Failed` 状态，调用返回结构化错误，不跨服务器回退。
- 每个模型 step 的工具声明与 MCP 适配器调用绑定到执行时的目录代次、服务器名、原始工具名与客户端实例。目录刷新或服务器替换后，旧代次上准备的调用不会落到新实例上，而是以结构化错误拒绝，避免“模型看到的定义”与“实际执行的动作”漂移。
- MCP 客户端的每次请求有闲置超时：收到进度通知会重置窗口；丢弃请求会通过传输层发送取消通知并只取消该请求。会话结束或管理器丢弃时关闭传输。

### 5.4 命名、过滤与暴露

- **命名。** 模型可见名称为 `mcp__<server>__<tool>`，所有非 `[A-Za-z0-9_]` 字符替换为 `_`，长度上限 64 字符；超长或与已有名称冲突时使用原始 `server\0tool` 的 SHA-256 前 8 位十六进制作为后缀。跨服务器仍冲突时用 `_2`、`_3` 等确定性后缀。服务器命名空间为 `mcp__<server>`。适配器保留原始服务器名与原始工具名用于协议调用，模型可见名只是清洗后的别名。
- **过滤。** `McpToolFilter` 的 `deny` 优先于 `allow`；为空 allow 表示允许所有未被拒绝的工具。过滤同时作用于工具与合成的 `read_resource`。
- **暴露。** 每个服务器形成一个分组 `mcp:<server>`，分组默认不活跃；其工具进入目录时使用 `Deferred` 语义（可通过宿主配置或分组默认活跃改为直接暴露）。服务器工具只有被搜索、分组激活或显式 loadout 激活后才进入模型工具声明。服务器说明与分组描述作为分组元数据与工具描述的一部分呈现，长度受限、来源标注为 MCP，不直接拼进系统指令。
- **资源工具。** 每个声明了资源的服务器可暴露一个合成只读工具 `mcp__<server>__read_resource`，参数为 `uri`，描述中附有受限数量的资源预览（最多 20 条、总长 4000 字符，超出截断）。它带只读注解并经过常规权限判定；资源列表与读取不受模型可见工具面额外豁免。
- **服务器注解。** `tools/list` 的 annotations 映射到 `ToolAnnotations`，但只有服务器显式开启 `trust_annotations` 时才映射 `read_only_hint` 与 `is_read_only`；`destructive_hint`、`idempotent_hint`、`open_world_hint` 作为提示保留但不自动放行。未信任的服务器工具默认按非只读、潜在修改处理，且 `McpToolAdapter` 默认声明 `ExecutionMode::Sequential`。

### 5.5 认证与凭据

- `McpClient` 的 HTTP 传输通过 `OAuthTokenStore` 按服务器名与端点读取 bearer token；存储可以是注入的内存存储或宿主提供的文件存储。令牌缺失、格式非法、续期失败或 401 响应都 fail closed，并在服务器状态中体现为需要认证/失败，而不是退回匿名重试。
- 凭据存储与交互登录流程属于宿主或可选适配器：授权码、PKCE、动态客户端注册、local 回调等流程不在 `loom-core` 或工具循环中；宿主通过 `/mcp login`、协议 RPC 或 UI 完成登录后写入存储。
- 原始 token、刷新令牌、带凭据的请求头绝不进入执行状态、会话 JSONL、传播元数据、日志、trace 或模型消息（与执行上下文的凭据规则一致）；`${VAR}` 解析值只存在于连接配置的内存表示中。
- 服务器凭据作用域绑定服务器名与端点；项目配置不能改写用户层授权端点或复用其他服务器的凭据，除非宿主显式信任并记录来源。

### 5.6 结果、错误、取消与截断

- MCP `tools/call` 结果映射到 loom 内容块：文本、图片与音频原生映射（媒体使用唯一 `ContentBlock::Media` 表示），嵌入资源与资源链接解包为文本或媒体，未知类型保留为紧凑 JSON 文本；空内容时 `structuredContent` 作为 JSON 文本可供模型看到。`isError` 映射为错误工具结果。
- `structuredContent` 同时保存在工具结果的结构化输出中，供嵌套或程序化调用方使用；受整体大小上限约束，不含 `_meta` 等客户端私有元数据。
- 输出截断统一在结果边界完成：模型可见文本受输出预算与 `ContextHandle` 治理（完整内容存入 `blob:<sha256>`），进度通知转为 `ToolExecutionUpdate`；错误保留尾部根因。资源读取内容同样经过预算。
- 错误按 `LoomError` 分类并带阶段：配置错误、协议错误、传输错误、超时与权限错误可区分；服务器返回的 JSON-RPC 错误不伪装成成功结果。取消从 `ToolContext` 传播到 MCP 请求并在传输层发出取消通知，调用失败不自动重试有副作用的工具调用。
- 来自 MCP 的文本与资源是**不可信数据**，进入上下文时带来源标签并受指令/数据分离保护（`ProvenanceFormatter`），不能因为角色是工具结果就绕过来源隔离。

### 5.7 可组合、禁用与替换

- `loom-runtime` 的 MCP 支持是可选能力：没有配置源时不创建 `McpManager`；宿主可显式关闭 MCP，不构造客户端、不监听通知、不暴露 `/mcp`。
- 宿主可注入自己的 `McpConfig`、OAuth 存储、连接策略、超时与重连参数；也可替换或包装管理器，或只使用 `loom-mcp` 构造自己的适配层。
- 编码 Agent 的 `/mcp` 命令、默认配置路径与状态展示属于参考宿主接线；运行时提供数据结构与格式化辅助，不包含应用路径。
- 二级宿主可在不依赖 `loom-coding-agent` 的情况下启用、替换或禁用 MCP，并通过公共 trait 注入工具面与权限策略。

---

## 6. 与上下文工程、执行上下文的交点

### 6.1 请求投影

| 来源 | 进入哪一段 | 变更时的缓存语义 |
| :--- | :--- | :--- |
| 模型可见工具声明与提示摘要 | `S0` | 工具移除/替换/重排开启新 `ContextEpoch`；延迟工具激活尾部追加，记录为预期扩展 |
| 技能元数据索引 | `S0` | 仅当 `model_index_digest` 或模型可调用技能可用性改变时才开启新 `ContextEpoch`（`SystemPromptChanged`）；仅 slash、仅正文或被预算省略条目的更新只替换 `ResourceSnapshotHandle`，不引发 Epoch 抖动 |
| 技能正文（`SkillTool` 或 `/skill:`） | `S2` 工具结果或用户消息 | 纯追加，不进工具前缀 |
| MCP 分组描述与工具描述 | `S0`（工具激活时） | 延迟工具或 MCP 服务器分组的首次激活严格**尾部追加**并保持粘性，**不开启新 `ContextEpoch`**（记为预期的工具前缀扩展）。任何活跃工具的移除、Schema 变更、替换、重排或安全撤销（包括 `tools/list_changed` 修改活跃工具）都会递增 `catalog_generation` 并**开启新 `ContextEpoch`**。非活跃分组的后台刷新不切换 Epoch。 |
| MCP 工具调用结果与资源读取 | `S2`，大输出转 `ContextHandle` | 纯追加，受输出预算与压缩治理 |
| `/mcp` 状态、技能诊断 | 命令输出/UI 事件 | 不进入模型上下文，除非宿主显式提交 |

服务器说明与技能描述都受字节预算与来源标签约束；任何第三方向 `S0` 贡献自由文本的能力都必须经过可确定的截断与排序，保证跨次运行逐字节一致。

### 6.2 执行上下文

- 每次工具调用、MCP 调用、技能读取与嵌套调用都带有 `ExecutionRef` 与 `ExecutionFrame`；结果、进度和错误事件都携带同一身份。
- 工具写入的状态与产生的 artifact 收据通过 `ExecutionEffects` 提交（见执行上下文架构）；技能正文和 MCP 结果都是结果内容，不直接写会话状态。
- MCP 服务器进程与远程端点**不会**获得 Loom 的执行状态、服务或 `ExecutionEnvelope` 中的调用租约；只允许宿主显式配置的有界 trace 元数据。MCP 进度与取消是控制路径。
- 凭据通过宿主 broker 或存储解析，不进入状态、日志、trace 或模型消息；技能脚本经普通工具执行，遵守同样的凭据与审批边界。
- 子 Agent 的工具面从父级有效上限继续收窄：继承父级激活集与延迟工具纪律，不获得新的上限外工具、凭据或 MCP 服务器授权。宿主通过 `ChildDerivationOptions::tool_rewriter` 为每个子 Agent 的 `SkillTool` 绑定只读 `ResourceSnapshotHandle` 与全新的 `BoundedSkillLoadCache`（每次 `resume_child` 同样新建），在 worktree 中独立重发现项目技能而不逃逸至父工作区，当 `skill` 工具被过滤时省略 `# Skills`，并在配置了 `dependencies.skills` 时同步收窄 S0 索引与 `SkillTool` 白名单。子 Agent 的前台/后台取消与派生规则遵循执行上下文的 `ChildExecutionSpec`。

---

## 7. 端到端示例

### 7.1 按需发现的 MCP 工具

```text
会话启动，配置了 github 与 docs 两个 MCP 服务器（均未连接）
  -> tool_search("create github issue") 搜索待加载分组 mcp:github
  -> LazyGroupLoader 在 deadline 内连接 github，initialize，tools/list 返回 40 个工具
  -> 过滤 deny 规则，命名清洗为 mcp__github__create_issue 等，注册分组并尾部激活
  -> 下一轮模型请求在 S0 尾部追加这些工具声明（记为预期工具前缀扩展）
  -> 模型调用 mcp__github__create_issue
  -> preflight 校验参数 -> before_tool_call -> 权限闸门（服务器注解未信任，按修改型工具判定）
  -> McpToolAdapter 使用绑定的服务器实例与原始工具名执行，携带操作取消、deadline 与进度
  -> 进度通知转为 ToolExecutionUpdate；结果文本超过预算时保存 blob:<sha256>，返回摘要与句柄
  -> 结果按 source order 提交，后续模型调用看到 S2 中的有界结果
```

若用户在调用前取消该操作，只有该 MCP 请求被取消并发送取消通知，invocation 不被标记为取消；若 github 服务器刷新了工具列表，新目录在下一轮生效，旧代次上准备的调用以结构化错误拒绝而不落到新客户端。

### 7.2 技能的隐式与显式调用

```text
S0 技能索引列出 pdf-tools：提取 PDF 文本与表单（directory: /home/u/.loom/skills/pdf-tools）
  -> 模型判断需要该技能，调用 skill(name="pdf-tools", args="invoice.pdf")
  -> SkillTool 复核文件（无 symlink、<= 1 MiB、frontmatter_digest 一致、已验证包核对 SHA-256）
  -> 单遍跳过代码跨度展开占位符，按 24,000 B（UTF-8 边界）分页，offset=0 附带 <= 4 KiB bundle 清单，最末行附分页 footer
  -> 将 (pdf-tools, expanded_body_digest, offset, page_bytes) 写入 BoundedSkillLoadCache；当前页进入 S2
  -> 模型经普通工具与权限闸门访问 references/ 或执行 scripts/（或传 offset=next_offset 读取下一页）
  -> 相同 args 与 offset 再次调用时返回简短“已加载”引用，除非传入 refresh=true 或缓存已被压缩/分支切换/重载清理
```

用户显式输入 `/skill:pdf-tools extract forms`（或无冲突别名 `/pdf-tools extract forms`）时，`CommandRegistry` 展开正文并以 `SubmitToModel` 提交给模型；即使该技能设置了 `disable-model-invocation: true`，该显式路径仍然可用，而模型调用 `skill` 工具会被拒绝。反之，`disable-slash-command: true` 会从命令菜单省略并拒绝显式 slash 调用，同时保留 `SkillTool` 可用。用户可通过 `/skills list`、`/skills show <name>` 与 `/skills reload` 查看生效技能、降级状态、来源与重载 diff，且不将诊断注入模型上下文。

### 7.3 命名冲突与替换

两个服务器都声明了 `search` 工具：第一个得到 `mcp__alpha__search`，第二个得到 `mcp__beta__search`；同一服务器内清洗后同名或超长的工具获得哈希后缀，跨服务器仍冲突时按确定性后缀 `_2` 递增。扩展注册与基础工具同名的工具时，是否替换由 `ToolOverlayPolicy` 决定：允许则替换基础槽位并记录新来源，不允许则保留基础工具并记录拒绝诊断。MCP 服务器移除或扩展重载使目录代次递增，旧代次调用以结构化错误失败。

---

## 8. 安全不变量与失败语义

1. **目录是事实，投影是派生。** 模型工具面只能从目录收窄或激活，不能凭空引入未注册工具；`Hidden` 工具永不出现在模型声明或搜索中。
2. **可见性不等于可调用，也不等于已授权。** 每一次调用都经过参数校验、改写重校验与权限闸门；嵌套调用同样如此。
3. **第三方元数据不可信。** MCP 描述、服务器说明、注解与技能正文都按来源标注并限制长度；`readOnlyHint` 只有服务器显式受信才生效。
4. **技能不授予能力。** `allowed-tools` 默认仅元数据；技能正文不能绕过工具权限或审批。
5. **撤销不是隐藏。** 安全或配置撤销移除工具并递增代次、开启新 Epoch；移除后旧引用 fail closed。
6. **按需可用但不阻塞。** 未请求的 MCP 服务器不阻塞 turn；等待连接受取消、deadline 与超时限制；超时返回待定或结构化错误，不暴露部分工具。
7. **配置 fail closed。** malformed 配置、无效条目、命名空间冲突、缺失环境变量、不合法 URL 与未受信项目配置均拒绝该作用域，错误信息不回显秘密。
8. **凭据不投影。** OAuth token、请求头、环境引用解析值不进入状态、JSONL、事件、日志、trace 或模型消息。
9. **结果有界且可恢复。** 模型可见内容受预算与句柄治理；完整内容保留在 `blob:` 或会话条目中；结构化输出不绕过总大小限制。
10. **来源隔离。** MCP 输出与技能正文按不可信数据或受信指令的来源标记进入投影，不伪装成系统指令。
11. **子 Agent 只收窄。** 子级不能获得父级上限之外的工具、技能信任边界或 MCP 授权。
12. **二级宿主可组合。** 所有能力都能在不依赖 `loom-coding-agent` 的情况下启用、替换或关闭。

失败映射保持 `LoomError` 的现有分类与阶段约定：

- 未知工具、超出上限、被拒绝或撤销后的工具调用：工具错误结果，标识不可用原因，不执行任何副作用。
- 参数校验失败：`InvalidRequest` 类工具错误，不进入执行。
- 权限拒绝或审批未通过：权限类结果或挂起（见审批与权限架构），不执行。
- MCP 配置错误、命名冲突、缺失凭据、未受信项目配置：配置/权限错误 fail closed，不连接。
- MCP 连接或协议失败：传输/协议类错误，保留旧目录与状态，不跨服务器回退。
- 超时与取消：可区分工具本地超时、操作取消与 invocation 取消，不把工具超时误报为整个 run 被取消。
- 技能解析失败：跳过该技能并记录诊断；同名冲突保留确定性胜者并诊断。

---

## 9. Crate 责任与二级宿主可组合性

| Crate | 归属职责 | 二级宿主控制方式 |
| :--- | :--- | :--- |
| `loom-core` | `Tool`/`ToolSpec`/`ToolAnnotations`/`ToolOrigin`/`ToolExposure`/`ToolScope`、`Toolkit`/`ToolLoadout`、校验、嵌套调用契约与工具调用管线 | 注入工具与 loadout 策略；零 I/O、零应用假设 |
| `loom-tools` | 基础文件、搜索与 shell 工具，可替换 `ShellBackend`/`SearchBackend`，同文件写锁与基础分组 | 替换后端、选择工具子集或完全不使用 |
| `loom-resources` | `Skill` / `SkillBuilder`、`SkillOriginScope`、`SkillRootSpec`（`Flat` / `Versioned`）、JSON `ManifestSpec`、16 KiB 公平降级 `SkillIndexRenderer`、`VerifiedSkillBodyReader`（1 MiB 上限、24,000 B UTF-8 分页、安全 `args` 展开、4 KiB bundle 清单）、`BoundedSkillLoadCache`、`ResourceSnapshotHandle`、`SkillTool`、发现钩子与诊断 | 替换 `ResourceLoader`、`SkillIndexRenderer`、`SkillBodyReader`、`SkillBodyProvider` 与 `SkillLoadCache`；配置根/manifest/预算；禁用 `SkillTool` |
| `loom-mcp` | 独立 MCP 客户端：传输、协议、类型映射、配置 schema 与校验、命名清洗、环境引用、OAuth 存储 trait | 直接作为库使用，注入自己的配置与令牌存储；可不启用 |
| `loom-runtime` | 工具叠加策略、工具搜索与惰性组加载、上下文恢复工具、MCP 管理器与刷新监听、`SkillsRuntimeConfig`、独立 `reload_resources()`、统一 `CommandRegistry`、纯资源包加载与缓存失效观测器 | 自定义 `ToolOverlayPolicy`/`ToolSearchIndex`/`LazyGroupLoader`、自定义技能策略或 `SkillsRuntimeConfig::disabled()`、注入 MCP 配置或替换管理器、关闭 MCP |
| `loom-ext` / `loom-ext-host` | 扩展 `ToolContribution`、能力与 generation 门控（`skill:register`/`template:register`/`theme:register`/`resource:register`）、原子 `PreparedReload`、资源发现钩子贡献 | 自定义扩展适配器或禁用扩展宿主 |
| `loom-policy` | 基于宿主解析注解的权限规则判定 | 替换策略或规则来源 |
| `loom-session` / `loom-artifacts` / `loom-compaction` | 结果持久化、输出预算与 `ContextHandle`、可恢复压缩 | 替换存储/预算实现；不包含工具名特判 |
| `loom-protocol` / `loom-app-server` | 统一命令描述（`CommandInfo.aliases`、`CommandRunResult`、transient `commands_changed`）、独立 `resource/reload`、状态与事件快照；不理解模型工具语义 | 自定义 backend 与能力过滤 |
| `loom-coding-agent` | 参考宿主默认值：技能目录、`.loom/mcp.json`、`[resources]` 层信任规则、`/skills` 与 `/mcp` 命令、可选 watcher、基础工具集合、内置扩展策略、子 Agent worktree 与 `dependencies.skills` 接线 | 永远不是 harness 依赖 |
| `loom-embed` / `loom-secondary-host` | 证明无 `loom-coding-agent` 时能力可启用、替换与禁用 | 作为二级宿主测试矩阵 |

所有能力保持“可启用、可替换、可关闭”：没有 MCP 配置不创建 MCP 管理器；禁用技能不注册发现钩子与 `SkillTool`；替换工具搜索索引不影响核心循环；自定义技能根与工具叠加策略不需要修改任何 harness crate。

---

## 10. 实施顺序与验证策略

实施按以下顺序推进，每项行为变更都先加入会失败的回归测试：

1. **目录与投影统一。** 固化 `ToolCatalog` 与 `ToolLoadout` 的代次、来源、分组、命名空间与仅收窄语义；补齐延迟工具尾部追加、安全撤销开启新 Epoch 与待加载分组状态。
2. **工具信任与权限归一。** 所有工具来源走同一 preflight 与权限闸门；MCP 注解默认不信任；审批绑定最终校验参数。
3. **技能闭环。** 固化发现顺序与信任门控、元数据预算、`SkillTool` 去重与错误语义、`/skill:` 显式命令、重载与新 Epoch 的关系以及确定性诊断。
4. **MCP 加固。** 配置校验与秘密处理、惰性连接与取消、刷新差异与绑定代次、重连退避、命名冲突、过滤与注解信任、结果预算与进度/取消传播。
5. **跨领域与委派。** 工具前缀缓存语义、子 Agent 工具面收窄、技能索引只读与 MCP 授权边界。
6. **二级宿主验证。** 不依赖 `loom-coding-agent` 完成工具叠换、技能启停、MCP 配置注入与替换。

测试保持确定性与离线，使用 `ScriptedProvider`、内存存储、假传输与 wiremock：

- **核心契约测试。** 目录到 loadout 只收窄；`Hidden` 工具不可被模型声明或搜索；嵌套调用受深度与上限约束；并行批次按源顺序提交；改写后参数重新校验。
- **技能测试。** 非受信项目技能根、manifest 与扩展跳过并诊断；malformed frontmatter、控制字符与符号链接被拒绝；16 KiB 两阶段公平降级（`full -> - <name> -> omitted`）含 footer 严格不超限；`disable-model-invocation` × `disable-slash-command` 门控生效；1 MiB 文件上限、24,000 B UTF-8 分页、4 KiB bundle 清单、跳过代码跨度的单遍 `args` 展开，以及压缩/分支切换/重载触发的 `BoundedSkillLoadCache` 清理均确定可测；独立 `reload_resources()` / `resource/reload` 仅在模型可见索引变化时开启新 Epoch；lockfile 包篡改在读取期 fail-closed。
- **MCP 测试。** 假服务器验证分页、`list_changed` 刷新、刷新失败保留旧工具、取消传播与进度重置超时；命名冲突哈希与 `__` 拒绝；`tool_filter` 拒绝优先；未信任 `readOnlyHint` 不导致自动只读；缺失 `${VAR}` 报错不泄露其他值；非法配置与 URL fail closed；惰性连接不阻塞普通 turn 且超时后不部分暴露工具。
- **运行时与缓存测试。** 延迟激活只尾部追加且粘性保持；安全撤销开启新 Epoch；MCP 刷新不导致未变化工具的重复声明；输出预算生成 `blob:` 句柄且结果可经 `context_read` 恢复。
- **二级宿主测试。** 无 `loom-coding-agent` 时禁用 MCP、替换工具搜索索引、注入技能根与自定义工具叠换策略仍可运行；关闭技能或 MCP 后不加载相应工具与钩子。
- **安全测试。** 凭据、解析后的环境值与令牌不出现在工具结果、事件、日志或捕获的 `ModelRequest` 中；不可信 MCP 描述与技能正文带来源标签；子 Agent 无法触达父级上限外的工具或凭据。

---

## 11. 刻意的设计取舍

1. **目录与模型工具面分离。** 增加一层快照与投影，换来工具面可审计、可缓存、只收窄且不会被连接状态意外改写。
2. **MCP 工具默认延迟暴露。** 首次使用前多一次搜索或分组激活，换来 `S0` 体积与注意力可控，且符合前缀缓存经济学。
3. **注解默认不信任。** 即使第三方声明只读也不自动放行，换取权限判定不依赖服务器自报；宿主可按服务器显式开启信任。
4. **技能是指令包而非权限。** 技能正文可引导流程但不自带能力或白名单授权，换取技能安装不扩大权限面。
5. **所有工具走统一 preflight 与权限闸门。** MCP、嵌套调用与扩展工具没有审批旁路，换取一致的审计与恢复语义。
6. **惰性连接与等待上限优先于阻塞。** 普通 turn 不等待未请求的服务器，等待受取消与 deadline 约束；可用性晚于激活，但不会卡死会话。
7. **刷新与调用绑定代次。** 目录刷新后旧调用失败而不是落到新实例，换取模型所见与执行一致。
8. **不做工具名与路径硬编码。** 技能读取方式、基础工具与 MCP 默认值都由宿主或能力描述决定，换取 harness crate 与编码 Agent 解耦。
9. **MCP prompts、sampling 与 elicitation 默认不接入。** 它们需要独立的审批与交互契约，先由宿主扩展接入，避免在核心工具面打开未治理的提示注入与模型调用通道。
10. **有界元数据与可恢复输出。** 描述、Schema、索引与输出都有预算，超限截断并保留恢复句柄，而不是静默丢弃或无限扩张。

## 参考资料

- [Model Context Protocol Specification 2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25/index.md)
- [Model Context Protocol 2026-07-28 changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog) *（延期 / 远期跟踪 — `server/discover`、MRTR、`subscriptions/listen`）*
- [MCP Authorization](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization)
- [Agent Skills Specification](https://agentskills.io/specification)
- [OpenAI Codex: Agent Skills](https://developers.openai.com/codex/skills)
- [OpenAI Codex: Model Context Protocol](https://developers.openai.com/codex/mcp)
- [OpenAI Codex: Configuration Reference](https://developers.openai.com/codex/config-reference)
- [OpenAI Codex: Agent approvals & security](https://developers.openai.com/codex/security)
- [系统优化计划](system-optimization-plan.md)
- [会话持久化与恢复架构](session-persistence.md)
- [上下文工程架构](context-engineering.md)
- [执行上下文架构](execution-context.md)
- [审批与权限架构](approval.md)
- [Hooks 架构](hooks.md)
- [Middleware 体系](middleware.md)
