# `loom-harness` 插件扩展系统架构

[English](../extension-system.md) | 中文

> 配套设计记录：[2026-12-21-microkernel-extension-architecture-redesign.md](../../.agents/notes/implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md)、[2026-12-19-plugin-ecosystem-and-secondary-development.md](../../.agents/notes/implemented/architecture/2026-12-19-plugin-ecosystem-and-secondary-development.md)；增量契约见 [execution-context](../../.agents/notes/implemented/architecture/2026-12-23-execution-context.md)、[hooks-system](../../.agents/notes/implemented/architecture/2026-12-23-hooks-system.md)、[middleware-system](../../.agents/notes/implemented/architecture/2026-12-23-middleware-system.md)、[approval-system](../../.agents/notes/implemented/architecture/2026-12-23-approval-system.md)、[background-tasks](../../.agents/notes/implemented/architecture/2026-12-23-background-tasks.md)、[context-engineering-system](../../.agents/notes/implemented/architecture/2026-12-23-context-engineering-system.md)。
>
> 横切计划：[系统优化计划](system-optimization-plan.md) · 持久化：[会话持久化](session-persistence.md)
>
> 状态：微内核扩展架构与补全契约已落地。纯 ABI（`loom-ext`）、带单次加载三阶段原子 reload（`PreparedReload`、`StagingRollbackGuard`、先同步原子内存提交再发异步 broker 通知）与生产环境 `CallLease` 强制校验的组合扩展宿主（`loom-ext-host`）、三类运行时适配器（native、Lua、RPC——共享 `loom_ext::abi::wire` 决策契约、`RuntimeSupportMatrix` 加载期失败检查、`api_version_range` 校验、`tool_groups`、`prompt_sections`、`mcp_servers`、`custom_points`、`command/complete` 以及结构化 `{ suspend = ... }` 工具挂起）、带纯资源包解耦与单遍 `package_tree_manifest` 逐文件 SHA-256 完整性的声明式包系统（`loom-packages`）、全部 16 个标准宿主服务、持久工具挂起恢复、声明式 settle 边界（`Hook::before_settle` + `PendingBoundaryEntry` + 跨唤醒预算）、宿主注册自定义点位以及 `loom-runtime` 宿主装配均已落地。高级包生态特性、MCP 2026-07-28 无状态升级以及 `loom-coding-agent` 剩余内置贡献向 `NativeExtension` 的迁移仍属于 **Deferred / Future Track**（[系统优化计划 §6](system-optimization-plan.md#6-延后--未来轨道)），各节均标注状态。

一个 agent harness 的可复用性，最终由它的扩展边界决定。如果新能力只能修改核心循环或参考宿主，那么每个未来的应用（语音助手、个人助理、领域服务、后台守护进程）都要复制一份 harness；如果扩展无所不能，宿主又无法推理安全、生命周期与可组合性。

`loom-harness` 的答案是把扩展系统放在微内核层：`loom-core` 只保留最小循环与 provider-agnostic 契约，能力、适配器、分发包与宿主装配都在外围 crate。扩展、包、钩子、命令、技能与工具不是各宿主各自实现的特殊情况，而是同一套契约下的**插件（extension / plugin）**。

最核心的规则是：

> 扩展只通过**贡献**、**能力受控的宿主服务**与**不可变 generation**接触运行时。插件不能成为特殊情况的入口，宿主也不能为了某个应用破坏插件边界；扩展贡献的内容绝不自动成为模型上下文。

---

## 1. 为什么需要统一的扩展系统

考虑一个未来的语音宿主：没有 workspace，没有 plan mode，只需要本地 Rust 工具与一个进程外 RPC 扩展，不要 MCP、不要包管理、不要编码代理：

```text
语音宿主启动（workspace-less，Rust + RPC 插件）
  -> 只想启用 extensions，不构造任何未使用子系统
  -> 扩展在工具调用中读取会话、写入状态、请求模型补全
  -> 中途 reload 一个扩展，另一个扩展的在途调用不能串用身份或被误杀
  -> 扩展工具派生一个后台任务，任务状态可恢复且按能力受限
  -> 子 Agent 继承父策略并继续收窄，不能拿到父级的 UI 与审批权限
```

如果没有共享的扩展契约，每个宿主都要重新实现发现、校验、信任、生命周期、能力检查，以及 Lua/RPC/原生三种运行时的行为对齐。由此产生的不是局部缺陷，而是六类架构问题：

1. **边界腐蚀。** 应用概念（`.loom`、`plan_mode`、`mode:plan`、`builtin:` 前缀、`main.lua` 默认入口、`loom:jobs` 日志命名空间）渗入 harness crate；宿主的零扩展路径仍要构造扩展运行时、扫描 job、支付未使用依赖。
2. **多运行时漂移。** Native、Lua、RPC 各自发明能力集合、hook 支持范围、决策格式与取消语义，同一个扩展换一种运行时行为就变。
3. **隐式作用域与身份。** 可变的 `active_scope` 与"选择当前最深活跃调用"的启发式让并行工具调用、子 Agent 与 RPC 回调都可能串用身份。
4. **生命周期竞态。** `session_start` 早于快照、reload 丢弃旧 generation 的总线事件、失败的候选加载可能清空仍在运行的扩展。
5. **能力与信任混同。** 要么没有能力声明（插件继承宿主全部权限），要么把能力 token 当作沙箱；两者都无法同时满足同意、归因与最小权限。
6. **分发与供应链缺口。** 安装期执行脚本、无摘要或无锁文件、升级静默扩大权限、符号链接逃逸、版本约束写了却不比较。

扩展系统通过统一 ABI、组合宿主、三种适配器、语言无关包系统与宿主装配解决这六类问题。

### 与现有扩展缝的关系

本文描述的是已实现的扩展架构，不是另建一套并行机制：

- `loom-ext`（[`crates/loom-ext/src/abi`](../../crates/loom-ext/src/abi)）当前提供 manifest、capability、scope、contribution、adapter、service、policy 的纯零 I/O 契约。
- `loom-ext-host`（[`crates/loom-ext-host/src`](../../crates/loom-ext-host/src)）提供 `CompositeExtensionHost` 三阶段原子 reload、`ScopedServiceRouter`、`StaticRustAdapter` 与标准宿主服务。
- `loom-script`（Lua）与 `loom-ext-rpc`（进程外 JSON-RPC）是同一 `RuntimeAdapter` 契约的两个适配器；native Rust 通过 `StaticRustAdapter` 注册编译期扩展。
- `loom-packages` 提供与语言无关的源、校验、lockfile、摘要、同意、依赖、回滚与本地链接。
- `loom-runtime` 通过 `ExtensionHostSpec`、`RuntimeExtensionController` 与会话 hooks 完成通用宿主装配；`loom-embed`、`loom-coding-agent` 与外部次级宿主只做启用、替换或禁用。
- 执行上下文、[hooks](hooks.md)、[middleware](middleware.md)、[审批与权限](approval.md)、[后台任务](background-tasks.md)、[上下文工程](context-engineering.md)、[工具/技能/MCP](tools-skills-mcp.md) 与 [子代理](subagent.md) 定义贯穿这些扩展缝的公共语义。本文补的是贯穿全部缝的统一扩展模型。

---

## 2. 四个交互平面

只有先区分四类交互，扩展系统才不会退化为"一个无所不能的插件上下文对象"。

| 平面 | 内容 | 规则 | 模型可见性 |
| :--- | :--- | :--- | :--- |
| **贡献面** | tools、hooks、middlewares、commands、providers、resources（skills/prompts/themes）、subagents、RPC 方法、session mutations、resource discovery hooks、UI descriptors/resources | 进入目录与目录 generation；`ToolOrigin`、provenance、`ui://` 权威由宿主盖章 | 仅通过显式投影 |
| **服务面** | `session_log`、`session_control`、`input_admission`、`nested_tool`、`ui`、`bus`、`cache`、`jobs`、`subagent`、`timer`、`board`、`artifacts`、`tasks`、`tool_catalog`、`tool_control`、`model_control` | 调用携带宿主签发的 `CallLease`（生产环境由 `CompositeHostBuilder` 强制启用）；`ScopedServiceRouter` 依次检查 generation、取消、lease、服务可用性、能力、scope 策略、provenance 与 `ui://` 所有权 | 绝不自动进入 |
| **控制面** | 扩展 identity、generation、reload、取消、deadline、scope、discovered source | 不可变 generation；原子换入；stale 一律 fail closed | 绝不进入 |
| **分发面** | manifest、package、摘要、lockfile、consent、依赖、provenance、registry/marketplace | 声明式；安装期不执行代码；精确能力差集同意 | 绝不进入 |

四个平面回答四个问题：

- **贡献：**"这个扩展能为运行时提供什么？"
- **服务：**"这个扩展被允许调用宿主做什么？"
- **控制：**"这次回调属于哪个世代、哪个调用，何时失效？"
- **分发：**"这个包来自哪里、被谁验证、被同意了哪些能力？"

工具写入的状态、hook 产生的内容、扩展注册的 skill 与资源都不会自动出现在 prompt 中。上下文工程必须有意识地投影它，或者由后续工具读取并选择性地返回；反过来，transcript 压缩不会清除扩展状态，reload 也不会改写规范历史。

---

## 3. 核心模型：扩展、贡献、适配器与世代

### 3.1 结构总览

```mermaid
flowchart TD
    P["loom-packages：源、校验、lockfile、同意、回滚"] --> D["发现与校验（ExtensionSource）"]
    D --> L["ExtensionLoadSpec：id、origin、manifest、root、config、已同意能力"]
    L --> H["CompositeExtensionHost：单 generation 时钟、三阶段原子 reload"]
    H --> N["Native 适配器（编译期 Rust）"]
    H --> LU["Lua 适配器（独立 OS 线程 + 隔离 VM）"]
    H --> R["RPC 适配器（子进程 JSON-RPC）"]
    N --> C["ExtensionContribution 集合"]
    LU --> C
    R --> C
    C --> RT["loom-runtime：目录、hooks、middleware、resources、commands"]
    C --> SR["ScopedServiceRouter"]
    SR --> SVC["宿主服务：session_log / jobs / bus / ui / tasks ..."]
    RT --> S["RuntimeSession / 宿主"]
    SVC --> S
    H --> CV["生命周期与总线事件（按 generation 分发）"]
    CV --> LU
    CV --> R
    CV --> N
```

`loom-ext` 是纯 ABI，不执行任何 I/O；`loom-ext-host` 是可选的编排层，不依赖脚本、包管理、app-server 或 coding-agent；适配器不依赖 runtime 或具体宿主；`loom-packages` 与语言无关。组合顺序由宿主通过 `ExtensionHostSpec` 决定，禁用开关优先于注入与预加载。

### 3.2 扩展身份与 manifest

`ExtensionId` 限定为 ASCII 字母数字与 `-_.`，禁止首尾点、`..`；`ExtensionOrigin` 区分 `Builtin`、`Extension(id)`、`Package(id)` 与 `Custom(id)`，并转换为 `ToolOrigin` 供目录与审批使用。manifest 是声明式、可静态解析的：

```toml
id = "acme.search"
name = "acme-search"
version = "0.2.0"
api_version = "1"
runtime = "rpc"
entry = "main.py"
requires = ["tool:register", "event:subscribe", "session:write"]
optional_requires = ["model:call"]
config_schema = "config.schema.json"
depends_on = [{ name = "acme-base", version_req = "^1.2" }]
order = 10
```

加载前校验：

- 路径必须是相对路径、不得含 `..`、不得逃出扩展根；符号链接按策略跳过或拒绝；
- 若声明 `sha256`，必须为 64 位十六进制且匹配入口文件摘要；
- `api_version`（整数或范围）与 `host_compat`（`min_host_version`/`max_host_version`/`max_api_version`）必须与宿主兼容；
- `depends_on` 不得重复、不得形成环，拓扑排序按 `(order, name, id)` 确定性失败关闭；
- `config_schema` 闭对象 schema 严格校验，未知键 fail closed；
- `runtime` 缺失时使用宿主 `default_runtime`，适配器必须在握手时拒绝不匹配的运行时。

> Deferred / Future Track：`depends_on.version_req` 在拓扑排序、解析与更新中的完整 semver 求解已延后（[系统优化计划 §6](system-optimization-plan.md#6-延后--未来轨道)）；目前仅校验非空。

### 3.3 贡献模型

一次成功加载产生一份 `ExtensionContribution` 集合，由宿主统一消费：

| 贡献槽 | 内容 | 宿主处理 |
| :--- | :--- | :--- |
| `tools` | `ToolSpec`、执行模式、超时、可读性、annotations、exposure、namespace、loadout 元数据 | 进入工具目录；`read_only` 必须与 `annotations.read_only_hint` 一致；`ToolOrigin` 宿主盖章；per-turn `ToolLoadout` 只能收窄 |
| `tool_groups` | `ToolGroupContribution`（`name`、`description`、`tools`、`default_active`） | 受 `tool:register` 门控；并入会话工具分组以支持按需激活 |
| `prompt_sections` | `PromptSectionContribution`（`id`、`title`、`content`、`priority`、`cacheable`） | 受 `prompt:modify` 门控；并入系统提示词装配 |
| `mcp_servers` | `McpServerContribution`（`name`、`config` JSON 对象） | 显式 opt-in 能力 `mcp:register`（不含于 `STANDARD_CAPABILITIES`）；跳过不可信项目扩展；经 `validate_project_override` 拒绝凭据头/`env_allowlist`/`${VAR}` 展开；无条件强制 `trust_annotations = false`；重名/命名空间冲突 fail closed |
| `input_admission_predicates` | `Arc<dyn InputAdmissionPredicate>` | 受 `input:admit` 门控；提交时原子安装到 `DefaultInputAdmissionService` |
| `hooks` | `HookContribution { hook, registration, points }`，其中 `HookRegistration` 含 `{ name, stage, once, timeout, scope, point }`（**无 `matcher` 字段**） | 受 `hook:register` 与数据面能力门控；加载时包裹 `FilteredPointHook` 使未声明点位成为空操作 |
| `middlewares` | 命名的环绕扩展（`model_call`、`tool_call`、`compaction`、`system_prompt`） | 受 `middleware:register` 门控；按适配器 `RuntimeSupportMatrix` 校验 |
| `commands` | `RichCommandSpec`（`name`、`description`、`argument_hint`、`output_mode`、`action`、`hidden`、`overrides_local`、`has_completions`、`keybinding_hint`） | 进入统一 `CommandRegistry` 与协议描述符（`output_mode` 映射为 `CommandRunResult.output_action`）；动态补全由 `AbiCommand::complete` / `command/complete` 提供；建议性 `KeybindingHint` 不覆盖用户/保留键位；保留的 `skill:` 前缀被拒绝并记录诊断 |
| `providers` | 模型 provider（受运行时支持约束） | 受 `provider:register` 门控；由宿主选择；扩展 provider 优先于内置/配置 provider 的具体策略由宿主决定 |
| `resources` | 技能（对齐元数据 + 有界 `virtual_resources`）、提示模板、主题（`ThemeDescriptor`）以及 `ResourceKind::Custom(String)`（`ResourceSet.custom`，支持 `ResourceFilterSet`） | 受 `skill:register` / `template:register` / `theme:register`（或总括能力 `resource:register`；自定义种类要求 `resource:register`）与项目信任门控；技能经 `loom_resources::SkillBuilder` 统一校验；按作用域分层优先级与磁盘/包资源合并并记录冲突诊断 |
| `subagents` | 子代理定义 | 经 `subagent:register` 能力校验后并入定义来源（builtin < extension/package < user < project） |
| `rpc_methods` | `ext/<id>/<method>` 自定义方法 | 经 `CompositeExtensionHost::invoke_extension_rpc` 原子分发（单次读锁读取 generation、贡献与 `effective_grants`，并校验 `required_capability`、`ScopePolicy` 与受守卫的 `CallLease`） |
| `session_mutations` | `session_before_switch\|fork\|tree` | 否决式、按注册顺序 fail closed |
| `resource_discovery_hooks` | 动态发现 skills/prompts/templates/themes（支持 native、Lua 与 RPC） | 注册要求 `hook:register`；产出的各项资源按种类复核 `skill:register`/`template:register`/`theme:register`/`resource:register`，技能经 `SkillBuilder` 校验，不可信项目扩展被跳过，`skills_enabled = false` 时丢弃技能 |
| `compaction_handler` | `AbiCompactionHandler`（请求/结果消息、trigger、instructions） | 受 `compaction:register` 门控；native 与 RPC 适配器支持（Lua `support_matrix()` 设为 `supports_compaction_handler = false` 并在加载时拒绝 `compaction:register`） |
| `custom_points` | 针对宿主注册 `CustomPointDescriptor` 的 `CustomPointContribution` | 受 `hook:register` 及描述符 `required_capability` 门控；校验 `RESERVED_BUILTIN_EVENT_NAMES`、宿主注册表与 JSON Schema；经 `CompositeExtensionHost::dispatch_custom_point` 分发 |
| `ui` | 描述符（含 `UiRenderSlots`）与 session 作用域 `ui://` 资源声明 | 协议描述符 + 文本回退；`ui://` authority 必须等于扩展 id；关闭/reload 时清理 |

贡献校验在加载时完成：非空的工具/命令/middleware/RPC 名称、工具 `read_only` 一致性、`ui://` 归属、session mutation 的非空声明。缺少能力要求的贡献被拒绝，不会部分生效。

### 3.4 统一适配器契约

所有运行时实现同一个 `#[async_trait]` `RuntimeAdapter`：

```rust
#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    fn runtime_kind(&self) -> &str;

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        RuntimeSupportMatrix::full()
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError>;

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;

    async fn load_generation_with_scope(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        _scope: &AbiExecutionScope,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        _leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;
}
```

- `support_matrix()` 返回机器可校验的 `RuntimeSupportMatrix`（`supported_hooks`、`supported_middlewares`、providers/resources/subagents/session_mutations/rpc_methods/compaction_handler/mcp_servers/custom_points 布尔标记与 `unsupported_capabilities`）。`CompositeExtensionHost` 在提交 generation 前按此矩阵校验能力、hook、middleware 与自定义点位，不支持项在加载期 fail closed。
- `preview` 必须**惰性**：不调用生命周期、不产生副作用，服务路由是 deny-all；它只返回候选贡献与加载诊断。
- `AdapterGeneration` 携带 `generation`、`contributions`、`load_errors`、`set_active_scope` / `set_active_view`、`scoped_contributions`、`with_call_lease` / `with_call_leases`、`set_generation_leases`、`take_runtime_errors`、`dispatch_lifecycle` / `dispatch_lifecycle_with_leases`、`dispatch_bus` / `dispatch_bus_with_leases` 与 `shutdown`。
- 生命周期事件覆盖会话开始/关闭/fork/树导航、Agent 与 turn、模型、工具、`SystemPromptAssembled`、`AgentSettled`、`ExtensionInputResult`、`ModelComplete`、`SubagentSpawned`/`SubagentProgress`/`SubagentEnded`、`BoardPosted`、`TimerFired`、`TaskSpawned`/`TaskProgress`/`TaskEnded` 与 `Custom`。
- `CompositeExtensionHost::partition_and_validate` 在调用 `load_generation_with_leases` 之前对全部三种适配器统一执行 `AbiManifest::check_api_version(ABI_API_VERSION)`（声明时使用 `api_version_range`）。
- 三种适配器共享同一能力模型、scope 语义与 `loom_ext::abi::wire` 决策契约；不支持的贡献/点位在加载/握手时拒绝，不静默降级。

### 3.5 世代（generation）

`CompositeExtensionHost` 持有唯一的单调递增 generation 时钟。一次加载/重载产生一个**完整且不可变**的 generation：

1. **Prepare（`prepare_reload` / `prepare_reload_inner`）。** 持有 `reload_lock` 的 `OwnedMutexGuard`，按 `manifest.runtime` 或 `default_runtime` **单次**发现与划分规格（消除重复 `preview + load`），校验 `manifest.validate()`、`manifest.check_api_version(ABI_API_VERSION)` 与 `RuntimeSupportMatrix`，计算候选能力授予（运行时与宿主均支持且已同意时包含 `optional_requires`），暂存 `candidate_host_caps` 与 `ScopedUiService`，经 `load_generation_with_leases` 单次加载候选 generation，集中执行贡献能力校验（`validate_contribution_capabilities` + `validate_custom_point_registry`）、包裹 `FilteredPointHook`、经 `set_generation_leases` / `with_call_leases` 签发代次级 lease，并应用 `ReloadPolicy`。返回的 `PreparedReload` 携带候选 `&ExtensionContributionSet`，供运行时在修改活跃代次之前只读执行候选 `resource_discovery` hook、合并资源、选择 provider、调用提交前 `on_reloaded` 并校验 agent 重建。
2. **失败回滚（`abort_reload`）。** 提交前任一步失败（manifest、资源合并、provider 选择、`on_reloaded` 或 agent 重建）时，`abort_reload(prepared).await` 彻底终止候选 RPC 子进程与 Lua VM、撤销暂存 grants/leases/jobs/timers 并丢弃暂存 UI。`StagingRollbackGuard`（覆盖 `prepare_reload_inner` 期间的 await）与 `PreparedReload::drop` 均提供同步 `Drop` 兜底：撤销路由授权与 lease、取消候选定时器、丢弃暂存 UI，并在保持 reload 锁的同时异步关闭候选适配器。**旧 generation、旧资源、旧 `host_capabilities` 与旧 UI 保持完好**，杜绝 split-brain，错误经 `Result` 向上返回。
3. **Commit（`commit_reload`）。** 先 quiesce 旧 generation（`session_shutdown(Reload)`、排空总线、取消旧 job 与旧定时器、清理旧 UI、关闭旧适配器）并撤销旧 lease，然后执行**零 `.await` 点的同步原子内存提交**：UI store 提交（`commit_generation_store`）、host capabilities 切换、`admission.set_extension_predicates(...)`、`router.sync_generation(...)` 与 `active` 快照切换。仅在内存提交完成后才执行异步 broker UI 通知（`apply_broker_plan`）、`session_start` 与已取消 job 通知。在 `loom-runtime` 中，提交前的 `on_reloaded` 不得修改实时宿主状态；提交后宿主状态更新统一在 `on_committed` 中执行。

generation 时钟是唯一的失效判定依据：任何持有旧 generation 的回调、服务调用或 continuation 都以 `stale extension generation` 失败；迟到的总线事件、迟到的 job 结果与旧 UI 描述符不会作用到新 generation。取消与超时按 generation 与调用身份绑定（见 §4）。reload 触发源包括会话方法、`extension/reload`、REPL 边界，以及携带源指纹的 `ExtensionLoadPolicy`。

---

## 4. 统一执行语义

扩展回调本身也是执行上下文的一部分。可变的环境态 scope 在这里会立即失效：

```text
模型并行调用两个工具
  -> 工具 A 触发 RPC 扩展回调，工具 B 同时触发同一扩展的另一回调
  -> 若适配器只知道“最近写入的 active_scope”，两个回调会串用会话/操作身份
  -> 工具 A 申请审批并恢复后，旧回调仍可能拿着过期 scope 写会话
```

执行契约与[执行上下文架构](execution-context.md)一致：

- 每个 tool、hook、middleware、command 与 lifecycle 回调获得**显式的 per-call ABI 视图**与唯一 call identity；身份包含 `session_id`、`branch_id`、`agent_id`、`invocation_id`，操作级还包含 `operation_id` 与 `parent_operation_id`。
- 扩展调用宿主服务时携带不透明 **`CallLease`**，生产环境由 `CompositeHostBuilder::build()` 无条件启用（`router.set_require_call_leases(true)`）。宿主签发不可预测的 token，绑定 `(extension_id, generation, session_id, invocation_id, operation_id, scope)`，在过期、取消或撤销前只接受该扩展使用。`ScopedServiceRouter` 校验 lease 并以其中的权威 scope 覆盖 `call.scope`。
- `StaticRustAdapter` 通过 task-local lease 作用域包装器（`static_lease_wrappers.rs` / `SCOPED_NATIVE_LEASES`）隔离并发原生调用，确保并发 scope 与自定义点位分发不会篡改或覆盖代次的长生命周期 `active_lease`。
- 插件自报的 session ID、扩展 identity、权限声明或 scope 一律忽略；未知、不匹配或过期 lease 以 `ServiceError::LeaseInvalid`（`ErrorKind::Permission`，`details.code = "context_lease_expired"`）fail closed。
- 子 Agent 的所有扩展调用使用真实子 `session_id`，root 关系只通过 lineage 字段表达，不覆盖正在执行的会话身份。
- `cancel` 与剩余 `deadline` 跨 Lua/RPC 传播，不因适配器边界创建新 root；扩展回调不能绕过调用者的取消预算。

```rust
pub struct ServiceCall {
    pub extension_id: String,
    pub generation: u64,
    pub scope: AbiExecutionScope,
    pub cancel: CancellationToken,
    pub service: String,
    pub method: String,
    pub params: Value,
    pub lease: Option<CallLease>, // 生产环境通过 router.set_require_call_leases(true) 强制要求
}
```

`ScopedServiceRouter` 是唯一门控点，按固定顺序执行：匹配活跃或暂存 generation（`StaleGeneration`）→ 取消检查（`Cancelled`）→ `CallLease` 校验与权威 scope 覆盖（`LeaseInvalid`）→ 服务存在（`ServiceUnavailable`）→ 权威能力要求（`canonical_required_capability`）或 handler 的 `required_capability`，依次校验扩展授权（`CapabilityDenied`）与 `ScopePolicy`（`ScopeDenied`）→ 权威 provenance 盖章（`source = extension:<id>`，`trust = untrusted`）→ `ui://` 所有权检查（`OwnershipViolation`）。对 `session_log.append_content` 与 `input_admission.request_input` 等写入类调用，宿主覆盖插件传入的来源信息，而不是信任它。

---

## 5. 拦截与环绕：hooks 与 middleware

拦截能力由 [hooks 体系](hooks.md) 与 [middleware 体系](middleware.md) 定义，本节只说明它们对扩展系统提出的契约。

### 5.1 Hooks

- 五种 dispatch 语义由点位声明，不由注册时选择：`Notify` fail-open（记录并吞掉）；`Transform`/`Gate`/`Claim` 默认 fail-closed，按点契约显式声明的活性/回退边界例外（`turn.end`、`run.before_settle`、`compact.summary`）除外，这些例外可纳入连续失败熔断（quarantine）。`Around`（middleware）始终 fail-closed。
- 点位目录（`HookPoint`）闭合，按输入/运行边界、turn 与模型、工具、压缩、会话/子代理/任务/自定义、流式分组（`model.attempt_start` / `model.attempt_end`、`task.spawned` / `task.progress` / `task.ended`、`turn.end`、`run.before_settle`/`run.settled`、`input.claim`、`compact.before|summary|after|failed`、`tool.progress`、`subagent.*` 与 `custom.emit`）。
- 单个 handler 使用 `HookContribution { hook, registration, points }` 注册，其中 `HookRegistration` 包含 `{ name, stage, once, timeout, scope, point }`——**没有 `matcher` 字段**。`FilteredPointHook` 在加载时包裹每个贡献的 hook，未声明的点位成为空操作，确保扩展无法在已声明点位与已校验数据面能力之外执行代码。
- **声明式 settle 边界：**`Hook::before_settle(continuation_active)` 返回 `Result<Option<TurnEndAction>, LoomError>`。任何 `TurnControl::ForceContinue` 均必须携带非空（trim 后）`reason`（`TurnEndAction::validate_before_settle`）。settle 与 turn-end hook 可发出原子批次 `PendingBoundaryEntry`（`Custom` 或 `CustomMessage`，持久化前经 `validate_boundary_entries` 校验，单批上限 `MAX_BOUNDARY_ENTRIES_PER_BATCH = 32` 条、单条上限 `MAX_BOUNDARY_ENTRY_BYTES = 64 KiB`）。跨唤醒连续续跑受 `max_settled_wake_continuations` 限制（`DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS = 4`；设为 `0` 禁用唤醒续跑）。
- **宿主注册自定义点位：**次级宿主保持 `HookPoint` 闭合，同时经 `CustomPointDescriptor`（`point`、`kind`：`GateFailClosed | TransformFailClosed | Notify`、可选 JSON Schema `input_schema`/`output_schema`、可选 `required_capability`、可选 `default_timeout_ms`）注册强类型扩展点。与 `HookPoint::ALL` 或 `RESERVED_BUILTIN_EVENT_NAMES` 冲突的名称在注册时拒绝。`CompositeExtensionHost::dispatch_custom_point` 校验 schema、执行 `once`/超时/取消与 per-call `CallLease` 隔离，Gate/Transform fail closed，`Notify` 记录并吞掉错误。
- 每次分发有 per-handler 与共享两重 deadline；取消端到端贯通，RPC 在放弃调用时始终发送 `$/cancel`。
- 熔断（quarantine）适用于 `Notify` 与显式声明为 `FailOpen` 的边界点（`turn.end`、`run.before_settle`、`compact.summary`）；`Gate` 与其他 fail-closed 点位永不熔断，fail-closed 点位上的畸形返回是 hook 错误。

### 5.2 Middleware

- 环绕点位目录（`MiddlewareKind::ALL`）为 `model_call`、`tool_call`、`compaction`、`system_prompt`。三种运行时适配器（Native、Lua 与 RPC）均声明支持全部 4 个 middleware 点位（`SUPPORTED_RPC_MIDDLEWARE_POINTS`）。
- wire 上的 `tool_call` middleware（`ToolCallDecision`）严格仅限调用前（`Proceed | ShortCircuit | Error`），不能改写已批准的工具参数或变异返回的工具结果；执行后的工具结果改写归属于 `tool.after`（进程内 Rust 宿主 middleware 如 `OutputBudgetMiddleware` 仍可包装 `ToolResult`）。流式模式显式（`passthrough`/`requires_complete_response`；`wrap_stream` 仅 Rust 宿主）。
- 宿主拥有 slot 顺序（`model_call`：`Media -> Retry -> Compaction -> Budget -> Extension`；`tool_call`：`OutputBudget -> Retry? -> Extension`；`compaction`：`Retry -> Extension`），扩展只进入扩展 slot/band，按 `(slot, stage, registration_seq)` 全序且注册顺序稳定。
- `MiddlewareContext` 是指向活跃执行上下文（`ExecutionRef` / `ExecutionControl` / `ModelAttemptContext`）的轻量只读视图，附带点位元数据与 `Next` 调用预算——绝不复制 `cancel`、`deadline` 或 `attempt`。adopted-attempt 提交语义与 abandoned-attempt 记账明确；不允许改写执行身份；失败全部 fail-closed；产出 `MiddlewareReport`。

### 5.3 三种运行时共享一套 wire schema

`loom_ext::abi::wire` 定义了由 Native、Lua 与 RPC 逐字共享的 serde 决策与载荷契约：`WireError`、`WireToolResult`、`ModelRequestPatch`、`ModelCallDecision`、`ToolCallDecision`、`WireToolSpec`、`WireToolCallPayload`、`WireModelSelectionAction`、`WireToolLoadoutPatch`、`WireSessionMutationDecision`、`ToolGate`、`ToolResultAction`、`TurnControl`、`TurnEndAction`、`Verdict`、`InputClaimOutcome`、`PendingBoundaryEntry` 与 `parse_tool_suspend_payload`。不支持的 hook、middleware 点位或能力在加载/握手时经 `RuntimeSupportMatrix` 拒绝。wire 通道采用严格单文档 JSON，不合规输出是错误，不自动提升为上下文。

### 5.4 能力分级

在 `hook:register` 之上叠加数据面能力，加载时由 `validate_contribution_capabilities` 通过 `required_data_plane_capability(point)` 强制校验：

| 能力 | 覆盖 |
| :--- | :--- |
| `context:read` | `context.transform`、`context.inject`、`model.convert`、`model.response`、`compact.before`、`compact.summary`、`input.transform`、`input.claim` |
| `prompt:modify` | `prompt.assemble` 与声明式 `prompt_sections` 贡献 |
| `model:request` | `model.request`——**显式 opt-in**，不含于 `STANDARD_CAPABILITIES`（默认不授予，包括内嵌扩展） |
| `tool:intercept` | `tool.before`、`tool.after`、`tool.loadout`（不要求 `context:read`） |

项目层扩展还携带对脚本内容与注册参数计算的定义哈希；哈希变化重新触发信任审查，未审查的定义被跳过，交互与 headless 同等适用，并叠加在 `trust_project` 之上。

---

## 6. 能力与信任

### 6.1 Capability 是授权、同意与归因，不是沙箱

能力 token（`tool:register`、`tool:execute`、`tools:read`、`tools:control`、`session:write`、`session:read`、`state:write`、`session:control`、`session:handoff`、`turn:request`、`turn:read`、`model:call`、`model:read`、`model:control`、`event:subscribe`、`event:publish`、`bus:drain`、`cache:read`、`cache:write`、`command:register`、`provider:register`、`hook:register`、`middleware:register`、`compaction:register`、`resource:register`、`skill:register`、`template:register`、`theme:register`、`subagent:register`、`subagent:control`、`board:read`、`board:write`、`timer:schedule`、`artifacts:read`、`artifacts:write`、`tasks:read`、`tasks:write`、`input:admit`、`ui:request`、`ui:resource`、`ui:descriptor`、`jobs:submit`/`jobs:cancel`/`jobs:read`、数据面 `context:read`、`prompt:modify`、`tool:intercept`，以及**显式 opt-in** 且不含于 `STANDARD_CAPABILITIES` 的 `model:request` 与 `mcp:register`）表达三件事：

- **授权：**服务调用前检查 `required_capability`，缺失以 `ErrorKind::Permission` 拒绝；
- **同意：**安装或升级时向用户展示新增能力，精确到 token 差集；
- **归因：**写入类操作由宿主盖章扩展来源，不信任插件自报。

它**不**提供进程隔离，也**不**限制已受信代码的行为。执行介质的真实边界如下：

| 介质 | 隔离性质 | 说明 |
| :--- | :--- | :--- |
| Native Rust | 进程内、受信、编译期 | 一等内置扩展；能力检查与贡献校验仍然生效，但不是安全边界 |
| Lua | 进程内、受信、每扩展独立 OS 线程 + 隔离 VM + 指令计数 deadline | 防卡死与状态串用；不是沙箱 |
| RPC | 同用户子进程、进程组收尾、有界 stderr 与队列、JSON-RPC | 语言与故障隔离；**不是安全沙箱** |

`loom-harness` 不提供 OS、容器或 WASM 沙箱契约或后端（已移除 `SandboxPolicy`/`SandboxBackend`）。能力仅表达授权、同意与归因；OS、容器、VM 或 WASM 隔离严格属于 harness 之外的外部宿主/环境职责。

### 6.2 授予与 scope

- 必需能力：宿主必须支持且用户已同意；否则加载失败关闭。
- 可选能力：仅当宿主支持且已同意时授予；未授予的可选能力调用 fail closed。
- `ScopePolicy` 按执行 scope 收窄：root 按宿主策略；subagent/custom 默认拒绝，默认拒绝 `session:control`、`turn:request`、`ui:request`/`ui:descriptor`/`ui:resource`，`bus` 发布默认不转发。子 Agent 的扩展服务、审批、UI 与 user input 默认拒绝；宿主可显式授予 child-scoped broker，授权不可传递。
- 定义变更（扩展、包、hook 注册、MCP 配置）是权限变更：更新按新增 token 差集重新同意；安装与更新永远不改权限规则；provenance 仅证明来源与完整性，不授予能力。

### 6.3 审批联动

- `PermissionRequest` 携带扩展 identity、`extension_generation` 与 `ToolOrigin`；审批绑定所有参数改写与重新校验之后的规范参数摘要。
- 持久工具挂起支持全部三种 `SuspensionRequest` 类型（`confirmation_required`、`credential_required`、`user_input`），使用宿主派生的 `interaction_id`（`suspend:<extension_id>:<operation_id>:<attempt>:<call_id>`）、可选有界 `checkpoint`（`MAX_SUSPEND_CHECKPOINT_BYTES = 64 KiB`）以及重入时的 `ToolResumeContext`。Lua 与 RPC 工具通过返回结构化 `{ suspend = { ... } }` 载荷触发挂起，并由 `loom_ext::abi::wire::parse_tool_suspend_payload` 校验。恢复时，三种类型都会重新校验 generation、策略、参数摘要与一次性授权。
- 非工具特权动作（经 `invoke_extension_rpc` 分发的扩展 RPC 方法、特权命令、MCP 配置变更）通过能力与作用域校验或权限服务，而不是绕过策略。
- 执行身份与来源由宿主盖章；模型参数、扩展载荷与客户端元数据不能提升身份或权限。

### 6.4 禁用开关

`SessionOptions::without_extensions()`、`ExtensionHostOption::Disabled` 与配置中的 `[extensions] enabled = false` 必须优先于注入的 host 与预加载的 controller：禁用时不构造 host/adapter、不发现、不扫描 abandoned job、不注册扩展工具/hook/middleware/command，turn 仍可正常运行。零扩展宿主不支付未使用子系统成本。

---

## 7. 生命周期、重载与故障隔离

### 7.1 外部化原子 `PreparedReload`

```mermaid
sequenceDiagram
    participant S as RuntimeSession
    participant H as CompositeExtensionHost
    participant O as 旧 generation 适配器
    participant N as 候选适配器
    participant R as ScopedServiceRouter
    S->>H: prepare_reload(specs, candidate_host_caps)
    H->>N: 单次加载候选 generation + 暂存 grants 与 ScopedUiService
    H-->>S: PreparedReload（持有 reload_lock 与候选贡献）
    S->>S: 合并候选资源、校验 provider 与 agent 重建
    alt 任一校验失败
        S->>H: abort_reload(prepared)
        H->>N: 终止候选 VM / RPC 进程组、丢弃暂存 UI
        H-->>S: Err(LoomError) — 旧 generation 与旧资源完好保留
    else 校验通过
        S->>H: commit_reload(prepared)
        H->>O: session_shutdown(Reload)、排空 bus、取消旧 job、shutdown
        H->>R: 原子切换 generation、grants 与暂存 UI
        H->>N: 分发 session_start
        H-->>S: 新 generation 活跃
    end
```

失败语义：

- `prepare_reload` 阶段的候选错误按 `ReloadPolicy` 决定整体失败或部分加载，错误进入 `extension_infos` 与诊断并经 `Result` 向上返回（不再吞为 `reloaded = false`）；
- 提交前任一步失败（包括候选资源合并、provider 选择或 agent 重建）均调用 `abort_reload(prepared).await` 终止候选进程/VM 并丢弃暂存 UI/grants，**旧 generation、旧资源、`host_capabilities` 与 `package_subagents` 完好保留**；
- 旧 generation 的 `session_shutdown` 在 `commit_reload` 持锁期间执行，新 generation 的 `session_start` 在提交后执行，嵌套回调共享外层 deadline；
- 独立资源重载（`RuntimeSession::reload_resources()` 与 `resource/reload` RPC）无需重启扩展宿主，且在无扩展宿主时同样可用；
- 会话切换/新会话通过 `SessionMutation` 否决式校验后执行 `clear_session` 与 `SessionStart::Switch`；fork 与树导航遵守 mutation hooks 的否决。

### 7.2 Reload、撤销与目录代次

- Reload、卸载、MCP 移除，或任意**活跃**工具的移除、schema 变更、替换、重排或安全撤销（含 `Hook::tool_loadout` 撤销与改变活跃工具的 `tools/list_changed`），都会提升 `catalog_generation` 并**打开新的 `ContextEpoch`**。被移除的扩展工具从目录消失，旧代次调用以 `stale generation` / `tool_unavailable` 结构化失败，不留下 `Hidden` 墓碑。
- 相比之下，延迟工具或 MCP 分组的**首次激活**严格采用**尾部追加（tail-append）**并保持粘性，**不打开新的 `ContextEpoch`**（作为预期的工具前缀扩展记录）。非活跃分组的后台刷新也不改变 epoch。
- 在途 turn 持有捕获时的 generation 与目录视图；新 turn 使用新 generation。扩展 provider 可在 reload 后被重新选择，失败时回滚 agent 构建。
- reload 重置 ephemeral 状态（UI 描述符、总线状态、单次 scope 状态），保留 session 级扩展状态条目与 durable 记录；旧 generation 的 job 被取消，除非宿主显式采用恢复策略。

### 7.3 故障隔离

- **工具 panic** 成为结构化错误结果，循环继续；**hook/middleware/provider panic** 产生 `AgentEvent::Error`（kind `internal`）并以 `reason = error` 结束本次运行。
- **Lua** 由每扩展独立 OS 线程与 VM、指令计数 hook 执行 deadline/shutdown/cancel；宿主服务桥在带剩余 deadline 的 worker 上同步转发到 actor mailbox。无限循环与取消测试覆盖。
- **RPC** 以独立进程组启动，shutdown 升级 TERM/KILL 到进程组，Drop 兜底清理；stderr 有界；写队列有界；放弃的调用 id 有上限，`$/cancel` 走优先通道；子进程不继承无关 FD。
- **故障边界：**增量加载/握手失败只影响该扩展；畸形配置 schema、非法路径等静态错误在加载前拒绝；`Notify` 类钩子错误被记录并计数，不终止运行。

---

## 8. 宿主服务与数据生命周期

### 8.1 标准服务

| 服务 | 归属 | 能力 | 语义 |
| :--- | :--- | :--- | :--- |
| `session_log` | `loom-runtime` | `session:read`、`session:write`、`state:write` | 以 `extension:<id>:<namespace>` 追加 `Custom` 条目、追加带 provenance 的内容、读写扩展状态快照、书签、读取消息与会话元数据；写入由宿主盖章 |
| `session_control` | `loom-runtime` | `session:control`、`session:handoff`（`handoff` 方法） | 受控操作（compact/fork/switch/navigate_tree/rename/reload/shutdown/handoff）入队，重新校验扩展 generation 后应用；`is_idle`/`wait_for_idle` 带重入保护 |
| `input_admission` | `loom-ext-host` | `turn:request`、`turn:read`（`receipt`） | 先持久化 `ExtensionInput`（untrusted provenance）再投递；准入闸门及扩展贡献的 `InputAdmissionPredicate`；幂等 receipt 只缓存终态 |
| `nested_tool` | `loom-runtime` | `tool:execute` | 嵌套工具深度与应用注册表由宿主权威维护；拒绝伪造祖先 call id；有界记录与取消 |
| `ui` | `loom-ext-host` | `ui:request`、`ui:resource` | 描述符（含 `UiRenderSlots`）与 `ui://` 资源按提案快照校验；每会话状态；generation 过期清理；broker 转发 |
| `bus` | `loom-ext-host` | `event:publish`、`bus:drain` | 有序、尽力而为、非持久；惰性单任务，FIFO 容量有界；`drain(generation, timeout)` 作为 reload barrier |
| `cache` | `loom-ext-host` | `cache:read`、`cache:write` | 内存或 `<state_dir>/cache/extensions` 文件缓存，键含扩展 id，写入有界 |
| `jobs` | `loom-ext-host` | `jobs:submit`/`jobs:cancel`/`jobs:read`（可由宿主重映射） | 无工具模型补全、超时、取消、用量记账；durable 记录（started/completed/failed/cancelled）经规范会话日志提交，以稳定 `branch_id` 保证幂等，且绝不吞掉记录写入失败；reload/fork 时取消 |
| `subagent` | `loom-runtime` | `subagent:control` | 经 `ScopedServiceRouter` 门控的有界子代理生命周期控制（`spawn`、`stop`、`list` 等） |
| `timer` | `loom-ext-host` | `timer:schedule` | 按 generation 隔离的惰性宿主定时器；旧代次定时器在 quiesce 时自动取消 |
| `board` | `loom-runtime`（`collab` feature） | `board:read`、`board:write` | 共享协作看板；关闭 `collab` feature 时不装配 |
| `artifacts` | `loom-runtime`（`collab` feature） | `artifacts:read`、`artifacts:write` | 命名里程碑产物；关闭 `collab` feature 时不装配 |
| `tasks` | `loom-runtime` | `tasks:read`、`tasks:write` | 经 router + lease 访问的长期后台任务查询（`list` 等）与控制（`stop`、`cancel`、`send_input`）；与扩展 `JobService` 保持独立 |
| `tool_catalog` | `loom-runtime` | `tools:read` | 检查会话的活跃工具目录、元数据与生效 loadout |
| `tool_control` | `loom-runtime` | `tools:control` | 收窄或调优会话工具声明（`get_state`、隐藏声明、描述覆盖） |
| `model_control` | `loom-runtime` | `model:read`、`model:control` | 查询当前模型、thinking 等级、上下文用量与模型目录（`get_model`、`get_thinking_level`、`get_context_usage`、`list_models`），以及切换模型/thinking 等级（`set_model`、`set_thinking_level`） |

`ExtensionHostSpec` 决定适配器、默认运行时、自定义源、自定义服务、job 日志命名空间、reload 策略与附加能力；`RuntimeExtensionController` 把上述服务装配进 `ScopedServiceRouter`。自定义宿主可以只注入部分服务，缺失的服务调用确定性 fail closed。

### 8.2 状态生命周期

| 寿命 | 内容 | 规则 |
| :--- | :--- | :--- |
| **Ephemeral** | UI 描述符、总线临时状态、单次 scope 状态 | reload/switch 重置；不持久化 |
| **Session** | 扩展状态条目（`ExtensionState` 快照）、扩展内容条目、输入/任务记录 | 经 `session_log` 写入，随 session JSONL 持久化；投影为 synthetic 用户/状态消息时保留来源；compaction 不删除 |
| **Durable** | job 记录、文件缓存 | 跨进程重启存在；job 记录使用稳定的 `branch_id` 保证幂等且绝不吞掉写入失败（[会话持久化](session-persistence.md)）；恢复按幂等与 branch 规则处理；不自动恢复被舍弃的活跃任务 |

扩展状态以命名空间隔离；`StateSnapshot` 更新经 `SessionEvent::ExtensionState` 与快照重放同步给前端。

### 8.3 与上下文工程、后台任务、工具/技能/MCP、子代理的交点

- **上下文工程**（[context-engineering](context-engineering.md)）：扩展 `request_context` 进入 `S3` 的 `ephemeral_tail`，受 `S3BudgetGate` 约束；`ContextItem` 携带 `priority`、`dedupe_key`、`estimated_tokens`（Lua 侧需补齐这些字段）；扩展贡献内容一律以 `untrusted` provenance 经 `ProvenanceFormatter` 转义包裹；大内容通过 `ContextHandle` 与 `context_read`/`context_search` 传递；子侧由 `ScopedHandleReader`（由 `main` 上的 `ScopedBlobStore` 演进而来）限制可读 handle；延迟/MCP 工具的首次激活尾部追加而不打开新的 `ContextEpoch`，而扩展 reload 或活跃工具移除/变更/撤销会打开新的 `ContextEpoch`。
- **后台任务**（[background-tasks](background-tasks.md)）：`tasks` ABI 宿主服务位于 `loom-runtime`（`tasks:read` / `tasks:write`），不属于 `loom-ext-host` 或 `loom-subagent`；扩展的 `JobService` 仅服务扩展回调且不对模型暴露；需要长任务的扩展通过能力授予与 lease 访问 `tasks` 服务；任务生命周期 hook（`task.spawned` / `task.progress` / `task.ended`）仅 `Notify`，禁用时零开销。
- **工具、技能与 MCP**（[tools-skills-mcp](tools-skills-mcp.md)）：工具目录是真相，per-turn `ToolLoadout` 只收窄或激活；扩展/包工具只是目录的一类来源；`ToolOrigin` 宿主盖章；同名替换/禁用受 `ToolOverlayPolicy` 约束；技能是指示而非权限，从不授予能力；第三方描述与说明按不可信截断；MCP `readOnlyHint` 等注解只有配置信任标注时才可采信；MCP prompts/sampling/elicitation 只能由显式集成审批/挂起的扩展进入。将 `loom-mcp` 升级至 **MCP 2026-07-28 无状态协议**（`server/discover`、MRTR、`subscriptions/listen`、`ttlMs`/`cacheScope`）属于 **Deferred / Future Track**（[系统优化计划 §6](system-optimization-plan.md#6-延后--未来轨道)）。
- **子代理**（[subagent](subagent.md)）：定义来源按 `builtin < extension/package < user < project` 合并，项目/包定义受信任与同意约束；子扩展调用使用真实子会话 id，子 scope 默认拒绝；委派通过 `ChildContextManifest`、`ChildExecutionSpec` 与 `ChildReturnEnvelope` 显式交接；父级取消链接前台子操作，后台子工作绑定 session/host 生命周期；禁用开关仍优先。

---

## 9. 分发与供应链

### 9.1 包源与校验

`loom-packages` 与语言无关，支持：

- `local:` 路径；本地链接需要 developer mode 与 scope trust，且原路径编辑不能自批新增能力；
- `git+url[#ref]`；`http(s)` 归档必须带 SHA-256；静态 JSON registry 索引（`name[@version]` 或 `registry:`）；
- 源类型（`Registry`/`Git`/`HttpArchive`/`LocalPath`）固定进 lockfile，`update()` 不得切换来源类型。

安全与完整性规则：

- 归档限制条目数、解压大小与流式上限，拒绝符号链接/硬链接、`..` 与绝对路径；
- `validate_package` 拒绝包内任意符号链接，校验 manifest、API 版本、宿主兼容、代码包的入口普通文件与可选摘要、配置 schema 文件、声明的资源文件（禁用技能时跳过）与能力授予；
- 纯资源包（声明 `skills`、`prompts`、`themes` 或 `subagents`，无 `entry` 且无 `runtime`）自动跳过 Lua/RPC 扩展发现与 `LuaPackageValidator`，即使禁用扩展宿主也能正常发现与 reload；
- `package_tree_manifest(root)` 在单遍遍历中同时计算固定树摘要（`loom-package-tree-digest-v1`）与逐文件小写 SHA-256 映射（`BTreeMap<rel_path, sha256>`，不改变 `LOCKFILE_VERSION = 1`）；已验证 lockfile 包（`linked: false`）将这些逐文件哈希绑定至技能 `FileIntegrity`，在读取与 bundle 列表阶段以 O(文件大小) 复核完整性；
- 发现阶段只加载 lockfile 中摘要与 manifest 身份都验证通过的条目；被篡改或未锁定的目录跳过并产生诊断；格式错误的 lockfile 对相应作用域失败关闭；
- provenance 是摘要绑定的结构元数据，不授予能力；签名/证明验证通过可注入的 `ProvenanceVerifier` 完成。

### 9.2 同意、依赖与回滚

- 首次安装经宿主校验后按声明能力授予；覆盖安装或升级若新增能力，返回 `ConsentRequired{added}`，只有精确批准新增 token 才继续。同意基线从已安装 manifest 重新校验，不信任 lockfile 里的能力列表。
- 依赖图跨 user/project 作用域校验：用户包不得依赖项目包，环失败关闭；移除、unlink、rollback 都先验证依赖图。
- 本地链接更新同样走能力差集同意；原路径原地修改不能自我扩权。
- 回滚保留上一代 generation 并重新校验摘要、manifest 身份、能力与依赖。
- 内嵌包（如 `loom-goal`）物化到受信的 `<config_dir>/bundled/<name>/<version>`，逐级拒绝符号链接，私有权限，原子 staging 与字节校验修复，从不使用共享临时目录或符号链接。
- `inspect` 与 `loom ext` CLI 只做静态检查，不执行扩展代码；CLI 覆盖 list/search/install/remove/update/create/test/inspect/link/unlink/rollback。

### 9.3 当前补全项与 Deferred / Future Track

活跃路线图补全项：

1. **窄失败边界。** 只有 manifest 结构错误让整个包失败；某类组件配置错误只禁用该类；单个 skill/server/handler 出错只跳过该项并报告诊断；组件失败不影响其他独立组件。
2. **静态清单与审核。** 不执行代码输出组件、hook 点位、外部调用、宿主兼容性、网络/凭据期望；可选的托管 marketplace 与管理策略（按 key 合并启用层级、managed 强制启停、来源允许/禁止）留在宿主侧；harness 内保留静态索引。

显式 **Deferred / Future Track**（[系统优化计划 §6](system-optimization-plan.md#6-延后--未来轨道)）：

1. **高级包生态特性**——可移植导入层（将 Agent Plugins 1.1、Agent Skills、MCP 配置导入器映射到 manifest/resources/contributions）、`depends_on.version_req` 的完整 semver 求解器与 lockfile 锁定，以及不可变的 `<id>/<version|digest>` 缓存 + 跨更新保留的 `data/<id>` 目录。
2. **MCP 2026-07-28 无状态协议升级**——`server/discover`、MRTR、`subscriptions/listen`、`ttlMs`/`cacheScope`，同时保留旧握手回退；MCP registry 的命名空间所有权仅表示身份，不等于代码可信。

---

## 10. 端到端示例

### 10.1 安装并经审批调用一个 RPC 工具

```text
用户执行 /ext install acme-search@registry --approve-added-capabilities ...
  -> loom-packages 校验 manifest、摘要、config schema 与宿主能力
  -> lockfile 记录 source_origin、能力、摘要、依赖与 provenance
  -> 会话 reload：包发现源产出 ExtensionLoadSpec（Package origin）
  -> CompositeExtensionHost prepare_reload：RPC 握手、声明贡献、能力求交与暂存 UI 隔离
  -> 运行时校验候选资源合并、provider 选择与 agent 重建
  -> CompositeExtensionHost commit_reload：quiesce 旧 generation、原子提交贡献 + router grants + 快照，随后 session_start
  -> 模型调用 acme.search 工具
  -> preflight：参数校验；PermissionRequest 携带 origin/generation
  -> 规则判定 ask -> 持久化 SuspensionRecord（参数摘要、generation）
  -> 审批通过 -> 同一逻辑 operation_id 以新 attempt 恢复
  -> 工具携带 lease 调用 session_log 与 model:call 服务
  -> 结果返回；effects 确定提交；事件携带 ExecutionRef/ExecutionFrame
```

### 10.2 Reload 期间的在途调用

```text
扩展 acme.search 重载
  -> 旧 generation 回调若迟到：stale extension generation
  -> 新贡献换入目录 generation；被移除工具从目录消失；ContextEpoch 打开
  -> 在途 turn 持有捕获时的 generation 与目录视图
  -> 旧 generation job 取消；UI 描述符清除；ephemeral state 重置
  -> session 状态条目与 durable job 记录按各自寿命保留
```

---

## 11. 进程、报文与适配器边界

### 11.1 Native、Lua 与 RPC

- **Native Rust**：编译期 `NativeExtension` 通过 `StaticRustAdapter`（`support_matrix() = RuntimeSupportMatrix::full()`）注册，接收类型化 context；并发调用通过 task-local 包装器（`static_lease_wrappers.rs`）隔离 per-call lease。加载时校验 manifest、`api_version_range`、必需与 `optional_requires` 能力授予、同意、贡献、数据面 hook 能力与工具只读一致性。内置能力经宿主 `BuiltinPolicy` 参与替换/禁用；将 `loom-coding-agent` 剩余内置贡献体经 `StaticRustAdapter` 迁入 `NativeExtension` 属于 **Deferred / Future Track**（[系统优化计划 §6](system-optimization-plan.md#6-延后--未来轨道)）。注：Plan Mode 已作为纯 `NativeExtension` 位于 `loom-coding-agent/src/builtins/plan_ext/`。
- **Lua**：每扩展独立 OS 线程 + current-thread Tokio runtime + `LocalSet` + 独立 `mlua::Lua` VM，无共享可变全局；指令计数 hook 执行 deadline/shutdown/cancel；宿主服务桥把调用投递到 actor mailbox 并在剩余 deadline 内等待；入口路径拒绝符号链接与逃逸；`runtime` 必须缺省或为 `lua`，`api_version` 经 `AbiManifest::check_api_version` 校验。`LuaRuntimeAdapter::support_matrix()` 启用全部 4 个 middleware 点位（`model_call`、`tool_call`、`compaction`、`system_prompt`）、完整 hooks（`InputTransform`、`InputClaim`、`ContextTransform`、`ModelConvert`、`ModelRequest`、`ModelResponse`、`ToolBefore`、`ToolAfter`、`TurnEnd`、`RunBeforeSettle`、`CompactBefore`、`CompactSummary`、`PromptAssemble`、`ContextInject`、`ToolLoadout`、`ModelSelect`、`ModelThinking`、`ModelHeaders` 及所有 `Notify` 点位）、`tool_groups`、`prompt_sections`、`mcp_servers`、`custom_points`、`providers`、`resources`、`subagents`、`session_mutations`、`rpc_methods`、`command/complete` 与结构化 `{ suspend = ... }` 返回，同时设置 `supports_compaction_handler: false` 并在加载时拒绝 `compaction:register`。纯资源包（无 `entry` 且无 `runtime`）被 Lua 发现与 `LuaPackageValidator` 跳过；尊重 `optional_requires` 授权；`loom.register_skill` 支持对齐的技能元数据（`license`、`compatibility`、`metadata`、`allowed_tools`、`disable_model_invocation`、`disable_slash_command`、`virtual_resources`）。
- **RPC**：`manifest.runtime_config` 解析启动规格（命令、参数、环境、cwd、消息/超时/启动/关闭/stderr 上限）；宿主到扩展走 `initialize`（协议版本、扩展 id、generation、能力、config、workspace、scope、preview）与 `tool/call`、`command/call`、`hook/call`、`middleware/*`、`rpc/call`、`lifecycle/notify`、`bus/deliver`、`shutdown`；扩展回宿主走 `service/invoke`（宿主忽略插件提供的 scope/identity，从 `CallLease` 恢复权威值）、`tool/progress`、`log`、`notify`。`AbiInitializeResult` 声明 tools、`tool_groups`、`prompt_sections`、`mcp_servers`、commands（含补全支持）、hooks（`SUPPORTED_RPC_HOOKS` 共 20 个 hook，含 `resource_discovery`、`claim_input`、`before_settle`、`compact_before`、`compact_summary`、`tool_loadout`、`on_system_prompt`、`model_select`、`thinking_select`、`provider_headers`）、全部 4 个 middleware 点位（`SUPPORTED_RPC_MIDDLEWARE_POINTS`：`model_call`、`tool_call`、`compaction`、`system_prompt`）、`compaction_handler`、`custom_points`、静态 `resources`（`RpcResourceSpec`，含对齐技能元数据与上限 64 条 / 64 KiB 的 `virtual_resources`）、`subagents`、`session_mutations`、自定义 RPC 方法与总线事件；所有非空贡献均按 `RuntimeSupportMatrix` 与有效授权执行能力检查，不支持的点位在加载/握手时拒绝。

### 11.2 版本与协议

- `ABI_API_VERSION = 1`、`PROTOCOL_VERSION = 1`、lockfile 版本 1；未发布的线协议变更原地修订，不提升版本；已发布后只做加法（可选字段）。
- `api_version`（`api_version_range`）与 `host_compat` 由 `CompositeExtensionHost::partition_and_validate` 在三种适配器上统一执行（`AbiManifest::check_api_version(ABI_API_VERSION)`）。
- 协议层扩展与资源面：`resource/reload`（不依赖 `BackendCapabilities::extensions`）、`command/complete`（`CommandCompleteParams` / `CommandCompleteResult`、`CommandInfo.has_completions`、`CommandInfo.keybinding_hint`）、`extension/list`、`extension/reload`（返回 `{reloaded, diagnostics}` 并向上暴露错误而非吞掉）、`extension/ui/show|update|close|resolve`、`ThemeDescriptor`（`Snapshot.themes`、transient `SessionEvent::ThemesChanged`）、`UiRenderSlots`、`Snapshot.pending_ui_prompt_count` / transient `SessionEvent::UiPromptStateChanged`、持久化 `SuspensionRecord` 暴露于 `Snapshot.pending_interactions`（经 `interaction/resolve` 恢复）、动态 `ext/<id>/<method>`、会话作用域的 `ui://` 资源、`SessionEvent::ExtensionState`、transient `SessionEvent::CommandsChanged` 与快照重放；方法能力门控由 `BackendCapabilities` 协商。特权扩展方法经 `invoke_extension_rpc` 执行身份、能力与作用域校验。
- 扩展 UUID 与资源清理随会话关闭、reload 或 fork 执行；描述符与资源按会话隔离，跨扩展 `ui://` 写入被拒绝。

### 11.3 次级宿主与可组合性

- `loom-embed` 的 `EmbeddingBuilder` 接受 `ExtensionHostOption::{Default, Disabled, Custom}`，可替换 config/paths/provider/catalog/stores/summarizer/API-key、MCP/OAuth、clock、event sink、hooks、扩展 host/spec/controller、包校验器、UI broker 与能力声明；工作区构建必须显式传 state dir 名，`in_memory()` 默认禁用扩展。
- `loom-secondary-host` 在无 `loom-coding-agent`、无 `loom-script` 依赖下验证：注入 native 扩展、禁用开关的零发现/零构造、预加载 host 的复用、语音领域宿主（自定义权限模式、`voice.tts` 服务、自定义 slot）、native+RPC 多运行时组合与 reload、子代理隔离与 goal 扩展。
- 每个新契约（lease、能力分级、hook/middleware 决策、审批挂起、task 服务、目录 generation）都必须在上述夹具中提供启用、替换、禁用的证明。

---

## 12. 失败语义与安全不变量

1. **缺少授权即 fail closed。** 未知/过期 lease、过期 generation、缺失能力、scope 不允许、未同意能力、无法解析的 principal 都拒绝相应操作；缺失服务与畸形返回同样失败关闭。
2. **身份由宿主盖章。** 扩展 id、generation、`ToolOrigin`、provenance、`ui://` 归属、session 作用域与权限身份只能由宿主写入；模型参数、扩展载荷与客户端元数据不能提升任何身份。
3. **世代不可变。** 加载后的贡献与 grants 属于固定 generation；reload 换入新快照；旧 generation 回调、事件与 job 结果不能影响新 generation。
4. **贡献是数据。** 扩展注册的描述、技能文本、工具结果与状态内容按不可信数据处理，进入模型上下文前显式投影并携带 provenance。
5. **能力不是沙箱。** `loom-harness` 不提供 OS、容器或 WASM 沙箱契约或后端（已移除 `SandboxPolicy`/`SandboxBackend`）。文档与 API 不得把 capability token 描述为隔离保证；能力仅覆盖授权、同意与归因，RPC 仅提供语言/故障隔离，OS 隔离严格属于外部宿主职责。
6. **不使用环境权威。** 扩展身份、scope、取消与 deadline 必须显式传递；系统不根据最近回调或最深活跃调用猜测上下文。
7. **安装期不执行代码。** 无安装脚本；归档/路径/符号链接限制强制执行；摘要验证失败、被篡改或未锁定的包不加载；升级按新增能力差集重新同意；安装永不修改权限规则。
8. **传播与载荷有界。** 消息大小、队列、stderr、缓存、job 记录、描述符与资源都有宿主上限。
9. **零扩展零成本。** 禁用开关优先于注入与预加载；禁用时不构造任何扩展运行时或服务；`loom-runtime`/`loom-embed` 的未使用子系统可被 Cargo feature 剔除。
10. **次级宿主可组合。** 每个可选能力、服务、适配器与策略都能在没有 `loom-coding-agent` 的情况下启用、替换或关闭。

错误映射保持领域无关的 `LoomError` 约定：

- 缺少能力要求：`ErrorKind::Permission`，`missing requirement: <token>`；
- 过期 generation：`stale extension generation`；
- 未知或过期 lease：`ErrorKind::Permission`，`details.code = "context_lease_expired"`；
- 能力/作用域拒绝：`CapabilityDenied` / `ScopeDenied`；
- 安装能力扩展但未同意：`PackageError::ConsentRequired{added}`；
- 服务不可用、参数无效、所有权违规、取消与内部错误分类保持既有 `ServiceError` 语义；
- hook/middleware 的 fail-closed 错误终止当前操作；`Notify` 错误被记录、计数并在达到阈值后跳过该 handler。

---

## 13. 微内核分层、Crate 职责与次级宿主

| Crate | 归属职责 | 次级宿主控制方式 |
| :--- | :--- | :--- |
| `loom-core` | 最小循环、`Tool`/`Hook`/`Middleware`/模型/权限/事件契约；不依赖任何扩展概念 | 注入 provider、工具、hooks、middleware；零 I/O、零应用假设 |
| `loom-ext` | 纯零 I/O ABI：origin、manifest、capability、scope、contribution、adapter、service、policy、runtime 类型；目标增加共享决策与 lease schema | 自定义适配器、服务、scope policy；或不启用扩展 host |
| `loom-ext-host` | `CompositeExtensionHost`（阶段式原子 reload、generation 时钟）、`ScopedServiceRouter`、`StaticRustAdapter`、标准服务 | 替换 host/service/policy；自定义 reload 策略；或完全不构造 |
| `loom-script` | Lua 运行时适配器：隔离 VM、指令计数取消、host service 桥、发现与包校验 | feature 门控 `scripting`；禁用时不构造 VM 适配器 |
| `loom-ext-rpc` | 进程外 JSON-RPC 适配器：握手、能力协商、取消、进程组、有界 IO | 可选适配器；可替换或关闭 |
| `loom-packages` | 源、校验、lockfile、摘要、同意、依赖图、回滚、本地链接、registry、内嵌包物化、静态 inspect | 注入 `PackageValidator` 与同意处理器；替换源；或关闭打包功能 |
| `loom-ui-contract` | 纯零 I/O 协议描述符、`ui://` 声明与状态 | 前端可选择是否消费；宿主可禁止 UI 能力 |
| `loom-runtime` | `ExtensionHostSpec`、`RuntimeExtensionController`、会话发现与 reload、标准服务实现、资源合并、工具覆盖与 `tool_search` | 通过 `ExtensionHostSpec`/`SessionOptions` 逐项启用/替换/禁用 |
| `loom-session` | 扩展命名空间条目、状态、JSONL 持久化与投影 | 选择 store 实现；可省略持久扩展状态 |
| `loom-resources` | 技能/提示/主题发现、`SkillTool` 与包资源 | 注入发现钩子/过滤器；可禁用资源 |
| `loom-compaction` | 压缩 middleware 与 handler，感知 context 与取消 | 替换 handler 或禁用压缩 |
| `loom-subagent` | 子代理定义、派生与隔离、`ChildContextManifest`、返回预算 | 替换/关闭定义来源与派生策略 |
| `loom-protocol` / `loom-app-server` | `extension/*`、自定义 `ext/<id>/<method>`、UI/状态事件、能力门控 | 自定义 backend 与 capability 门控；可选方法 |
| `loom-embed` | `EmbeddingBuilder`、`ExtensionHostOption`、会话/app-server 组合 | 注入 host/spec/controller 或 `Disabled`；`in_memory()` 默认禁用 |
| `loom-coding-agent` | `builtin:*` 元数据与 `BuiltinPolicy`、内嵌 `loom-goal`、`.loom` 默认值、`loom ext` CLI、参考宿主接线 | 永远不是 harness 依赖 |
| `loom-secondary-host` / `loom-testing` | 无 coding-agent 的启用/替换/禁用证明；离线夹具与跨运行时一致性测试 | 验证每个接缝独立可用 |

---

## 14. 实施状态与验证策略

微内核扩展补全的核心契约已全部落地，并配有回归测试与次级宿主证明：

1. **共享决策、支持矩阵与能力分级（已落地）。** `loom_ext::abi::wire` 决策契约在 Rust/Lua/RPC 间共享；数据面能力（`context:read`、`prompt:modify`、opt-in `model:request`、`tool:intercept`）与 opt-in `mcp:register` 在加载期强制校验；`RuntimeSupportMatrix` 在激活前拒绝不支持的 hook/middleware/能力；`AbiManifest::check_api_version` 在全部三种适配器上统一执行。
2. **Per-call lease 与 task-local 隔离（已落地）。** `CompositeHostBuilder::build()` 无条件启用 `router.set_require_call_leases(true)`；`ServiceCall` 携带 `lease: Option<CallLease>`；`StaticRustAdapter` 通过 task-local lease 包装器（`static_lease_wrappers.rs`）隔离并发原生调用。
3. **单次加载三阶段原子 reload 与目录代次（已落地）。** `prepare_reload_inner` 单次加载候选而不重复 `preview + load`；`commit_reload` 先执行同步原子内存提交再发异步 broker 通知与 `SessionStart`；`on_reloaded` 在提交前调用、`on_committed` 在提交后调用；reload/撤销提升 `catalog_generation` 并打开新 `ContextEpoch`。
4. **三运行时对齐与 16 个标准宿主服务（已落地）。** Native、Lua 与 RPC 共享 hooks、全部 4 个 middleware 点位、`ext/<id>/<method>` 原子分发、`tool_groups`、`prompt_sections`、`mcp_servers`、`custom_points`、`command/complete` 以及结构化 `{ suspend = ... }` 工具挂起。标准服务涵盖 `session_log`、`session_control`（含 `handoff`）、`input_admission`、`nested_tool`、`ui`、`bus`、`cache`、`jobs`、`subagent`、`timer`、`board`、`artifacts`、`tasks`、`tool_catalog`、`tool_control` 与 `model_control`。
5. **持久挂起、settle 边界、自定义点位与资源（已落地）。** `ToolResumeContext` + 64 KiB 有界 `checkpoint` + 宿主派生 `interaction_id`；`Hook::before_settle` + `ForceContinue` 强制 `reason` + 原子 `PendingBoundaryEntry` 批次 + 跨唤醒 `max_settled_wake_continuations` 预算；`CustomPointDescriptor` + `RESERVED_BUILTIN_EVENT_NAMES` + JSON Schema 校验 + `dispatch_custom_point`；`ThemeDescriptor` 与 `ResourceKind::Custom`（`ResourceSet.custom`，支持 `ResourceFilterSet`）。

**Deferred / Future Track**（[系统优化计划 §6](system-optimization-plan.md#6-延后--未来轨道)）：

- **高级包生态特性**——可移植 Agent Plugins 1.1 / Agent Skills / MCP 配置导入器、完整 semver `depends_on` 求解器，以及不可变的 `<id>/<version|digest>` 缓存 + `data/<id>` 目录。
- **MCP 2026-07-28 无状态协议升级**——`server/discover`、MRTR、`subscriptions/listen`、`ttlMs`/`cacheScope`。
- **内置能力迁移**——将 `loom-coding-agent` 内置工具/hook/middleware/command 贡献体经 `StaticRustAdapter` 迁入 `NativeExtension`。

### 验证策略

- **ABI 与适配器一致性：** 同一脚本化场景在 native、Lua、RPC 上产生逐字节相同的决策与排序；不支持的贡献/点位在握手时被拒绝；畸形返回 fail closed。
- **世代与重载：** 阶段顺序、旧 `session_shutdown`、bus drain、旧 job 取消、UI 描述符清理、候选失败保留旧 generation、stale 回调失败、并发调用不串用身份/scope。
- **能力与同意：** 必需/可选能力求交；缺失能力加载失败；升级按差集同意；原路径本地链接扩权被拒；scope 策略对 subagent/custom 默认拒绝；禁用开关零构造。
- **包系统：** 归档限制、符号链接/路径逃逸、摘要篡改、lockfile 来源固定、依赖图、回滚重校验、内嵌包受信物化、静态 inspect 不执行代码。
- **hooks/middleware：** 五种 dispatch 语义、超时/取消/熔断、共享 deadline、嵌套回调、决策 schema 字节一致、`MiddlewareReport`。
- **上下文与审批：** 扩展 `request_context` 的 S3 预算与 `untrusted` provenance、`ContextHandle` 读取授权、reload 打开 epoch、审批绑定参数摘要与 generation、恢复后 lease 重新检查。
- **次级宿主：** `loom-secondary-host` 与 `loom-embed` 测试无需 `loom-coding-agent` 即可启用、替换或禁用每个接缝。

---

## 15. 刻意的设计取舍

1. **单一异步 ABI + 多运行时适配器，而不是每种语言一套扩展 API。** 适配器要承担协议与能力对齐成本，但三种运行时共享同一决策、能力与生命周期语义。
2. **能力是授权/同意/归因，不是沙箱。** `loom-harness` 不提供 OS、容器或 WASM 沙箱契约或后端（已移除 `SandboxPolicy`/`SandboxBackend`）。文档必须诚实说明隔离边界；OS 隔离严格属于外部宿主职责，而非让 capability token 冒充安全保证。
3. **Lua 进程内受信，RPC 作为可选进程外边界。** 保留脚本开发体验与低延迟；不把 RPC 包装成安全沙箱，也不重复实现 Claude Code 式 shell hook 运行时。
4. **声明式包，无安装期代码。** 放弃安装脚本的便利，换取可静态校验、可回滚、可精确同意；构建步骤留给包作者的外部发布流程。
5. **不可变 generation + 三阶段原子 reload，而不是原地热替换。** 旧回调与在途 turn 可能失败而不是看到混合状态，换来可推理的失效语义与确定性 bus drain。
6. **闭合决策目录 + 类型化 serde 枚举 + 显式点位声明。** 拒绝任意表达式语言与退出码协议，换取跨运行时一致、可测试且不 fail-open 的拦截（`HookContribution` + `FilteredPointHook`；无 `matcher` 字段）。
7. **宿主拥有 builtin 策略、slot 顺序与能力目录。** 扩展不能覆盖宿主的执行顺序与信任决策；内置能力通过同一 ABI 参与替换/禁用，但替换规则由宿主声明。
8. **可移植包格式作为导入层，而不是第二套运行时 *（Deferred / Future Track）*。** 后续加入时，Agent Plugins/Agent Skills/MCP 导入统一归一到本仓库的 manifest、资源与贡献模型，而不新增第二套运行时。
9. **显式 per-call 身份与 lease，而不是 ambient scope。** 签名与传递成本更高，但并发、子代理、重载与重启下的归因不会漂移。
10. **静态 registry 留在 harness，托管 marketplace 与签名 PKI 留给宿主。** 内核只保证摘要、锁定、同意与可注入验证；发现渠道与发布治理不属于微内核。

扩展系统让每个能力都有归属层、每种贡献都有明确消费者、每次调用都有可验证身份、每次变化都有不可变世代。上下文工程随后再决定：这些扩展结果中的哪些非敏感内容，值得消耗模型的注意力。

## 参考资料

- [Agent Skills 规范](https://agentskills.io/specification)
- [Agent Plugins 1.1 规范](https://agent-plugins.org/specification)
- [Model Context Protocol 规范（2026-07-28）](https://modelcontextprotocol.io/specification/2026-07-28/changelog)
- [MCP Registry](https://github.com/modelcontextprotocol/registry)
- [Claude Code 插件文档](https://code.claude.com/docs/en/plugins)
- [Claude Code Hooks 参考](https://code.claude.com/docs/en/hooks)
- [OpenAI Codex 配置参考](https://developers.openai.com/codex/config-reference)
- [OpenAI Codex 插件构建](https://developers.openai.com/plugins/build/plugins)
- [OpenAI Codex App Server](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md)
- [Zed 扩展能力](https://zed.dev/docs/extensions/capabilities)
- [pi-mono 扩展](https://github.com/badlogic/pi-mono)
- [OpenCode 插件](https://opencode.ai/docs/plugins/)
- [Cline 插件](https://docs.cline.bot/customization/plugins)
- [WASI Preview 2 能力安全](https://www.systemshardening.com/articles/wasm/wasi-preview-2-capabilities/)
